//! Pure WOLF map scene, actor movement, route execution, passability, page reselection,
//! triggers, tile replacement (`242`), camera control (`281`), and `130`/`173`/`201`/`202` state.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_scene.rs`, `native_scene/{route,route/path,route_host,
//! tile_commands,trigger}.rs`, `startup.rs`: `9440C0`, `9D27D0`, `9F16E0`, `9F4FB0`, `9F63E0`,
//! `9F6900`, `9F8AA0`, `9FEDE0`, `9FF930`, `A1F9B0`, `429370`).
//!
//! Version-agnostic across WOLF 2.x (16 tileset slots) and WOLF 3.x (32 tileset slots).
//! Emits pure GPU-ready [`DrawQuad`] lists via [`crate::tile_actor::emit_map_scene_quads`] with
//! zero CPU pixel compositing.

use crate::arithmetic::{DatabaseAddress, DatabaseKind, WolfInteger};
use crate::host::{InputPolicy, InputState};
use crate::picture::SwingState;
use crate::render_scene::{
    BlendMode, DrawQuad, QuadGeometry, RenderLayer, SceneZoom, TextureRef, UvRect,
};
use crate::tile_actor::{
    MapActorRenderInput, MapViewportInput, TileActorError, WOLF1_TILESET_SLOTS,
    WOLF2_TILESET_SLOTS, WOLF3_TILESET_SLOTS, emit_map_scene_quads,
};
use crate::world::{DatabaseValue, VarContext, WorldError, WorldState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use thiserror::Error;
use wolf_data::{GameConfig, Map, MapEvent, MoveData, Page, RawCommand, RouteCommand, TileSet};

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
        if !self.continuous && self.remaining_ticks > 0 {
            self.remaining_ticks -= 1;
            if self.remaining_ticks == 0 {
                self.power = 0;
            }
        }
        if self.vertical_remaining_ticks > 0 {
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

/// Active parabolic jump state (`9F16E0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpState {
    pub total_ticks: i32,
    pub remaining_ticks: i32,
    pub from_quarters: [i32; 2],
    pub to_quarters: [i32; 2],
}

impl JumpState {
    /// Computes the IDA-verified vertical jump arc offset in pixels (`9F16E0`).
    ///
    /// Formula: `((peak^2 - (rem - peak)^2) * 3) / (160 / tile_px).max(1) + height_offset`.
    pub fn vertical_offset_pixels(&self, tile_px: u32, height_offset: i32) -> i32 {
        let peak = i64::from(self.total_ticks) / 2;
        let delta = i64::from(self.remaining_ticks) - peak;
        let denom = (160 / i64::from(tile_px.max(1))).max(1);
        let arc = ((peak * peak - delta * delta) * 3) / denom;
        (arc as i32).saturating_add(height_offset)
    }
}

/// Smooth quarter-pixel motion between two half-tile coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepMotion {
    pub from_quarters: [i32; 2],
    pub to_quarters: [i32; 2],
    pub total_ticks: i32,
    pub elapsed_ticks: i32,
}

fn default_true() -> bool {
    true
}

/// Active movement route attached to an actor by page autonomy or opcode `201`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRoute {
    pub commands: Vec<RouteCommand>,
    pub cursor: usize,
    pub repeat: bool,
    pub skip_blocked: bool,
    pub wait_frames: i32,
    pub path_goal: Option<[i32; 2]>,
    pub path_nodes: VecDeque<[i32; 2]>,
    /// `true` when installed by opcode `201` (`SetMoveRoute`); `false` for page autonomous routes (`move_type == 1`).
    #[serde(default)]
    pub forced: bool,
    /// Whether an active A* `path_goal` avoids other events (`59`: `false`, `60`/`61`: `true`).
    #[serde(default = "default_true")]
    pub path_avoid_events: bool,
    /// Whether an active A* `path_goal` allows 8-way diagonal steps (`61`: `true`).
    #[serde(default)]
    pub path_allow_diagonal: bool,
}

/// Active `290` `0x01` character flash (linearly decaying RGB tint over `duration` ticks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorFlash {
    pub channels: [i16; 3],
    pub duration: i32,
    pub remaining: i32,
}

impl ActorFlash {
    pub fn current(self) -> [i32; 3] {
        if self.duration <= 0 || self.remaining <= 0 {
            return [0; 3];
        }
        // IDA `dec_9B2320.c` L255: channels stored in `[-100, 100]` and scaled by `2.55`.
        let ratio = 1000_i64 * i64::from(self.remaining) / i64::from(self.duration.max(1));
        self.channels.map(|c| {
            let scaled = (ratio * i64::from(c)) / 1000;
            (scaled as f64 * 2.55) as i32
        })
    }

    pub fn tick(&mut self) -> bool {
        if self.remaining > 0 {
            self.remaining -= 1;
        }
        self.remaining > 0
    }
}

/// Persistent tweened `290` `0x21` character RGB color tone.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorToneTween {
    pub from: [i16; 3],
    pub to: [i16; 3],
    pub duration: i32,
    pub remaining: i32,
}

impl ActorToneTween {
    pub fn set(&mut self, target: [i32; 3], duration: i32) {
        let clamped = target.map(|v| v.clamp(-255, 255) as i16);
        let duration = duration.max(0);
        if duration == 0 {
            self.from = clamped;
            self.to = clamped;
            self.duration = 0;
            self.remaining = 0;
        } else {
            let cur = self.current();
            self.from = cur.map(|v| v.clamp(-255, 255) as i16);
            self.to = clamped;
            self.duration = duration;
            self.remaining = duration;
        }
    }

    pub fn current(self) -> [i32; 3] {
        if self.duration <= 0 || self.remaining <= 0 {
            return self.to.map(i32::from);
        }
        std::array::from_fn(|i| {
            let to = i64::from(self.to[i]);
            let from = i64::from(self.from[i]);
            (to + (from - to) * i64::from(self.remaining) / i64::from(self.duration.max(1))) as i32
        })
    }

    pub fn tick(&mut self) {
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.from = self.to;
            }
        }
    }
}

/// Active `290` `0x21` (auto-blink triangle wave) / `0x31` (auto-flash sawtooth wave) shared
/// periodic character color pulse (`period <= 0` clears; IDA `sub_A12A00` / `dec_9B2320.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorAutoFlash {
    /// Clamped RGB offsets in `[-100, 100]` (multiplied by `2.55` at render time).
    pub channels: [i16; 3],
    pub period: i32,
    pub phase: i32,
    /// `false` = `0x21` triangle wave (`2*period`, `abs(phase - period)/period`);
    /// `true` = `0x31` sawtooth wave (`period`, `(period - phase)/period`).
    #[serde(default)]
    pub sawtooth: bool,
}

impl ActorAutoFlash {
    pub fn current(self) -> [i32; 3] {
        if self.period <= 0 {
            return [0; 3];
        }
        let p = i64::from(self.period.max(1));
        let num = if self.sawtooth {
            p - i64::from(self.phase)
        } else {
            (i64::from(self.phase) - p).abs()
        };
        let ratio = 1000_i64 * num / p;
        self.channels.map(|c| {
            let scaled = (ratio * i64::from(c)) / 1000;
            (scaled as f64 * 2.55) as i32
        })
    }

    pub fn tick(&mut self) {
        if self.period > 0 {
            let cycle = if self.sawtooth {
                self.period
            } else {
                self.period.saturating_mul(2)
            };
            self.phase = (self.phase + 1) % cycle.max(1);
        }
    }
}

/// Linear integer scalar tween used for `290` `0x61` (`height_offset`) and `0x71` (`offset_x`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScalarTween {
    pub from: i32,
    pub to: i32,
    pub duration: i32,
    pub remaining: i32,
}

impl ScalarTween {
    pub const fn new(from: i32, to: i32, duration: i32) -> Self {
        Self {
            from,
            to,
            duration,
            remaining: duration,
        }
    }

    pub fn current(self) -> i32 {
        if self.duration <= 0 || self.remaining <= 0 {
            return self.to;
        }
        (i64::from(self.to)
            + (i64::from(self.from) - i64::from(self.to)) * i64::from(self.remaining)
                / i64::from(self.duration.max(1))) as i32
    }

    pub fn tick(&mut self) -> (i32, bool) {
        if self.remaining > 0 {
            self.remaining -= 1;
        }
        (self.current(), self.remaining > 0)
    }
}

fn default_standing_frame() -> i16 {
    1
}

/// Runtime state of the player (`id = -2`) or a map event (`id >= 0`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorState {
    pub id: i32,
    /// Logical position in WOLF half-tile units (`x2, y2`).
    pub position: [i32; 2],
    /// Smooth visual position in quarter-pixel units (`x2 * tile_px * 2`, `y2 * tile_px * 2`).
    pub render_quarters: [i32; 2],
    /// Facing direction in numpad layout (`1..=9`, default `2` = down).
    pub direction: i16,
    /// Current animation pattern frame (`0..patterns`).
    pub frame: i16,
    /// Per-actor resting/standing pattern frame (initialized from `page.graphic.frame` / `patterns`,
    /// updated by route `50..=52 | 56..=57`, restored on jump/idle per IDA `route.rs:129`).
    #[serde(default = "default_standing_frame")]
    pub standing_frame: i16,
    pub anim_counter: i32,
    pub opacity: u8,
    pub blend: BlendMode,
    pub graphic: String,
    pub tile_id: i32,
    pub through: bool,
    /// Collision half-height flag from `page.flags & 0x20` (separate from movement `step_width`).
    pub half_height: bool,
    /// Movement step width in half-tile units (`1` = half-tile, `2` = full-tile; reset from `Game.dat` `configuration[8]` on page activation).
    pub step_width: i32,
    pub direction_fix: bool,
    pub walk_anim: bool,
    pub step_anim: bool,
    pub above_player: bool,
    pub move_speed: u8,
    pub move_frequency: u8,
    pub anim_speed: u8,
    pub move_type: u8,
    /// Page trigger expansion `[extra_x, extra_y]` in half-tile units.
    pub trigger_expansion: [i32; 2],
    pub height_offset: i32,
    pub erased: bool,
    pub active_page: Option<usize>,
    pub jump: Option<JumpState>,
    pub step: Option<StepMotion>,
    pub route: Option<ActiveRoute>,
    /// True during the tick an actor completed or attempted a movement step (for touch triggers).
    pub moved_this_tick: bool,
    /// Target half-tile bumped when blocked (used for touch triggers on blocked steps).
    pub bumped_target: Option<[i32; 2]>,
    /// Target half-tile bumped during VM-phase `201` execution (carried into the next tick's
    /// `scan_touch_triggers` so forced `201` collisions with a stationary player fire `trigger == 4`).
    #[serde(skip)]
    pub pending_vm_bump: Option<[i32; 2]>,
    /// Cooldown counter for autonomous page movement (`move_frequency`).
    pub auto_cooldown: i32,
    /// Horizontal pixel offset (`290` `0x71`, `9_1xx_xx7` `X座標ずらし`).
    #[serde(default)]
    pub offset_x: i32,
    /// Vertical pixel offset (`9_1xx_xx8` `Y座標ずらし`).
    #[serde(default)]
    pub offset_y: i32,
    /// Page shadow graphic ID (`page.shadow_graphic`, exposed via `9_1xx_xx5` `影グラフィック番号`).
    #[serde(default)]
    pub shadow_graphic: u8,
    /// Autonomous page route (`move_type == 1`, `9F8F65`/`A04534`) preserved across forced `201` routes.
    #[serde(default)]
    pub page_route: Option<ActiveRoute>,
    /// Active tween for `height_offset` (`290` `0x61`).
    #[serde(default)]
    pub height_tween: Option<ScalarTween>,
    /// Active tween for `offset_x` (`290` `0x71`).
    #[serde(default)]
    pub offset_x_tween: Option<ScalarTween>,
    /// Additive opacity delta (`290` `0x41`, `GamePro.exe` `0xa2c9e6`, `0x9cabd5..0x9cac06`).
    #[serde(default)]
    pub opacity_offset: i32,
    /// Active tween for `opacity_offset` (`290` `0x41`).
    #[serde(default)]
    pub opacity_offset_tween: Option<ScalarTween>,
    /// Continuous walk animation override while stationary (`290` `0x81`, `GamePro.exe` `0xa2cabd`, `0x9f1010`).
    #[serde(default)]
    pub force_walk_anim: bool,
    /// Active character flash (`290` `0x01`).
    #[serde(default)]
    pub flash: Option<ActorFlash>,
    /// Active character shake (`290` `0x11`).
    #[serde(default)]
    pub shake: Option<SwingState>,
    /// Persistent tweened character color tone (`290` `0x21`).
    #[serde(default)]
    pub color_tone: ActorToneTween,
    /// Active periodic character auto-flash (`290` `0x31`).
    #[serde(default)]
    pub auto_flash: Option<ActorAutoFlash>,
    /// Forced 1-based CharaChip sprite cell override (`290` `0x51`; `None` = normal anim).
    #[serde(default)]
    pub forced_cell: Option<u32>,
    /// Overlay CharaChip layers (`290` `0x331`; key `< 0` behind actor, `> 0` in front).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overlay_graphics: BTreeMap<i32, String>,
    /// Whether the active ScreenMask clips this actor (`290` `0x73`/`0x83`/`0x03`).
    #[serde(default)]
    pub masked: bool,
    /// Consecutive idle ticks since this actor last stepped or jumped (IDA `route.rs:544-660`).
    #[serde(default)]
    pub idle_ticks: i32,
    /// Recent-movement hysteresis counter (`4` while moving, `-1`/tick when idle).
    #[serde(default)]
    pub recent_movement: i32,
    /// Ping-pong walk-animation step direction (`false` = forward `+1`, `true` = reverse `-1`;
    /// used when `Game.dat cfg[34] == 0`, IDA `sub_9D7120` `0x9D73BA`).
    #[serde(default)]
    pub anim_reverse: bool,
}

impl ActorState {
    fn new_player(
        x2: i32,
        y2: i32,
        tile_px: u32,
        graphic: String,
        step_width: i32,
        half_height: bool,
        standing_frame: i16,
    ) -> Self {
        let q = half_to_quarters([x2, y2], tile_px);
        Self {
            id: PLAYER_ACTOR_ID,
            position: [x2, y2],
            render_quarters: q,
            direction: 2,
            frame: standing_frame,
            standing_frame,
            anim_counter: 0,
            opacity: 255,
            blend: BlendMode::Normal,
            graphic,
            tile_id: -1,
            through: false,
            half_height,
            step_width,
            direction_fix: false,
            walk_anim: true,
            step_anim: false,
            above_player: false,
            move_speed: 3,
            move_frequency: 5,
            anim_speed: 2,
            move_type: 0,
            trigger_expansion: [0, 0],
            height_offset: 0,
            erased: false,
            active_page: None,
            jump: None,
            step: None,
            route: None,
            moved_this_tick: false,
            bumped_target: None,
            pending_vm_bump: None,
            auto_cooldown: 0,
            offset_x: 0,
            offset_y: 0,
            shadow_graphic: 0,
            page_route: None,
            height_tween: None,
            offset_x_tween: None,
            opacity_offset: 0,
            opacity_offset_tween: None,
            force_walk_anim: false,
            flash: None,
            shake: None,
            color_tone: ActorToneTween::default(),
            auto_flash: None,
            forced_cell: None,
            overlay_graphics: BTreeMap::new(),
            masked: false,
            idle_ticks: 0,
            recent_movement: 0,
            anim_reverse: false,
        }
    }

    fn new_follower(
        id: i32,
        x2: i32,
        y2: i32,
        tile_px: u32,
        step_width: i32,
        standing_frame: i16,
    ) -> Self {
        let mut a = Self::new_player(
            x2,
            y2,
            tile_px,
            String::new(),
            step_width,
            false,
            standing_frame,
        );
        a.id = id;
        a.through = true;
        a
    }

    fn new_event(event: &MapEvent, tile_px: u32, step_width: i32) -> Self {
        // IDA `native_scene.rs:179-191`: page 0 flags `0x80` shifts initial X by `-0.5` tile
        // and `0x40` shifts initial Y by `-0.5` tile.
        let p0_flags = event.pages.first().map_or(0, |p| p.flags);
        let pos = [
            (event.x as i32) * 2 - i32::from((p0_flags & 0x80) != 0),
            (event.y as i32) * 2 - i32::from((p0_flags & 0x40) != 0),
        ];
        Self {
            id: event.id as i32,
            position: pos,
            render_quarters: half_to_quarters(pos, tile_px),
            direction: 2,
            frame: 1,
            standing_frame: 1,
            anim_counter: 0,
            opacity: 255,
            blend: BlendMode::Normal,
            graphic: String::new(),
            tile_id: -1,
            through: false,
            half_height: false,
            step_width,
            direction_fix: false,
            walk_anim: true,
            step_anim: false,
            above_player: false,
            move_speed: 3,
            move_frequency: 3,
            anim_speed: 2,
            move_type: 0,
            trigger_expansion: [0, 0],
            height_offset: 0,
            erased: false,
            active_page: None,
            jump: None,
            step: None,
            route: None,
            moved_this_tick: false,
            bumped_target: None,
            pending_vm_bump: None,
            auto_cooldown: 0,
            offset_x: 0,
            offset_y: 0,
            shadow_graphic: 0,
            page_route: None,
            height_tween: None,
            offset_x_tween: None,
            opacity_offset: 0,
            opacity_offset_tween: None,
            force_walk_anim: false,
            flash: None,
            shake: None,
            color_tone: ActorToneTween::default(),
            auto_flash: None,
            forced_cell: None,
            overlay_graphics: BTreeMap::new(),
            masked: false,
            idle_ticks: 0,
            recent_movement: 0,
            anim_reverse: false,
        }
    }

    /// Advances all `290` character visual effects on this actor by one 60Hz tick.
    pub fn tick_effects(&mut self) {
        if let Some(mut flash) = self.flash {
            self.flash = flash.tick().then_some(flash);
        }
        if let Some(mut shake) = self.shake {
            shake.tick();
            self.shake = (shake.count > 0).then_some(shake);
        }
        self.color_tone.tick();
        if let Some(auto) = &mut self.auto_flash {
            auto.tick();
        }
        if let Some(mut tween) = self.height_tween {
            let (val, active) = tween.tick();
            self.height_offset = val;
            self.height_tween = active.then_some(tween);
        }
        if let Some(mut tween) = self.offset_x_tween {
            let (val, active) = tween.tick();
            self.offset_x = val;
            self.offset_x_tween = active.then_some(tween);
        }
        if let Some(mut tween) = self.opacity_offset_tween {
            let (val, active) = tween.tick();
            self.opacity_offset = val;
            self.opacity_offset_tween = active.then_some(tween);
        }
    }

    /// Returns effective draw opacity (`(opacity + opacity_offset).clamp(0, 255)`, `GamePro.exe` `0x9cabd5`).
    pub const fn effective_opacity(&self) -> u8 {
        let sum = (self.opacity as i32).saturating_add(self.opacity_offset);
        if sum <= 0 {
            0
        } else if sum >= 255 {
            255
        } else {
            sum as u8
        }
    }

    /// Returns the combined DxLib RGB tint from `0x01` flash, `0x21` tone, and `0x31` auto-flash.
    pub fn combined_tint(&self) -> [i16; 3] {
        let f = self.flash.map(ActorFlash::current).unwrap_or([0; 3]);
        let t = self.color_tone.current();
        let a = self
            .auto_flash
            .map(ActorAutoFlash::current)
            .unwrap_or([0; 3]);
        std::array::from_fn(|i| {
            (f[i] + t[i] + a[i]).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        })
    }

    /// Returns `[dx, dy]` screen-pixel offsets combining `0x71`/`9_1xx_xx7..8` offsets and `0x11` shake.
    pub fn effect_offset_pixels(&self) -> [i32; 2] {
        let (sx, sy) = self.shake.map(SwingState::offset).unwrap_or((0, 0));
        [
            self.offset_x.saturating_add(sx),
            self.offset_y.saturating_add(sy),
        ]
    }

    /// Returns `true` if the actor is currently executing a step, jump, or route.
    pub fn is_busy(&self) -> bool {
        self.step.is_some() || self.jump.is_some() || self.route.is_some()
    }

    /// Returns the actor's step width in half-tiles (`1` in half-tile mode, `2` in full-tile mode).
    pub const fn step_width(&self) -> i32 {
        self.step_width
    }

    /// Applies page graphic/flags/movement attributes (`9F8EB3..9F8F61`, `route.rs:260-285`),
    /// respecting `page.page_transfer` direction/frame retention on page reselection and resetting
    /// `step_width` from `configured_step_mode` (`9F8EA7`).
    fn apply_page(
        &mut self,
        page: &Page,
        page_idx: usize,
        reselect: bool,
        configured_step_mode: u8,
    ) {
        let retain = reselect && page.page_transfer.is_some_and(|flag| flag != 0);

        self.active_page = Some(page_idx);
        // 9F8E08/9F8E10: graphic, tile_id, opacity, and blend always update from the new page.
        self.tile_id = page.graphic.tile_id;
        self.graphic = page.graphic.name.as_str().to_owned();
        self.opacity = page.graphic.opacity;
        self.blend = decode_page_blend(page.graphic.render_mode);
        if !retain {
            self.direction = decode_page_direction(page.graphic.direction);
            self.standing_frame = i16::from(page.graphic.frame);
            self.frame = self.standing_frame;
            self.anim_reverse = false;
            self.overlay_graphics.clear();
        }

        // Exact IDA-verified page.flags bit layout (`route.rs:271-276`):
        // 0x01 = stationary (step) animation, 0x02 = walking animation,
        // 0x04 = direction fixed, 0x08 = through, 0x10 = above player, 0x20 = half-height collision.
        self.step_anim = (page.flags & 0x01) != 0;
        self.walk_anim = (page.flags & 0x02) != 0;
        self.direction_fix = (page.flags & 0x04) != 0;
        self.through = (page.flags & 0x08) != 0;
        self.above_player = (page.flags & 0x10) != 0;
        self.half_height = (page.flags & 0x20) != 0;
        // 9F8EA7: page activation resets route-modified step width from Game.dat configuration[8].
        self.step_width = 1 + i32::from(configured_step_mode == 1);

        self.anim_speed = page.movement.animation_speed;
        self.move_speed = page.movement.move_speed;
        self.move_frequency = page.movement.move_frequency;
        self.move_type = page.movement.move_type;
        self.shadow_graphic = page.shadow_graphic;
        self.trigger_expansion = [
            i32::from(page.collision_width),
            i32::from(page.collision_height),
        ];

        // IDA WOLF spec (`GamePro.exe` `9F8F65`/`A04534`, `wolf-rs` `route.rs:283, 286, 632`):
        // `move_type`: 0 = Fixed, 1 = Custom Route (`page.routes`), 2 = Random Move, 3 = Approach Player.
        // Always update autonomous `page_route` even while a forced `201` route is running, and
        // install it into `route` immediately when no forced route is active.
        let new_page_route = if page.movement.move_type == 1 && !page.routes.is_empty() {
            Some(ActiveRoute {
                commands: page.routes.clone(),
                cursor: 0,
                repeat: (page.route_flags & 1) != 0,
                skip_blocked: (page.route_flags & 2) != 0,
                wait_frames: 0,
                path_goal: None,
                path_nodes: VecDeque::new(),
                forced: false,
                path_avoid_events: true,
                path_allow_diagonal: false,
            })
        } else {
            None
        };
        self.page_route = new_page_route.clone();
        if !self.route.as_ref().is_some_and(|r| r.forced) {
            self.route = new_page_route;
        }
    }

    fn jump_offset_pixels(&self, tile_px: u32) -> i32 {
        self.jump.map_or(self.height_offset, |j| {
            j.vertical_offset_pixels(tile_px, self.height_offset)
        })
    }

    fn to_render_input(&self, tile_px: u32) -> Option<MapActorRenderInput> {
        if self.erased {
            return None;
        }
        if self.id >= 0 && self.active_page.is_none() {
            return None;
        }
        if self.tile_id < 0 && self.graphic.is_empty() && self.overlay_graphics.is_empty() {
            return None;
        }
        Some(MapActorRenderInput {
            id: self.id,
            position_half_tiles: self.position,
            render_quarters: self.render_quarters,
            jump_offset_pixels: self.jump_offset_pixels(tile_px),
            offset_pixels: self.effect_offset_pixels(),
            graphic: self.graphic.clone(),
            tile_id: self.tile_id,
            direction: self.direction,
            frame: self.frame,
            animated: self.step.is_some()
                || self.step_anim
                || (self.force_walk_anim && self.walk_anim),
            forced_cell: self.forced_cell,
            opacity: self.effective_opacity(),
            rgb_tint: self.combined_tint(),
            blend: self.blend,
            masked: self.masked,
            through: self.through,
            above_player: self.above_player,
            overlay_graphics: self
                .overlay_graphics
                .iter()
                .map(|(&slot, path)| (slot, path.clone()))
                .collect(),
        })
    }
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

/// Default WOLF quarter-pixel/tick walking speed table (`Game.dat` words `1..=14`).
pub const DEFAULT_WALKING_SPEEDS: [i16; 7] = [1, 2, 4, 8, 16, 32, 64];

fn default_walking_speeds() -> [i16; 7] {
    DEFAULT_WALKING_SPEEDS
}

fn default_diagonal_percent() -> [i32; 2] {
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

const fn default_parallax_none() -> i32 {
    -1
}

fn default_fog_none() -> i32 {
    -1
}

fn default_fog_opacity() -> i32 {
    255
}

fn normalize_fog_path(raw: &str) -> String {
    raw.trim().replace('\\', "/")
}

/// Resolves a fog image path against `dimensions`, trying the normalized path directly first,
/// then stripping a leading `Data/` prefix (case-insensitive), then prepending `Picture/` when
/// not already under `Picture/`.
pub fn resolve_fog_image_dimensions(
    raw_path: &str,
    dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
) -> Option<(String, [u32; 2])> {
    if raw_path.is_empty() {
        return None;
    }
    if let Ok(dims) = dimensions(raw_path) {
        return Some((raw_path.to_owned(), dims));
    }
    let stripped = if raw_path
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
    {
        let s = &raw_path[5..];
        if let Ok(dims) = dimensions(s) {
            return Some((s.to_owned(), dims));
        }
        s
    } else {
        raw_path
    };
    if !stripped
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("picture/"))
    {
        let prefixed = format!("Picture/{stripped}");
        if let Ok(dims) = dimensions(&prefixed) {
            return Some((prefixed, dims));
        }
    }
    None
}

/// Native WOLF RPG Editor map parallax background (`遠景`, `imouto_game.exe` `0x4c85c0`,
/// `0x4c9100..0x4c92aa`, `0x4c7d60..0x4c81cf`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapParallaxState {
    /// Active parallax image path (empty = parallax disabled).
    #[serde(default)]
    pub path: String,
    /// Horizontal auto-scroll speed in 1/8-pixel units per tick (`Sys[67]`).
    #[serde(default)]
    pub scroll_x: i32,
    /// Vertical auto-scroll speed in 1/8-pixel units per tick (`Sys[68]`).
    #[serde(default)]
    pub scroll_y: i32,
    /// Camera-sync divisor (`0` = fixed to viewport, `1` = 1:1 with map camera, `2` = half-speed).
    #[serde(default)]
    pub map_sync: i32,
    /// Horizontal 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_x: i64,
    /// Vertical 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_y: i64,
    /// Last parallax ID synced with `Sys[66]` (`-1` none, `-3` inline, `>= 0` `SysDB[13]` row).
    #[serde(default = "default_parallax_none")]
    pub parallax_id: i32,
    /// Last synced `SysStr[30]` (`遠景の画像ﾌｧｲﾙ名`) value to detect runtime script overrides.
    #[serde(default)]
    pub last_sys_str30: String,
    /// Cached image dimensions `[width, height]` (0 = unresolved).
    #[serde(default)]
    pub image_size: [u32; 2],
}

impl Default for MapParallaxState {
    fn default() -> Self {
        Self {
            path: String::new(),
            scroll_x: 0,
            scroll_y: 0,
            map_sync: 0,
            acc_x: 0,
            acc_y: 0,
            parallax_id: -1,
            last_sys_str30: String::new(),
            image_size: [0, 0],
        }
    }
}

impl MapParallaxState {
    /// Loads map parallax configuration for `map_id` from `SysDB[0]` (field 4 = `ints[3]`
    /// `遠景番号`, field 7 = `strs[3]` inline spec) and `SysDB[13]` (`遠景` table), matching
    /// `imouto_game.exe` `0x4c85c0`.
    pub fn load_for_map(map_id: u32, world: &WorldState, prev: Option<&Self>) -> Self {
        let raw_id = world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row: map_id as usize,
                field: 4,
            })
            .ok()
            .and_then(|v| match v {
                DatabaseValue::Number(n) => Some(n),
                DatabaseValue::Text(_) => None,
            })
            .unwrap_or(-1);

        match raw_id {
            -2 => prev.cloned().unwrap_or_default(),
            -1 => Self::default(),
            -3 => {
                let raw_spec = world
                    .databases
                    .read_value(DatabaseAddress {
                        kind: DatabaseKind::System,
                        type_id: 0,
                        row: map_id as usize,
                        field: 7,
                    })
                    .ok()
                    .map(DatabaseValue::into_text)
                    .unwrap_or_default();
                let mut lines = raw_spec.split('\n').map(|l| l.trim_end_matches('\r'));
                let path = lines.next().unwrap_or("").trim().replace('\\', "/");
                let scroll_x = lines
                    .next()
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                let scroll_y = lines
                    .next()
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                let map_sync = lines
                    .next()
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                Self {
                    path,
                    scroll_x,
                    scroll_y,
                    map_sync,
                    acc_x: 0,
                    acc_y: 0,
                    parallax_id: -3,
                    last_sys_str30: String::new(),
                    image_size: [0, 0],
                }
            }
            id if id >= 0 => Self::from_sysdb13_row(world, id),
            _ => Self::default(),
        }
    }

    fn from_sysdb13_row(world: &WorldState, row_id: i32) -> Self {
        let row = row_id as usize;
        let path = world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 13,
                row,
                field: 0,
            })
            .ok()
            .map(DatabaseValue::into_text)
            .unwrap_or_default()
            .trim()
            .replace('\\', "/");
        let read_int = |field: usize| -> i32 {
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 13,
                    row,
                    field,
                })
                .ok()
                .and_then(|v| match v {
                    DatabaseValue::Number(n) => Some(n),
                    DatabaseValue::Text(_) => None,
                })
                .unwrap_or(0)
        };
        Self {
            path,
            scroll_x: read_int(1),
            scroll_y: read_int(2),
            map_sync: read_int(3),
            acc_x: 0,
            acc_y: 0,
            parallax_id: row_id,
            last_sys_str30: String::new(),
            image_size: [0, 0],
        }
    }

    /// Writes active parallax settings to WOLF system slots `Sys[66..=68]` and `SysStr[30]`
    /// (`遠景の画像ﾌｧｲﾙ名`, `imouto_game.exe` `0x44047a` `case 10`).
    pub fn sync_to_world(&mut self, world: &mut WorldState) {
        world.systems.set_number(66, self.parallax_id);
        world.systems.set_number(67, self.scroll_x);
        world.systems.set_number(68, self.scroll_y);
        let _ = world.systems.set_string(30, self.path.clone());
        self.last_sys_str30 = self.path.clone();
    }

    /// Reconciles runtime script changes to `Sys[66..=68]` and `SysStr[30]`.
    pub fn sync_from_world(&mut self, world: &mut WorldState) {
        let sys66 = world.systems.number(66);
        let sys_str30 = world.systems.string(30).to_owned();
        if sys66 != self.parallax_id {
            if sys66 == -1 {
                *self = Self::default();
                self.sync_to_world(world);
                return;
            } else if sys66 >= 0 {
                *self = Self::from_sysdb13_row(world, sys66);
                self.sync_to_world(world);
                return;
            } else {
                self.parallax_id = sys66;
            }
        } else if sys_str30 != self.last_sys_str30 {
            self.path = sys_str30.trim().replace('\\', "/");
            self.image_size = [0, 0];
            self.last_sys_str30 = sys_str30;
        }
        self.scroll_x = world.systems.number(67);
        self.scroll_y = world.systems.number(68);
    }

    /// Advances the 1/8-pixel scroll accumulators by 1 tick (`imouto_game.exe` `0x4c9100`).
    pub fn tick(&mut self) {
        if self.path.is_empty() {
            return;
        }
        self.acc_x = self.acc_x.wrapping_add(i64::from(self.scroll_x));
        self.acc_y = self.acc_y.wrapping_add(i64::from(self.scroll_y));
        if self.image_size[0] > 0 {
            let period_x = i64::from(self.image_size[0]) * 8;
            self.acc_x = self.acc_x.rem_euclid(period_x);
        }
        if self.image_size[1] > 0 {
            let period_y = i64::from(self.image_size[1]) * 8;
            self.acc_y = self.acc_y.rem_euclid(period_y);
        }
    }

    /// Emits seamlessly tiled [`DrawQuad`]s on [`RenderLayer::MapParallax`] across `viewport`
    /// (`imouto_game.exe` `0x4c7d60..0x4c81cf`).
    pub fn emit_quads(
        &self,
        viewport: [u32; 2],
        camera_px: [i32; 2],
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
        out: &mut Vec<DrawQuad>,
    ) {
        if self.path.is_empty() || viewport[0] == 0 || viewport[1] == 0 {
            return;
        }
        let (resolved_path, dims) = match dimensions(&self.path) {
            Ok(d) => (self.path.as_str(), d),
            Err(_) => {
                if self
                    .path
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
                    && let Ok(d) = dimensions(&self.path[5..])
                {
                    (&self.path[5..], d)
                } else {
                    return;
                }
            }
        };
        let [img_w, img_h] = dims;
        if img_w == 0 || img_h == 0 {
            return;
        }
        if img_w == 1 && img_h == 1 {
            out.push(DrawQuad {
                layer: crate::render_scene::RenderLayer::MapParallax,
                texture: crate::render_scene::TextureRef::ImagePath(resolved_path.to_owned()),
                uv: crate::render_scene::UvRect::FULL,
                geometry: crate::render_scene::QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: viewport[0] as f32,
                    height: viewport[1] as f32,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: crate::render_scene::BlendMode::Normal,
                masked: false,
            });
            return;
        }
        let period_x = i64::from(img_w) * 8;
        let period_y = i64::from(img_h) * 8;
        let cam_x = if self.map_sync != 0 {
            (-i64::from(camera_px[0]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let cam_y = if self.map_sync != 0 {
            (-i64::from(camera_px[1]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let px_off_x = ((self.acc_x.wrapping_add(cam_x)).rem_euclid(period_x) >> 3) as i32;
        let px_off_y = ((self.acc_y.wrapping_add(cam_y)).rem_euclid(period_y) >> 3) as i32;
        let iw = img_w as i32;
        let ih = img_h as i32;
        let start_x = if px_off_x == 0 { 0 } else { px_off_x - iw };
        let start_y = if px_off_y == 0 { 0 } else { px_off_y - ih };
        let vw = viewport[0] as i32;
        let vh = viewport[1] as i32;
        let mut y = start_y;
        while y < vh {
            let mut x = start_x;
            while x < vw {
                out.push(DrawQuad {
                    layer: crate::render_scene::RenderLayer::MapParallax,
                    texture: crate::render_scene::TextureRef::ImagePath(resolved_path.to_owned()),
                    uv: crate::render_scene::UvRect::FULL,
                    geometry: crate::render_scene::QuadGeometry::Rect {
                        x: x as f32,
                        y: y as f32,
                        width: img_w as f32,
                        height: img_h as f32,
                    },
                    rotation: 0.0,
                    opacity: 255,
                    rgb_tint: [0, 0, 0],
                    blend: crate::render_scene::BlendMode::Normal,
                    masked: false,
                });
                x = x.saturating_add(iw);
            }
            y = y.saturating_add(ih);
        }
    }
}

/// Native WOLF RPG Editor foreground map fog (`フォグ`, `imouto_game.exe` `0x4c92b0..0x4ca96b`).
///
/// Controlled by `Sys[61]` (fog ID: `-1` disabled, `-2` custom `SysS[31]`, `>= 0` `SysDB[13]` row),
/// `Sys[62]` (X scroll in 1/8 px/tick), `Sys[63]` (Y scroll in 1/8 px/tick), `Sys[64]` (blend mode:
/// `<= 0` Normal, `1` Add, `2` Sub, `>= 3` Multiply), `Sys[65]` (opacity `0..=255`, boot default
/// `255`), and `SysS[31]` (`フォグの画像ﾌｧｲﾙ名`). Unlike parallax (`遠景`), map transfers
/// (`LoadMap` `0x4498c0`) never reset Fog; it persists across map changes until scripts alter
/// `Sys[61]` or `SysS[31]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapFogState {
    /// Active fog image path (empty = fog disabled).
    #[serde(default)]
    pub path: String,
    /// Horizontal auto-scroll speed in 1/8-pixel units per tick (`Sys[62]`).
    #[serde(default)]
    pub scroll_x: i32,
    /// Vertical auto-scroll speed in 1/8-pixel units per tick (`Sys[63]`).
    #[serde(default)]
    pub scroll_y: i32,
    /// Camera-sync divisor (`0` = fixed to viewport, `1` = 1:1 with map camera, `2` = half-speed).
    #[serde(default)]
    pub map_sync: i32,
    /// Active blend selector (`Sys[64]`: `<= 0` Normal, `1` Add, `2` Sub, `>= 3` Multiply).
    #[serde(default)]
    pub blend_mode: i32,
    /// Active opacity (`Sys[65]`, clamped `0..=255` on draw; native boot default `255`).
    #[serde(default = "default_fog_opacity")]
    pub opacity: i32,
    /// Horizontal 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_x: i64,
    /// Vertical 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_y: i64,
    /// Last fog ID synced with `Sys[61]` (`-1` none, `-2` custom `SysS[31]`, `>= 0` `SysDB[13]` row).
    #[serde(default = "default_fog_none")]
    pub fog_id: i32,
    /// Last synced `SysS[31]` (`フォグの画像ﾌｧｲﾙ名`) value to detect runtime script writes.
    #[serde(default)]
    pub last_sys_str31: String,
    /// Cached image dimensions `[width, height]` (`0` = unresolved).
    #[serde(default)]
    pub image_size: [u32; 2],
}

impl Default for MapFogState {
    fn default() -> Self {
        Self {
            path: String::new(),
            scroll_x: 0,
            scroll_y: 0,
            map_sync: 0,
            blend_mode: 0,
            opacity: 255,
            acc_x: 0,
            acc_y: 0,
            fog_id: -1,
            last_sys_str31: String::new(),
            image_size: [0, 0],
        }
    }
}

impl MapFogState {
    /// Loads a fog preset row from `SysDB[13]` (`遠景画像`, shared with parallax; `0x4c9c5f..0x4c9d10`).
    fn from_sysdb13_row(world: &WorldState, row_id: i32) -> Self {
        let row = row_id as usize;
        let path = world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 13,
                row,
                field: 0,
            })
            .ok()
            .map(DatabaseValue::into_text)
            .map(|s| normalize_fog_path(&s))
            .unwrap_or_default();
        let read_int = |field: usize| -> i32 {
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 13,
                    row,
                    field,
                })
                .ok()
                .and_then(|v| match v {
                    DatabaseValue::Number(n) => Some(n),
                    DatabaseValue::Text(_) => None,
                })
                .unwrap_or(0)
        };
        Self {
            path,
            scroll_x: read_int(1),
            scroll_y: read_int(2),
            map_sync: read_int(3),
            blend_mode: 0,
            opacity: 255,
            acc_x: 0,
            acc_y: 0,
            fog_id: row_id,
            last_sys_str31: String::new(),
            image_size: [0, 0],
        }
    }

    /// Maps `Sys[64]` (`ﾌｫｸﾞ描画ﾀｲﾌﾟ`) to [`BlendMode`] (`imouto_game.exe` `0x4c92fc..0x4c9505`).
    pub const fn effective_blend_mode(&self) -> BlendMode {
        match self.blend_mode {
            ..=0 => BlendMode::Normal,
            1 => BlendMode::Add,
            2 => BlendMode::Sub,
            _ => BlendMode::Multiply,
        }
    }

    /// Clamps `Sys[65]` (`ﾌｫｸﾞ不透明度`) to `0..=255` (`imouto_game.exe` `0x4c9305..0x4c9370`).
    pub const fn effective_opacity(&self) -> u8 {
        if self.opacity <= 0 {
            0
        } else if self.opacity >= 255 {
            255
        } else {
            self.opacity as u8
        }
    }

    /// Writes active fog state to WOLF system slots `Sys[61..=65]` and `SysS[31]`.
    pub fn sync_to_world(&mut self, world: &mut WorldState) {
        world.systems.set_number(61, self.fog_id);
        world.systems.set_number(62, self.scroll_x);
        world.systems.set_number(63, self.scroll_y);
        world.systems.set_number(64, self.blend_mode);
        world.systems.set_number(65, self.opacity);
        let _ = world.systems.set_string(31, self.path.clone());
        self.last_sys_str31 = self.path.clone();
    }

    /// Applies a direct runtime write to `SysS[31]` (`imouto_game.exe` `0x4ca0a0..0x4ca96b`),
    /// supporting both 1-line (`"path"`) and newline-delimited 2/3/4-line specs
    /// (`"path\nscroll_x\nscroll_y\nmap_sync"` with `map_sync` clamped to `-999..=999`).
    fn apply_inline_spec(&mut self, raw: &str, world: &mut WorldState) {
        let mut lines = raw.split('\n').map(|l| l.trim_end_matches('\r'));
        let path = normalize_fog_path(lines.next().unwrap_or(""));
        let _ = world.systems.set_string(31, path.clone());
        self.last_sys_str31 = path.clone();
        self.acc_x = 0;
        self.acc_y = 0;
        self.image_size = [0, 0];
        if path.is_empty() {
            self.path.clear();
            self.fog_id = -1;
            world.systems.set_number(61, -1);
            return;
        }
        self.path = path;
        if let Some(sx_str) = lines.next() {
            let sx = WolfInteger::parse_native_integer(sx_str.trim()).unwrap_or(0);
            self.scroll_x = sx;
            world.systems.set_number(62, sx);
        }
        if let Some(sy_str) = lines.next() {
            let sy = WolfInteger::parse_native_integer(sy_str.trim()).unwrap_or(0);
            self.scroll_y = sy;
            world.systems.set_number(63, sy);
        }
        if let Some(sync_str) = lines.next() {
            let sync = WolfInteger::parse_native_integer(sync_str.trim())
                .unwrap_or(0)
                .clamp(-999, 999);
            self.map_sync = sync;
        }
        self.fog_id = -2;
        world.systems.set_number(61, -2);
    }

    /// Reconciles runtime script changes to `Sys[61..=65]` and `SysS[31]` (`imouto_game.exe`
    /// `0x4c92bd..0x4c92e2`, `0x4c9b50..0x4c9ee3`, `0x4ca0a0..0x4ca96b`).
    pub fn sync_from_world(&mut self, world: &mut WorldState) {
        let sys61 = world.systems.number(61);
        let sys_str31 = world.systems.string(31).to_owned();
        if sys61 != self.fog_id {
            if sys61 == -1 {
                self.path.clear();
                self.acc_x = 0;
                self.acc_y = 0;
                self.image_size = [0, 0];
                self.fog_id = -1;
                let _ = world.systems.set_string(31, String::new());
                self.last_sys_str31.clear();
            } else if sys61 >= 0 {
                let loaded = Self::from_sysdb13_row(world, sys61);
                self.path = loaded.path;
                self.scroll_x = loaded.scroll_x;
                self.scroll_y = loaded.scroll_y;
                self.map_sync = loaded.map_sync;
                self.acc_x = 0;
                self.acc_y = 0;
                self.image_size = [0, 0];
                self.fog_id = sys61;
                world.systems.set_number(62, self.scroll_x);
                world.systems.set_number(63, self.scroll_y);
                let _ = world.systems.set_string(31, self.path.clone());
                self.last_sys_str31 = self.path.clone();
            } else if sys61 == -2 {
                if sys_str31 != self.last_sys_str31 {
                    self.apply_inline_spec(&sys_str31, world);
                } else {
                    self.path = normalize_fog_path(&sys_str31);
                    self.acc_x = 0;
                    self.acc_y = 0;
                    self.image_size = [0, 0];
                    self.fog_id = -2;
                    let _ = world.systems.set_string(31, self.path.clone());
                    self.last_sys_str31 = self.path.clone();
                }
            } else {
                self.path.clear();
                self.acc_x = 0;
                self.acc_y = 0;
                self.image_size = [0, 0];
                self.fog_id = sys61;
            }
        } else if sys_str31 != self.last_sys_str31 {
            self.apply_inline_spec(&sys_str31, world);
        }
        self.scroll_x = world.systems.number(62);
        self.scroll_y = world.systems.number(63);
        self.blend_mode = world.systems.number(64);
        self.opacity = world.systems.number(65);
    }

    /// Advances the 1/8-pixel fog scroll accumulators by 1 tick (`imouto_game.exe` `0x4c9ef0`).
    pub fn tick(&mut self) {
        if self.path.is_empty() {
            return;
        }
        self.acc_x = self.acc_x.wrapping_add(i64::from(self.scroll_x));
        self.acc_y = self.acc_y.wrapping_add(i64::from(self.scroll_y));
        if self.image_size[0] > 0 {
            let period_x = i64::from(self.image_size[0]) * 8;
            self.acc_x = self.acc_x.rem_euclid(period_x);
        }
        if self.image_size[1] > 0 {
            let period_y = i64::from(self.image_size[1]) * 8;
            self.acc_y = self.acc_y.rem_euclid(period_y);
        }
    }

    /// Emits seamlessly tiled [`DrawQuad`]s on [`RenderLayer::MapFog`] across `viewport`
    /// (`imouto_game.exe` `0x4c92b0..0x4c9b4b`).
    pub fn emit_quads(
        &self,
        viewport: [u32; 2],
        camera_px: [i32; 2],
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
        out: &mut Vec<DrawQuad>,
    ) {
        let opacity = self.effective_opacity();
        if self.path.is_empty() || opacity == 0 || viewport[0] == 0 || viewport[1] == 0 {
            return;
        }
        let Some((resolved_path, [img_w, img_h])) =
            resolve_fog_image_dimensions(&self.path, dimensions)
        else {
            return;
        };
        if img_w == 0 || img_h == 0 {
            return;
        }
        let blend = self.effective_blend_mode();
        if img_w == 1 && img_h == 1 {
            out.push(DrawQuad {
                layer: crate::render_scene::RenderLayer::MapFog,
                texture: crate::render_scene::TextureRef::ImagePath(resolved_path),
                uv: crate::render_scene::UvRect::FULL,
                geometry: crate::render_scene::QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: viewport[0] as f32,
                    height: viewport[1] as f32,
                },
                rotation: 0.0,
                opacity,
                rgb_tint: [0, 0, 0],
                blend,
                masked: false,
            });
            return;
        }
        let period_x = i64::from(img_w) * 8;
        let period_y = i64::from(img_h) * 8;
        let cam_x = if self.map_sync != 0 {
            (-i64::from(camera_px[0]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let cam_y = if self.map_sync != 0 {
            (-i64::from(camera_px[1]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let px_off_x = ((self.acc_x.wrapping_add(cam_x)).rem_euclid(period_x) >> 3) as i32;
        let px_off_y = ((self.acc_y.wrapping_add(cam_y)).rem_euclid(period_y) >> 3) as i32;
        let iw = img_w as i32;
        let ih = img_h as i32;
        let start_x = if px_off_x == 0 { 0 } else { px_off_x - iw };
        let start_y = if px_off_y == 0 { 0 } else { px_off_y - ih };
        let vw = viewport[0] as i32;
        let vh = viewport[1] as i32;
        let mut y = start_y;
        while y < vh {
            let mut x = start_x;
            while x < vw {
                out.push(DrawQuad {
                    layer: crate::render_scene::RenderLayer::MapFog,
                    texture: crate::render_scene::TextureRef::ImagePath(resolved_path.clone()),
                    uv: crate::render_scene::UvRect::FULL,
                    geometry: crate::render_scene::QuadGeometry::Rect {
                        x: x as f32,
                        y: y as f32,
                        width: img_w as f32,
                        height: img_h as f32,
                    },
                    rotation: 0.0,
                    opacity,
                    rgb_tint: [0, 0, 0],
                    blend,
                    masked: false,
                });
                x = x.saturating_add(iw);
            }
            y = y.saturating_add(ih);
        }
    }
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
        let tile_px = config
            .and_then(|c| c.tile_size())
            .filter(|&s| s >= 2 && s % 2 == 0)
            .map(u32::from)
            .unwrap_or(32);
        let directions = config
            .and_then(|c| c.direction_count())
            .filter(|&d| matches!(d, 4 | 8))
            .unwrap_or(4);
        let event_directions = config
            .and_then(|c| c.configuration.get(2).copied())
            .filter(|&d| matches!(d, 4 | 8))
            .unwrap_or(0);
        let shadows_enabled = config.and_then(|c| c.configuration.get(5).copied()) == Some(1);
        let patterns = config
            .and_then(|c| c.pattern_count())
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
            .map(usize::from)
            .unwrap_or(map.layers as usize);
        let player_graphic = config
            .map(|c| c.default_character_graphic.as_str().to_owned())
            .unwrap_or_default();
        let player_half_height = config.and_then(|c| c.configuration.get(9).copied()) == Some(1);
        let native_version = config.and_then(|c| c.native_version_word());
        let player_walking_speeds = parse_walking_speeds(config, true);
        let event_walking_speeds = parse_walking_speeds(config, false);
        let diagonal_percent = [world.systems.number(129), world.systems.number(130)]
            .map(|v| if v > 0 { v } else { 100 });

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
            let actor = ActorState::new_event(ev, tile_px, default_step_width);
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
                    tile_px,
                    default_step_width,
                    player_standing_frame,
                ),
            );
        }
        let mut party_characters = BTreeMap::new();
        if !player_graphic.is_empty() {
            party_characters.insert(1, (player_graphic.clone(), String::new()));
        }

        let base_tileset_flags = tileset.flags.clone();
        let autotile_anim_frames = vec![1_i32; slots];
        let autotile_frame_intervals: Vec<i32> = tileset
            .images
            .iter()
            .map(|p| {
                crate::tile_actor::animation_period(p.as_str()).clamp(1, i32::MAX as u64) as i32
            })
            .collect();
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

        let mut scene = Self {
            map_id,
            width: map.width,
            height: map.height,
            layers: map.layers,
            tiles: map.tiles.clone(),
            tileset,
            tile_px,
            directions,
            patterns,
            loop_axes,
            collision_layer_limit,
            configured_step_mode,
            native_version,
            tick: 0,
            player: ActorState::new_player(
                start_tile[0] * 2,
                start_tile[1] * 2,
                tile_px,
                player_graphic,
                default_step_width,
                player_half_height,
                player_standing_frame,
            ),
            events,
            camera: CameraState::default(),
            pending_transfer: None,
            waited_actors: Vec::new(),
            party_followers,
            party_characters,
            saved_party_characters: BTreeMap::new(),
            caterpillar_enabled: false,
            party_flag: true,
            tileset_id: map.tileset,
            pending_tileset_id: None,
            screen_shake: ScreenShakeState::default(),
            player_walking_speeds,
            event_walking_speeds,
            diagonal_percent,
            pending_erases: Vec::new(),
            parallax: MapParallaxState::default(),
            fog: MapFogState::default(),
            event_directions,
            shadows_enabled,
            shadow_paths: BTreeMap::new(),
            player_shadow_row: None,
            follower_shadow_rows: [None; 5],
            camera_center_offset: [0, 0],
            chara_y_offset: 0,
            player_trail: VecDeque::new(),
            player_pixel_trail: VecDeque::new(),
            pending_pixel_move: false,
            last_player_step_dir: 0,
            last_viewport: config
                .and_then(|c| c.logical_resolution())
                .map(|(w, h)| [w, h])
                .unwrap_or([320, 240]),
            last_scene_zoom_bits: None,
            sys_camera_override_mask: 0,
            base_tileset_flags,
            base_tileset_id: Some(map.tileset),
            autotile_anim_frames,
            autotile_frame_intervals,
            autotile_meta_tileset_id: Some(map.tileset),
            map_masked: false,
            sys_char_y_offset,
            walk_anim_cyclic,
            behavior_version,
        };
        scene.sync_shadows_from_world(world);
        scene.sync_camera_center_offset(world);
        scene.reselect_all_pages(world, false)?;
        Ok(scene)
    }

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

    /// Returns the name of map event `event_id` on the current map (`<<GET_MAPEVENT_NAME_FROM_ID>>`,
    /// `GamePro.exe` `0xa1b289..0xa1b2af`), or `None` if no such event exists.
    pub fn event_name_by_id(&self, event_id: u32) -> Option<&str> {
        self.events.get(&event_id).map(|rt| rt.event.name.as_str())
    }

    /// Synchronizes `Sys[131]` / `Sys[132]` (`主人公 中心X/Y補正`) camera center pixel offsets
    /// and `Sys[49]` (`イベントの縦位置補正`, `Game.exe` `0x4c48c2`) character vertical Y offset.
    pub fn sync_camera_center_offset(&mut self, world: &WorldState) {
        self.camera_center_offset = [
            world.systems.number(131).clamp(-99_999, 99_999),
            world.systems.number(132).clamp(-99_999, 99_999),
        ];
        self.chara_y_offset = world.systems.number(49).clamp(-9_999, 9_999);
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
                runtime.actor.shadow_graphic = 0;
                runtime.actor.page_route = None;
                continue;
            }
            let selected = select_event_page(&runtime.event.pages, event_id, map_id, world)?;
            if selected != runtime.actor.active_page {
                match selected {
                    Some(page_idx) => {
                        let was_active = runtime.actor.active_page.is_some();
                        runtime.actor.apply_page(
                            &runtime.event.pages[page_idx],
                            page_idx,
                            reselect && was_active,
                            step_mode,
                        );
                    }
                    None => {
                        runtime.actor.active_page = None;
                        runtime.actor.shadow_graphic = 0;
                        runtime.actor.page_route = None;
                        if !runtime.actor.route.as_ref().is_some_and(|r| r.forced) {
                            runtime.actor.route = None;
                        }
                    }
                }
            }
        }
        Ok(())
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

    /// Reads the raw tile word at `(layer, x, y)` in native WOLF column-major storage order.
    pub fn tile_word(&self, layer: usize, x: i32, y: i32) -> Option<i32> {
        let tiles = self.tiles.as_ref()?;
        if layer >= self.layers as usize || self.width == 0 || self.height == 0 {
            return None;
        }
        let wx = self.wrap_tile_axis(x, 0)?;
        let wy = self.wrap_tile_axis(y, 1)?;
        let idx = (layer * self.width as usize + wx) * self.height as usize + wy;
        tiles.get(idx).copied()
    }

    fn wrap_tile_axis(&self, coord: i32, axis: usize) -> Option<usize> {
        let limit = if axis == 0 { self.width } else { self.height } as i32;
        if limit <= 0 {
            return None;
        }
        if self.loop_axes[axis] {
            Some(coord.rem_euclid(limit) as usize)
        } else if (0..limit).contains(&coord) {
            Some(coord as usize)
        } else {
            None
        }
    }

    /// Returns the topmost non-empty tile's flat tileset slot index at half-tile `(x2, y2)`.
    pub fn top_tile_number(&self, x2: i32, y2: i32) -> Option<i32> {
        let tx = x2.div_euclid(2);
        let ty = y2.div_euclid(2);
        for layer in (0..self.layers as usize).rev() {
            let word = self.tile_word(layer, tx, ty)?;
            if let Some(slot) = self.tileset.tile_slot_index(word) {
                if slot == 0 && layer > 0 {
                    continue;
                }
                return Some(slot as i32);
            }
        }
        Some(0)
    }

    /// Returns the topmost non-empty tile's terrain tag at half-tile `(x2, y2)`.
    pub fn tile_tag(&self, x2: i32, y2: i32) -> u8 {
        let tx = x2.div_euclid(2);
        let ty = y2.div_euclid(2);
        for layer in (0..self.layers as usize).rev() {
            if let Some(word) = self.tile_word(layer, tx, ty)
                && let Some(slot) = self.tileset.tile_slot_index(word)
            {
                if slot == 0 && layer > 0 {
                    continue;
                }
                if let Some(&tag) = self.tileset.tags.get(slot) {
                    return tag;
                }
            }
        }
        0
    }

    /// Returns `true` if any layer at tile `(tx, ty)` has the WOLF counter flag (`0x80`).
    pub fn is_counter_tile(&self, tx: i32, ty: i32) -> bool {
        for layer in 0..self.layers as usize {
            if let Some(word) = self.tile_word(layer, tx, ty)
                && self
                    .tileset
                    .tile_flag(word)
                    .is_some_and(|flag| (flag & 0x80) != 0)
            {
                return true;
            }
        }
        false
    }

    /// Tests tile terrain passability at half-tile `(x2, y2)` following GamePro `9FEDE0`:
    /// 2-point horizontal foot sampling (`sample_x = x2 + dx, sample_y = y2 + 1`),
    /// `0x20` quadrant-blocked tiles, directional bitmasks + half-grid edge rules, `0x200` star
    /// pass-through, and cross-version 16-slot (2.x) / 32-slot (3.x) tilesets.
    pub fn passable_direction(
        &self,
        x2: i32,
        y2: i32,
        half_height: bool,
        direction: i16,
        step: i32,
    ) -> bool {
        let mw2 = (self.width as i32) * 2;
        let mh2 = (self.height as i32) * 2;
        if mw2 <= 0 || mh2 <= 0 {
            return false;
        }
        // 9FED80 validates the full two-point footprint before wrapping samples.
        if (!self.loop_axes[0] && !(0..mw2 - 1).contains(&x2))
            || (!self.loop_axes[1] && !(-i32::from(half_height)..mh2 - 1).contains(&y2))
        {
            return false;
        }
        let limit = self.collision_layer_limit.min(self.layers as usize);
        if limit == 0 {
            return true;
        }
        let dir_mask = match direction {
            2 => 0x01,
            4 => 0x02,
            6 => 0x04,
            8 => 0x08,
            _ => 0,
        };
        for dx in 0..2 {
            let sample_x = x2.wrapping_add(dx);
            let sample_y = y2.wrapping_add(1);
            let tx = sample_x.rem_euclid(mw2) / 2;
            let ty = sample_y.rem_euclid(mh2) / 2;
            let mut layer = (limit as i32) - 1;
            while layer >= 0 {
                let property = loop {
                    let Some(word) = self.tile_word(layer as usize, tx, ty) else {
                        return false;
                    };
                    let Some(index) = self.tileset.tile_slot_index(word) else {
                        return false;
                    };
                    // Only autotile slot 0 (word == 100_000 -> index == 0) on upper layers defers down
                    // (native_scene.rs:788-796); base tile 0 (word == 0 -> index == slots) is opaque.
                    if index == 0 && layer > 0 {
                        layer -= 1;
                        continue;
                    }
                    let Some(&prop) = self.tileset.flags.get(index) else {
                        return false;
                    };
                    break prop;
                };
                if (property & 0x20) != 0 {
                    if step == 2 && (property & 0x0F) != 0 {
                        return false;
                    }
                    // Quadrant bits in WOLF TileSetData (`8=TL, 4=TR, 2=BL, 1=BR`) correspond to
                    // `(sample_x % 2, sample_y % 2)` inside the tile selected by `ty = sample_y / 2`.
                    let blocked = match (sample_x.rem_euclid(2), sample_y.rem_euclid(2)) {
                        (0, 0) => 8,
                        (0, 1) => 2,
                        (1, 0) => 4,
                        (1, 1) => 1,
                        _ => 0,
                    };
                    if (property & blocked) != 0 {
                        return false;
                    }
                } else {
                    let side_overlap = x2.rem_euclid(2) == 1
                        && ((direction == 6 && dx == 0 && (property & 0x04) != 0)
                            || (direction == 4 && dx == 1 && (property & 0x02) != 0));
                    let edge = match direction {
                        4 | 6 => dx == 0 && x2.rem_euclid(2) == 0,
                        2 => y2.rem_euclid(2) == 0,
                        8 => y2.rem_euclid(2) == 1,
                        _ => false,
                    };
                    if (property & 0x0F) == 0x0F
                        || side_overlap
                        || ((property & dir_mask) != 0 && (step == 2 || (step == 1 && edge)))
                    {
                        return false;
                    }
                }
                // 0x200 = star pass-through (`☆`): continue downward to lower layers.
                if (property & 0x200) != 0 && layer > 0 {
                    layer -= 1;
                    continue;
                }
                break;
            }
        }
        true
    }

    /// Checks whether `mover_id` can step from `from` to `to` in `direction`, checking map bounds,
    /// directional exit/entry terrain passability, and solid actor footprints.
    #[allow(clippy::too_many_arguments)]
    pub fn can_step(
        &self,
        mover_id: i32,
        from: [i32; 2],
        to: [i32; 2],
        direction: i16,
        through: bool,
        half_height: bool,
        step_width: i32,
        avoid_events: bool,
    ) -> bool {
        let max_x2 = (self.width as i32) * 2 - 1;
        let max_y2 = (self.height as i32) * 2 - 1;
        if (!self.loop_axes[0] && !(0..max_x2).contains(&to[0]))
            || (!self.loop_axes[1] && !(-i32::from(half_height)..max_y2).contains(&to[1]))
        {
            return false;
        }
        if through {
            return true;
        }
        // Directional check on orthogonal axes (diagonals require both cardinal axes clear).
        let single_axis = [direction];
        let axes: &[i16] = match direction {
            1 => &[2, 4],
            3 => &[2, 6],
            7 => &[8, 4],
            9 => &[8, 6],
            _ => &single_axis,
        };
        let step = step_width.clamp(1, 2);
        for &axis in axes {
            if !self.passable_direction(from[0], from[1], half_height, axis, step)
                || !self.passable_direction(to[0], to[1], half_height, 10 - axis, step)
            {
                return false;
            }
        }
        if !self.passable_direction(to[0], to[1], half_height, 0, step) {
            return false;
        }
        // GamePro 9EFD50 (`wolf-rs` `trigger.rs:39`): full-height actors (`half_height == true`)
        // moving in half-tile steps also require their upper half (`to[1] - 1`) to be clear.
        if half_height
            && step == 1
            && !self.passable_direction(to[0], to[1] - 1, half_height, 0, step)
        {
            return false;
        }
        if !avoid_events {
            return true;
        }
        // Check solid events (and player if mover is an event)
        if mover_id != PLAYER_ACTOR_ID
            && !self.player.through
            && self.player.jump.is_none()
            && self.footprints_overlap(
                to,
                half_height,
                self.player.position,
                self.player.half_height,
            )
        {
            return false;
        }
        for rt in self.events.values() {
            let a = &rt.actor;
            if a.id == mover_id
                || a.erased
                || a.active_page.is_none()
                || a.through
                || a.above_player
                || a.jump.is_some()
            {
                continue;
            }
            if a.tile_id < 0 && a.graphic.is_empty() {
                continue;
            }
            if self.footprints_overlap(to, half_height, a.position, a.half_height) {
                return false;
            }
        }
        true
    }

    fn footprints_overlap(&self, a: [i32; 2], a_half: bool, b: [i32; 2], b_half: bool) -> bool {
        let mut candidates = vec![b];
        if self.loop_axes[0] {
            let span = (self.width as i32) * 2;
            candidates.push([b[0] - span, b[1]]);
            candidates.push([b[0] + span, b[1]]);
        }
        if self.loop_axes[1] {
            let span = (self.height as i32) * 2;
            let base = candidates.clone();
            for p in base {
                candidates.push([p[0], p[1] - span]);
                candidates.push([p[0], p[1] + span]);
            }
        }
        candidates.iter().any(|p| {
            (a[0] - 1..=a[0] + 1).contains(&p[0])
                && (p[1] == a[1] || (b_half && p[1] == a[1] + 1) || (a_half && p[1] == a[1] - 1))
        })
    }

    /// Executes WOLF opcode `130` (`PlaceMove` / MapTransfer, IDA `A18560`).
    ///
    /// Wire args: `[target, x, y, map_id?, flags?, direction?]`:
    /// - `target == -1`: Player map transfer (`args[3]` = target map ID or `-1` for current map;
    ///   `args[4]` bit 0 selects half-tile precision (`factor = 2 - (flags & 1)`); optional `args[5]`
    ///   sets facing direction `1..=9 != 5`). Returns `Ok(Some(req))` and stores `pending_transfer`.
    /// - `target == -10001`: Registered preset place from `SysDatabase` type 7 row `args[1]`
    ///   (`field 0 = map_id`, `field 1 = x`, `field 2 = y`), transferring the player.
    /// - `target == -2` / `-3..=-7` / `>= 0`: Relocates the target map event or party follower
    ///   on the current map without triggering a map reload (`Ok(None)`).
    pub fn execute_transfer_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<Option<MapTransferRequest>, SceneError> {
        if cmd.opcode != 130 || cmd.args.is_empty() {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("130 requires args, got {}", cmd.args.len()),
            });
        }
        let raw_target = cmd.args[0];
        let min_args = if raw_target == -10_001 { 2 } else { 3 };
        if cmd.args.len() < min_args {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!(
                    "130 target {raw_target} requires at least {min_args} args, got {}",
                    cmd.args.len()
                ),
            });
        }
        let flags = cmd.args.get(4).copied().unwrap_or(0);
        let direction = cmd
            .args
            .get(5)
            .map(|&n| world.resolve_operand(n, ctx))
            .transpose()?
            .filter(|d| (1..=9).contains(d) && *d != 5)
            .map(|d| d as i16);

        // Registered preset place (`-10001`): look up `[map_id, x, y]` in SysDatabase type 7.
        if raw_target == -10_001 {
            let preset_row = world.resolve_operand(cmd.args[1], ctx)?;
            if preset_row < 0 {
                return Ok(None);
            }
            let row_idx = preset_row as usize;
            let read_preset = |field: usize| -> Result<i32, SceneError> {
                Ok(world.databases.read_number(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 7,
                    row: row_idx,
                    field,
                })?)
            };
            let target_map = read_preset(0)?;
            let px = read_preset(1)?;
            let py = read_preset(2)?;
            let map_id = if target_map < 0 {
                self.map_id
            } else {
                target_map as u32
            };
            let factor = 2 - (flags & 1);
            let req = MapTransferRequest {
                map_id,
                x_half_tiles: px.saturating_mul(factor),
                y_half_tiles: py.saturating_mul(factor),
                direction,
                transition: flags,
            };
            if map_id == self.map_id {
                self.player.position = [req.x_half_tiles, req.y_half_tiles];
                self.player.render_quarters = half_to_quarters(self.player.position, self.tile_px);
                self.player.step = None;
                self.player.jump = None;
                if let Some(d) = direction {
                    self.player.direction = d;
                }
            }
            self.pending_transfer = Some(req.clone());
            return Ok(Some(req));
        }

        let x = world.resolve_operand(cmd.args[1], ctx)?;
        let y = world.resolve_operand(cmd.args[2], ctx)?;
        let factor = 2 - (flags & 1);
        let x_half_tiles = x.saturating_mul(factor);
        let y_half_tiles = y.saturating_mul(factor);

        // NOTE: In WOLF opcode `130` (`A18560`), `-1` is the Player and `-2` is ThisEvent
        // (opposite to `201`/`124` where `PLAYER_ACTOR_ID == -2` and `THIS_EVENT_ACTOR_ID == -1`).
        let target_resolved = if raw_target < 0 {
            raw_target
        } else {
            world.resolve_operand(raw_target, ctx)?
        };
        if target_resolved == -1 {
            let map_id = match cmd.args.get(3).copied() {
                None | Some(-1) => self.map_id,
                Some(raw_map) => {
                    let resolved = world.resolve_operand(raw_map, ctx)?;
                    if resolved < 0 {
                        self.map_id
                    } else {
                        resolved as u32
                    }
                }
            };
            let req = MapTransferRequest {
                map_id,
                x_half_tiles,
                y_half_tiles,
                direction,
                transition: flags,
            };
            if map_id == self.map_id {
                self.player.position = [x_half_tiles, y_half_tiles];
                self.player.render_quarters = half_to_quarters(self.player.position, self.tile_px);
                self.player.step = None;
                self.player.jump = None;
                self.player_trail.clear();
                self.player_pixel_trail.clear();
                self.pending_pixel_move = false;
                self.last_player_step_dir = 0;
                if let Some(d) = direction {
                    self.player.direction = d;
                }
            }
            self.pending_transfer = Some(req.clone());
            return Ok(Some(req));
        }

        // Non-player actor relocation (`-2` = ThisEvent, `-3..=-7` = follower, `>= 0` = MapEvent)
        let mapped_actor_selector = if target_resolved == -2 {
            THIS_EVENT_ACTOR_ID
        } else {
            target_resolved
        };
        let tile_px = self.tile_px;
        if let Ok(actor_id) = self.resolve_actor_id(mapped_actor_selector, ctx)
            && let Some(actor) = self.actor_mut(actor_id)
        {
            actor.position = [x_half_tiles, y_half_tiles];
            actor.render_quarters = half_to_quarters(actor.position, tile_px);
            actor.step = None;
            actor.jump = None;
            if let Some(d) = direction {
                actor.direction = d;
            }
        }
        Ok(None)
    }

    /// Executes WOLF opcode `290` Character Effect (`flags & 0x0F == 1`), covering all 22 real
    /// WOLF forms (`GamePro.exe` `0xa2c46f`): `0x01` Flash, `0x11` Shake, `0x21` Color Tone,
    /// `0x31` Auto-Flash, `0x41` Opacity Offset Tween, `0x51` Forced Sprite Cell, `0x61` Y Height
    /// Offset, `0x71` X Offset, `0x81` Force Walk Anim, `0x91` Direction, `0xA1` Step Anim,
    /// `0xB1` Walk Anim, `0xC1` Direction Fix, `0xD1` Through, `0xE1` Above Player, `0xF1` Move
    /// Speed, `0x101` Move Frequency, `0x111` Anim Speed, `0x121` Step Width, `0x131` Standing
    /// Pattern, `0x321` Change CharaChip, and `0x331` Overlay CharaChip Layer.
    pub fn execute_character_effect_290(
        &mut self,
        flags: i32,
        resolved_args: &[i32],
        text: &str,
        ctx: VarContext,
    ) {
        // IDA `sub_A12A00` `0xA12FA5..0xA12FAE`: bits 4..=11 only (bits 12..=31 ignored).
        let submode = ((flags as u32) >> 4) & 0xFF;
        let dur = resolved_args.get(1).copied().unwrap_or(0).max(0);
        let raw_target = resolved_args.get(2).copied().unwrap_or(PLAYER_ACTOR_ID);
        let Ok(actor_id) = self.resolve_actor_id(raw_target, ctx) else {
            return;
        };
        let p0 = resolved_args.get(4).copied().unwrap_or(0);
        let p1 = resolved_args.get(5).copied().unwrap_or(0);
        let p2 = resolved_args.get(6).copied().unwrap_or(0);

        // `0x071`: Collision-checked pixel movement (`sub_9DB7E0(actor, dx, dy)`).
        if submode == 0x07 {
            let _ = self.move_actor_pixels(actor_id, p0, p1);
            return;
        }

        let ver340 = self.effective_behavior_version() >= 340;
        let Some(actor) = self.actor_mut(actor_id) else {
            return;
        };
        let mut updated_graphic = false;
        match submode {
            // `0x001`: Character Flash (`[1, dur, actor, 0, R, G, B]`; RGB clamped [-100, 100], *2.55).
            0x00 => {
                if dur <= 0 {
                    actor.flash = None;
                } else {
                    actor.flash = Some(ActorFlash {
                        channels: [p0, p1, p2].map(|v| v.clamp(-100, 100) as i16),
                        duration: dur,
                        remaining: dur,
                    });
                }
            }
            // `0x011`: Character Shake (`[0x11, leg_dur, actor, 0, dx, dy, count]`;
            // IDA `sub_A12A00`: `leg = max(dur, 1)`, clears ONLY when `count <= 0`, infinite for `count >= 100_000`).
            0x01 => {
                if p2 <= 0 {
                    actor.shake = None;
                } else {
                    let leg = dur.max(1);
                    actor.shake = Some(SwingState {
                        x: p0.clamp(-32768, 32768),
                        y: p1.clamp(-32768, 32768),
                        count: p2,
                        leg,
                        remaining: leg.saturating_mul(2),
                    });
                }
            }
            // `0x021` (Auto-Blink triangle) & `0x031` (Auto-Flash sawtooth): shared slot `+256..+268`!
            // RGB clamped [-100, 100] and scaled * 2.55; `dur <= 0` stops effect.
            0x02 | 0x03 => {
                actor.color_tone = ActorToneTween::default();
                if dur <= 0 {
                    actor.auto_flash = None;
                } else {
                    actor.auto_flash = Some(ActorAutoFlash {
                        channels: [p0, p1, p2].map(|v| v.clamp(-100, 100) as i16),
                        period: dur,
                        phase: 0,
                        sawtooth: submode == 0x03,
                    });
                }
            }
            // `0x041`: Additive opacity offset (`args[4]` stored unclamped, clamped at render; tweened over `args[1]`).
            0x04 => {
                if dur <= 0 {
                    actor.opacity_offset = p0;
                    actor.opacity_offset_tween = None;
                } else {
                    actor.opacity_offset_tween =
                        Some(ScalarTween::new(actor.opacity_offset, p0, dur));
                }
            }
            // `0x051`: Force fixed 1-based sprite cell (`args[4]`; <= 0 restores normal anim).
            0x05 => {
                actor.forced_cell = (p0 > 0).then_some(p0 as u32);
            }
            // `0x061`: Actor Y height offset (`args[4]`, INSTANT — ignores `args[1]` duration; IDA `0xA1328F`).
            0x06 => {
                actor.height_offset = p0;
                actor.height_tween = None;
            }
            // `0x081`: Force walking animation while stationary (`0xa2cabd`, `0x9f1010`).
            0x08 => {
                actor.force_walk_anim = p0.clamp(0, 1) != 0;
            }
            // `0x091`: Set facing direction (`1..=9`, excluding `5`; `0xa2cae7`).
            0x09 => {
                if (1..=9).contains(&p0) && p0 != 5 {
                    actor.direction = p0 as i16;
                }
            }
            // `0x0A1`: Toggle idle stepping animation (`step_anim`; `0xa2cb0f`).
            0x0a => {
                actor.step_anim = p0.clamp(0, 1) != 0;
            }
            // `0x0B1`: Toggle walking animation (`walk_anim`; `0xa2cb43`).
            0x0b => {
                actor.walk_anim = p0.clamp(0, 1) != 0;
            }
            // `0x0C1`: Toggle direction lock (`direction_fix`; `0xa2cb77`).
            0x0c => {
                actor.direction_fix = p0.clamp(0, 1) != 0;
            }
            // `0x0D1`: Toggle pass-through (`through`; `0xa2cbab`).
            0x0d => {
                actor.through = p0.clamp(0, 1) != 0;
            }
            // `0x0E1`: Toggle draw above player (`above_player`; `0xa2cbd9`).
            0x0e => {
                actor.above_player = p0.clamp(0, 1) != 0;
            }
            // `0x0F1`: Set movement speed (`0..=6`; `0xa2cc0d`).
            0x0f => {
                actor.move_speed = p0.clamp(0, 6) as u8;
            }
            // `0x101`: Set autonomous movement frequency (`0..=6`; `0xa2cc7d`).
            0x10 => {
                actor.move_frequency = p0.clamp(0, 6) as u8;
            }
            // `0x111`: Set animation cadence speed (`0..=6`; `0xa2cced`).
            0x11 => {
                actor.anim_speed = p0.clamp(0, 6) as u8;
            }
            // `0x121`: Set step width (`0` -> half-tile `1`, `1` -> full-tile `2`; `0xa2cd5d`).
            0x12 => {
                actor.step_width = p0.saturating_add(1).clamp(1, 2);
            }
            // `0x131`: Set 1-based standing pattern frame (`1..=5` -> `0..=4`; unconditionally sets BOTH standing & current frame!).
            0x13 => {
                let frame = p0.saturating_sub(1).clamp(0, 4) as i16;
                actor.standing_frame = frame;
                actor.frame = frame;
            }
            // `0x321`: Change actor character graphic (`sub_9DB1B0`: accepts `""` to clear graphic & clears overlays when `ver >= 340`).
            0x32 => {
                actor.graphic = text.to_owned();
                actor.tile_id = -1;
                if text.is_empty() && ver340 {
                    actor.overlay_graphics.clear();
                }
                updated_graphic = true;
            }
            // `0x331`: Overlay CharaChip layer (`sub_9DB510`: `"<CLEAR>"` wipes all `slot != 0` keeping base,
            // `slot == 0` replaces base graphic, `slot != 0` updates/clears overlay layer `slot`).
            0x33 => {
                if text == "<CLEAR>" {
                    actor.overlay_graphics.clear();
                } else if p0 == 0 {
                    actor.graphic = text.to_owned();
                    actor.tile_id = -1;
                    if text.is_empty() && ver340 {
                        actor.overlay_graphics.clear();
                    }
                    updated_graphic = true;
                } else if text.is_empty() {
                    actor.overlay_graphics.remove(&p0);
                } else {
                    actor.overlay_graphics.insert(p0, text.to_owned());
                }
            }
            _ => {}
        }
        if updated_graphic {
            self.sync_actor_graphic_to_party(actor_id, text);
        }
    }

    /// Collision-checked relative pixel movement for `op=290[chara] 0x071` (IDA `sub_9DB7E0` `0x9DB7E0..0x9DBD13`).
    ///
    /// Steps X then Y in units up to one half-tile (`tile_px / 2`), validating half-tile passability
    /// (plus orthogonal corner checks when mid-tile), updating logical tile coordinates, quarter-pixel
    /// render coordinates, walk-animation grace (`recent_movement = 4`), and player camera scroll.
    /// Returns `[actual_dx, actual_dy]` moved in pixels.
    pub fn move_actor_pixels(&mut self, actor_id: i32, dx: i32, dy: i32) -> [i32; 2] {
        if dx == 0 && dy == 0 {
            return [0, 0];
        }
        let Some((pos, render_q, through, half_h)) = self
            .actor(actor_id)
            .map(|a| (a.position, a.render_quarters, a.through, a.half_height))
        else {
            return [0, 0];
        };
        let tile_px = (self.tile_px as i32).max(2);
        let half_px = (tile_px / 2).max(1);
        let mw2 = (self.width as i32).saturating_mul(2);
        let mh2 = (self.height as i32).saturating_mul(2);
        if mw2 <= 0 || mh2 <= 0 {
            return [0, 0];
        }

        let mut x2 = pos[0];
        let mut y2 = pos[1];
        // Normalize current subpixel offset inside `[0, half_px)` relative to `(x2, y2)`.
        let cur_px_x = render_q[0].div_euclid(4);
        let cur_px_y = render_q[1].div_euclid(4);
        let mut intra_x = cur_px_x - x2.saturating_mul(half_px);
        let mut intra_y = cur_px_y - y2.saturating_mul(half_px);
        if !(0..half_px).contains(&intra_x) {
            let shift = intra_x.div_euclid(half_px);
            x2 = x2.wrapping_add(shift);
            if self.loop_axes[0] {
                x2 = x2.rem_euclid(mw2);
            }
            intra_x = intra_x.rem_euclid(half_px);
        }
        if !(0..half_px).contains(&intra_y) {
            let shift = intra_y.div_euclid(half_px);
            y2 = y2.wrapping_add(shift);
            if self.loop_axes[1] {
                y2 = y2.rem_euclid(mh2);
            }
            intra_y = intra_y.rem_euclid(half_px);
        }

        let mut moved_x = 0_i32;
        let mut moved_y = 0_i32;
        let mut bumped: Option<[i32; 2]> = None;

        // 1. Horizontal pixel movement (Right: dir 6, Left: dir 4)
        let mut rem_x = dx;
        while rem_x > 0 {
            let mut next_x2 = x2 + 1;
            if self.loop_axes[0] {
                next_x2 = next_x2.rem_euclid(mw2);
            }
            if intra_x == 0 {
                let mut ok = self.can_step(
                    actor_id,
                    [x2, y2],
                    [next_x2, y2],
                    6,
                    through,
                    half_h,
                    1,
                    true,
                );
                if ok && intra_y > 0 {
                    let mut corner_y = y2 + 1;
                    if self.loop_axes[1] {
                        corner_y = corner_y.rem_euclid(mh2);
                    }
                    ok = self.can_step(
                        actor_id,
                        [x2, corner_y],
                        [next_x2, corner_y],
                        6,
                        through,
                        half_h,
                        1,
                        true,
                    );
                }
                if !ok {
                    bumped = Some([next_x2, y2]);
                    break;
                }
            }
            let step_px = rem_x.min(half_px - intra_x);
            intra_x += step_px;
            rem_x -= step_px;
            moved_x = moved_x.saturating_add(step_px);
            if intra_x >= half_px {
                intra_x = 0;
                x2 = next_x2;
            }
        }
        while rem_x < 0 {
            if intra_x > 0 {
                let step_px = (-rem_x).min(intra_x);
                intra_x -= step_px;
                rem_x += step_px;
                moved_x = moved_x.saturating_sub(step_px);
            } else {
                let mut prev_x2 = x2 - 1;
                if self.loop_axes[0] {
                    prev_x2 = prev_x2.rem_euclid(mw2);
                }
                let mut ok = self.can_step(
                    actor_id,
                    [x2, y2],
                    [prev_x2, y2],
                    4,
                    through,
                    half_h,
                    1,
                    true,
                );
                if ok && intra_y > 0 {
                    let mut corner_y = y2 + 1;
                    if self.loop_axes[1] {
                        corner_y = corner_y.rem_euclid(mh2);
                    }
                    ok = self.can_step(
                        actor_id,
                        [x2, corner_y],
                        [prev_x2, corner_y],
                        4,
                        through,
                        half_h,
                        1,
                        true,
                    );
                }
                if !ok {
                    bumped = Some([prev_x2, y2]);
                    break;
                }
                x2 = prev_x2;
                let step_px = (-rem_x).min(half_px);
                intra_x = half_px - step_px;
                rem_x += step_px;
                moved_x = moved_x.saturating_sub(step_px);
            }
        }

        // 2. Vertical pixel movement (Down: dir 2, Up: dir 8)
        let mut rem_y = dy;
        while rem_y > 0 {
            let mut next_y2 = y2 + 1;
            if self.loop_axes[1] {
                next_y2 = next_y2.rem_euclid(mh2);
            }
            if intra_y == 0 {
                let mut ok = self.can_step(
                    actor_id,
                    [x2, y2],
                    [x2, next_y2],
                    2,
                    through,
                    half_h,
                    1,
                    true,
                );
                if ok && intra_x > 0 {
                    let mut corner_x = x2 + 1;
                    if self.loop_axes[0] {
                        corner_x = corner_x.rem_euclid(mw2);
                    }
                    ok = self.can_step(
                        actor_id,
                        [corner_x, y2],
                        [corner_x, next_y2],
                        2,
                        through,
                        half_h,
                        1,
                        true,
                    );
                }
                if !ok {
                    if bumped.is_none() {
                        bumped = Some([x2, next_y2]);
                    }
                    break;
                }
            }
            let step_px = rem_y.min(half_px - intra_y);
            intra_y += step_px;
            rem_y -= step_px;
            moved_y = moved_y.saturating_add(step_px);
            if intra_y >= half_px {
                intra_y = 0;
                y2 = next_y2;
            }
        }
        while rem_y < 0 {
            if intra_y > 0 {
                let step_px = (-rem_y).min(intra_y);
                intra_y -= step_px;
                rem_y += step_px;
                moved_y = moved_y.saturating_sub(step_px);
            } else {
                let mut prev_y2 = y2 - 1;
                if self.loop_axes[1] {
                    prev_y2 = prev_y2.rem_euclid(mh2);
                }
                let mut ok = self.can_step(
                    actor_id,
                    [x2, y2],
                    [x2, prev_y2],
                    8,
                    through,
                    half_h,
                    1,
                    true,
                );
                if ok && intra_x > 0 {
                    let mut corner_x = x2 + 1;
                    if self.loop_axes[0] {
                        corner_x = corner_x.rem_euclid(mw2);
                    }
                    ok = self.can_step(
                        actor_id,
                        [corner_x, y2],
                        [corner_x, prev_y2],
                        8,
                        through,
                        half_h,
                        1,
                        true,
                    );
                }
                if !ok {
                    if bumped.is_none() {
                        bumped = Some([x2, prev_y2]);
                    }
                    break;
                }
                y2 = prev_y2;
                let step_px = (-rem_y).min(half_px);
                intra_y = half_px - step_px;
                rem_y += step_px;
                moved_y = moved_y.saturating_sub(step_px);
            }
        }

        let patterns = i16::from(self.patterns.max(1));
        let cyclic = self.walk_anim_cyclic;
        if let Some(actor) = self.actor_mut(actor_id) {
            if moved_x != 0 || moved_y != 0 {
                actor.position = [x2, y2];
                actor.render_quarters = [
                    x2.saturating_mul(tile_px * 2)
                        .saturating_add(intra_x.saturating_mul(4)),
                    y2.saturating_mul(tile_px * 2)
                        .saturating_add(intra_y.saturating_mul(4)),
                ];
                actor.step = None;
                actor.moved_this_tick = true;
                actor.idle_ticks = 0;
                actor.recent_movement = 4;
                if actor.walk_anim {
                    actor.anim_counter += 1;
                    let period = anim_period_ticks(actor.anim_speed);
                    if actor.anim_counter >= period {
                        actor.anim_counter = 0;
                        advance_walk_frame(actor, patterns, cyclic);
                    }
                }
            }
            if let Some(b) = bumped {
                actor.bumped_target = Some(b);
            }
        }
        if actor_id == PLAYER_ACTOR_ID && (moved_x != 0 || moved_y != 0) {
            // IDA `sub_9DF430`: prepend pixel-move delta to `player_pixel_trail` so
            // `update_caterpillar_followers` trails party followers behind pixel-moved players.
            self.player_pixel_trail.push_front([moved_x, moved_y]);
            while self.player_pixel_trail.len() > 256 {
                self.player_pixel_trail.pop_back();
            }
            self.pending_pixel_move = true;
            let vp = self.last_viewport;
            self.refresh_camera_position(vp);
        }
        [moved_x, moved_y]
    }

    /// Toggles ScreenMask clipping (`290` `0x73` enable / `0x83` disable) on map events/actors
    /// whose IDs fall within `first..=last`.
    pub fn set_actors_masked(&mut self, first: i32, last: i32, enabled: bool) {
        self.set_actors_masked_with_self(first, last, enabled, None);
    }

    /// Toggles ScreenMask clipping (`290` `0x73`/`0x83`) on map events/actors in `first..=last`,
    /// also resolving `-1` ("This Event") to `self_event_id` per WOLF 3.72 `sub_A12A00`.
    pub fn set_actors_masked_with_self(
        &mut self,
        first: i32,
        last: i32,
        enabled: bool,
        self_event_id: Option<u32>,
    ) {
        let lo = first.min(last);
        let hi = first.max(last);
        if (lo..=hi).contains(&PLAYER_ACTOR_ID) {
            self.player.masked = enabled;
        }
        if (lo..=hi).contains(&-1)
            && let Some(ev_id) = self_event_id
            && let Some(rt) = self.events.get_mut(&ev_id)
        {
            rt.actor.masked = enabled;
        }
        for (&fid, follower) in &mut self.party_followers {
            if (lo..=hi).contains(&fid) {
                follower.masked = enabled;
            }
        }
        for (&ev_id, rt) in &mut self.events {
            if (lo..=hi).contains(&(ev_id as i32)) {
                rt.actor.masked = enabled;
            }
        }
    }

    /// Returns the active behavior version word (explicit `set_behavior_version` or `Game.dat` word 15).
    fn effective_behavior_version(&self) -> u16 {
        if self.behavior_version > 0 {
            self.behavior_version
        } else {
            self.native_version
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(0)
        }
    }

    /// Returns the unmodified base tileset attribute flag for flat slot `index` (`dword_143378C`,
    /// never mutated by `op=240` Chip Override; IDA `0x9FC31C`).
    fn base_tileset_flag(&self, index: usize) -> Option<i32> {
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
    fn autotile_anim_frames_for(&self, slot: usize) -> i32 {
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
    fn autotile_frame_interval_for(&self, slot: usize) -> i32 {
        if self.autotile_meta_tileset_id == Some(self.tileset_id)
            && let Some(&iv) = self.autotile_frame_intervals.get(slot)
            && iv >= 1
        {
            return iv;
        }
        self.tileset
            .images
            .get(slot)
            .map(|p| {
                crate::tile_actor::animation_period(p.as_str()).clamp(1, i32::MAX as u64) as i32
            })
            .unwrap_or(20)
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
                .map(|p| {
                    crate::tile_actor::animation_period(p.as_str()).clamp(1, i32::MAX as u64) as i32
                })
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
            let path = self
                .tileset
                .images
                .get(slot)
                .map(|s| s.as_str())
                .unwrap_or("");
            let iv = crate::tile_actor::animation_period(path).clamp(1, i32::MAX as u64) as i32;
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

    /// Reads the raw `.mps` tile word at wrapped half-tile `(x2, y2)` on 0-based `layer`
    /// matching native `sub_9E52C0` unconditional modulo wrap (`(w2 + x2 % w2) % w2`).
    fn raw_tile_word_wrapped(&self, layer: usize, x2: i32, y2: i32) -> Option<i32> {
        let tiles = self.tiles.as_ref()?;
        if layer >= self.layers as usize || self.width == 0 || self.height == 0 {
            return None;
        }
        let w2 = (self.width as i32).saturating_mul(2);
        let h2 = (self.height as i32).saturating_mul(2);
        let wx = (x2.rem_euclid(w2) / 2) as usize;
        let wy = (y2.rem_euclid(h2) / 2) as usize;
        let idx = (layer * self.width as usize + wx) * self.height as usize + wy;
        tiles.get(idx).copied()
    }

    /// Returns `true` if any active, non-erased, solid (non-through, non-above_player, non-jumping,
    /// graphic/tile-bearing) map event blocks footprint `[x2, y2]` (`sub_9D68A0`).
    fn has_blocking_solid_event(&self, x2: i32, y2: i32, full_h: bool) -> bool {
        for rt in self.events.values() {
            let a = &rt.actor;
            if a.erased
                || a.active_page.is_none()
                || a.through
                || a.above_player
                || a.jump.is_some()
            {
                continue;
            }
            if a.tile_id < 0 && a.graphic.is_empty() && a.overlay_graphics.is_empty() {
                continue;
            }
            if self.footprints_overlap([x2, y2], full_h, a.position, a.half_height) {
                return true;
            }
        }
        false
    }

    /// Extended IDA-exact WOLF 3.72 `op=124 0x2000` tile/screen query accepting active `scene_zoom`
    /// (`sub_9FAD60` `0x9FB726..0x9FD282`, selectors `0..=30`, `150..=155`, `161..=162`; unknown -> `0`).
    pub fn query_tile_124_ext(
        &self,
        flags: u32,
        x: i32,
        y: i32,
        scene_zoom: Option<SceneZoom>,
    ) -> i32 {
        let selector = (flags >> 16) & 0xFF;
        let half = (flags & 0x20) != 0;
        let (x2, y2) = if half {
            (x, y)
        } else {
            (x.wrapping_mul(2), y.wrapping_mul(2))
        };
        match selector {
            0 => i32::from(self.tile_tag(x2, y2)),
            1 => self.event_at_position(x2, y2, false),
            2 => {
                // IDA A159D0..A15A42: tile passability only (`0` = passable, `1` = blocked).
                let tile_pass = self.passable_direction(x2, y2, false, 0, 1);
                i32::from(!tile_pass)
            }
            3 => {
                // IDA `0x9FBCFF`: tile + solid-event passability (`0` = passable, `1` = blocked).
                let step = if half { 1 } else { 2 };
                let full_h = !half || self.player.half_height;
                let tile_pass = self.passable_direction(x2, y2, full_h, 0, step);
                let upper_pass =
                    !(half && full_h) || self.passable_direction(x2, y2 - 1, full_h, 0, step);
                let blocked_by_event = self.has_blocking_solid_event(x2, y2, full_h);
                i32::from(!(tile_pass && upper_pass && !blocked_by_event))
            }
            4 => self
                .top_tile_number(x2, y2)
                .map_or(0, |n| self.external_tile_number(n)),
            5..=7 => {
                let layer = (selector - 5) as usize;
                self.layer_tile_number(layer, x2, y2)
                    .map_or(0, |n| self.external_tile_number(n))
            }
            8..=10 => {
                let layer = (selector - 8) as usize;
                if half {
                    i32::from(self.layer_tile_tag(layer, x2, y2))
                } else {
                    let foot_y = y2.wrapping_add(1);
                    i32::from(
                        self.layer_tile_tag(layer, x2, foot_y)
                            .max(self.layer_tile_tag(layer, x2.wrapping_add(1), foot_y)),
                    )
                }
            }
            // `11..=16`: Autotile queries via `sub_9B81F0` (`0x9FC37D..0x9FC4A5`).
            11..=16 => {
                let slots = self.tileset.slot_count() as i32;
                let max_word = (slots + 1).saturating_mul(100_000);
                let mut found: Option<(i32, i32)> = None;
                for l in (0..self.layers as usize).rev() {
                    if let Some(raw) = self.raw_tile_word_wrapped(l, x2, y2)
                        && (200_000..max_word).contains(&raw)
                    {
                        let tile_id = raw / 100_000 - 1;
                        if (1..slots).contains(&tile_id) {
                            found = Some((raw, tile_id));
                            break;
                        }
                    }
                }
                let Some((raw, tile_id)) = found else {
                    return -1;
                };
                let slot = tile_id as usize;
                let raw_n = self.autotile_anim_frames_for(slot);
                let n = raw_n.max(1);
                let iv = self.autotile_frame_interval_for(slot).max(1);
                let f = ((self.tick / (iv as u64)) % (n as u64)) as i32;
                let quad = x2.rem_euclid(2) + 2 * y2.rem_euclid(2);
                match selector {
                    11 => {
                        if !half {
                            (raw % 10_000) + 1111
                        } else {
                            match quad {
                                0 => (raw % 10_000) / 1000 + 1,
                                1 => (raw % 1000) / 100 + 1,
                                2 => (raw % 100) / 10 + 1,
                                _ => (raw % 10) + 1,
                            }
                        }
                    }
                    12 => f + 1,
                    13 => raw_n,
                    14 => {
                        if !half {
                            -1
                        } else {
                            match quad {
                                0 => 2 * (f + 2 * n * ((raw % 100_000) / 1000)) + 1,
                                1 => 2 * (f + 2 * n * ((raw % 1000) / 100)) + 2,
                                2 => 2 * (f + n * (2 * ((raw % 100) / 10) + 1)) + 1,
                                _ => 2 * (f + n * (2 * (raw % 10) + 1)) + 2,
                            }
                        }
                    }
                    15 => 20_i32.saturating_mul(raw_n),
                    16 => self.external_tile_number(tile_id),
                    _ => unreachable!(),
                }
            }
            // `17, 18, 19, 28, 29`: Layer 0..=4 BASE tileset attribute 5-bit mask (`0x9FC282..0x9FC378`).
            17..=19 | 28..=29 => {
                let layer = match selector {
                    17 => 0,
                    18 => 1,
                    19 => 2,
                    28 => 3,
                    _ => 4,
                };
                if layer >= self.layers as usize {
                    return -1;
                }
                let Some(tid) = self.layer_tile_number(layer, x2, y2) else {
                    return -1;
                };
                let Ok(idx) = usize::try_from(tid) else {
                    return -1;
                };
                let Some(raw_flag) = self.base_tileset_flag(idx) else {
                    return -1;
                };
                let f = raw_flag as u32;
                (((f >> 4) & 0x01)
                    + ((f >> 7) & 0x02)
                    + ((f >> 7) & 0x04)
                    + ((f >> 3) & 0x08)
                    + ((f >> 3) & 0x10)) as i32
            }
            // `20`: 4-directional step passability bitmask (`0..=15`: +1 U, +2 L, +4 R, +8 D; `0x9FC4AA`).
            20 => {
                let mut mask = 0_i32;
                if !half {
                    if self.passable_direction(x2, y2, true, 8, 2)
                        && self.passable_direction(x2, y2 - 2, true, 2, 2)
                    {
                        mask += 1;
                    }
                    if self.passable_direction(x2, y2, true, 4, 2)
                        && self.passable_direction(x2 - 2, y2, true, 6, 2)
                    {
                        mask += 2;
                    }
                    if self.passable_direction(x2, y2, true, 6, 2)
                        && self.passable_direction(x2 + 2, y2, true, 4, 2)
                    {
                        mask += 4;
                    }
                    if self.passable_direction(x2, y2, true, 2, 2)
                        && self.passable_direction(x2, y2 + 2, true, 8, 2)
                    {
                        mask += 8;
                    }
                } else if self.player.half_height {
                    if self.passable_direction(x, y - 1, true, 8, 1)
                        && self.passable_direction(x, y - 2, true, 2, 1)
                    {
                        mask += 1;
                    }
                    if self.passable_direction(x, y, true, 4, 1)
                        && self.passable_direction(x - 1, y, true, 6, 1)
                    {
                        mask += 2;
                    }
                    if self.passable_direction(x, y, true, 6, 1)
                        && self.passable_direction(x + 1, y, true, 4, 1)
                    {
                        mask += 4;
                    }
                    if self.passable_direction(x, y, true, 2, 1)
                        && self.passable_direction(x, y + 1, true, 8, 1)
                    {
                        mask += 8;
                    }
                } else {
                    if self.passable_direction(x, y, false, 8, 1)
                        && self.passable_direction(x, y - 1, false, 2, 1)
                    {
                        mask += 1;
                    }
                    if self.passable_direction(x, y, false, 4, 1)
                        && self.passable_direction(x - 1, y, false, 6, 1)
                    {
                        mask += 2;
                    }
                    if self.passable_direction(x, y, false, 6, 1)
                        && self.passable_direction(x + 1, y, false, 4, 1)
                    {
                        mask += 4;
                    }
                    if self.passable_direction(x, y, false, 2, 1)
                        && self.passable_direction(x, y + 1, false, 8, 1)
                    {
                        mask += 8;
                    }
                }
                mask
            }
            // `21`: Counter tile check (`0x80` runtime flag on any layer top-down; `0x9FC800`).
            21 => i32::from((0..self.layers as usize).rev().any(|l| {
                self.layer_tile_number(l, x2, y2)
                    .and_then(|t| usize::try_from(t).ok())
                    .and_then(|idx| self.tileset.flags.get(idx).copied())
                    .is_some_and(|f| (f & 0x80) != 0)
            })),
            // `22, 23`: Tile -> logical screen pixel center X / Y with camera & zoom (`0x9FC82C`).
            22 | 23 => {
                let zoom = scene_zoom.map_or(1.0_f64, |z| f64::from(z.scale_percent) / 100.0);
                let [zcx, zcy] = scene_zoom.map_or([0.0_f64, 0.0_f64], |z| {
                    [f64::from(z.center[0]), f64::from(z.center[1])]
                });
                let unit_x2 = (self.tile_px as i32) * if half { 1 } else { 2 };
                let center = unit_x2 / 4;
                if selector == 22 {
                    let world_x = x.wrapping_mul(unit_x2) / 2 + center;
                    ((f64::from(world_x - self.camera.position[0]) - zcx) * zoom + zcx) as i32
                } else {
                    let world_y = y.wrapping_mul(unit_x2) / 2 + center;
                    ((f64::from(world_y - self.camera.position[1]) - zcy) * zoom + zcy) as i32
                }
            }
            // `24, 25`: Layer 3 & Layer 4 tile number (fallback `0`, NOT `-1`; `0x9FBEE5`/`0x9FBF27`).
            24 | 25 => {
                let layer = (selector - 21) as usize;
                if layer >= self.layers as usize {
                    return 0;
                }
                self.layer_tile_number(layer, x2, y2)
                    .map_or(0, |n| self.external_tile_number(n))
            }
            // `26, 27`: Layer 3 & Layer 4 terrain tag (fallback `0`; `0x9FC143`/`0x9FC1E3`).
            26 | 27 => {
                let layer = (selector - 23) as usize;
                if layer >= self.layers as usize {
                    return 0;
                }
                if half {
                    i32::from(self.layer_tile_tag(layer, x2, y2))
                } else {
                    let foot_y = y2.wrapping_add(1);
                    i32::from(
                        self.layer_tile_tag(layer, x2, foot_y)
                            .max(self.layer_tile_tag(layer, x2.wrapping_add(1), foot_y)),
                    )
                }
            }
            // `30`: In-place stacked tile directional passability bitmask (`0..=15`; `0x9FC933..0x9FCC77`).
            30 => {
                if self.layers == 0 {
                    return 15;
                }
                let top_layer = (self.layers as usize) - 1;
                let mut stack = Vec::with_capacity(self.layers as usize);
                let top = self.layer_tile_number(top_layer, x2, y2).unwrap_or(0);
                if top != 0 {
                    stack.push(top);
                }
                let mut cur = top;
                for l in (0..top_layer).rev() {
                    let pass_through = cur == 0
                        || usize::try_from(cur)
                            .ok()
                            .and_then(|idx| self.tileset.flags.get(idx).copied())
                            .is_some_and(|f| (f & 0x200) != 0);
                    if pass_through {
                        cur = self.layer_tile_number(l, x2, y2).unwrap_or(0);
                    }
                    if cur != 0 && stack.last().copied() != Some(cur) {
                        stack.push(cur);
                    }
                }
                if stack.is_empty() {
                    stack.push(self.layer_tile_number(0, x2, y2).unwrap_or(0));
                }
                let mut mask = 15_i32;
                for tid in stack {
                    let f = usize::try_from(tid)
                        .ok()
                        .and_then(|idx| self.tileset.flags.get(idx).copied())
                        .unwrap_or(0);
                    if (f & 0x20) != 0 {
                        if !half {
                            mask = 0;
                        } else {
                            let quad_bit = match (x2.rem_euclid(2), y2.rem_euclid(2)) {
                                (0, 0) => 0x08, // TL
                                (1, 0) => 0x04, // TR
                                (0, 1) => 0x02, // BL
                                _ => 0x01,      // BR
                            };
                            if (f & quad_bit) != 0 {
                                mask = 0;
                            }
                        }
                    } else {
                        if (f & 0x01) != 0 {
                            mask &= !8; // Down blocked -> clear bit 3
                        }
                        if (f & 0x02) != 0 {
                            mask &= !2; // Left blocked -> clear bit 1
                        }
                        if (f & 0x04) != 0 {
                            mask &= !4; // Right blocked -> clear bit 2
                        }
                        if (f & 0x08) != 0 {
                            mask &= !1; // Up blocked -> clear bit 0
                        }
                    }
                }
                mask
            }
            // `150..=155, 161, 162`: Logical screen-pixel queries (`0x9FCCAB..0x9FD1F8`; `half` ignored).
            150..=155 | 161..=162 => {
                let tile_px = (self.tile_px as i32).max(1);
                let map_px_w = (self.width as i32).saturating_mul(tile_px);
                let map_px_h = (self.height as i32).saturating_mul(tile_px);
                if map_px_w <= 0 || map_px_h <= 0 {
                    return if matches!(selector, 150 | 151) { -1 } else { 0 };
                }
                let zoom = scene_zoom.map_or(1.0_f64, |z| f64::from(z.scale_percent) / 100.0);
                let safe_zoom = if zoom.abs() < 1e-6 { 1.0 } else { zoom };
                let [zcx, zcy] = scene_zoom.map_or([0.0_f64, 0.0_f64], |z| {
                    [f64::from(z.center[0]), f64::from(z.center[1])]
                });
                let inv_x = ((f64::from(x) - zcx) / safe_zoom + zcx) as i32;
                let inv_y = ((f64::from(y) - zcy) / safe_zoom + zcy) as i32;
                let wx = inv_x
                    .wrapping_add(self.camera.position[0])
                    .rem_euclid(map_px_w);
                let wy = inv_y
                    .wrapping_add(self.camera.position[1])
                    .rem_euclid(map_px_h);
                match selector {
                    150 | 151 => {
                        let with_expand = selector == 151;
                        let wrap_offsets =
                            [(0, 0), (map_px_w, 0), (0, map_px_h), (map_px_w, map_px_h)];
                        for (&ev_id, rt) in &self.events {
                            if rt.actor.erased {
                                continue;
                            }
                            let dx0 = wx - rt.actor.render_quarters[0] / 4;
                            let dy0 = wy - rt.actor.render_quarters[1] / 4;
                            let y_min = if rt.actor.half_height { 0 } else { tile_px / 2 };
                            let (exp_x, exp_y) = if with_expand {
                                rt.actor
                                    .active_page
                                    .and_then(|idx| rt.event.pages.get(idx))
                                    .map_or((0, 0), |p| {
                                        (
                                            (tile_px * i32::from(p.collision_width)) / 2,
                                            (tile_px * i32::from(p.collision_height)) / 2,
                                        )
                                    })
                            } else {
                                (0, 0)
                            };
                            for (ox, oy) in wrap_offsets {
                                let dx = dx0 + ox;
                                let dy = dy0 + oy;
                                if dx >= -exp_x
                                    && dx < tile_px + exp_x
                                    && dy >= y_min - exp_y
                                    && dy < tile_px + exp_y
                                {
                                    return ev_id as i32;
                                }
                            }
                        }
                        -1
                    }
                    152 => wx / tile_px,
                    153 => wy / tile_px,
                    154 => wx / (tile_px / 2).max(1),
                    155 => wy / (tile_px / 2).max(1),
                    161 => wx,
                    162 => wy,
                    _ => unreachable!(),
                }
            }
            // IDA `0x9FCC77`: unknown `0x2000` selectors (`31..=149`, `>= 163`) return `0`, NOT `-1`.
            _ => 0,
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

    /// Executes WOLF opcode `173` (`EraseEvent`): hides and disables `event_id` until map reload.
    pub fn execute_erase_event(&mut self, event_id: u32) -> Result<(), SceneError> {
        let rt = self
            .events
            .get_mut(&event_id)
            .ok_or(SceneError::UnknownActor(event_id as i32))?;
        rt.actor.erased = true;
        rt.actor.active_page = None;
        rt.actor.shadow_graphic = 0;
        rt.actor.page_route = None;
        rt.actor.route = None;
        rt.actor.step = None;
        rt.actor.overlay_graphics.clear();
        self.pending_erases.retain(|&(id, _)| id != event_id);
        Ok(())
    }

    /// Schedules or immediately executes WOLF opcode `173` (`EraseEvent`, `args = [target, delay_frames]`).
    ///
    /// Returns `Ok(true)` if `event_id` was erased immediately (`delay_frames <= 0`), or
    /// `Ok(false)` if scheduled to expire after `delay_frames` map ticks.
    pub fn schedule_erase_event(
        &mut self,
        event_id: u32,
        delay_frames: i32,
    ) -> Result<bool, SceneError> {
        if !self.events.contains_key(&event_id) {
            return Err(SceneError::UnknownActor(event_id as i32));
        }
        if delay_frames <= 0 {
            self.execute_erase_event(event_id)?;
            return Ok(true);
        }
        if let Some((_, rem)) = self
            .pending_erases
            .iter_mut()
            .find(|(id, _)| *id == event_id)
        {
            *rem = delay_frames;
        } else {
            self.pending_erases.push((event_id, delay_frames));
        }
        Ok(false)
    }

    /// Executes WOLF opcode `201` (`SetMoveRoute`, IDA `native_scene.rs:554-576`):
    /// installs `cmd.movement` onto target actor, immediately steps the route once so instant
    /// directives (`37` `direction_fix=false`, `38` `through`, `8..=15`/`22..=27` facing/turns,
    /// `45` opacity, etc.) take effect before any subsequent same-tick `201`/`124`, syncs live
    /// actor properties to `world`, and returns `(actor_id, effects, should_wait)` where
    /// `should_wait` is `true` when `movement.flags & 4 != 0` and the actor remains busy.
    pub fn execute_route_command(
        &mut self,
        cmd: &RawCommand,
        world: &mut WorldState,
        ctx: VarContext,
    ) -> Result<(i32, Vec<SceneEffect>, bool), SceneError> {
        if cmd.opcode != 201 || cmd.args.is_empty() {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: "201 requires target actor arg and MoveData".into(),
            });
        }
        let movement: &MoveData =
            cmd.movement
                .as_ref()
                .ok_or_else(|| SceneError::InvalidCommand {
                    opcode: 201,
                    reason: "201 missing MoveData payload".into(),
                })?;
        let raw_target = world.resolve_operand(cmd.args[0], ctx)?;
        let actor_id = match self.resolve_actor_id(raw_target, ctx) {
            Ok(id) => id,
            Err(_) => return Ok((raw_target, Vec::new(), false)),
        };
        let bound_commands = bind_route_commands(&movement.routes, actor_id, world, ctx);
        let Some(actor) = self.actor_mut(actor_id) else {
            // Native WOLF treats 201 targeting an absent event/follower on this map as a no-op.
            return Ok((actor_id, Vec::new(), false));
        };
        // Preserve `actor.page_route` so finishing this forced route restores autonomous movement (`A04534`).
        actor.route = Some(ActiveRoute {
            commands: bound_commands,
            cursor: 0,
            repeat: (movement.flags & 1) != 0,
            skip_blocked: (movement.flags & 2) != 0,
            wait_frames: 0,
            path_goal: None,
            path_nodes: VecDeque::new(),
            path_avoid_events: true,
            path_allow_diagonal: false,
            forced: true,
        });
        let can_step_now = actor_id == PLAYER_ACTOR_ID
            || (-7..=-3).contains(&actor_id)
            || self
                .events
                .get(&(actor_id as u32))
                .is_some_and(|e| e.actor.active_page.is_some());
        let mut effects = Vec::new();
        let skip_move_wait = world.systems.number(50) != 0;
        let in_motion = self
            .actor(actor_id)
            .is_some_and(|a| a.step.is_some() || a.jump.is_some());
        if can_step_now && (!in_motion || skip_move_wait) {
            if let Some(a) = self.actor_mut(actor_id) {
                a.bumped_target = None;
            }
            self.advance_actor_route(actor_id, world, self.tile_px, &mut effects)?;
            if let Some(a) = self.actor_mut(actor_id)
                && let Some(bump) = a.bumped_target
            {
                a.pending_vm_bump = Some(bump);
            }
        }
        self.sync_actor_props_to_world(world);
        let still_busy = self
            .actor(actor_id)
            .is_some_and(|a| a.route.as_ref().is_some_and(|r| r.forced && !r.repeat));
        let should_wait = (movement.flags & 4) != 0 && still_busy;
        if should_wait && !self.waited_actors.contains(&actor_id) {
            self.waited_actors.push(actor_id);
        }
        Ok((actor_id, effects, should_wait))
    }

    /// Evaluates WOLF opcode `202` (`WaitForMove`): returns `true` when all waited routes
    /// (or all active non-repeating routes if `waited_actors` is empty) have finished.
    pub fn wait_for_move_complete(&mut self) -> bool {
        let player = &self.player;
        let followers = &self.party_followers;
        let events = &self.events;
        self.waited_actors.retain(|&id| {
            let actor = if id == PLAYER_ACTOR_ID {
                Some(player)
            } else if (-7..=-3).contains(&id) {
                followers.get(&id)
            } else if id >= 0 {
                events.get(&(id as u32)).map(|e| &e.actor)
            } else {
                None
            };
            actor.is_some_and(|a| a.route.as_ref().is_some_and(|r| r.forced && !r.repeat))
        });
        if !self.waited_actors.is_empty() {
            return false;
        }
        // If no explicit wait bit was set, check player + non-repeating event routes.
        let player_busy = self.player.route.as_ref().is_some_and(|r| !r.repeat)
            || self.player.step.is_some()
            || self.player.jump.is_some();
        let any_event_busy = self.events.values().any(|rt| {
            rt.actor
                .route
                .as_ref()
                .is_some_and(|r| r.forced && !r.repeat)
        });
        !player_busy && !any_event_busy
    }

    /// Executes WOLF opcode `242` (`ChangeTile` / rectangle tile replacement + 3x3 autotile seam
    /// recalculation per `A1F9B0` / `A1F8C0`), honoring 16-slot (2.x) vs 32-slot (3.x) tilesets.
    pub fn execute_tile_replace_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<(), SceneError> {
        if cmd.opcode != 242
            || cmd.args.len() != 6
            || !cmd.strings.is_empty()
            || cmd.movement.is_some()
        {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: "242 requires 6 numeric operands and no strings/movement".into(),
            });
        }
        let mut vals = [0i32; 6];
        for (dst, &raw) in vals.iter_mut().zip(&cmd.args) {
            *dst = world.resolve_operand(raw, ctx)?;
        }
        let slots = self.tileset.slot_count() as i32;
        vals[5] = if cmd.args[5] < 1_000_000 {
            literal_tile_number(vals[5], slots)?
        } else if self.native_version.is_some_and(|v| v < 230) && slots == 32 && vals[5] >= 16 {
            vals[5].wrapping_add(16)
        } else {
            vals[5]
        };
        self.replace_tiles_rect(vals[0], vals[1], vals[2], vals[3], vals[4], vals[5])
    }

    /// Replaces a rectangle `[x..x+w, y..y+h]` on 1-based `layer` with tileset slot `tile_number`
    /// and recomputes autotile seams across the boundary and 1-cell border (`A1F9B0`).
    pub fn replace_tiles_rect(
        &mut self,
        layer_1based: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        tile_number: i32,
    ) -> Result<(), SceneError> {
        let layer = i64::from(layer_1based) - 1;
        let max_props = self.tileset.flags.len();
        let mw = self.width as i32;
        let mh = self.height as i32;
        // A1FA76..DA: out-of-range selectors are a silent no-op.
        if layer < 0
            || layer >= i64::from(self.layers)
            || tile_number < 0
            || (tile_number as usize) >= max_props
            || x < 0
            || x >= mw
            || y < 0
            || y >= mh
            || width <= 0
            || height <= 0
        {
            return Ok(());
        }
        let slots = self.tileset.slot_count() as i32;
        let clamped_w = width.min(mw - x);
        let clamped_h = height.min(mh - y);
        let end_x = x.saturating_add(clamped_w);
        let end_y = y.saturating_add(clamped_h);
        let map_w = self.width as usize;
        let map_h = self.height as usize;
        let tiles = self.tiles.as_mut().ok_or(SceneError::MissingTileBuffer)?;
        let required = self.layers as usize * map_w * map_h;
        if tiles.len() != required {
            return Err(SceneError::MissingTileBuffer);
        }
        let index = |px: i32, py: i32| (layer as usize * map_w + px as usize) * map_h + py as usize;
        let word = if tile_number < slots {
            (tile_number + 1) * 100_000 + 4444
        } else {
            tile_number - slots
        };
        for px in x..end_x {
            for py in y..end_y {
                tiles[index(px, py)] = word;
            }
        }
        // Recompute seams along the written rectangle perimeter and 1-tile neighborhood.
        for px in (x - 1).max(0)..end_x.saturating_add(1).min(mw) {
            for py in (y - 1).max(0)..end_y.saturating_add(1).min(mh) {
                if px > x && px < end_x - 1 && py > y && py < end_y - 1 {
                    continue;
                }
                let group = tiles[index(px, py)] / 100_000;
                if group < 2 {
                    continue;
                }
                let mut adj = [true; 9];
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        let nx = px + dx;
                        let ny = py + dy;
                        if (0..mw).contains(&nx) && (0..mh).contains(&ny) {
                            adj[((dy + 1) * 3 + dx + 1) as usize] =
                                tiles[index(nx, ny)] / 100_000 == group;
                        }
                    }
                }
                tiles[index(px, py)] = group * 100_000 + autotile_shape(adj);
            }
        }
        Ok(())
    }

    /// Executes WOLF opcode `240` (`Chip` — runtime tileset passability flag override).
    ///
    /// Wire args: `[tile_number_or_var, new_flag_or_var]`.
    pub fn execute_chip_override_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<(), SceneError> {
        if cmd.opcode != 240 || cmd.args.len() < 2 {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("240 requires 2 args, got {}", cmd.args.len()),
            });
        }
        let tile_raw = world.resolve_operand(cmd.args[0], ctx)?;
        let new_flag = world.resolve_operand(cmd.args[1], ctx)?;
        let slots = self.tileset.slot_count() as i32;
        let slot = if cmd.args[0] < 1_000_000 {
            literal_tile_number(tile_raw, slots).unwrap_or(tile_raw)
        } else if self.native_version.is_some_and(|v| v < 230) && slots == 32 && tile_raw >= 16 {
            tile_raw.wrapping_add(16)
        } else {
            tile_raw
        };
        // Snapshot unmodified base tileset flags (`dword_143378C`) before `op=240` mutates runtime flags.
        if self.base_tileset_id != Some(self.tileset_id)
            || self.base_tileset_flags.len() != self.tileset.flags.len()
        {
            self.base_tileset_flags = self.tileset.flags.clone();
            self.base_tileset_id = Some(self.tileset_id);
        }
        if slot >= 0
            && let Some(entry) = self.tileset.flags.get_mut(slot as usize)
        {
            *entry = new_flag;
        }
        Ok(())
    }

    /// Executes WOLF opcode `241` (`ChipSet` — queues a tileset swap committed by `WolfEngine`).
    pub fn execute_tileset_change_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<(), SceneError> {
        if cmd.opcode != 241 || cmd.args.is_empty() {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: "241 requires tileset ID operand".into(),
            });
        }
        let id = world.resolve_operand(cmd.args[0], ctx)?;
        if id >= 0 {
            self.pending_tileset_id = Some(id as u32);
        }
        Ok(())
    }

    /// Executes WOLF opcode `270` (`Party` — 6-slot party graphics & special ops per
    /// `GamePro.exe` `0x4bc900..0x4bd115` / `A2A570`).
    ///
    /// - `mode = flags & 0x0F`:
    ///   - `0`: clear 1-based slot `args[1]` (`1..=6`)
    ///   - `1`: insert graphic at slot `args[1]` (shift `5->6..slot->slot+1`)
    ///   - `2`: replace slot `args[1]`
    ///   - `3`: remove by graphic name across all 6 slots (`strs[0]` or `args[1]` string var when `flags & 0x100`)
    ///   - `4`: special party sub-op (`flags & 0xF0`):
    ///     - `0x00` (`4`): compact/left-shift non-empty party graphics
    ///     - `0x10` (`20`): clear all 6 party graphics
    ///     - `0x20` (`36`): align caterpillar trail to player (`0x4a2f90`)
    ///     - `0x30` (`52`) / `0x40` (`68`): caterpillar ON / OFF (`0x11b07f1`)
    ///     - `0x50` (`84 = 0x54`) / `0x60` (`100 = 0x64`): set `opacity = 0` / `255` on ALL 6 party actors
    ///     - `0x70` (`116`) / `0x80` (`132`): save / restore all 6 party graphics (`0x11ad504`)
    ///     - `0x90` (`148`) / `0xA0` (`164`): party flag `0x11ad649 = 1 / 0`
    pub fn execute_party_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<(), SceneError> {
        if cmd.opcode != 270 || cmd.args.is_empty() {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: "270 requires flags operand".into(),
            });
        }
        let flags = cmd.args[0] as u32;
        let mode = flags & 0x0F;
        match mode {
            0..=2 => {
                let Some(&raw_slot) = cmd.args.get(1) else {
                    return Ok(());
                };
                let slot = world.resolve_operand(raw_slot, ctx)?;
                if !(1..=6).contains(&slot) {
                    return Ok(());
                }
                let graphic = if mode == 0 {
                    String::new()
                } else if (flags & 0x100) != 0 {
                    let raw_addr = cmd.args.get(2).copied().unwrap_or(0);
                    let s = world
                        .read_encoded_as_text(raw_addr, ctx)
                        .unwrap_or_default();
                    normalize_party_graphic(&s)
                } else {
                    let raw_s = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                    normalize_party_graphic(raw_s)
                };
                match mode {
                    0 | 2 => {
                        self.party_characters.insert(slot, (graphic, String::new()));
                    }
                    1 => {
                        // IDA A2A9A3..A2AAF5: shift slots 5->6 down to slot->slot+1; slot 6 drops.
                        for dest in ((slot + 1)..=6).rev() {
                            let prev = self
                                .party_characters
                                .get(&(dest - 1))
                                .cloned()
                                .unwrap_or_default();
                            self.party_characters.insert(dest, prev);
                        }
                        self.party_characters.insert(slot, (graphic, String::new()));
                    }
                    _ => {}
                }
                self.sync_party_graphics_to_actors();
            }
            3 => {
                // `GamePro.exe` `0x4bcd97..0x4bcdd5`: remove by graphic name across all 6 party slots.
                let target = if (flags & 0x100) != 0 {
                    let raw_addr = cmd.args.get(1).copied().unwrap_or(0);
                    let s = world
                        .read_encoded_as_text(raw_addr, ctx)
                        .unwrap_or_default();
                    normalize_party_graphic(&s)
                } else {
                    let raw_s = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                    normalize_party_graphic(raw_s)
                };
                for s in 1..=6 {
                    let current = if s == 1 {
                        self.party_characters
                            .get(&1)
                            .map(|(g, _)| g.as_str())
                            .unwrap_or(self.player.graphic.as_str())
                    } else {
                        self.party_characters
                            .get(&s)
                            .map(|(g, _)| g.as_str())
                            .unwrap_or("")
                    };
                    if eq_party_graphic(current, &target) {
                        self.party_characters
                            .insert(s, (String::new(), String::new()));
                    }
                }
                self.sync_party_graphics_to_actors();
            }
            4 => {
                // `GamePro.exe` `0x4bcde8..0x4bd100`: special party sub-ops (`flags & 0xF0`).
                match flags & 0xF0 {
                    // 0x00 (`4`): compact / left-shift non-empty party graphics across slots 1..=6.
                    0x00 => {
                        let mut compacted = Vec::with_capacity(6);
                        for s in 1..=6 {
                            let entry = if s == 1 {
                                self.party_characters
                                    .get(&1)
                                    .cloned()
                                    .unwrap_or_else(|| (self.player.graphic.clone(), String::new()))
                            } else {
                                self.party_characters.get(&s).cloned().unwrap_or_default()
                            };
                            if !entry.0.is_empty() {
                                compacted.push(entry);
                            }
                        }
                        for s in 1..=6 {
                            let entry =
                                compacted.get((s - 1) as usize).cloned().unwrap_or_default();
                            self.party_characters.insert(s, entry);
                        }
                        self.sync_party_graphics_to_actors();
                    }
                    // 0x10 (`20`): clear all 6 party graphics.
                    0x10 => {
                        for s in 1..=6 {
                            self.party_characters
                                .insert(s, (String::new(), String::new()));
                        }
                        self.sync_party_graphics_to_actors();
                    }
                    // 0x20 (`36`): align caterpillar trail to player (`0x4a2f90`).
                    0x20 => {
                        self.player_trail.clear();
                        self.player_pixel_trail.clear();
                        self.pending_pixel_move = false;
                        self.last_player_step_dir = 0;
                        for follower in self.party_followers.values_mut() {
                            follower.position = self.player.position;
                            follower.render_quarters = self.player.render_quarters;
                            follower.direction = self.player.direction;
                            follower.frame = follower.standing_frame;
                            follower.step = None;
                            follower.jump = None;
                        }
                    }
                    // 0x30 (`52`): parallel/same-direction formation move ON (`0x14ed1a1 = 1`, `0x14ed1a4 = 0`).
                    0x30 => {
                        self.caterpillar_enabled = true;
                        self.last_player_step_dir = 0;
                    }
                    // 0x40 (`68`): parallel/same-direction formation move OFF -> normal trail (`0x14ed1a1 = 0`).
                    0x40 => {
                        self.caterpillar_enabled = false;
                        self.last_player_step_dir = 0;
                    }
                    // 0x50 (`84 = 0x54`): hide all 6 party actors (`opacity = 0`).
                    0x50 => {
                        self.player.opacity = 0;
                        for follower in self.party_followers.values_mut() {
                            follower.opacity = 0;
                        }
                    }
                    // 0x60 (`100 = 0x64`): show all 6 party actors (`opacity = 255`).
                    0x60 => {
                        self.player.opacity = 255;
                        for follower in self.party_followers.values_mut() {
                            follower.opacity = 255;
                        }
                    }
                    // 0x70 (`116`): save all 6 party graphics (`0x11ad504`).
                    0x70 => {
                        let mut saved = BTreeMap::new();
                        let lead_extra = self
                            .party_characters
                            .get(&1)
                            .map(|(_, e)| e.clone())
                            .unwrap_or_default();
                        saved.insert(1, (self.player.graphic.clone(), lead_extra));
                        for s in 2..=6 {
                            let entry =
                                self.party_characters.get(&s).cloned().unwrap_or_else(|| {
                                    let fid = -(s + 1);
                                    let g = self
                                        .party_followers
                                        .get(&fid)
                                        .map(|f| f.graphic.clone())
                                        .unwrap_or_default();
                                    (g, String::new())
                                });
                            saved.insert(s, entry);
                        }
                        self.saved_party_characters = saved;
                    }
                    // 0x80 (`132`): restore all 6 party graphics from saved buffer (`0x11ad504`).
                    0x80 => {
                        for s in 1..=6 {
                            let entry = self
                                .saved_party_characters
                                .get(&s)
                                .cloned()
                                .unwrap_or_default();
                            self.party_characters.insert(s, entry);
                        }
                        self.sync_party_graphics_to_actors();
                    }
                    // 0x90 (`148`): party flag ON (`0x11ad649 = 1`).
                    0x90 => {
                        self.party_flag = true;
                    }
                    // 0xA0 (`164`): party flag OFF (`0x11ad649 = 0`).
                    0xA0 => {
                        self.party_flag = false;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn sync_party_graphics_to_actors(&mut self) {
        if let Some((lead, _)) = self.party_characters.get(&1) {
            self.player.graphic = lead.clone();
        }
        for s in 2..=6 {
            let follower_id = -(s + 1);
            let g = self
                .party_characters
                .get(&s)
                .map(|(p, _)| p.clone())
                .unwrap_or_default();
            if let Some(f) = self.party_followers.get_mut(&follower_id) {
                f.graphic = g;
            }
        }
    }

    fn sync_actor_graphic_to_party(&mut self, actor_id: i32, graphic: &str) {
        let slot = if actor_id == PLAYER_ACTOR_ID {
            Some(1)
        } else if (-7..=-3).contains(&actor_id) {
            Some(-(actor_id + 1))
        } else {
            None
        };
        if let Some(slot) = slot {
            let extra = self
                .party_characters
                .get(&slot)
                .map(|(_, e)| e.clone())
                .unwrap_or_default();
            self.party_characters
                .insert(slot, (graphic.to_owned(), extra));
        }
    }

    /// Executes WOLF opcode `280` (`MapEffect` — deterministic screen shake, `GamePro.exe` `0x4bd130`/`0x4a6dd0`).
    ///
    /// Wire args: `[packed_flags, duration]`.
    /// - `power = flags & 0x0F` -> amplitude `2^power` pixels (`0x4a6de0`/`0x4a6e28`).
    /// - `speed = (flags >> 4) & 0x0F` -> oscillation speed level (`1..=16`).
    /// - `mode = (flags >> 8) & 0x0F`:
    ///   - `0` = Horizontal shake (`remaining = duration + 1`, `duration == 0` -> `1` tick, NEVER infinite!)
    ///   - `1` = Vertical shake (`remaining = duration + 1`)
    ///   - `2` = Stop both horizontal and vertical shakes immediately (`0x4a6e80`)
    pub fn execute_map_effect_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<(), SceneError> {
        if cmd.opcode != 280 || cmd.args.is_empty() {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: "280 requires flags operand".into(),
            });
        }
        let flags = world.resolve_operand(cmd.args[0], ctx)? as u32;
        let duration = cmd
            .args
            .get(1)
            .map(|&a| world.resolve_operand(a, ctx))
            .transpose()?
            .unwrap_or(0)
            .max(0);
        let power_nibble = flags & 0x0F;
        let speed_nibble = (flags >> 4) & 0x0F;
        let mode = (flags >> 8) & 0x0F;
        let amp = 1_i32 << power_nibble.min(10);
        let speed = speed_nibble as i32 + 1;
        let remaining = duration.saturating_add(1);
        match mode {
            0 => {
                self.screen_shake.power = amp;
                self.screen_shake.remaining_ticks = remaining;
                self.screen_shake.continuous = false;
                self.screen_shake.speed = speed;
            }
            1 => {
                self.screen_shake.vertical_power = amp;
                self.screen_shake.vertical_remaining_ticks = remaining;
                self.screen_shake.vertical_speed = speed;
            }
            2 => {
                self.screen_shake = ScreenShakeState::default();
            }
            _ => {}
        }
        Ok(())
    }

    /// Returns `true` when an active `281` camera scroll animation is in progress.
    pub fn is_camera_scrolling(&self) -> bool {
        self.camera.scroll_offset_target.is_some() || self.camera.scroll_target.is_some()
    }

    /// Carries persistent player & party-follower visual/movement attributes across a map transfer
    /// (`load_map`), relocating player and followers cleanly onto `start_half_tiles` of the new map.
    pub fn carry_over_party_from(
        &mut self,
        prev: &MapScene,
        start_half_tiles: [i32; 2],
        direction: Option<i16>,
    ) {
        let src = &prev.player;
        let dst = &mut self.player;
        dst.graphic = src.graphic.clone();
        dst.tile_id = src.tile_id;
        dst.opacity = src.opacity;
        dst.opacity_offset = src.opacity_offset;
        dst.opacity_offset_tween = src.opacity_offset_tween;
        dst.force_walk_anim = src.force_walk_anim;
        dst.blend = src.blend;
        dst.move_speed = src.move_speed;
        dst.anim_speed = src.anim_speed;
        dst.step_width = src.step_width;
        dst.through = src.through;
        dst.direction_fix = src.direction_fix;
        dst.walk_anim = src.walk_anim;
        dst.step_anim = src.step_anim;
        dst.above_player = src.above_player;
        dst.half_height = src.half_height;
        dst.standing_frame = src.standing_frame;
        dst.frame = src.standing_frame;
        dst.direction = direction.unwrap_or(src.direction);
        dst.color_tone = src.color_tone;
        dst.flash = src.flash;
        dst.shake = src.shake;
        dst.auto_flash = src.auto_flash;
        dst.height_offset = src.height_offset;
        dst.offset_x = src.offset_x;
        dst.offset_y = src.offset_y;
        dst.shadow_graphic = src.shadow_graphic;
        dst.overlay_graphics = src.overlay_graphics.clone();
        dst.forced_cell = src.forced_cell;
        dst.masked = src.masked;

        self.party_characters = prev.party_characters.clone();
        self.saved_party_characters = prev.saved_party_characters.clone();
        self.caterpillar_enabled = prev.caterpillar_enabled;
        self.party_flag = prev.party_flag;
        self.map_masked = prev.map_masked;
        self.sys_char_y_offset = prev.sys_char_y_offset;
        self.walk_anim_cyclic = prev.walk_anim_cyclic;
        self.behavior_version = prev.behavior_version;
        self.player_trail.clear();
        self.player_pixel_trail.clear();
        self.pending_pixel_move = false;
        self.last_player_step_dir = 0;
        self.party_followers.clear();
        let follower_q = half_to_quarters(start_half_tiles, self.tile_px);
        for (&fid, prev_f) in &prev.party_followers {
            let mut f = prev_f.clone();
            f.position = start_half_tiles;
            f.render_quarters = follower_q;
            f.direction = dst.direction;
            f.frame = f.standing_frame;
            f.step = None;
            f.jump = None;
            f.route = None;
            f.page_route = None;
            f.moved_this_tick = false;
            f.bumped_target = None;
            self.party_followers.insert(fid, f);
        }
    }

    /// Executes WOLF opcode `281` (`ScrollScreen` / camera lock & scroll).
    ///
    /// Packed `args[0]` (`flags`):
    /// - `mode = flags & 0x0F`:
    ///   - `0`: Relative scroll `(dx, dy)` in full tiles (`flags & 0x200` = half-tiles); does NOT lock camera
    ///   - `1`: Return scroll offset smoothly to player (`[0, 0]`) at `scroll_speed`
    ///   - `2`: Lock camera XY (`lock_mask = 3`)
    ///   - `3`: Unlock camera (`lock_mask = 0`)
    ///   - `4`: 3-arg WOLF standard = Lock X (`lock_mask |= 1`); 4-arg legacy = scroll `(dx, dy, speed)`
    ///   - `5`: 3-arg WOLF standard = Lock Y (`lock_mask |= 2`); 2-arg = explicit `lock_mask`
    /// - `speed_nibble = (flags >> 4) & 0x0F` (`8+` = WOLF instant `一瞬`)
    /// - `flags & 0x100`: wait until scroll finishes (enforced in `vm.rs` via `FiberWait::CameraScroll`)
    pub fn execute_camera_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<(), SceneError> {
        if cmd.opcode != 281 || cmd.args.is_empty() {
            return Err(SceneError::InvalidCommand {
                opcode: cmd.opcode,
                reason: "281 requires mode operand".into(),
            });
        }
        let flags = world.resolve_operand(cmd.args[0], ctx)? as u32;
        let mode = flags & 0x0F;
        let speed_nibble = ((flags >> 4) & 0x0F) as u8;
        let instant = speed_nibble >= 8;
        self.sys_camera_override_mask = 0;
        let scroll_speed = match speed_nibble {
            0 => 1,
            1 => 2,
            2 => 4,
            3 => 6,
            4 => 8,
            5 => 12,
            6 => 16,
            7 => 32,
            _ => i32::MAX,
        };
        match mode {
            0 => {
                let dx = cmd
                    .args
                    .get(1)
                    .map(|&a| world.resolve_operand(a, ctx))
                    .transpose()?
                    .unwrap_or(0);
                let dy = cmd
                    .args
                    .get(2)
                    .map(|&a| world.resolve_operand(a, ctx))
                    .transpose()?
                    .unwrap_or(0);
                let unit = if (flags & 0x200) != 0 {
                    (self.tile_px as i32 / 2).max(1)
                } else {
                    self.tile_px as i32
                };
                let base_off = self
                    .camera
                    .scroll_offset_target
                    .unwrap_or(self.camera.scroll_offset);
                let target = [
                    base_off[0].saturating_add(dx.saturating_mul(unit)),
                    base_off[1].saturating_add(dy.saturating_mul(unit)),
                ];
                self.camera.scroll_target = None;
                if instant || target == self.camera.scroll_offset {
                    self.camera.scroll_offset = target;
                    self.camera.scroll_offset_target = None;
                } else {
                    self.camera.scroll_offset_target = Some(target);
                    self.camera.scroll_speed = scroll_speed;
                }
            }
            1 => {
                self.camera.scroll_target = None;
                self.camera.locked_base = None;
                if instant || self.camera.scroll_offset == [0, 0] {
                    self.camera.scroll_offset = [0, 0];
                    self.camera.scroll_offset_target = None;
                } else {
                    self.camera.scroll_offset_target = Some([0, 0]);
                    self.camera.scroll_speed = scroll_speed;
                }
            }
            2 => {
                self.camera.lock_mask = 3;
            }
            3 => {
                self.camera.lock_mask = 0;
                self.camera.locked_base = None;
            }
            4 => {
                if cmd.args.len() >= 4 {
                    let dx = world.resolve_operand(cmd.args[1], ctx)?;
                    let dy = world.resolve_operand(cmd.args[2], ctx)?;
                    let speed = world.resolve_operand(cmd.args[3], ctx)?.max(1);
                    let base_off = self
                        .camera
                        .scroll_offset_target
                        .unwrap_or(self.camera.scroll_offset);
                    let target = [
                        base_off[0].saturating_add(dx.saturating_mul(self.tile_px as i32)),
                        base_off[1].saturating_add(dy.saturating_mul(self.tile_px as i32)),
                    ];
                    self.camera.scroll_target = None;
                    if target == self.camera.scroll_offset {
                        self.camera.scroll_offset_target = None;
                    } else {
                        self.camera.scroll_offset_target = Some(target);
                        self.camera.scroll_speed = speed;
                    }
                } else {
                    self.camera.lock_mask |= 1;
                }
            }
            5 => {
                if cmd.args.len() == 2 {
                    let mask = world.resolve_operand(cmd.args[1], ctx)?;
                    self.camera.lock_mask = (mask & 3) as u8;
                    if self.camera.lock_mask == 0 {
                        self.camera.locked_base = None;
                    }
                } else {
                    self.camera.lock_mask |= 2;
                }
            }
            other => {
                return Err(SceneError::InvalidCommand {
                    opcode: 281,
                    reason: format!("unsupported 281 camera mode {other}"),
                });
            }
        }
        Ok(())
    }

    /// Queries actor attributes for WOLF opcode `124` (category `0x1000`, `GamePro.exe` `0x9fff4f`).
    ///
    /// Selectors:
    /// - `0`: X (full tiles), `1`: Y (full tiles)
    /// - `2`: X (half tiles), `3`: Y (half tiles)
    /// - `4`: height offset (`height_offset`)
    /// - `5`: direction (`1..=9`)
    /// - `6`: screen X (pixels relative to camera), `7`: screen Y (pixels relative to camera)
    /// - `8`: opacity (`0..=255`)
    /// - `9`: terrain tag under actor (`tile_tag`)
    /// - `10`: actor ID
    /// - `11..=17`: legacy compatibility getters (`frame`, `move_speed`, `move_frequency`, `anim_speed`, `tile_id`, `trigger_expansion`)
    /// - `8`: shadow graphic ID (`actor.shadow_graphic`, `-1` if map event has no active page)
    /// - `9`: tile tag at actor position
    /// - `10`: actor/event ID
    /// - `11`: on-screen flag (`1` if within `(-tile, vp_w + tile) x (-tile, vp_h + 2*tile)`, else `0`)
    /// - `12`: active event page number 1-based (`0` for player/follower or inactive/erased event)
    /// - `13`: active event page trigger kind (`0..=4`, `0` for player/follower, `-1` if inactive/erased)
    /// - `14`/`15`: active page trigger expansion `[extra_x, extra_y]` (`0` if party or inactive)
    /// - `16`: current animation pattern frame (`0` if inactive event)
    /// - `17`: moving flag (`1` if stepping/jumping/moved this tick, else `0`)
    /// - `18`: horizontal sprite pattern count (`0` if graphicless, `1` if tile, else `patterns`)
    /// - `19`: vertical sprite direction row count (`0` if graphicless, `1` if tile, else `4`)
    /// - `20`: current 1-based sprite cell index (`0` if graphicless; honors `forced_cell`)
    /// - `21`/`22`: `offset_x`/`offset_y` (`0` if graphicless)
    /// - `23`/`24`/`25`: `move_speed` / `move_frequency` / `anim_speed`
    /// - `26`: `opacity` (`0..=255`), `27`: `through` (`0`/`1`)
    /// - `28`/`29`: shake/zoom-adjusted screen X / Y (pass `scene_zoom` via [`Self::query_actor_with_zoom`])
    /// - `30`: directional passability bitmask (`bit0=Up(8), bit1=Left(4), bit2=Right(6), bit3=Down(2)`)
    pub fn query_actor(&self, actor_id: i32, selector: i32) -> Result<i32, SceneError> {
        self.query_actor_with_context(actor_id, selector, None, None)
    }

    /// Queries actor attributes for WOLF opcode `124` (`0x1000`), applying `scene_zoom` on
    /// selectors `28`/`29` (`GamePro.exe` `0xa00408..0xa0046a`).
    pub fn query_actor_with_zoom(
        &self,
        actor_id: i32,
        selector: i32,
        scene_zoom: Option<SceneZoom>,
    ) -> Result<i32, SceneError> {
        self.query_actor_with_context(actor_id, selector, scene_zoom, None)
    }

    /// Queries actor attributes for WOLF opcode `124` (`0x1000`) with full scene zoom and viewport
    /// context (`owh_game_exe` `sub_45BB90` `0x45bd07..0x45c191`, `kalwud_372` `sub_9FAD60`).
    pub fn query_actor_with_context(
        &self,
        actor_id: i32,
        selector: i32,
        scene_zoom: Option<SceneZoom>,
        viewport: Option<[u32; 2]>,
    ) -> Result<i32, SceneError> {
        let actor = self
            .actor(actor_id)
            .ok_or(SceneError::UnknownActor(actor_id))?;
        let w = self.width as i32;
        let h = self.height as i32;
        let tile = self.tile_px as i32;
        let [x2, y2] = actor.position;
        let has_graphic = !actor.graphic.is_empty() || actor.tile_id >= 0;
        let is_party = actor.id < 0;
        let map_event_active = !is_party && !actor.erased && actor.active_page.is_some();
        Ok(match selector {
            0 => {
                if w > 0 {
                    w.wrapping_add(x2 / 2) % w
                } else {
                    x2.div_euclid(2)
                }
            }
            1 => {
                if h > 0 {
                    h.wrapping_add(y2 / 2) % h
                } else {
                    y2.div_euclid(2)
                }
            }
            2 => {
                if w > 0 {
                    (2 * w).wrapping_add(x2) % (2 * w)
                } else {
                    x2
                }
            }
            3 => {
                if h > 0 {
                    (2 * h).wrapping_add(y2) % (2 * h)
                } else {
                    y2
                }
            }
            4 => actor.height_offset,
            5 => i32::from(actor.direction),
            6 => actor.render_quarters[0] / 4 - self.camera.position[0] + tile / 2,
            7 => {
                actor.render_quarters[1] / 4 - self.camera.position[1] + tile
                    - actor.jump_offset_pixels(self.tile_px)
            }
            8 => {
                if !is_party && !map_event_active {
                    -1
                } else {
                    i32::from(actor.shadow_graphic)
                }
            }
            9 => i32::from(self.tile_tag(x2, y2)),
            10 => actor.id,
            11 => {
                let [vp_w, vp_h] = viewport.unwrap_or([640, 480]);
                let vp_w = vp_w as i32;
                let vp_h = vp_h as i32;
                let raw_x = actor.render_quarters[0] / 4 - self.camera.position[0] + tile / 2;
                let raw_y = actor.render_quarters[1] / 4 - self.camera.position[1] + tile
                    - actor.jump_offset_pixels(self.tile_px);
                let map_w_px = w.saturating_mul(tile);
                let map_h_px = h.saturating_mul(tile);
                let sx = if self.loop_axes[0] && map_w_px > 0 {
                    raw_x % map_w_px
                } else {
                    raw_x
                };
                let sy = if self.loop_axes[1] && map_h_px > 0 {
                    raw_y % map_h_px
                } else {
                    raw_y
                };
                i32::from(sx > -tile && sx < vp_w + tile && sy > -tile && sy < vp_h + 2 * tile)
            }
            12 => {
                if is_party || !map_event_active {
                    0
                } else {
                    actor.active_page.map_or(0, |p| p as i32 + 1)
                }
            }
            13 => {
                if is_party {
                    0
                } else if !map_event_active {
                    -1
                } else {
                    self.events
                        .get(&(actor.id as u32))
                        .and_then(|rt| {
                            rt.actor
                                .active_page
                                .and_then(|idx| rt.event.pages.get(idx))
                                .map(|p| i32::from(p.conditions.trigger))
                        })
                        .unwrap_or(-1)
                }
            }
            14 => {
                if is_party || !map_event_active {
                    0
                } else {
                    actor.trigger_expansion[0]
                }
            }
            15 => {
                if is_party || !map_event_active {
                    0
                } else {
                    actor.trigger_expansion[1]
                }
            }
            16 => {
                if !is_party && !map_event_active {
                    0
                } else {
                    i32::from(actor.frame)
                }
            }
            17 => {
                if !is_party && !map_event_active {
                    0
                } else {
                    i32::from(actor.step.is_some() || actor.jump.is_some() || actor.moved_this_tick)
                }
            }
            18..=20 => {
                if !has_graphic {
                    0
                } else {
                    let spec = crate::tile_actor::ActorSpec {
                        graphic: actor.graphic.as_str(),
                        tile_id: actor.tile_id,
                        direction: actor.direction,
                        frame: actor.frame,
                        animated: actor.step.is_some()
                            || actor.step_anim
                            || (actor.force_walk_anim && actor.walk_anim),
                    };
                    let (cols, rows, cell) = crate::tile_actor::resolve_actor_sheet_grid_cell(
                        spec,
                        actor.forced_cell,
                        self.directions,
                        self.patterns,
                    );
                    match selector {
                        18 => cols,
                        19 => rows,
                        _ => cell,
                    }
                }
            }
            21 => {
                if has_graphic {
                    actor.offset_x
                } else {
                    0
                }
            }
            22 => {
                if has_graphic {
                    actor.offset_y
                } else {
                    0
                }
            }
            23 => i32::from(actor.move_speed),
            24 => i32::from(actor.move_frequency),
            25 => i32::from(actor.anim_speed),
            26 => i32::from(actor.opacity),
            27 => i32::from(actor.through),
            28 => {
                let base_x = actor.render_quarters[0] / 4 - self.camera.position[0] + tile / 2;
                let shake = self.screen_shake_offset();
                let sx = base_x.saturating_add(shake[0].round() as i32);
                if let Some(zoom) = scene_zoom {
                    let cx = zoom.center[0].round() as i32;
                    let pct = zoom.scale_percent.round() as i32;
                    sx.saturating_add((i64::from(sx - cx) * i64::from(pct - 100) / 100) as i32)
                } else {
                    sx
                }
            }
            29 => {
                let base_y = actor.render_quarters[1] / 4 - self.camera.position[1] + tile
                    - actor.jump_offset_pixels(self.tile_px)
                    - actor.height_offset;
                let shake = self.screen_shake_offset();
                let sy = base_y.saturating_add(shake[1].round() as i32);
                if let Some(zoom) = scene_zoom {
                    let cy = zoom.center[1].round() as i32;
                    let pct = zoom.scale_percent.round() as i32;
                    sy.saturating_add((i64::from(sy - cy) * i64::from(pct - 100) / 100) as i32)
                } else {
                    sy
                }
            }
            30 => {
                let step = actor.step_width().clamp(1, 2);
                let mut mask = 0_i32;
                for (bit, dir) in [(0, 8_i16), (1, 4), (2, 6), (3, 2)] {
                    let d = direction_delta(dir);
                    let mut next = [x2 + d[0] * step, y2 + d[1] * step];
                    if self.loop_axes[0] && w > 0 {
                        next[0] = next[0].rem_euclid(w * 2);
                    }
                    if self.loop_axes[1] && h > 0 {
                        next[1] = next[1].rem_euclid(h * 2);
                    }
                    if self.can_step(
                        actor_id,
                        [x2, y2],
                        next,
                        dir,
                        actor.through,
                        actor.half_height,
                        step,
                        true,
                    ) {
                        mask |= 1 << bit;
                    }
                }
                mask
            }
            _ => -1,
        })
    }

    /// Converts an internal flat tileset slot index to WOLF's external `124` tile number,
    /// stripping the 16-slot WOLF 2.x gap for `native_version < 230` (IDA `A2F760`).
    pub fn external_tile_number(&self, slot: i32) -> i32 {
        let slots = self.tileset.slot_count() as i32;
        if slots == 32 && self.native_version.is_some_and(|v| v < 230) {
            if (16..32).contains(&slot) {
                -1
            } else if slot >= 32 {
                slot - 16
            } else {
                slot
            }
        } else {
            slot
        }
    }

    /// Returns the flat tileset slot index on a specific 0-based `layer` at half-tile `(x2, y2)`.
    pub fn layer_tile_number(&self, layer: usize, x2: i32, y2: i32) -> Option<i32> {
        let tx = x2.div_euclid(2);
        let ty = y2.div_euclid(2);
        let word = self.tile_word(layer, tx, ty)?;
        self.tileset.tile_slot_index(word).map(|s| s as i32)
    }

    /// Returns the terrain tag on a specific 0-based `layer` at half-tile `(x2, y2)`.
    pub fn layer_tile_tag(&self, layer: usize, x2: i32, y2: i32) -> u8 {
        self.layer_tile_number(layer, x2, y2)
            .and_then(|s| usize::try_from(s).ok())
            .and_then(|idx| self.tileset.tags.get(idx).copied())
            .unwrap_or(0)
    }

    /// Returns the first active map event ID occupying half-tile `(x2, y2)`, or `-1` if none.
    ///
    /// When `solid_only` is `true`, ignores `through`, `above_player`, and graphicless events.
    pub fn event_at_position(&self, x2: i32, y2: i32, solid_only: bool) -> i32 {
        for (&event_id, rt) in &self.events {
            let a = &rt.actor;
            if a.erased || a.active_page.is_none() {
                continue;
            }
            if solid_only
                && (a.through || a.above_player || (a.tile_id < 0 && a.graphic.is_empty()))
            {
                continue;
            }
            if (a.position[0] - x2).abs() <= 1 && (a.position[1] - y2).abs() <= 1 {
                return event_id as i32;
            }
        }
        -1
    }

    /// Executes an IDA-exact WOLF `124` category `0x2000` tile/coordinate query (delegates to
    /// [`Self::query_tile_124_ext`] with `scene_zoom = None`).
    pub fn query_tile_124(&self, flags: u32, x: i32, y: i32) -> i32 {
        self.query_tile_124_ext(flags, x, y, None)
    }

    /// Queries map/tile attributes for WOLF opcode `124` (category `0x2000` / `0x3000`).
    ///
    /// Selectors: `0` = top tile number, `1` = tile terrain tag, `2` = passable (`1`/`0`),
    /// `3` = map ID, `4` = map width, `5` = map height, `6` = camera X, `7` = camera Y.
    pub fn query_tile_or_map(&self, x2: i32, y2: i32, selector: i32) -> i32 {
        match selector {
            0 => self.top_tile_number(x2, y2).unwrap_or(0),
            1 => i32::from(self.tile_tag(x2, y2)),
            2 => i32::from(self.passable_direction(x2, y2, false, 0, 1)),
            3 => self.map_id as i32,
            4 => self.width as i32,
            5 => self.height as i32,
            6 => self.camera.position[0],
            7 => self.camera.position[1],
            _ => -1,
        }
    }

    /// Resolves a raw actor selector (`-1` ThisEvent, `-2` Player, `-3..=-7` Party, `>= 0` Event ID).
    pub fn resolve_actor_id_for_context(&self, raw_target: i32, ctx: VarContext) -> Option<i32> {
        self.resolve_actor_id(raw_target, ctx).ok()
    }

    fn wrap_loop_screen_coord(&self, axis: usize, rel: i32) -> i32 {
        if axis > 1 || !self.loop_axes[axis] {
            return rel;
        }
        let map_px = (if axis == 0 { self.width } else { self.height } as i32)
            .saturating_mul(self.tile_px as i32);
        if map_px <= 0 {
            return rel;
        }
        let vp = if self.last_viewport[axis] > 0 {
            self.last_viewport[axis] as i32
        } else {
            map_px
        };
        let base = (vp / 2).saturating_sub(map_px / 2);
        (rel - base).rem_euclid(map_px) + base
    }

    /// Returns the active screen-space pixel position `[x, y]` of `actor_id` (foot-centered,
    /// including jump arc & height offset; IDA `sub_9D6EC0`).
    pub fn actor_screen_position(&self, actor_id: i32) -> Option<[i32; 2]> {
        let actor = self.actor(actor_id)?;
        let tile = self.tile_px as i32;
        let (sx, sy) = actor.shake.map(SwingState::offset).unwrap_or((0, 0));
        let world_x = actor.render_quarters[0] / 4 + tile / 2 + actor.offset_x + sx;
        let world_y = actor.render_quarters[1] / 4 + tile - actor.jump_offset_pixels(self.tile_px)
            + actor.offset_y
            + sy;
        Some([
            self.wrap_loop_screen_coord(0, world_x.saturating_sub(self.camera.position[0])),
            self.wrap_loop_screen_coord(1, world_y.saturating_sub(self.camera.position[1])),
        ])
    }

    /// Returns the ground-level screen-space pixel position `[x, y]` of `actor_id`
    /// (excluding jump arc & height offset; used by `290[chara] 0x341` `layer_mode == -1`,
    /// IDA `sub_9D6FA0`).
    pub fn actor_ground_screen_position(&self, actor_id: i32) -> Option<[i32; 2]> {
        let actor = self.actor(actor_id)?;
        let tile = self.tile_px as i32;
        let (sx, sy) = actor.shake.map(SwingState::offset).unwrap_or((0, 0));
        let world_x = actor.render_quarters[0] / 4 + tile / 2 + actor.offset_x + sx;
        let world_y = actor.render_quarters[1] / 4 + tile + actor.offset_y + sy;
        Some([
            self.wrap_loop_screen_coord(0, world_x.saturating_sub(self.camera.position[0])),
            self.wrap_loop_screen_coord(1, world_y.saturating_sub(self.camera.position[1])),
        ])
    }

    /// Returns the map event ID located under logical screen pixel `screen_point` (`124 0x3000`
    /// selector `13` without trigger expansion, selector `30` with trigger expansion; IDA
    /// `kalwud_372` `sub_9FAD60`), or `-1` when no event occupies that cell.
    pub fn event_at_screen_point(
        &self,
        screen_point: [f32; 2],
        include_expansion: bool,
        scene_zoom: Option<SceneZoom>,
    ) -> i32 {
        let mut sx = f64::from(screen_point[0]);
        let mut sy = f64::from(screen_point[1]);
        if !sx.is_finite() || !sy.is_finite() {
            return -1;
        }
        if let Some(z) = scene_zoom
            && z.scale_percent.abs() > 0.001
        {
            let factor = f64::from(z.scale_percent) / 100.0;
            sx = f64::from(z.center[0]) + (sx - f64::from(z.center[0])) / factor;
            sy = f64::from(z.center[1]) + (sy - f64::from(z.center[1])) / factor;
        }
        let tile_px = (self.tile_px as i32).max(1);
        let map_px_w = (self.width as i32).saturating_mul(tile_px).max(1);
        let map_px_h = (self.height as i32).saturating_mul(tile_px).max(1);
        let mut world_x = sx.floor() as i32 + self.camera.position[0];
        let mut world_y = sy.floor() as i32 + self.camera.position[1];
        if self.loop_axes[0] {
            world_x = world_x.rem_euclid(map_px_w);
        }
        if self.loop_axes[1] {
            world_y = world_y.rem_euclid(map_px_h);
        }
        let half_px = (tile_px / 2).max(1);
        for (&ev_id, rt) in &self.events {
            let Some(page_idx) = rt.actor.active_page else {
                continue;
            };
            let Some(page) = rt.event.pages.get(page_idx) else {
                continue;
            };
            let ev_x = rt.actor.position[0].saturating_mul(half_px);
            let ev_y = rt.actor.position[1].saturating_mul(half_px);
            let (exp_x, exp_y) = if include_expansion {
                (
                    i32::from(page.collision_width).saturating_mul(half_px),
                    i32::from(page.collision_height).saturating_mul(half_px),
                )
            } else {
                (0, 0)
            };
            let min_x = ev_x.saturating_sub(exp_x);
            let max_x = ev_x.saturating_add(tile_px).saturating_add(exp_x);
            let min_y = ev_y.saturating_sub(exp_y);
            let max_y = ev_y.saturating_add(tile_px).saturating_add(exp_y);
            if world_x >= min_x && world_x < max_x && world_y >= min_y && world_y < max_y {
                return ev_id as i32;
            }
        }
        -1
    }

    /// Returns the tileset image filename for slot `slot` (`0` = base, `1..` = autotiles)
    /// for `op=122 0x40200 <<GET_TILE_FILENAME>>`.
    pub fn tileset_slot_filename(&self, slot: usize) -> Option<&str> {
        self.tileset.images.get(slot).map(|s| s.as_str())
    }

    /// Resolves the `ProgramLibrary` event ID backing `event_id` (equals `event_id` for normal
    /// map events, or the cloned template's source event ID for `<<MAKE_EVENT.../COPY=...>>`).
    pub fn program_event_id_for(&self, event_id: u32) -> u32 {
        self.events
            .get(&event_id)
            .map_or(event_id, MapEventRuntime::program_event_id)
    }

    /// Dynamically creates or clones a map event on the active map (`op=122 0x40200 <<MAKE_EVENT_X=...>>`,
    /// IDA `kalwud_372` `sub_A21E90`, #36).
    ///
    /// Returns `Ok((new_id, name, graphic))` on success, or an IDA-matched `<<Error>> ...` message.
    pub fn make_dynamic_event(
        &mut self,
        params: MakeEventParams,
        world: &WorldState,
    ) -> Result<(u32, String, String), String> {
        if self.events.len() >= 10_000 {
            return Err("<<Error>> Events Limit 10000".to_owned());
        }
        let new_id: u32 = match params.explicit_id {
            Some(id) => {
                if id < 0 || self.events.contains_key(&(id as u32)) {
                    return Err("<<Error>> Invalid ID".to_owned());
                }
                id as u32
            }
            None => {
                let mut candidate = 0u32;
                while self.events.contains_key(&candidate) {
                    candidate = candidate
                        .checked_add(1)
                        .ok_or_else(|| "<<Error>> Invalid ID".to_owned())?;
                }
                candidate
            }
        };

        let copy_src = match params.copy_from {
            Some(src_id) if src_id >= 0 => self.events.get(&(src_id as u32)).cloned(),
            _ => None,
        };
        let program_event_id = copy_src.as_ref().map(MapEventRuntime::program_event_id);

        let trimmed_gfx = params.graphic.trim();
        let tile_override: Option<i32> = if let Some(rest) = trimmed_gfx
            .strip_prefix("<TILE>")
            .or_else(|| trimmed_gfx.strip_prefix("<tile>"))
        {
            // IDA `sub_A21E90` (`0xC81280`): `<TILE><N>` rejects `N < 32` with double-spaced error!
            let n = rest.trim().parse::<i32>().unwrap_or(0);
            if n < 32 {
                return Err("<<Error>>  <TILE> must be >= 32".to_owned());
            }
            Some(n - 32)
        } else {
            None
        };

        // IDA `sub_A21E90` (`0xa22710..0xa2272f`): `/TR=1 -> 0 (Decide)`, `/TR=2 -> 3 (PlayerTouch)`,
        // `/TR=3 -> 4 (EventTouch)` (official WOLF dynamic-event trigger codes).
        let mapped_trigger = params.trigger.map(|tr| match tr {
            1 => 0,
            2 => 3,
            3 => 4,
            other => other,
        });

        let mut pages = if let Some(src) = &copy_src {
            src.event.pages.clone()
        } else {
            let mut raw_cond = vec![0u8; 37];
            raw_cond[0] = mapped_trigger.unwrap_or(0);
            vec![wolf_data::Page {
                span: wolf_data::Span { start: 0, end: 0 },
                graphic: wolf_data::PageGraphic {
                    tile_id: tile_override.unwrap_or(-1),
                    name: wolf_data::WolfString {
                        text: if tile_override.is_some() {
                            String::new()
                        } else {
                            trimmed_gfx.to_owned()
                        },
                        raw: Vec::new(),
                        encoding: wolf_data::TextEncoding::Utf8,
                        span: wolf_data::Span { start: 0, end: 0 },
                    },
                    direction: 2,
                    frame: 1,
                    opacity: 255,
                    render_mode: 0,
                },
                conditions: wolf_data::PageConditions::from_bytes(raw_cond),
                movement: wolf_data::PageMovement::from_bytes([2, 3, 2, 0]),
                // IDA `0xa229e4..0xa22a07`: `/1X1SIZE` sets `0x20` (`half_height`); `/HALF` is coordinate-only.
                flags: if params.one_by_one { 0x20 } else { 0x00 },
                route_flags: 0,
                routes: Vec::new(),
                commands: Vec::new(),
                features_count: 3,
                // IDA `0xa2294b..0xa229de`: `/SHADE=N` sets `shadow_graphic` (`0..=255`), not opacity.
                shadow_graphic: params.shade.unwrap_or(0),
                collision_width: params.extend.map_or(0, |e| e.0),
                collision_height: params.extend.map_or(0, |e| e.1),
                page_transfer: None,
                extra_features: Vec::new(),
            }]
        };

        // Apply optional overrides even when cloned from `/COPY=src`.
        if let Some(first) = pages.first_mut() {
            if let Some(tr) = mapped_trigger {
                first.conditions.trigger = tr;
                if let Some(b0) = first.conditions.raw.first_mut() {
                    *b0 = tr;
                }
            }
            if let Some((ew, eh)) = params.extend {
                first.collision_width = ew;
                first.collision_height = eh;
            }
            if let Some(shade) = params.shade {
                first.shadow_graphic = shade;
            }
            if params.one_by_one {
                first.flags |= 0x20;
            }
            if let Some(tile_id) = tile_override {
                first.graphic.tile_id = tile_id;
                first.graphic.name.text.clear();
            } else if !trimmed_gfx.is_empty() {
                first.graphic.tile_id = -1;
                first.graphic.name.text = trimmed_gfx.to_owned();
            }
        }

        let name = copy_src
            .as_ref()
            .map(|s| s.event.name.text.clone())
            .unwrap_or_else(|| format!("Ev{new_id}"));
        let tile_x = params.x.max(0) as u32;
        let tile_y = params.y.max(0) as u32;
        let ev = MapEvent {
            span: wolf_data::Span { start: 0, end: 0 },
            id: new_id,
            name: wolf_data::WolfString {
                text: name.clone(),
                raw: Vec::new(),
                encoding: wolf_data::TextEncoding::Utf8,
                span: wolf_data::Span { start: 0, end: 0 },
            },
            x: if params.half { tile_x / 2 } else { tile_x },
            y: if params.half { tile_y / 2 } else { tile_y },
            pages,
        };
        let mut actor = ActorState::new_event(&ev, self.tile_px, self.player.step_width());
        let half_pos = if params.half {
            [params.x, params.y]
        } else {
            [params.x.saturating_mul(2), params.y.saturating_mul(2)]
        };
        actor.position = half_pos;
        let half_q = (self.tile_px as i32).saturating_mul(2);
        actor.render_quarters = [
            half_pos[0].saturating_mul(half_q),
            half_pos[1].saturating_mul(half_q),
        ];
        if let Some(shade) = params.shade {
            actor.shadow_graphic = shade;
        }
        let graphic = actor.graphic.clone();
        self.events.insert(
            new_id,
            MapEventRuntime {
                event: ev,
                actor,
                program_event_id,
                dynamic_made: true,
            },
        );
        let _ = self.reselect_all_pages(world, true);
        let final_graphic = self
            .events
            .get(&new_id)
            .map(|rt| rt.actor.graphic.clone())
            .unwrap_or(graphic);
        Ok((new_id, name, final_graphic))
    }

    /// Deletes a dynamically created map event (`op=122 0x40200 <<DELETE_EVENT_ID>>`,
    /// IDA `kalwud_372` `sub_A14BB0:1842..1884`).
    pub fn delete_dynamic_event(&mut self, event_id: i32) -> Result<u32, &'static str> {
        let Ok(id) = u32::try_from(event_id) else {
            return Err("<<NotFound>>");
        };
        let Some(rt) = self.events.get(&id) else {
            return Err("<<NotFound>>");
        };
        if !rt.dynamic_made {
            return Err("<<CanNotDelete>> Not <<MAKE_EVENT..>> Event");
        }
        if rt.event.pages.len() > 1 {
            return Err("<<CanNotDelete>> Multiple pages exist");
        }
        if let Some(p) = rt.event.pages.first() {
            if p.commands.len() > 1 {
                return Err("<<CanNotDelete>> Event contains commands");
            }
            if p.conditions.trigger == 1 || p.conditions.trigger == 2 {
                return Err("<<CanNotDelete>> Invalid trigger");
            }
        }
        self.events.remove(&id);
        Ok(id)
    }

    /// Renames an event on the active map (`op=122 0x40200 <<SET_EVENT_NAME_ID=...>>`).
    pub fn set_event_name(&mut self, event_id: u32, name: String) -> bool {
        if let Some(rt) = self.events.get_mut(&event_id) {
            rt.event.name.text = name;
            true
        } else {
            false
        }
    }

    /// Evaluates `op=122 0x40200 <<FIND_PATH_DIR...>>` over the active map passability grid.
    #[allow(clippy::too_many_arguments)]
    pub fn find_path_dir_query(
        &self,
        actor_id: i32,
        sx: i32,
        sy: i32,
        ex: i32,
        ey: i32,
        allow_diagonal: bool,
        output_pos: bool,
        max_len: Option<usize>,
    ) -> String {
        if self.width == 0 || self.height == 0 {
            return "<<NoMap>> Map Size = 0".to_owned();
        }
        if sx == ex && sy == ey {
            return String::new();
        }
        let Some(steps) = self.find_path_with_options(
            actor_id,
            [sx.saturating_mul(2), sy.saturating_mul(2)],
            [ex, ey],
            false,
            true,
            false,
            allow_diagonal,
        ) else {
            return "<<NoPath>>".to_owned();
        };
        if let Some(limit) = max_len
            && limit > 0
            && steps.len() > limit
        {
            return "<<NoPath/TooFar>>".to_owned();
        }
        if output_pos {
            let mut out = String::new();
            for step in steps {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!("{},{}", step[0], step[1]));
            }
            out
        } else {
            let mut out = String::with_capacity(steps.len());
            let mut cur = [sx, sy];
            let mw = self.width as i32;
            let mh = self.height as i32;
            for next in steps {
                let mut dx = next[0] - cur[0];
                let mut dy = next[1] - cur[1];
                if self.loop_axes[0] && dx.abs() > 1 {
                    dx = if dx > 0 { dx - mw } else { dx + mw };
                }
                if self.loop_axes[1] && dy.abs() > 1 {
                    dy = if dy > 0 { dy - mh } else { dy + mh };
                }
                let dir = match (dx.signum(), dy.signum()) {
                    (-1, 1) => '1',
                    (0, 1) => '2',
                    (1, 1) => '3',
                    (-1, 0) => '4',
                    (1, 0) => '6',
                    (-1, -1) => '7',
                    (0, -1) => '8',
                    (1, -1) => '9',
                    _ => continue,
                };
                out.push(dir);
                cur = next;
            }
            out
        }
    }

    /// Scans for a decide-key trigger (`trigger == 0`) in front of the player, reaching one extra
    /// tile across counter tiles (`0x80` per `9FF930`).
    pub fn scan_decide_trigger(&self) -> Option<TriggerEvent> {
        let dir = self.player.direction;
        let step = self.player.step_width();
        let d = direction_delta(dir);
        let front = [
            self.player.position[0] + d[0] * step,
            self.player.position[1] + d[1] * step,
        ];
        // Check under player first for non-solid / through events, then directly in front.
        if let Some(ev) = self.find_trigger_at(self.player.position, 0, false) {
            return Some(ev);
        }
        if let Some(ev) = self.find_trigger_at(front, 0, true) {
            return Some(ev);
        }
        // Counter-tile reach-over (`0x80`): check one full tile beyond `front`.
        if self.is_counter_tile(front[0].div_euclid(2), front[1].div_euclid(2)) {
            let over = [front[0] + d[0] * 2, front[1] + d[1] * 2];
            if let Some(ev) = self.find_trigger_at(over, 0, true) {
                return Some(ev);
            }
        }
        None
    }

    /// Scans for player-touch (`trigger == 3`) and event-touch (`trigger == 4`) triggers based
    /// on the current tick's movement, bump targets, and stationary event-touch overlap
    /// (`9F63E0`/`9F72D0`/`9F94A0`).
    pub fn scan_touch_triggers(&self) -> Vec<TriggerEvent> {
        let mut out = Vec::new();
        if self.player.jump.is_some() {
            return out;
        }
        // Player overlap / bump triggers (trigger 3 & 4)
        if self.player.moved_this_tick || self.player.bumped_target.is_some() {
            let probe = self.player.bumped_target.unwrap_or(self.player.position);
            for trigger_kind in [3u8, 4u8] {
                if let Some(ev) =
                    self.find_trigger_at(probe, trigger_kind, self.player.bumped_target.is_some())
                    && !out.contains(&ev)
                {
                    out.push(ev);
                }
            }
        }
        // Event-touch triggers (trigger 4): IDA 9F63E0 (`trigger.rs:130`) fires whenever a
        // non-jumping trigger-4 event overlaps (or bumped into) the player's footprint,
        // including when both are stationary (e.g. immediately after a `130` map transfer).
        for (&event_id, rt) in &self.events {
            let Some(page_idx) = rt.actor.active_page else {
                continue;
            };
            if rt.actor.erased
                || rt.event.pages[page_idx].conditions.trigger != 4
                || rt.actor.jump.is_some()
            {
                continue;
            }
            let [ex, ey] = rt.actor.trigger_expansion;
            let hits_player = |pos: [i32; 2]| -> bool {
                if ex > 0 || ey > 0 {
                    let dx = (self.player.position[0] - pos[0]).abs();
                    let dy = (self.player.position[1] - pos[1]).abs();
                    dx <= ex + 1 && dy <= ey + 1
                } else {
                    self.footprints_overlap(
                        pos,
                        rt.actor.half_height,
                        self.player.position,
                        self.player.half_height,
                    )
                }
            };
            let overlaps =
                hits_player(rt.actor.position) || rt.actor.bumped_target.is_some_and(hits_player);
            if overlaps {
                let trig = TriggerEvent {
                    event_id,
                    page_index: page_idx,
                    trigger: 4,
                };
                if !out.contains(&trig) {
                    out.push(trig);
                }
            }
        }
        out
    }

    /// Lists all active map events whose current page trigger is `1` (Auto) or `2` (Parallel),
    /// in ascending map event ID order.
    pub fn active_auto_and_parallel_events(&self) -> Vec<TriggerEvent> {
        let mut list = Vec::new();
        for (&event_id, rt) in &self.events {
            if let Some(page_idx) = rt.actor.active_page {
                let trigger = rt.event.pages[page_idx].conditions.trigger;
                if matches!(trigger, 1 | 2) {
                    list.push(TriggerEvent {
                        event_id,
                        page_index: page_idx,
                        trigger,
                    });
                }
            }
        }
        list
    }

    fn find_trigger_at(
        &self,
        target: [i32; 2],
        expected_trigger: u8,
        front: bool,
    ) -> Option<TriggerEvent> {
        for (&event_id, rt) in &self.events {
            let Some(page_idx) = rt.actor.active_page else {
                continue;
            };
            if rt.actor.jump.is_some() {
                continue;
            }
            let page = &rt.event.pages[page_idx];
            if page.conditions.trigger != expected_trigger {
                continue;
            }
            let [ex, ey] = rt.actor.trigger_expansion;
            let dx = (target[0] - rt.actor.position[0]).abs();
            let dy = (target[1] - rt.actor.position[1]).abs();
            let reach_x = if front { 1 + ex } else { ex.max(1) };
            let reach_y = if front { 1 + ey } else { ey.max(1) };
            if dx <= reach_x && dy <= reach_y {
                return Some(TriggerEvent {
                    event_id,
                    page_index: page_idx,
                    trigger: expected_trigger,
                });
            }
        }
        None
    }

    /// Advances the scene by one 60Hz tick: steps player input movement (if free), runs active
    /// actor routes, interpolates quarter-pixel steps & jump arcs, and updates camera following.
    ///
    /// Autonomous map event movement (`move_type == 1 | 2 | 3`) runs unconditionally; callers
    /// driving a full VM should use [`Self::tick_with_options`] to gate autonomous NPC movement
    /// on `!main_active || allow_move_during_event` (`GamePro.exe` `0x4b8a60` / `0x4a3da8`).
    pub fn tick(
        &mut self,
        world: &mut WorldState,
        viewport: [u32; 2],
        input: Option<&InputState>,
        policy: InputPolicy,
        allow_player_control: bool,
    ) -> Result<Vec<SceneEffect>, SceneError> {
        self.tick_with_options(world, viewport, input, policy, allow_player_control, true)
    }

    /// Advances the scene by one 60Hz tick with separate gating for direct player keyboard
    /// control (`!main_active && !transition`) and autonomous non-forced NPC movement
    /// (`!main_active || allow_move_during_event`, `op=230`/`231`).
    pub fn tick_with_options(
        &mut self,
        world: &mut WorldState,
        viewport: [u32; 2],
        input: Option<&InputState>,
        policy: InputPolicy,
        allow_player_control: bool,
        allow_autonomous_npc_move: bool,
    ) -> Result<Vec<SceneEffect>, SceneError> {
        self.tick = self.tick.saturating_add(1);
        self.parallax.sync_from_world(world);
        self.parallax.tick();
        self.fog.sync_from_world(world);
        self.fog.tick();
        self.sync_shadows_from_world(world);
        self.sync_camera_center_offset(world);
        self.diagonal_percent = [world.systems.number(129), world.systems.number(130)]
            .map(|v| if v > 0 { v } else { 100 });
        self.player.moved_this_tick = false;
        self.player.bumped_target = self.player.pending_vm_bump.take();
        self.player.tick_effects();
        for follower in self.party_followers.values_mut() {
            follower.pending_vm_bump = None;
            follower.tick_effects();
        }
        for rt in self.events.values_mut() {
            rt.actor.moved_this_tick = false;
            rt.actor.bumped_target = rt.actor.pending_vm_bump.take();
            rt.actor.tick_effects();
        }

        let mut effects = Vec::new();

        // 0. Advance delayed `173` (`EraseEvent`) countdowns before actor motion/triggers.
        if !self.pending_erases.is_empty() {
            let mut expired = Vec::new();
            self.pending_erases.retain_mut(|(ev_id, rem)| {
                *rem -= 1;
                if *rem <= 0 {
                    expired.push(*ev_id);
                    false
                } else {
                    true
                }
            });
            for ev_id in expired {
                if self.execute_erase_event(ev_id).is_ok() {
                    effects.push(SceneEffect::EventErased {
                        map_id: self.map_id,
                        event_id: ev_id,
                    });
                }
            }
        }

        // 1. Player direct movement from logical & `125` simulated directional input (if free and allowed).
        if allow_player_control
            && !self.player.is_busy()
            && let Some(inp) = input
            && !inp.blocked
        {
            let dir = desired_player_direction(inp, policy, self.effective_event_directions());
            if dir != 0 {
                self.try_start_step(PLAYER_ACTOR_ID, dir, true);
            }
        }

        // 2. Advance player motion & route.
        self.step_actor(
            PLAYER_ACTOR_ID,
            world,
            &mut effects,
            allow_autonomous_npc_move,
        )?;

        // 2a. Advance caterpillar party followers along `player_trail` spaced by `Sys[37]`.
        self.update_caterpillar_followers(world);

        // 2b. Advance party follower routes (`-3..=-7`).
        let follower_ids: Vec<i32> = self.party_followers.keys().copied().collect();
        for fid in follower_ids {
            self.step_actor(fid, world, &mut effects, allow_autonomous_npc_move)?;
        }

        // 3. Advance every active map event's motion, route, and autonomous wandering.
        let event_ids: Vec<u32> = self.events.keys().copied().collect();
        for event_id in event_ids {
            self.step_actor(
                event_id as i32,
                world,
                &mut effects,
                allow_autonomous_npc_move,
            )?;
        }

        // 4. Advance screen shake and camera scrolling / player centering.
        self.screen_shake.tick();
        self.update_camera(viewport);

        Ok(effects)
    }

    fn step_actor(
        &mut self,
        actor_id: i32,
        world: &mut WorldState,
        effects: &mut Vec<SceneEffect>,
        allow_autonomous_npc_move: bool,
    ) -> Result<(), SceneError> {
        let tile_px = self.tile_px;
        let patterns = i16::from(self.patterns.max(1));

        // Active parabolic jump interpolation (`9F16E0`)
        let jump_state = self.actor(actor_id).and_then(|a| a.jump);
        if let Some(mut jump) = jump_state {
            if jump.remaining_ticks > 0 {
                jump.remaining_ticks -= 1;
                let elapsed = jump.total_ticks - jump.remaining_ticks;
                let total = jump.total_ticks.max(1);
                let qx = jump.from_quarters[0]
                    + (i64::from(jump.to_quarters[0] - jump.from_quarters[0]) * i64::from(elapsed)
                        / i64::from(total)) as i32;
                let qy = jump.from_quarters[1]
                    + (i64::from(jump.to_quarters[1] - jump.from_quarters[1]) * i64::from(elapsed)
                        / i64::from(total)) as i32;
                if let Some(a) = self.actor_mut(actor_id) {
                    a.idle_ticks = 0;
                    a.recent_movement = 4;
                    a.render_quarters = [qx, qy];
                    if jump.remaining_ticks == 0 {
                        a.render_quarters = jump.to_quarters;
                        a.jump = None;
                        a.moved_this_tick = true;
                        retire_completed_route_if_idle(a);
                    } else {
                        a.jump = Some(jump);
                    }
                }
            }
            return Ok(());
        }

        // Active smooth quarter-pixel step interpolation
        if self.advance_active_step(actor_id, tile_px, patterns) {
            if world.systems.number(50) != 0
                && self
                    .actor(actor_id)
                    .is_some_and(|a| a.route.as_ref().is_some_and(|r| r.forced))
            {
                self.advance_actor_route(actor_id, world, tile_px, effects)?;
            }
            return Ok(());
        }

        // Active movement route execution (forced `201` routes always run immediately; autonomous
        // `move_type == 1` page routes require `allow_autonomous_npc_move` (`GamePro.exe`
        // `0x4a3da8`: `!main_active || allow_move_during_event`) and pace by `auto_move_cooldown`).
        if let Some((is_forced, freq)) = self
            .actor(actor_id)
            .and_then(|a| a.route.as_ref().map(|r| (r.forced, a.move_frequency)))
        {
            if is_forced || allow_autonomous_npc_move {
                if !is_forced
                    && actor_id >= 0
                    && let Some(a) = self.actor_mut(actor_id)
                {
                    if a.auto_cooldown > 0 {
                        a.auto_cooldown -= 1;
                        self.advance_idle_animation(actor_id, patterns);
                        return Ok(());
                    }
                    a.auto_cooldown = auto_move_cooldown(freq);
                }
                self.advance_actor_route(actor_id, world, tile_px, effects)?;
                // Immediately advance tick 1 of any newly initiated route step so consecutive
                // route steps suffer zero wasted gap ticks (matching direct input & native WOLF).
                if self.advance_active_step(actor_id, tile_px, patterns) {
                    return Ok(());
                }
                if self.actor(actor_id).is_some_and(|a| a.jump.is_some()) {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.idle_ticks = 0;
                        a.recent_movement = 4;
                    }
                    return Ok(());
                }
            }
            self.advance_idle_animation(actor_id, patterns);
            return Ok(());
        }

        // Autonomous wandering for map events (`move_type`: 0=Fixed, 1=Custom Route, 2=Random, 3=Approach)
        if actor_id >= 0 && allow_autonomous_npc_move {
            let (move_type, freq, active, erased) = match self.actor(actor_id) {
                Some(a) => (
                    a.move_type,
                    a.move_frequency,
                    a.active_page.is_some(),
                    a.erased,
                ),
                None => return Ok(()),
            };
            if active && !erased && matches!(move_type, 2 | 3) {
                let ready = if let Some(a) = self.actor_mut(actor_id) {
                    if a.auto_cooldown > 0 {
                        a.auto_cooldown -= 1;
                        false
                    } else {
                        a.auto_cooldown = auto_move_cooldown(freq);
                        true
                    }
                } else {
                    false
                };
                if ready {
                    let ev_dirs = self.effective_event_directions();
                    let dir = match move_type {
                        2 => {
                            let dirs = [2i16, 4, 6, 8, 1, 3, 7, 9];
                            let max_idx = if ev_dirs == 8 { 7 } else { 3 };
                            let pick = world.rng.random_inclusive(0, max_idx).unwrap_or(0) as usize;
                            dirs[pick]
                        }
                        3 => {
                            let pos = self.actor(actor_id).unwrap().position;
                            approach_direction_with_dirs(pos, self.player.position, ev_dirs)
                        }
                        _ => 0,
                    };
                    if dir != 0
                        && self.try_start_step(actor_id, dir, true)
                        && self.advance_active_step(actor_id, tile_px, patterns)
                    {
                        return Ok(());
                    }
                }
            }
        }

        self.advance_idle_animation(actor_id, patterns);
        Ok(())
    }

    fn advance_active_step(&mut self, actor_id: i32, tile_px: u32, patterns: i16) -> bool {
        let Some(mut step) = self.actor(actor_id).and_then(|a| a.step) else {
            return false;
        };
        step.elapsed_ticks += 1;
        let total = step.total_ticks.max(1);
        let done = step.elapsed_ticks >= total;
        let qx = if done {
            step.to_quarters[0]
        } else {
            step.from_quarters[0]
                + (i64::from(step.to_quarters[0] - step.from_quarters[0])
                    * i64::from(step.elapsed_ticks)
                    / i64::from(total)) as i32
        };
        let qy = if done {
            step.to_quarters[1]
        } else {
            step.from_quarters[1]
                + (i64::from(step.to_quarters[1] - step.from_quarters[1])
                    * i64::from(step.elapsed_ticks)
                    / i64::from(total)) as i32
        };
        let cyclic = self.walk_anim_cyclic;
        if let Some(a) = self.actor_mut(actor_id) {
            a.idle_ticks = 0;
            a.recent_movement = 4;
            a.render_quarters = [qx, qy];
            if a.walk_anim {
                a.anim_counter += 1;
                let period = anim_period_ticks(a.anim_speed);
                if a.anim_counter >= period {
                    a.anim_counter = 0;
                    advance_walk_frame(a, patterns, cyclic);
                }
            }
            if done {
                a.render_quarters = half_to_quarters(a.position, tile_px);
                a.step = None;
                a.moved_this_tick = true;
                retire_completed_route_if_idle(a);
            } else {
                a.step = Some(step);
            }
        }
        true
    }

    fn advance_idle_animation(&mut self, actor_id: i32, patterns: i16) {
        let cyclic = self.walk_anim_cyclic;
        let Some(a) = self.actor_mut(actor_id) else {
            return;
        };
        a.idle_ticks = a.idle_ticks.saturating_add(1);
        a.recent_movement = (a.recent_movement - 1).max(0);
        if a.step_anim || (a.force_walk_anim && a.walk_anim) {
            a.anim_counter += 1;
            let period = anim_period_ticks(a.anim_speed);
            if a.anim_counter >= period {
                a.anim_counter = 0;
                advance_walk_frame(a, patterns, cyclic);
            }
        } else if !a.force_walk_anim
            && a.frame != a.standing_frame
            && a.idle_ticks > a.recent_movement + 1
        {
            // IDA `route.rs:544-660`: after brief idle hysteresis (~3–4 ticks), return to standing pose.
            a.frame = a.standing_frame;
            a.anim_counter = 0;
            a.anim_reverse = false;
        }
    }

    fn advance_actor_route(
        &mut self,
        actor_id: i32,
        world: &mut WorldState,
        tile_px: u32,
        effects: &mut Vec<SceneEffect>,
    ) -> Result<(), SceneError> {
        let mut route = match self.actor_mut(actor_id).and_then(|a| a.route.take()) {
            Some(r) => r,
            None => return Ok(()),
        };

        if route.wait_frames > 0 {
            route.wait_frames -= 1;
            if route.wait_frames == 0
                && route.path_goal.is_none()
                && route.cursor >= route.commands.len()
                && !route.repeat
            {
                if route.forced
                    && let Some(a) = self.actor_mut(actor_id)
                {
                    a.route = a.page_route.clone();
                }
                return Ok(());
            }
            if let Some(a) = self.actor_mut(actor_id) {
                a.route = Some(route);
            }
            return Ok(());
        }

        // Continue active A* path queue (`60`) if present
        if let Some(goal) = route.path_goal {
            let pos = self.actor(actor_id).unwrap().position;
            if (pos[0] - goal[0] * 2).abs() <= 1 && (pos[1] - goal[1] * 2).abs() <= 1 {
                route.path_goal = None;
                route.path_nodes.clear();
                route.cursor += 1;
            } else {
                while route
                    .path_nodes
                    .front()
                    .is_some_and(|n| [n[0] * 2, n[1] * 2] == pos)
                {
                    route.path_nodes.pop_front();
                }
                if let Some(next_tile) = route.path_nodes.front().copied() {
                    let target_half = [next_tile[0] * 2, next_tile[1] * 2];
                    let path_dirs = if route.path_allow_diagonal { 8 } else { 4 };
                    let dir = approach_direction_with_dirs(pos, target_half, path_dirs);
                    if dir != 0 && self.try_start_step(actor_id, dir, route.path_avoid_events) {
                        if self
                            .actor(actor_id)
                            .is_some_and(|a| a.position == target_half)
                        {
                            route.path_nodes.pop_front();
                        }
                        if let Some(a) = self.actor_mut(actor_id) {
                            a.route = Some(route);
                        }
                        return Ok(());
                    } else if route.skip_blocked {
                        route.path_goal = None;
                        route.path_nodes.clear();
                        route.cursor += 1;
                    } else {
                        if let Some(a) = self.actor_mut(actor_id) {
                            a.route = Some(route);
                        }
                        return Ok(());
                    }
                } else {
                    route.path_goal = None;
                    route.cursor += 1;
                }
            }
            if let Some(a) = self.actor_mut(actor_id) {
                let finished = route.cursor >= route.commands.len() && !route.repeat;
                if route.cursor >= route.commands.len() && route.repeat {
                    route.cursor = 0;
                }
                if finished {
                    a.route = if route.forced {
                        a.page_route.clone()
                    } else {
                        None
                    };
                } else {
                    a.route = Some(route);
                }
            }
            return Ok(());
        }

        // Execute up to 16 instant route commands per tick until a motion/wait/end occurs.
        let route_ctx = VarContext {
            map_id: Some(self.map_id),
            event_id: (actor_id >= 0).then_some(actor_id as u32),
            common_event: None,
        };
        for _ in 0..16 {
            if route.cursor >= route.commands.len() {
                if route.repeat && !route.commands.is_empty() {
                    route.cursor = 0;
                } else {
                    if route.forced
                        && let Some(a) = self.actor_mut(actor_id)
                    {
                        a.route = a.page_route.clone();
                    }
                    return Ok(());
                }
            }
            let mut cmd = route.commands[route.cursor].clone();
            // IDA `route.rs:750-754`: resolve numeric variable operands on all non-destination route args.
            for (idx, arg) in cmd.args.iter_mut().enumerate() {
                if (idx != 0 || !matches!(cmd.opcode, 28 | 55))
                    && *arg >= 1_000_000
                    && let Ok(resolved) = world.resolve_operand(*arg, route_ctx)
                {
                    *arg = resolved;
                }
            }
            match cmd.opcode {
                // IDA wolf-rs route.rs:780-1040 exact WOLF 201 route opcode table:
                // 0..=7: Directional movement steps: 0=down, 1=left, 2=right, 3=up, 4=DL, 5=DR, 6=UL, 7=UR
                0..=7 => {
                    let dir = [2i16, 4, 6, 8, 1, 3, 7, 9][usize::from(cmd.opcode)];
                    if self.try_start_step_with_facing(actor_id, dir, true, true) {
                        route.cursor += 1;
                        break;
                    } else if route.skip_blocked {
                        route.cursor += 1;
                    } else {
                        break;
                    }
                }
                // 8..=15: Face direction (8..=11 cardinal D/L/R/U; 12..=15 diagonal DL/DR/UL/UR)
                8..=15 => {
                    let raw_dir = [2i16, 4, 6, 8, 1, 3, 7, 9][usize::from(cmd.opcode - 8)];
                    // Native `sub_475DD0`: sprite facing folds to cardinal whenever `cfg[1] == 4`.
                    let facing_dirs = self.directions;
                    if let Some(a) = self.actor_mut(actor_id)
                        && !a.direction_fix
                    {
                        a.direction = map_facing_direction(facing_dirs, raw_dir, a.direction);
                    }
                    route.cursor += 1;
                    break;
                }
                // 16: Random step, 17: Toward player, 18: Away from player,
                // 19: Step forward, 20: Step backward (keep facing),
                // 53: Step toward event `args[0]`, 54: Step toward tile `(args[0], args[1])`
                16..=20 | 53 | 54 => {
                    let dirs = self.directions_for_actor(actor_id);
                    let actor = self.actor(actor_id).unwrap();
                    let actor_pos = actor.position;
                    let actor_dir = actor.direction;
                    let keep_facing = cmd.opcode == 20;
                    let mut alternate: Option<i16> = None;
                    let dir = match cmd.opcode {
                        16 => {
                            let max_idx = if dirs == 8 { 7 } else { 3 };
                            let table = [2i16, 4, 6, 8, 1, 3, 7, 9];
                            table[world.rng.random_inclusive(0, max_idx).unwrap_or(0) as usize]
                        }
                        17 | 18 | 53 | 54 => {
                            let dest = match cmd.opcode {
                                17 | 18 => Some(self.player.position),
                                53 => cmd
                                    .args
                                    .first()
                                    .and_then(|&ev_id| self.actor(ev_id).map(|a| a.position)),
                                _ => Some([
                                    cmd.args.first().copied().unwrap_or(0).wrapping_mul(2),
                                    cmd.args.get(1).copied().unwrap_or(0).wrapping_mul(2),
                                ]),
                            };
                            let Some(target) = dest else {
                                route.cursor += 1;
                                break;
                            };
                            let mut d = [target[0] - actor_pos[0], target[1] - actor_pos[1]];
                            if cmd.opcode == 18 {
                                d = [-d[0], -d[1]];
                            }
                            if d == [0, 0] {
                                if matches!(cmd.opcode, 53 | 54) || route.skip_blocked {
                                    route.cursor += 1;
                                }
                                break;
                            }
                            if dirs == 8 && d[0] != 0 && d[1] != 0 {
                                match (d[0] > 0, d[1] > 0) {
                                    (false, true) => 1,
                                    (true, true) => 3,
                                    (false, false) => 7,
                                    (true, false) => 9,
                                }
                            } else {
                                let x_dir = if d[0] < 0 { 4 } else { 6 };
                                let y_dir = if d[1] < 0 { 8 } else { 2 };
                                let horiz = if d[0].abs() == d[1].abs() {
                                    (world.rng.random_inclusive(0, 1).unwrap_or(0) & 1) == 0
                                } else {
                                    d[0].abs() > d[1].abs()
                                };
                                if horiz {
                                    if d[1] != 0 {
                                        alternate = Some(y_dir);
                                    }
                                    x_dir
                                } else {
                                    if d[0] != 0 {
                                        alternate = Some(x_dir);
                                    }
                                    y_dir
                                }
                            }
                        }
                        19 => actor_dir,
                        _ => reverse_direction(actor_dir),
                    };
                    let mut moved = false;
                    let mut first_bump = None;
                    for candidate in std::iter::once(dir).chain(alternate) {
                        if candidate != 0 {
                            if self.try_start_step_with_facing(
                                actor_id,
                                candidate,
                                true,
                                !keep_facing,
                            ) {
                                moved = true;
                                break;
                            }
                            if first_bump.is_none() {
                                first_bump = self.actor(actor_id).and_then(|a| a.bumped_target);
                            }
                        }
                    }
                    if !moved
                        && let Some(first) = first_bump
                        && let Some(a) = self.actor(actor_id)
                        && self.footprints_overlap(
                            first,
                            a.half_height,
                            self.player.position,
                            self.player.half_height,
                        )
                        && let Some(a_mut) = self.actor_mut(actor_id)
                    {
                        a_mut.bumped_target = Some(first);
                    }
                    if moved || route.skip_blocked {
                        route.cursor += 1;
                    }
                    break;
                }
                // 21: Relative jump (`args=[dx, dy]` in `step_width` units; `dx==0 && dy==0` skips passability)
                // 62: Absolute jump to full tile `[gx, gy]` (`GamePro.exe` `0xa040dc..0xa04140`)
                21 | 62 => {
                    let (
                        pos,
                        step_w,
                        half_h,
                        through,
                        move_speed,
                        dir_fix,
                        from_q,
                        anim_active,
                        prev_dir,
                    ) = {
                        let a = self.actor(actor_id).unwrap();
                        (
                            a.position,
                            a.step_width(),
                            a.half_height,
                            a.through,
                            a.move_speed,
                            a.direction_fix,
                            a.render_quarters,
                            a.walk_anim || a.step_anim,
                            a.direction,
                        )
                    };
                    let (dx, dy) = if cmd.opcode == 62 {
                        let gx = cmd.args.first().copied().unwrap_or(0);
                        let gy = cmd.args.get(1).copied().unwrap_or(0);
                        (
                            gx.saturating_mul(2).saturating_sub(pos[0]),
                            gy.saturating_mul(2).saturating_sub(pos[1]),
                        )
                    } else {
                        (
                            cmd.args
                                .first()
                                .copied()
                                .unwrap_or(0)
                                .saturating_mul(step_w),
                            cmd.args.get(1).copied().unwrap_or(0).saturating_mul(step_w),
                        )
                    };
                    let delta = [dx, dy];
                    let target_half = [pos[0].saturating_add(dx), pos[1].saturating_add(dy)];
                    let jump_dir = if delta != [0, 0] {
                        if dx.unsigned_abs() > dy.unsigned_abs() {
                            if dx < 0 { 4 } else { 6 }
                        } else if dy < 0 {
                            8
                        } else {
                            2
                        }
                    } else {
                        prev_dir
                    };
                    if !dir_fix
                        && delta != [0, 0]
                        && let Some(a) = self.actor_mut(actor_id)
                    {
                        a.direction = jump_dir;
                    }
                    let min_y = if half_h && step_w != 1 { -1 } else { 0 };
                    let max_x = (self.width as i32) * 2 - 1;
                    let max_y = (self.height as i32) * 2 - 1;
                    let in_bounds = (self.loop_axes[0] || (0..max_x).contains(&target_half[0]))
                        && (self.loop_axes[1] || (min_y..max_y).contains(&target_half[1]));
                    let wrapped = [
                        if self.loop_axes[0] && self.width > 0 {
                            target_half[0].rem_euclid((self.width as i32) * 2)
                        } else {
                            target_half[0]
                        },
                        if self.loop_axes[1] && self.height > 0 {
                            target_half[1].rem_euclid((self.height as i32) * 2)
                        } else {
                            target_half[1]
                        },
                    ];
                    let clear = in_bounds
                        && (delta == [0, 0]
                            || through
                            || self.can_step(
                                actor_id, pos, wrapped, 0, through, half_h, step_w, true,
                            ));
                    if !clear {
                        if route.skip_blocked {
                            route.cursor += 1;
                        }
                        break;
                    }
                    let to_q = half_to_quarters(wrapped, tile_px);
                    // IDA 9F2C8D..9F2CE9: peak = (floor(sqrt(dx^2 + dy^2)) - speed + 15) / 2
                    let dist = (f64::from(dx).powi(2) + f64::from(dy).powi(2)).sqrt() as i32;
                    let peak = ((dist - i32::from(move_speed) + 15) / 2).max(1);
                    let total = peak * 2;
                    let reset_offsets =
                        cmd.opcode == 62 && self.native_version.is_some_and(|v| v >= 358);
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.position = wrapped;
                        if reset_offsets {
                            a.offset_x = 0;
                            a.offset_y = 0;
                            a.offset_x_tween = None;
                        }
                        if anim_active {
                            a.frame = a.standing_frame;
                        }
                        a.jump = Some(JumpState {
                            total_ticks: total,
                            remaining_ticks: total,
                            from_quarters: from_q,
                            to_quarters: to_q,
                        });
                    }
                    if actor_id == PLAYER_ACTOR_ID && delta != [0, 0] {
                        self.record_player_trail(pos, jump_dir);
                    }
                    route.cursor += 1;
                    break;
                }
                // 22: Turn right 90°, 23: Turn left 90°, 24: Turn random 90°,
                // 25: Face random, 26: Face toward player, 27: Face away from player
                22..=27 => {
                    let rand_val = if matches!(cmd.opcode, 24 | 25) {
                        world.rng.random_inclusive(0, 7).unwrap_or(0)
                    } else {
                        0
                    };
                    let move_dirs = self.directions_for_actor(actor_id);
                    let facing_dirs = self.directions;
                    let player_pos = self.player.position;
                    if let Some(a) = self.actor_mut(actor_id)
                        && !a.direction_fix
                    {
                        let turn_right = |d: i16| {
                            if facing_dirs == 8 {
                                match d {
                                    2 => 1,
                                    1 => 4,
                                    4 => 7,
                                    7 => 8,
                                    8 => 9,
                                    9 => 6,
                                    6 => 3,
                                    3 => 2,
                                    other => other,
                                }
                            } else {
                                match d {
                                    2 | 1 => 4,
                                    4 | 7 => 8,
                                    8 | 9 => 6,
                                    6 | 3 => 2,
                                    other => other,
                                }
                            }
                        };
                        let turn_left = |d: i16| {
                            if facing_dirs == 8 {
                                match d {
                                    2 => 3,
                                    3 => 6,
                                    6 => 9,
                                    9 => 8,
                                    8 => 7,
                                    7 => 4,
                                    4 => 1,
                                    1 => 2,
                                    other => other,
                                }
                            } else {
                                match d {
                                    2 | 3 => 6,
                                    6 | 9 => 8,
                                    8 | 7 => 4,
                                    4 | 1 => 2,
                                    other => other,
                                }
                            }
                        };
                        let new_dir = match cmd.opcode {
                            22 => turn_right(a.direction),
                            23 => turn_left(a.direction),
                            24 => {
                                if rand_val & 1 == 0 {
                                    turn_right(a.direction)
                                } else {
                                    turn_left(a.direction)
                                }
                            }
                            25 => {
                                let table = [8i16, 6, 4, 2, 1, 3, 7, 9];
                                let idx = (rand_val as usize) % if move_dirs == 8 { 8 } else { 4 };
                                map_facing_direction(facing_dirs, table[idx], a.direction)
                            }
                            26 => {
                                let d = approach_direction_with_dirs(
                                    a.position,
                                    player_pos,
                                    facing_dirs,
                                );
                                if d != 0 { d } else { a.direction }
                            }
                            _ => {
                                let d = approach_direction_with_dirs(
                                    a.position,
                                    player_pos,
                                    facing_dirs,
                                );
                                if d != 0 {
                                    reverse_direction(d)
                                } else {
                                    a.direction
                                }
                            }
                        };
                        a.direction = new_dir;
                    }
                    route.cursor += 1;
                    break;
                }
                // 28: Variable assign (`args[0] = args[1]`), 55: Variable add (`args[0] += args[1]`)
                28 | 55 => {
                    if cmd.args.len() >= 2
                        && let Ok(dst) = crate::arithmetic::decode_numeric_address(
                            cmd.args[0],
                            route_ctx.common_event,
                        )
                    {
                        let rhs = cmd.args[1];
                        let val = if cmd.opcode == 55 {
                            world
                                .read_number(dst, route_ctx)
                                .unwrap_or(0)
                                .wrapping_add(rhs)
                        } else {
                            rhs
                        };
                        let _ = world.write_number(dst, val, route_ctx);
                    }
                    route.cursor += 1;
                }
                // 29: Move speed, 30: Move frequency, 31: Anim speed
                29 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.move_speed = cmd.args.first().copied().unwrap_or(3).clamp(0, 6) as u8;
                    }
                    route.cursor += 1;
                }
                30 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.move_frequency = cmd.args.first().copied().unwrap_or(3).clamp(0, 6) as u8;
                    }
                    route.cursor += 1;
                }
                31 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.anim_speed = cmd.args.first().copied().unwrap_or(2).clamp(0, 6) as u8;
                    }
                    route.cursor += 1;
                }
                // 32/33: step_anim ON/OFF
                32 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.step_anim = true;
                    }
                    route.cursor += 1;
                }
                33 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.step_anim = false;
                    }
                    route.cursor += 1;
                }
                // 34/35: walk_anim ON/OFF
                34 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.walk_anim = true;
                    }
                    route.cursor += 1;
                }
                35 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.walk_anim = false;
                    }
                    route.cursor += 1;
                }
                // 36/37: direction_fix ON/OFF
                36 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.direction_fix = true;
                    }
                    route.cursor += 1;
                }
                37 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.direction_fix = false;
                    }
                    route.cursor += 1;
                }
                // 38/39: through ON/OFF
                38 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.through = true;
                    }
                    route.cursor += 1;
                }
                39 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.through = false;
                    }
                    route.cursor += 1;
                }
                // 40/41: above_player ON/OFF
                40 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.above_player = true;
                    }
                    route.cursor += 1;
                }
                41 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.above_player = false;
                    }
                    route.cursor += 1;
                }
                // 44: Graphic change from SysDB type 8 row `args[0]` (`A035B2..A03647`)
                44 => {
                    if let Some(&row) = cmd.args.first()
                        && row >= 0
                        && let Ok(path) = world.databases.read_text(DatabaseAddress {
                            kind: DatabaseKind::System,
                            type_id: 8,
                            row: row as usize,
                            field: 0,
                        })
                    {
                        if let Some(a) = self.actor_mut(actor_id) {
                            a.graphic = path.clone();
                            a.tile_id = -1;
                        }
                        self.sync_actor_graphic_to_party(actor_id, &path);
                    }
                    route.cursor += 1;
                }
                // 45: Opacity (`0..=255`, `A03651..A03719`)
                45 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.opacity = cmd.args.first().copied().unwrap_or(255).clamp(0, 255) as u8;
                    }
                    route.cursor += 1;
                }
                // 46: Play route SE (SysDB type 3 row)
                46 => {
                    if let Some(&se_row) = cmd.args.first() {
                        effects.push(SceneEffect::PlayRouteSe(se_row));
                    }
                    route.cursor += 1;
                }
                // 47: Wait `args[0]` frames
                47 => {
                    let wait = cmd.args.first().copied().unwrap_or(0).max(0);
                    route.wait_frames = wait.saturating_sub(1);
                    route.cursor += 1;
                    if wait > 0 {
                        break;
                    }
                }
                // 48/49: step_width = 1 (half-tile) / 2 (full-tile)
                48 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.step_width = 1;
                    }
                    route.cursor += 1;
                }
                49 => {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.step_width = 2;
                    }
                    route.cursor += 1;
                }
                // 50..=52 | 56..=57: Standing pattern frame (0, 1, 2, 3, 4; updates both `standing_frame` & `frame`)
                50..=52 | 56..=57 => {
                    let pat = match cmd.opcode {
                        50..=52 => i16::from(cmd.opcode - 50),
                        56 => 3,
                        _ => 4,
                    };
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.standing_frame = pat;
                        a.frame = pat;
                    }
                    route.cursor += 1;
                }
                // 58: WOLF 3.x actor height offset in pixels (`高さ変更`)
                58 => {
                    let h = cmd.args.first().copied().unwrap_or(0);
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.height_offset = h;
                        a.height_tween = None;
                    }
                    route.cursor += 1;
                }
                // 59/159: Bounded A* ignoring other events (`0xa043f6`, `mode=0x00`).
                // 60/160: Bounded A* avoiding events (`429370`, `mode=0x01`).
                // 61/161: Bounded A* avoiding events with 8-way diagonal steps (`mode=0x11`).
                59..=61 | 159..=161 => {
                    let gx = cmd.args.first().copied().unwrap_or(0);
                    let gy = cmd.args.get(1).copied().unwrap_or(0);
                    let avoid_events = !matches!(cmd.opcode, 59 | 159);
                    let allow_diagonal =
                        matches!(cmd.opcode, 61 | 161) || self.directions_for_actor(actor_id) == 8;
                    let (pos, half_h) = {
                        let actor = self.actor(actor_id).unwrap();
                        (actor.position, actor.half_height)
                    };
                    if pos == [gx.saturating_mul(2), gy.saturating_mul(2)] {
                        route.cursor += 1;
                        break;
                    }
                    if let Some(mut nodes) = self.find_path_with_options(
                        actor_id,
                        pos,
                        [gx, gy],
                        half_h,
                        avoid_events,
                        false,
                        allow_diagonal,
                    ) {
                        let mut moved = false;
                        if let Some(first_tile) = nodes.front().copied() {
                            let target_half = [first_tile[0] * 2, first_tile[1] * 2];
                            let path_dirs = if allow_diagonal { 8 } else { 4 };
                            let dir = approach_direction_with_dirs(pos, target_half, path_dirs);
                            if dir != 0 && self.try_start_step(actor_id, dir, avoid_events) {
                                moved = true;
                                if self
                                    .actor(actor_id)
                                    .is_some_and(|a| a.position == target_half)
                                {
                                    nodes.pop_front();
                                }
                            }
                        }
                        if matches!(cmd.opcode, 59..=61) {
                            if moved || !route.skip_blocked {
                                route.path_goal = Some([gx, gy]);
                                route.path_nodes = nodes;
                                route.path_avoid_events = avoid_events;
                                route.path_allow_diagonal = allow_diagonal;
                            } else {
                                route.cursor += 1;
                            }
                        } else if moved || route.skip_blocked {
                            route.cursor += 1;
                        }
                        break;
                    } else if route.skip_blocked {
                        route.cursor += 1;
                    } else {
                        break;
                    }
                }
                // Other route opcodes: advance cleanly
                _ => {
                    route.cursor += 1;
                }
            }
        }

        let in_motion = self
            .actor(actor_id)
            .is_some_and(|a| a.step.is_some() || a.jump.is_some());
        if in_motion
            || route.wait_frames > 0
            || route.path_goal.is_some()
            || route.cursor < route.commands.len()
            || (route.repeat && !route.commands.is_empty())
        {
            if !in_motion
                && route.wait_frames == 0
                && route.path_goal.is_none()
                && route.cursor >= route.commands.len()
                && route.repeat
            {
                route.cursor = 0;
            }
            if let Some(a) = self.actor_mut(actor_id) {
                a.route = Some(route);
            }
        } else if route.forced
            && let Some(a) = self.actor_mut(actor_id)
        {
            // A04534: restore displaced autonomous page route once forced `201` route finishes.
            a.route = a.page_route.clone();
        }
        Ok(())
    }

    /// Attempts to begin a half-tile or full-tile step for `actor_id` in `direction`.
    pub fn try_start_step(&mut self, actor_id: i32, direction: i16, avoid_events: bool) -> bool {
        self.try_start_step_with_facing(actor_id, direction, avoid_events, true)
    }

    fn try_start_step_with_facing(
        &mut self,
        actor_id: i32,
        direction: i16,
        avoid_events: bool,
        update_facing: bool,
    ) -> bool {
        let (pos, step_w, through, half_h, move_speed, dir_fix) = match self.actor(actor_id) {
            Some(a) => (
                a.position,
                a.step_width(),
                a.through,
                a.half_height,
                a.move_speed,
                a.direction_fix,
            ),
            None => return false,
        };
        // Native WOLF (`Game.exe` `sub_441780` / `sub_475DD0`): sprite facing folds diagonal steps
        // to cardinal whenever character sprite sheets are 4-directional (`cfg[1] == 4`), even when
        // movement itself is 8-directional (`cfg[2] == 8`).
        let facing_dirs = self.directions;
        let mapped_dir = if update_facing && !dir_fix {
            if let Some(a) = self.actor_mut(actor_id) {
                let d = map_facing_direction(facing_dirs, direction, a.direction);
                a.direction = d;
                d
            } else {
                direction
            }
        } else {
            self.actor(actor_id).map_or(direction, |a| a.direction)
        };
        let delta = direction_delta(direction);
        let unwrapped_next = [pos[0] + delta[0] * step_w, pos[1] + delta[1] * step_w];
        let mut next = unwrapped_next;
        if self.loop_axes[0] && self.width > 0 {
            next[0] = next[0].rem_euclid((self.width as i32) * 2);
        }
        if self.loop_axes[1] && self.height > 0 {
            next[1] = next[1].rem_euclid((self.height as i32) * 2);
        }
        if !self.can_step(
            actor_id,
            pos,
            next,
            direction,
            through,
            half_h,
            step_w,
            avoid_events,
        ) {
            if let Some(a) = self.actor_mut(actor_id) {
                a.bumped_target = Some(next);
            }
            return false;
        }
        let tile_px = self.tile_px;
        let from_q = half_to_quarters(pos, tile_px);
        let to_q = half_to_quarters(unwrapped_next, tile_px);
        let base_ticks = self.compute_step_duration_ticks(actor_id, move_speed, step_w, delta);
        if let Some(a) = self.actor_mut(actor_id) {
            a.position = next;
            a.step = Some(StepMotion {
                from_quarters: from_q,
                to_quarters: to_q,
                total_ticks: base_ticks,
                elapsed_ticks: 0,
            });
        }
        if actor_id == PLAYER_ACTOR_ID && pos != next {
            self.record_player_trail(pos, mapped_dir);
        }
        true
    }

    fn record_player_trail(&mut self, prev_pos: [i32; 2], dir: i16) {
        if self.caterpillar_enabled {
            // `GamePro.exe` `0x9e3641..0x9e3686`: parallel same-direction formation mode (`0x14ed1a1`).
            self.last_player_step_dir = dir;
            return;
        }
        self.player_trail.push_front((prev_pos, dir));
        while self.player_trail.len() > 64 {
            self.player_trail.pop_back();
        }
    }

    fn update_caterpillar_followers(&mut self, world: &WorldState) {
        // `GamePro.exe` `0x9e3870..0x9e3a5c`: `party_flag` (`0x14e999d`, `op=270 0x94`/`0xA4`)
        // is the master party-following switch; `caterpillar_enabled` (`0x14ed1a1`, `op=270 0x34`/`0x44`)
        // switches between trail-following (`false`, spaced by `Sys[37]`) and simultaneous
        // same-direction formation movement (`true`, `last_player_step_dir`).
        if !self.party_flag {
            self.last_player_step_dir = 0;
            self.pending_pixel_move = false;
            return;
        }
        // IDA `sub_9DF5F0` (`0x9df7d3..0x9df854`): when the player moved via `op=290 0x71`
        // (`move_actor_pixels`), trail followers along `player_pixel_trail` spaced by `3 * Sys[37]`.
        if self.pending_pixel_move {
            self.pending_pixel_move = false;
            let sys37 = world.systems.number(37).max(1) as usize;
            let px_spacing = (3 * sys37).max(1);
            let tile_px = self.tile_px as i32;
            let half_px = (tile_px / 2).max(1);
            let patterns = i16::from(self.patterns.max(1));
            let cyclic = self.walk_anim_cyclic;
            let dirs = self.directions;
            let max_px_x = (self.width as i32)
                .saturating_mul(tile_px)
                .saturating_sub(tile_px)
                .max(0);
            let max_px_y = (self.height as i32)
                .saturating_mul(tile_px)
                .saturating_sub(tile_px)
                .max(0);
            let behavior_v331 = self.behavior_version == 0 || self.behavior_version >= 331;
            for slot in 1..=5_usize {
                let fid = -(slot as i32 + 2);
                let sample_idx = if self.caterpillar_enabled {
                    0
                } else {
                    slot * px_spacing
                };
                let Some(&[dx, dy]) = self.player_pixel_trail.get(sample_idx) else {
                    continue;
                };
                if dx == 0 && dy == 0 {
                    continue;
                }
                let Some(f) = self.party_followers.get_mut(&fid) else {
                    continue;
                };
                if f.route.is_some() || f.step.is_some() || f.jump.is_some() {
                    continue;
                }
                let cur_px_x = f.render_quarters[0] / 4;
                let cur_px_y = f.render_quarters[1] / 4;
                let next_px_x = if self.loop_axes[0] && self.width > 0 {
                    cur_px_x
                        .saturating_add(dx)
                        .rem_euclid((self.width as i32) * tile_px)
                } else {
                    cur_px_x.saturating_add(dx).clamp(0, max_px_x)
                };
                let next_px_y = if self.loop_axes[1] && self.height > 0 {
                    cur_px_y
                        .saturating_add(dy)
                        .rem_euclid((self.height as i32) * tile_px)
                } else {
                    cur_px_y.saturating_add(dy).clamp(0, max_px_y)
                };
                f.render_quarters = [next_px_x.saturating_mul(4), next_px_y.saturating_mul(4)];
                f.position = [next_px_x.div_euclid(half_px), next_px_y.div_euclid(half_px)];
                f.moved_this_tick = true;
                f.idle_ticks = 0;
                f.recent_movement = 4;
                if !f.direction_fix && (dirs == 8 || behavior_v331) {
                    f.direction = pixel_delta_facing_direction(dx, dy, dirs, f.direction);
                }
                if f.walk_anim {
                    f.anim_counter += 1;
                    let period = anim_period_ticks(f.anim_speed);
                    if f.anim_counter >= period {
                        f.anim_counter = 0;
                        advance_walk_frame(f, patterns, cyclic);
                    }
                }
            }
            let max_trail = (18 * sys37).max(1) + 1;
            while self.player_pixel_trail.len() > max_trail {
                self.player_pixel_trail.pop_back();
            }
        }
        let tile_px = self.tile_px;
        let dirs = self.directions;
        let player_speed = self.player.move_speed;
        let player_step_w = self.player.step_width();
        let step_ticks = self
            .player
            .step
            .map(|s| s.total_ticks)
            .or_else(|| self.player.jump.map(|j| j.total_ticks))
            .unwrap_or_else(|| {
                self.compute_step_duration_ticks(
                    PLAYER_ACTOR_ID,
                    player_speed,
                    player_step_w,
                    [1, 0],
                )
            });

        if self.caterpillar_enabled {
            let dir = self.last_player_step_dir;
            self.last_player_step_dir = 0;
            if !(1..=9).contains(&dir) || dir == 5 {
                return;
            }
            let delta = direction_delta(dir);
            let max_x = (self.width as i32) * 2 - 1;
            let max_y = (self.height as i32) * 2 - 1;
            for slot in 1..=5_usize {
                let fid = -(slot as i32 + 2);
                let Some(f) = self.party_followers.get_mut(&fid) else {
                    continue;
                };
                f.move_speed = player_speed;
                if f.route.is_some() || f.step.is_some() || f.jump.is_some() {
                    continue;
                }
                let unwrapped = [
                    f.position[0] + delta[0] * player_step_w,
                    f.position[1] + delta[1] * player_step_w,
                ];
                let mut target_pos = unwrapped;
                if self.loop_axes[0] && self.width > 0 {
                    target_pos[0] = target_pos[0].rem_euclid((self.width as i32) * 2);
                } else if !(0..max_x).contains(&target_pos[0]) {
                    continue;
                }
                if self.loop_axes[1] && self.height > 0 {
                    target_pos[1] = target_pos[1].rem_euclid((self.height as i32) * 2);
                } else if !(0..max_y).contains(&target_pos[1]) {
                    continue;
                }
                if !f.direction_fix {
                    f.direction = map_facing_direction(dirs, dir, f.direction);
                }
                let from_q = f.render_quarters;
                let to_q = half_to_quarters(unwrapped, tile_px);
                f.position = target_pos;
                f.step = Some(StepMotion {
                    from_quarters: from_q,
                    to_quarters: to_q,
                    total_ticks: step_ticks.max(1),
                    elapsed_ticks: 0,
                });
            }
            return;
        }

        if self.player_trail.is_empty() {
            return;
        }
        let spacing = world.systems.number(37).clamp(1, 10) as usize;
        for slot in 1..=5_usize {
            let fid = -(slot as i32 + 2);
            let trail_idx = slot * spacing - 1;
            let Some(&(target_pos, trail_dir)) = self.player_trail.get(trail_idx) else {
                continue;
            };
            let Some(f) = self.party_followers.get_mut(&fid) else {
                continue;
            };
            f.move_speed = player_speed;
            if f.route.is_some() || f.step.is_some() || f.jump.is_some() {
                continue;
            }
            if f.position == target_pos {
                continue;
            }
            let move_dir = approach_direction_with_dirs(f.position, target_pos, dirs);
            let desired_dir = if move_dir != 0 { move_dir } else { trail_dir };
            if !f.direction_fix && (1..=9).contains(&desired_dir) && desired_dir != 5 {
                f.direction = map_facing_direction(dirs, desired_dir, f.direction);
            }
            let from_q = f.render_quarters;
            let to_q = half_to_quarters(target_pos, tile_px);
            f.position = target_pos;
            f.step = Some(StepMotion {
                from_quarters: from_q,
                to_quarters: to_q,
                total_ticks: step_ticks.max(1),
                elapsed_ticks: 0,
            });
        }
    }

    fn compute_step_duration_ticks(
        &self,
        actor_id: i32,
        move_speed: u8,
        step_w: i32,
        delta: [i32; 2],
    ) -> i32 {
        let is_player_group = actor_id == PLAYER_ACTOR_ID || (-7..=-3).contains(&actor_id);
        let speed_table = if is_player_group {
            &self.player_walking_speeds
        } else {
            &self.event_walking_speeds
        };
        let base_speed = i32::from(speed_table[usize::from(move_speed.min(6))]).max(1);
        let distance_qpx = step_w.clamp(1, 2) * (self.tile_px as i32) * 2;
        let eff_speed = if delta[0] != 0 && delta[1] != 0 {
            let pct = self.diagonal_percent[0]
                .min(self.diagonal_percent[1])
                .clamp(1, 1000);
            (base_speed.saturating_mul(pct) / 100).max(1)
        } else {
            base_speed
        };
        ((distance_qpx + eff_speed - 1) / eff_speed).max(1)
    }

    /// Bounded A* grid search ported from `wolf-rs/crates/wolf-player/src/native_scene/route/path.rs`
    /// (`429370`): 500 base budget (`- 300` local), 100/101 orthogonal/diagonal step cost,
    /// deterministic priority queue without coordinate tie-breaking drift.
    pub fn find_path(
        &self,
        actor_id: i32,
        start_half: [i32; 2],
        goal_tile: [i32; 2],
        half: bool,
        avoid_events: bool,
        local: bool,
    ) -> Option<VecDeque<[i32; 2]>> {
        self.find_path_with_options(
            actor_id,
            start_half,
            goal_tile,
            half,
            avoid_events,
            local,
            self.directions_for_actor(actor_id) == 8,
        )
    }

    /// Bounded A* grid search with explicit `allow_diagonal` control (Route `59`/`60`/`61`).
    #[allow(clippy::too_many_arguments)]
    pub fn find_path_with_options(
        &self,
        actor_id: i32,
        start_half: [i32; 2],
        goal_tile: [i32; 2],
        half: bool,
        avoid_events: bool,
        local: bool,
        allow_diagonal: bool,
    ) -> Option<VecDeque<[i32; 2]>> {
        let mw = self.width as i32;
        let mh = self.height as i32;
        if !(0..mw).contains(&goal_tile[0]) || !(0..mh).contains(&goal_tile[1]) {
            return None;
        }
        let start = [
            start_half[0] / 2,
            start_half[1] / 2 + i32::from(!half && start_half[1] % 2 == 1),
        ];
        if start == goal_tile {
            return Some(VecDeque::new());
        }
        let delta = [
            i64::from(goal_tile[0]) - i64::from(start_half[0] / 2),
            i64::from(goal_tile[1]) - i64::from(start_half[1] / 2),
        ];
        let budget = (2 * (delta[0] * delta[0] + delta[1] * delta[1]) + 500
            - if local { 300 } else { 0 })
        .max(0) as usize;
        let dirs: &[i16] = if allow_diagonal {
            &[8, 9, 6, 3, 2, 1, 4, 7]
        } else {
            &[8, 6, 2, 4]
        };
        let heuristic = |p: [i32; 2]| -> i64 {
            let d = [
                axis_dist(goal_tile[0], p[0], mw, self.loop_axes[0]),
                axis_dist(goal_tile[1], p[1], mh, self.loop_axes[1]),
            ];
            if allow_diagonal {
                d[0] * d[0] + d[1] * d[1]
            } else {
                d[0] + d[1]
            }
        };

        let mut open = Vec::new();
        heap_push(
            &mut open,
            OpenNode {
                pos: start,
                priority: heuristic(start),
            },
        );
        let mut dist: BTreeMap<[i32; 2], i64> = BTreeMap::from([(start, 0)]);
        let mut prev: BTreeMap<[i32; 2], [i32; 2]> = BTreeMap::new();

        for _ in 0..budget {
            let current = heap_pop(&mut open)?;
            if current.pos == goal_tile {
                let mut path = VecDeque::from([goal_tile]);
                let mut cur = goal_tile;
                while cur != start {
                    cur = *prev.get(&cur)?;
                    path.push_front(cur);
                    if path.len() > dist.len() {
                        return None;
                    }
                }
                path.pop_front();
                return Some(path);
            }
            let base_cost = dist[&current.pos];
            for &dir in dirs {
                let d = direction_delta(dir);
                let mut next = [current.pos[0] + d[0], current.pos[1] + d[1]];
                if self.loop_axes[0] && mw > 0 {
                    next[0] = next[0].rem_euclid(mw);
                }
                if self.loop_axes[1] && mh > 0 {
                    next[1] = next[1].rem_euclid(mh);
                }
                if !(0..mw).contains(&next[0]) || !(0..mh).contains(&next[1]) {
                    continue;
                }
                let ok = self.can_step(
                    actor_id,
                    [current.pos[0] * 2, current.pos[1] * 2],
                    [next[0] * 2, next[1] * 2],
                    dir,
                    false,
                    half,
                    2,
                    avoid_events && next != goal_tile,
                );
                if !ok {
                    continue;
                }
                let next_cost = base_cost + if d[0] != 0 && d[1] != 0 { 101 } else { 100 };
                if dist.get(&next).is_some_and(|&old| next_cost >= old) {
                    continue;
                }
                dist.insert(next, next_cost);
                prev.insert(next, current.pos);
                heap_push(
                    &mut open,
                    OpenNode {
                        pos: next,
                        priority: next_cost + heuristic(next),
                    },
                );
            }
        }
        None
    }

    /// Updates camera position: advances any active `281` scroll tween by one tick and
    /// recomputes clamped `camera.position = clamp(base + scroll_offset)`.
    pub fn update_camera(&mut self, viewport: [u32; 2]) {
        self.last_viewport = viewport;
        self.sys_camera_override_mask = 0;
        if let Some(target) = self.camera.scroll_offset_target {
            let speed = self.camera.scroll_speed.max(1);
            for (axis, &tgt) in target.iter().enumerate() {
                let off = &mut self.camera.scroll_offset[axis];
                let diff = tgt - *off;
                if diff.abs() <= speed {
                    *off = tgt;
                } else {
                    *off += diff.signum() * speed;
                }
            }
            if self.camera.scroll_offset == target {
                self.camera.scroll_offset_target = None;
            }
        } else if let Some(target) = self.camera.scroll_target {
            // Legacy `#316` checkpoint fallback for pre-Wave-2 absolute `scroll_target`.
            let tile = self.tile_px as i32;
            let map_px = [
                (self.width as i32).saturating_mul(tile),
                (self.height as i32).saturating_mul(tile),
            ];
            let zoom = self.last_scene_zoom();
            let clamp_axis = |axis: usize, value: i32| -> i32 {
                let vp = viewport[axis] as i32;
                if self.loop_axes[axis] {
                    value
                } else {
                    let (lo, hi) = Self::zoomed_camera_axis_bounds(map_px[axis], vp, zoom, axis);
                    value.clamp(lo, hi)
                }
            };
            let clamped_target = [clamp_axis(0, target[0]), clamp_axis(1, target[1])];
            let speed = self.camera.scroll_speed.max(1);
            for (axis, &tgt) in clamped_target.iter().enumerate() {
                let pos = &mut self.camera.position[axis];
                let diff = tgt - *pos;
                if diff.abs() <= speed {
                    *pos = tgt;
                } else {
                    *pos += diff.signum() * speed;
                }
                *pos = clamp_axis(axis, *pos);
            }
            if self.camera.position == clamped_target {
                self.camera.scroll_target = None;
            }
            return;
        }
        self.refresh_camera_position(viewport);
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

    /// Computes `[min, max]` camera clamp bounds along `axis` (`0` = X, `1` = Y) accounting for
    /// active `op=290(0x02)` map zoom (`SceneZoom`), matching BrowserWoditor / native WOLF so
    /// zoomed small maps (e.g. `ネモリアール Map005` `944×992` @ `300%` on `1280×720`) scroll
    /// smoothly across `[-426, +90]` instead of pinning the player to the left edge.
    pub fn zoomed_camera_axis_bounds(
        map_px: i32,
        vp: i32,
        zoom: Option<SceneZoom>,
        axis: usize,
    ) -> (i32, i32) {
        if let Some(z) = zoom {
            let factor = f64::from(z.scale_percent) / 100.0;
            if factor > 0.005 && (factor - 1.0).abs() > 1e-4 {
                let cx = f64::from(z.center[axis]);
                let vp_f = f64::from(vp);
                let map_f = f64::from(map_px);
                let cam_min = (-cx * (1.0 - 1.0 / factor)).round() as i32;
                let cam_max = (map_f - cx - (vp_f - cx) / factor).round() as i32;
                return if cam_max <= cam_min {
                    (cam_min, cam_min)
                } else {
                    (cam_min, cam_max)
                };
            }
        }
        if map_px <= vp {
            (0, 0)
        } else {
            (0, map_px - vp)
        }
    }

    /// Recomputes clamped `camera.position` from current player/locked base + `scroll_offset`
    /// without advancing active smooth scroll tweens (so instant `281` updates same-frame).
    pub fn refresh_camera_position(&mut self, viewport: [u32; 2]) {
        self.last_viewport = viewport;
        if self.camera.scroll_target.is_some() {
            return;
        }
        let tile = self.tile_px as i32;
        let map_px = [
            (self.width as i32).saturating_mul(tile),
            (self.height as i32).saturating_mul(tile),
        ];
        let zoom = self.last_scene_zoom();
        let clamp_axis = |axis: usize, value: i32| -> i32 {
            let vp = viewport[axis] as i32;
            if self.loop_axes[axis] {
                value
            } else {
                let (lo, hi) = Self::zoomed_camera_axis_bounds(map_px[axis], vp, zoom, axis);
                value.clamp(lo, hi)
            }
        };
        let desired = [
            clamp_axis(
                0,
                self.player.render_quarters[0] / 4 + tile / 2 - (viewport[0] as i32) / 2
                    + self.camera_center_offset[0],
            ),
            clamp_axis(
                1,
                self.player.render_quarters[1] / 4 + tile / 2 - (viewport[1] as i32) / 2
                    + self.camera_center_offset[1],
            ),
        ];
        let prev_base = self.camera.locked_base.unwrap_or([
            self.camera.position[0].saturating_sub(self.camera.scroll_offset[0]),
            self.camera.position[1].saturating_sub(self.camera.scroll_offset[1]),
        ]);
        let mut base = desired;
        for axis in 0..2 {
            if (self.camera.lock_mask & (1 << axis)) != 0 {
                base[axis] = prev_base[axis];
            }
        }
        self.camera.locked_base = (self.camera.lock_mask != 0).then_some(base);
        for (axis, (&b, &off)) in base
            .iter()
            .zip(self.camera.scroll_offset.iter())
            .enumerate()
        {
            if (self.sys_camera_override_mask & (1 << axis)) != 0 {
                continue;
            }
            self.camera.position[axis] = clamp_axis(axis, b.saturating_add(off));
        }
    }

    /// Applies a script write to `Sys[104]` (`axis = 0`, camera X) or `Sys[105]` (`axis = 1`,
    /// camera Y), matching native `Game.exe` `sub_440F10` (`0x4418e5..0x441b4e`).
    ///
    /// Clamps the written pixel coordinate against the active map bounds and viewport, updates
    /// `camera.position[axis]` immediately (so same-tick `124` screen-coordinate queries and `150`
    /// map-relative pictures reflect the new origin), updates `camera.locked_base` when the axis
    /// is locked (`281`), and mirrors the clamped value back into `Sys[104]`/`Sys[105]`.
    pub fn write_camera_axis(&mut self, axis: usize, value: i32, world: &mut WorldState) {
        if axis > 1 {
            return;
        }
        let vp = if self.last_viewport[axis] > 0 {
            self.last_viewport[axis] as i32
        } else if axis == 0 {
            320
        } else {
            240
        };
        let tile = self.tile_px as i32;
        let map_px = if axis == 0 {
            (self.width as i32).saturating_mul(tile)
        } else {
            (self.height as i32).saturating_mul(tile)
        };
        let clamped = if self.loop_axes[axis] {
            if axis == 0 {
                // Native `Game.exe` `0x44198c..0x4419c5`: `[-vp/2 + 1 ..= map_px - vp/2]`.
                let min_x = -(vp / 2) + 1;
                let max_x = map_px.saturating_sub(vp / 2);
                if min_x <= max_x {
                    value.clamp(min_x, max_x)
                } else {
                    value
                }
            } else {
                // Native `Game.exe` `0x441ae9..0x441b25`: `[-vp/2 - 1 ..= map_px - vp/2 + 1]`.
                let min_y = -(vp / 2) - 1;
                let max_y = map_px.saturating_sub(vp / 2) + 1;
                if min_y <= max_y {
                    value.clamp(min_y, max_y)
                } else {
                    value
                }
            }
        } else {
            let (lo, hi) =
                Self::zoomed_camera_axis_bounds(map_px, vp, self.last_scene_zoom(), axis);
            value.clamp(lo, hi)
        };
        self.camera.position[axis] = clamped;
        self.camera.scroll_target = None;
        self.sys_camera_override_mask |= 1u8 << axis;
        if (self.camera.lock_mask & (1 << axis)) != 0 {
            let mut base = self.camera.locked_base.unwrap_or([
                self.camera.position[0].saturating_sub(self.camera.scroll_offset[0]),
                self.camera.position[1].saturating_sub(self.camera.scroll_offset[1]),
            ]);
            base[axis] = clamped.saturating_sub(self.camera.scroll_offset[axis]);
            self.camera.locked_base = Some(base);
        }
        world.systems.set_number(104 + axis as i32, clamped);
    }

    /// Writes a character/event graphic filename from `9_100_000..=9_199_999` field `9`
    /// (`StringVarAddress::ActorGraphic`, `Game.exe` `sub_43C920` `0x43d324..0x43d3f0` + `sub_47E790`).
    pub fn write_actor_graphic(&mut self, actor_id: i32, graphic: String, world: &mut WorldState) {
        let Some(actor) = self.actor_mut(actor_id) else {
            return;
        };
        actor.graphic = graphic.clone();
        actor.tile_id = -1;
        self.sync_actor_graphic_to_party(actor_id, &graphic);
        if actor_id == PLAYER_ACTOR_ID {
            let _ = world.systems.set_string(10, graphic.clone());
        }
        world.actor_graphics.insert(actor_id, graphic);
    }

    /// Applies any pending script writes queued on `world` (`Sys[104..=105]` camera axes and
    /// `9_100_000..=9_199_999` field-9 `ActorGraphic` mutations) immediately onto this scene.
    pub fn apply_pending_world_writes(&mut self, world: &mut WorldState) {
        if world.dirty_camera_sys_vars != 0 {
            let mask = std::mem::take(&mut world.dirty_camera_sys_vars);
            if (mask & 1) != 0 {
                let x = world.systems.number(104);
                self.write_camera_axis(0, x, world);
            }
            if (mask & 2) != 0 {
                let y = world.systems.number(105);
                self.write_camera_axis(1, y, world);
            }
        }
        if !world.pending_actor_graphic_writes.is_empty() {
            let pending = std::mem::take(&mut world.pending_actor_graphic_writes);
            for (actor_id, graphic) in pending {
                self.write_actor_graphic(actor_id, graphic, world);
            }
        }
    }

    /// Builds the `GamePro.exe` `0x9d034b..0x9d0649` `9_100_000..=9_199_999` (`ActorProp`) 9-field array:
    /// `[0]=x_tile, [1]=y_tile, [2]=x_half, [3]=y_half, [4]=height, [5]=shadow_graphic, [6]=direction, [7]=offset_x, [8]=offset_y`.
    /// (Fields `5..=8` differ from `124 0x1000` [`Self::query_actor`] where `5=dir, 6=scrX, 7=scrY, 8=opacity`.)
    pub fn actor_prop_array(&self, actor_id: i32) -> [i32; 9] {
        let Some(actor) = self.actor(actor_id) else {
            return [0; 9];
        };
        [
            self.query_actor(actor_id, 0).unwrap_or(0),
            self.query_actor(actor_id, 1).unwrap_or(0),
            self.query_actor(actor_id, 2).unwrap_or(0),
            self.query_actor(actor_id, 3).unwrap_or(0),
            actor.height_offset,
            i32::from(actor.shadow_graphic),
            i32::from(actor.direction),
            actor.offset_x,
            actor.offset_y,
        ]
    }

    /// Writes a writable `9_100_000..=9_199_999` (`ActorProp`) numeric field (`0x9ce166..0x9ce310`)
    /// onto `actor_id` and immediately refreshes `world.actor_props`.
    pub fn write_actor_prop(
        &mut self,
        actor_id: i32,
        field: u8,
        value: i32,
        world: &mut WorldState,
    ) {
        let tile_px = self.tile_px;
        let Some(actor) = self.actor_mut(actor_id) else {
            return;
        };
        match field {
            0 => {
                actor.position[0] = value.saturating_mul(2);
                actor.render_quarters = half_to_quarters(actor.position, tile_px);
                actor.step = None;
                actor.jump = None;
            }
            1 => {
                actor.position[1] = value.saturating_mul(2);
                actor.render_quarters = half_to_quarters(actor.position, tile_px);
                actor.step = None;
                actor.jump = None;
            }
            2 => {
                actor.position[0] = value;
                actor.render_quarters = half_to_quarters(actor.position, tile_px);
                actor.step = None;
                actor.jump = None;
            }
            3 => {
                actor.position[1] = value;
                actor.render_quarters = half_to_quarters(actor.position, tile_px);
                actor.step = None;
                actor.jump = None;
            }
            4 => {
                actor.height_offset = value;
                actor.height_tween = None;
            }
            5 => {
                let clamped = value.clamp(0, 255) as u8;
                actor.shadow_graphic = clamped;
                if actor_id == PLAYER_ACTOR_ID {
                    world.systems.set_number(36, value);
                    self.player_shadow_row = if value < 0 { None } else { Some(clamped) };
                } else if (-7..=-3).contains(&actor_id) {
                    let slot_idx = (-3 - actor_id) as usize;
                    let sys_idx = 87 + (-3 - actor_id);
                    world.systems.set_number(sys_idx, value);
                    self.follower_shadow_rows[slot_idx] = if value == -1 {
                        self.player_shadow_row
                    } else if value <= -2 {
                        None
                    } else {
                        Some(clamped)
                    };
                }
            }
            6 => {
                if (1..=9).contains(&value) && value != 5 {
                    actor.direction = value as i16;
                }
            }
            7 => {
                actor.offset_x = value;
                actor.offset_x_tween = None;
            }
            8 => {
                actor.offset_y = value;
            }
            _ => return,
        }
        let props = self.actor_prop_array(actor_id);
        world.actor_props.insert(actor_id, props);
    }

    /// Synchronizes live actor coordinates, shadow graphic IDs, directions, pixel offsets, and graphic
    /// names into `world.actor_props` and `world.actor_graphics` for `9_100_000..=9_199_999` reads,
    /// plus `Sys[35]` (player currently stepping/jumping).
    pub fn sync_actor_props_to_world(&self, world: &mut WorldState) {
        world.systems.set_number(
            35,
            i32::from(self.player.step.is_some() || self.player.jump.is_some()),
        );
        // SysS[10] (`主人公 キャラ画像名`): keep active player character graphic synced live.
        let _ = world.systems.set_string(10, self.player.graphic.clone());
        world.actor_props.clear();
        world.actor_graphics.clear();
        world.actor_names.clear();
        let mut record = |id: i32, graphic: &str| {
            world.actor_props.insert(id, self.actor_prop_array(id));
            world.actor_graphics.insert(id, graphic.to_owned());
        };
        record(PLAYER_ACTOR_ID, &self.player.graphic);
        for (&fid, follower) in &self.party_followers {
            record(fid, &follower.graphic);
        }
        for (&ev_id, rt) in &self.events {
            record(ev_id as i32, &rt.actor.graphic);
            world
                .actor_names
                .insert(ev_id, rt.event.name.as_str().to_owned());
        }
    }

    /// Emits all visible map tile quadrants and actors as GPU-ready [`DrawQuad`]s via
    /// [`crate::tile_actor::emit_map_scene_quads`], respecting WOLF 2.x (16-slot) vs 3.x (32-slot).
    /// Emits pure-data GPU [`DrawQuad`]s for this map scene (unzoomed viewport culling).
    pub fn emit_draw_quads(
        &self,
        viewport: [u32; 2],
        dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<Vec<DrawQuad>, SceneError> {
        self.emit_draw_quads_with_zoom(viewport, None, dimensions)
    }

    /// Emits pure-data GPU [`DrawQuad`]s for this map scene, expanding tile culling bounds when
    /// `scene_zoom` is active (`scale_percent < 100.0`) so zoomed-out terrain never clips to the
    /// unzoomed viewport rectangle (and emitting zero map quads when `scale_percent <= 0.0`).
    pub fn emit_draw_quads_with_zoom(
        &self,
        viewport: [u32; 2],
        scene_zoom: Option<SceneZoom>,
        mut dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<Vec<DrawQuad>, SceneError> {
        if scene_zoom.is_some_and(|z| z.scale_percent <= 0.0) {
            return Ok(Vec::new());
        }
        let mut quads = Vec::new();
        self.parallax
            .emit_quads(viewport, self.camera.position, &mut dimensions, &mut quads);
        let tiles = self.tiles.as_deref().unwrap_or(&[]);
        let images: Vec<String> = self
            .tileset
            .images
            .iter()
            .map(|s| s.as_str().to_owned())
            .collect();
        let mut actors = Vec::with_capacity(self.events.len() + self.party_followers.len() + 1);
        let apply_y_offsets = |input: &mut MapActorRenderInput, sys49: i32, sys34: i32| {
            // `Sys[34]` applies only to non-tile character sprites (`tile_id < 0`).
            let char_off = if input.tile_id < 0 { sys34 } else { 0 };
            input.offset_pixels[1] = input.offset_pixels[1]
                .saturating_add(sys49)
                .saturating_add(char_off);
        };
        if let Some(mut p) = self.player.to_render_input(self.tile_px) {
            apply_y_offsets(&mut p, self.chara_y_offset, self.sys_char_y_offset);
            actors.push(p);
        }
        for follower in self.party_followers.values() {
            if let Some(mut f) = follower.to_render_input(self.tile_px) {
                // `GamePro.exe` `0x4c07d0..0x4c12c3`: party followers share Player's render bucket
                // (follower `ActorState::through = true` is collision pass-through only).
                f.through = self.player.through;
                f.above_player = follower.above_player || self.player.above_player;
                apply_y_offsets(&mut f, self.chara_y_offset, self.sys_char_y_offset);
                actors.push(f);
            }
        }
        for rt in self.events.values() {
            if let Some(mut a) = rt.actor.to_render_input(self.tile_px) {
                apply_y_offsets(&mut a, self.chara_y_offset, self.sys_char_y_offset);
                actors.push(a);
            }
        }
        let input = MapViewportInput {
            viewport,
            camera: self.camera.position,
            map_size: [self.width, self.height],
            layers: if tiles.is_empty() { 0 } else { self.layers },
            loop_axes: self.loop_axes,
            tile_px: self.tile_px,
            tiles,
            tileset_images: &images,
            tileset_flags: &self.tileset.flags,
            tileset_slots: self.tileset.slot_count(),
            tick: self.tick,
            directions: self.directions,
            patterns: self.patterns,
            actors: &actors,
            scene_zoom,
            map_masked: self.map_masked,
        };
        quads.extend(emit_map_scene_quads(&input, &mut dimensions)?);
        if self.shadows_enabled && !self.shadow_paths.is_empty() {
            let mut shadow_idx = 0_i32;
            self.emit_actor_shadow_quad(
                &mut quads,
                &self.player,
                false,
                shadow_idx,
                &mut dimensions,
            );
            shadow_idx += 1;
            for follower in self.party_followers.values() {
                self.emit_actor_shadow_quad(
                    &mut quads,
                    follower,
                    true,
                    shadow_idx,
                    &mut dimensions,
                );
                shadow_idx += 1;
            }
            for rt in self.events.values() {
                self.emit_actor_shadow_quad(
                    &mut quads,
                    &rt.actor,
                    false,
                    shadow_idx,
                    &mut dimensions,
                );
                shadow_idx += 1;
            }
        }
        self.fog
            .emit_quads(viewport, self.camera.position, &mut dimensions, &mut quads);
        Ok(quads)
    }

    fn emit_actor_shadow_quad(
        &self,
        quads: &mut Vec<DrawQuad>,
        actor: &ActorState,
        is_follower: bool,
        shadow_idx: i32,
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) {
        if actor.erased || (actor.id >= 0 && actor.active_page.is_none()) {
            return;
        }
        if actor.graphic.is_empty() && actor.tile_id < 0 {
            return;
        }
        let opacity = actor.effective_opacity();
        if opacity == 0 {
            return;
        }
        // Native WOLF (`sub_9B6490` `0x9b701a` / `sub_9DF5F0`):
        // - Player uses `Sys[36]` (0-based `SysDB[9]` row; `< 0` = no shadow).
        // - Followers `-3..=-7` use `Sys[87..=91]` (`-1` inherits player, `<= -2` = none, `>= 0` = 0-based row).
        // - Map events pass `.mps` `page.shadow_graphic` directly as 0-based `SysDB[9][v]` (`0xFF` = none;
        //   when `SysDB[9][0]` is empty `""`, row `0` naturally resolves to no shadow).
        let shadow_row = if actor.id == PLAYER_ACTOR_ID {
            self.player_shadow_row
        } else if (-7..=-3).contains(&actor.id) {
            self.follower_shadow_rows[(-3 - actor.id) as usize]
        } else if actor.shadow_graphic == u8::MAX {
            None
        } else {
            Some(actor.shadow_graphic)
        };
        let Some(shadow_row) = shadow_row else {
            return;
        };
        let Some(path) = self.shadow_paths.get(&shadow_row) else {
            return;
        };
        let Ok([sw, sh]) = dimensions(path) else {
            return;
        };
        if sw == 0 || sh == 0 {
            return;
        }
        // IDA `sub_9B6490` (`0x9b701a..0x9b7197`) & `sub_9B1FE0`:
        // Every `SysDB[9]` shadow image is a character spritesheet sliced into `(cols, 4)`, where
        // `cols = patterns * (if is_8dir { 2 } else { 1 })` and bottom-center pivot is `(cell_w/2, cell_h)`.
        let patterns = u32::from(self.patterns.max(1));
        let is_8dir = self.directions == 8;
        let cols = if is_8dir { patterns * 2 } else { patterns };
        let cell_w = sw / cols;
        let cell_h = sh / 4;
        if cell_w == 0 || cell_h == 0 {
            return;
        }
        let pat = actor.frame.rem_euclid(patterns as i16) as u32;
        let (col, row) = if is_8dir && matches!(actor.direction, 1 | 3 | 7 | 9) {
            let r = match actor.direction {
                1 => 0u32,
                3 => 1,
                7 => 2,
                _ => 3,
            };
            (patterns + pat, r)
        } else {
            let r = match actor.direction {
                1..=3 => 0u32,
                4 => 1,
                6 => 2,
                _ => 3,
            };
            (pat, r)
        };
        let uv = UvRect {
            u_min: (col as f32) / (cols as f32),
            u_max: ((col + 1) as f32) / (cols as f32),
            v_min: (row as f32) / 4.0,
            v_max: ((row + 1) as f32) / 4.0,
        };
        let tile = self.tile_px as i32;
        let lift = actor
            .jump_offset_pixels(self.tile_px)
            .saturating_add(actor.height_offset)
            .max(0);
        // IDA `sub_9B34F0` (`0x9b38bc..0x9b39f0`): bottom-center aligned to ground feet `(cx, fy)`
        // with jump/height lift shrink (`shrink_x = min(4*half_w/5, lift/4)`, `shrink_y = min(half_w/2, lift/8)`).
        let half_w = (cell_w as f32) * 0.5;
        let shrink_x = (half_w * 0.8).min((lift as f32) * 0.25);
        let shrink_y = (half_w * 0.5).min((lift as f32) * 0.125);
        let w = ((cell_w as f32) - shrink_x * 2.0).max(1.0);
        let h = ((cell_h as f32) - shrink_y * 2.0).max(1.0);
        let raw_cx = actor.render_quarters[0] / 4 + tile / 2 - self.camera.position[0];
        let raw_fy = actor.render_quarters[1] / 4 + tile - self.camera.position[1];
        let wrapped_cx = self.wrap_loop_screen_coord(0, raw_cx);
        let wrapped_fy = self.wrap_loop_screen_coord(1, raw_fy);
        let cx = (wrapped_cx + actor.offset_x) as f32;
        let fy =
            (wrapped_fy + actor.offset_y + self.chara_y_offset + self.sys_char_y_offset) as f32;
        let x = cx - half_w + shrink_x;
        let y = fy - (cell_h as f32) + shrink_y;
        let depth_y = self.wrap_loop_screen_coord(
            1,
            actor.position[1] * tile / 2 + tile - self.camera.position[1],
        );
        let sub_order = -1000_i32 + shadow_idx;
        let above = if is_follower {
            actor.above_player || self.player.above_player
        } else {
            actor.above_player
        };
        let through = if is_follower {
            self.player.through
        } else {
            actor.through
        };
        let layer = if above {
            RenderLayer::MapActorAbove { depth_y, sub_order }
        } else if through {
            RenderLayer::MapActorBelow { depth_y, sub_order }
        } else {
            RenderLayer::MapInterleaved { depth_y, sub_order }
        };
        quads.push(DrawQuad {
            layer,
            texture: TextureRef::ImagePath(path.clone()),
            uv,
            geometry: QuadGeometry::Rect {
                x,
                y,
                width: w,
                height: h,
            },
            rotation: 0.0,
            opacity,
            rgb_tint: [100, 100, 100],
            blend: BlendMode::Normal,
            masked: actor.masked,
        });
    }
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

fn half_to_quarters(pos_half: [i32; 2], tile_px: u32) -> [i32; 2] {
    // 1 tile = 2 half-tiles = 4 * tile_px quarters => 1 half-tile = 2 * tile_px quarters.
    let scale = (tile_px as i32) * 2;
    [
        pos_half[0].saturating_mul(scale),
        pos_half[1].saturating_mul(scale),
    ]
}

/// Decodes `.mps` `page.graphic.direction` (`native_scene.rs:292-298`), which already stores
/// WOLF numpad directions (`1,2,3,4,6,7,8,9`; defaults to `2` = down if zero/invalid).
fn decode_page_direction(raw: u8) -> i16 {
    match raw {
        1..=4 | 6..=9 => i16::from(raw),
        _ => 2,
    }
}

fn decode_page_blend(render_mode: u8) -> BlendMode {
    match render_mode {
        1 => BlendMode::Add,
        2 => BlendMode::Sub,
        3 => BlendMode::Multiply,
        _ => BlendMode::Normal,
    }
}

fn normalize_party_graphic(raw: &str) -> String {
    let mut s = raw.to_owned();
    while s.contains("\\\\") {
        s = s.replace("\\\\", "\\");
    }
    s
}

fn eq_party_graphic(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return a == b;
    }
    let norm = |s: &str| {
        normalize_party_graphic(s)
            .replace('\\', "/")
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

fn direction_delta(direction: i16) -> [i32; 2] {
    match direction {
        1 => [-1, 1],
        2 => [0, 1],
        3 => [1, 1],
        4 => [-1, 0],
        6 => [1, 0],
        7 => [-1, -1],
        8 => [0, -1],
        9 => [1, -1],
        _ => [0, 0],
    }
}

fn reverse_direction(direction: i16) -> i16 {
    match direction {
        1..=9 if direction != 5 => 10 - direction,
        other => other,
    }
}

/// Maps a diagonal direction (`1`/`3`/`7`/`9`) onto a cardinal facing when `directions != 8`
/// (IDA `9F2E30`/`9F2E70`/`9F2EB0`/`9F2EF0`), preventing invalid diagonal facing on 4-dir sheets.
fn map_facing_direction(directions: u8, direction: i16, old: i16) -> i16 {
    if directions == 8 {
        return direction;
    }
    match direction {
        1 => {
            if old == 6 {
                4
            } else {
                2
            }
        }
        3 => {
            if old == 4 {
                6
            } else {
                2
            }
        }
        7 => {
            if old == 6 {
                4
            } else {
                8
            }
        }
        9 => {
            if old == 4 {
                6
            } else {
                8
            }
        }
        other => other,
    }
}

fn approach_direction(from: [i32; 2], to: [i32; 2]) -> i16 {
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    if dx == 0 && dy == 0 {
        return 0;
    }
    if dx.abs() >= dy.abs() {
        if dx > 0 { 6 } else { 4 }
    } else if dy > 0 {
        2
    } else {
        8
    }
}

fn approach_direction_with_dirs(from: [i32; 2], to: [i32; 2], directions: u8) -> i16 {
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    if dx == 0 && dy == 0 {
        return 0;
    }
    if directions == 8 && dx != 0 && dy != 0 {
        match (dx > 0, dy > 0) {
            (false, true) => 1,
            (true, true) => 3,
            (false, false) => 7,
            (true, false) => 9,
        }
    } else {
        approach_direction(from, to)
    }
}

fn desired_player_direction(input: &InputState, policy: InputPolicy, directions: u8) -> i16 {
    let sim = policy.simulated_buttons & 0xF0;
    if sim != 0 {
        // `125` simulated directional buttons honor `player_mask` gates (`op=126`), matching native
        // WOLF so WASD->`125` plugins cannot walk through modal `BanInput` popups (`いつか見た夢` P0).
        // Native WOLF selector layout (`host.rs:152`): `[2]=Up(8), [3]=Down(2), [4]=Left(4), [5]=Right(6)`.
        let phys_up = (input.logical.directions[2] != 0
            || matches!(input.logical.directions[0], 7..=9)
            || matches!(input.logical.directions[1], 7..=9))
            && policy.player_allows_direction(8);
        let phys_down = (input.logical.directions[3] != 0
            || matches!(input.logical.directions[0], 1..=3)
            || matches!(input.logical.directions[1], 1..=3))
            && policy.player_allows_direction(2);
        let phys_left = (input.logical.directions[4] != 0
            || matches!(input.logical.directions[0], 1 | 4 | 7)
            || matches!(input.logical.directions[1], 1 | 4 | 7))
            && policy.player_allows_direction(4);
        let phys_right = (input.logical.directions[5] != 0
            || matches!(input.logical.directions[0], 3 | 6 | 9)
            || matches!(input.logical.directions[1], 3 | 6 | 9))
            && policy.player_allows_direction(6);
        let down = ((sim & 0x10) != 0 && policy.player_allows_direction(2)) || phys_down;
        let left = ((sim & 0x20) != 0 && policy.player_allows_direction(4)) || phys_left;
        let right = ((sim & 0x40) != 0 && policy.player_allows_direction(6)) || phys_right;
        let up = ((sim & 0x80) != 0 && policy.player_allows_direction(8)) || phys_up;
        let dx = i32::from(right) - i32::from(left);
        let dy = i32::from(down) - i32::from(up);
        return if directions == 8 {
            match (dx, dy) {
                (-1, 1) => 1,
                (0, 1) => 2,
                (1, 1) => 3,
                (-1, 0) => 4,
                (1, 0) => 6,
                (-1, -1) => 7,
                (0, -1) => 8,
                (1, -1) => 9,
                _ => 0,
            }
        } else if dy > 0 {
            2
        } else if dy < 0 {
            8
        } else if dx < 0 {
            4
        } else if dx > 0 {
            6
        } else {
            0
        };
    }

    // Selector 0 = 4-way (`directions[0]`), Selector 1 = 8-way (`directions[1]`)
    let raw = if directions == 8 {
        if input.logical.directions[1] != 0 {
            input.logical.directions[1]
        } else {
            input.logical.directions[0]
        }
    } else {
        input.logical.directions[0]
    };
    if (1..=9).contains(&raw) && raw != 5 {
        return if policy.player_allows_direction(raw) {
            raw as i16
        } else {
            0
        };
    }
    // Fallback to cardinal up/down/left/right logical channels (`2..=5`: Up/Down/Left/Right)
    let up = input.logical.directions[2] != 0;
    let down = input.logical.directions[3] != 0;
    let left = input.logical.directions[4] != 0;
    let right = input.logical.directions[5] != 0;
    let dx = i32::from(right) - i32::from(left);
    let dy = i32::from(down) - i32::from(up);
    let dir = if directions == 8 {
        match (dx, dy) {
            (-1, 1) => 1,
            (0, 1) => 2,
            (1, 1) => 3,
            (-1, 0) => 4,
            (1, 0) => 6,
            (-1, -1) => 7,
            (0, -1) => 8,
            (1, -1) => 9,
            _ => 0,
        }
    } else if dy > 0 {
        2
    } else if dy < 0 {
        8
    } else if dx < 0 {
        4
    } else if dx > 0 {
        6
    } else {
        0
    };
    if dir != 0 && policy.player_allows_direction(i32::from(dir)) {
        dir
    } else {
        0
    }
}

fn anim_period_ticks(anim_speed: u8) -> i32 {
    match anim_speed {
        0 => 32,
        1 => 20,
        2 => 12,
        3 => 8,
        4 => 5,
        _ => 3,
    }
}

/// Advances an actor's walk animation pattern frame (`sub_9D7120` `0x9D73BA`, `Game.dat cfg[34]`):
/// `cyclic == false`: ping-pong (`[0,1,2,1]` for 3-pat, `[0,1,2,3,4,3,2,1]` for 5-pat);
/// `cyclic == true`: cyclic (`(frame + 1) % patterns`).
fn pixel_delta_facing_direction(dx: i32, dy: i32, dirs: u8, fallback: i16) -> i16 {
    if dx == 0 && dy == 0 {
        return fallback;
    }
    // IDA `sub_9DAE10`: atan2(dx, -dy) in tenths of a degree mapped to 8 octants (`0..=8`).
    let deg10 =
        (f64::from(dx).atan2(f64::from(-dy)) / std::f64::consts::PI * 1800.0 + 3600.0) as i32;
    let octant = (deg10.rem_euclid(3600) + 225) / 450;
    if dirs == 8 {
        match octant {
            0 | 8 => 8,
            1 => 9,
            2 => 6,
            3 => 3,
            4 => 2,
            5 => 1,
            6 => 4,
            7 => 7,
            _ => fallback,
        }
    } else {
        match octant {
            0 | 1 | 7 | 8 => 8,
            2 => 6,
            3..=5 => 2,
            6 => 4,
            _ => fallback,
        }
    }
}

fn advance_walk_frame(actor: &mut ActorState, patterns: i16, cyclic: bool) {
    let patterns = patterns.max(1);
    if patterns <= 1 {
        actor.frame = 0;
        actor.anim_reverse = false;
        return;
    }
    if cyclic {
        actor.anim_reverse = false;
        actor.frame = (actor.frame + 1).rem_euclid(patterns);
    } else {
        let mut next = if actor.anim_reverse {
            actor.frame - 1
        } else {
            actor.frame + 1
        };
        if next >= patterns {
            actor.anim_reverse = true;
            next = (patterns - 2).max(0);
        } else if next < 0 {
            actor.anim_reverse = false;
            next = 1.min(patterns - 1);
        }
        actor.frame = next;
    }
}

fn retire_completed_route_if_idle(actor: &mut ActorState) {
    if actor.step.is_none()
        && actor.jump.is_none()
        && let Some(r) = &actor.route
        && !r.repeat
        && r.wait_frames == 0
        && r.path_goal.is_none()
        && r.cursor >= r.commands.len()
    {
        let was_forced = r.forced;
        actor.route = if was_forced {
            actor.page_route.clone()
        } else {
            None
        };
    }
}

fn auto_move_cooldown(freq: u8) -> i32 {
    // IDA WOLF `route.rs:633`: `frequency == 0` is fastest (continuous, 0 wait), scaling as `freq^2 * 20`.
    i32::from(freq.min(6)).pow(2) * 20
}

/// Binds caller-scoped route command operands at `201` (`SetMoveRoute`) install time
/// (`A05B08..A05C27`, `wolf-rs` `route_host.rs:5-33`):
/// - Relocates target-event self variables (`1_100_000..1_200_000`) to absolute map-event
///   slots (`1_000_000 + target*10 + slot`) when `target >= 0`.
/// - Captures common-self (`1_600_000..1_700_000`), system (`9_000_000+`), and database
///   inputs from the caller's `ctx`, while leaving globals (`2_000_000..3_000_000`) and
///   absolute map-event variables (`1_000_000..1_100_000`) live for step-time resolution.
fn bind_route_commands(
    routes: &[RouteCommand],
    target: i32,
    world: &WorldState,
    ctx: VarContext,
) -> Vec<RouteCommand> {
    let mut out = routes.to_vec();
    for command in &mut out {
        for (index, arg) in command.args.iter_mut().enumerate() {
            if index == 0 && matches!(command.opcode, 28 | 55) {
                if (1_100_000..1_200_000).contains(arg) && target >= 0 {
                    *arg = arg
                        .wrapping_sub(100_000)
                        .wrapping_add(target.wrapping_mul(10));
                }
                continue;
            }
            if (1_100_000..1_200_000).contains(arg) {
                if target >= 0 {
                    *arg = arg
                        .wrapping_sub(100_000)
                        .wrapping_add(target.wrapping_mul(10));
                }
            } else if *arg >= 1_000_000
                && !(1_000_000..1_100_000).contains(arg)
                && !(2_000_000..3_000_000).contains(arg)
                && let Ok(v) = world.resolve_operand(*arg, ctx)
            {
                *arg = v;
            }
        }
    }
    out
}

fn literal_tile_number(number: i32, slots: i32) -> Result<i32, SceneError> {
    // AF3D31..AF3EA0 generalized cleanly for both 16-slot (2.x) and 32-slot (3.x) tilesets.
    let min_neg = -(slots + 2);
    match number {
        0..=7 => Ok(number),
        n if (min_neg..=-11).contains(&n) => Ok(-3 - n),
        n if n >= 8 => Ok(n.wrapping_add(slots - 8)),
        other => Err(SceneError::InvalidCommand {
            opcode: 242,
            reason: format!("invalid literal tile identifier {other}"),
        }),
    }
}

fn autotile_shape(n: [bool; 9]) -> i32 {
    fn quarter(vertical: bool, horizontal: bool, diagonal: bool) -> i32 {
        match (vertical, horizontal, diagonal) {
            (true, true, true) => 4,
            (true, true, false) => 3,
            (true, false, _) => 1,
            (false, true, _) => 2,
            (false, false, _) => 0,
        }
    }
    quarter(n[1], n[3], n[0]) * 1000
        + quarter(n[1], n[5], n[2]) * 100
        + quarter(n[7], n[3], n[6]) * 10
        + quarter(n[7], n[5], n[8])
}

fn axis_dist(a: i32, b: i32, limit: i32, loops: bool) -> i64 {
    let n = i64::from((a - b).abs());
    if loops && limit > 0 {
        n.min(i64::from(limit) - n)
    } else {
        n
    }
}

#[derive(Clone, Copy)]
struct OpenNode {
    pos: [i32; 2],
    priority: i64,
}

fn heap_push(heap: &mut Vec<OpenNode>, node: OpenNode) {
    let mut hole = heap.len();
    heap.push(node);
    while hole > 0 {
        let parent = (hole - 1) / 2;
        if heap[parent].priority <= node.priority {
            break;
        }
        heap[hole] = heap[parent];
        hole = parent;
    }
    heap[hole] = node;
}

fn heap_pop(heap: &mut Vec<OpenNode>) -> Option<OpenNode> {
    let root = *heap.first()?;
    let last = heap.pop().unwrap();
    if heap.is_empty() {
        return Some(root);
    }
    let mut hole = 0;
    while hole * 2 + 1 < heap.len() {
        let left = hole * 2 + 1;
        let right = left + 1;
        let child = if right < heap.len() && heap[right].priority <= heap[left].priority {
            right
        } else {
            left
        };
        heap[hole] = heap[child];
        hole = child;
    }
    while hole > 0 {
        let parent = (hole - 1) / 2;
        if heap[parent].priority <= last.priority {
            break;
        }
        heap[hole] = heap[parent];
        hole = parent;
    }
    heap[hole] = last;
    Some(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wolf_data::{
        PageCondition, PageConditions, PageGraphic, PageMovement, Span, TextEncoding, WolfString,
    };

    fn ws(s: &str) -> WolfString {
        WolfString {
            span: Span::new(0, 0),
            raw: s.as_bytes().to_vec(),
            text: s.to_owned(),
            encoding: TextEncoding::Utf8,
        }
    }

    fn make_tileset(slots: usize) -> TileSet {
        let mut images = vec![ws("MapChip/base.png")];
        for i in 1..slots {
            images.push(ws(&format!("MapChip/auto_{i}.png")));
        }
        TileSet {
            span: Span::new(0, 0),
            name: ws("TestSet"),
            images,
            tags: vec![0; 512],
            flags_marker: 0,
            flags: vec![0; 512],
        }
    }

    fn make_page(trigger: u8, cond_op: u8, cond_var: i32, cond_val: i32, dir: u8) -> Page {
        let mut conds = [PageCondition {
            op: 0,
            var: 0,
            value: 0,
        }; 4];
        conds[0] = PageCondition {
            op: cond_op,
            var: cond_var,
            value: cond_val,
        };
        Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: ws("CharaChip/npc.png"),
                direction: dir,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions {
                trigger,
                conditions: conds,
                raw: vec![0; 37],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0x01,
            route_flags: 0,
            routes: vec![],
            commands: vec![],
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        }
    }

    fn sample_map(w: u32, h: u32, layers: u32, events: Vec<MapEvent>) -> Map {
        Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("TestMap"),
            tileset: 0,
            width: w,
            height: h,
            unknown: None,
            layers,
            tiles: Some(vec![0; (layers * w * h) as usize]),
            tiles_span: Span::new(0, 0),
            events,
        }
    }

    #[test]
    fn passability_respects_16_and_32_slots_directional_star_and_counter() {
        let world = WorldState::new();

        // WOLF 2.x 16-slot tileset: base tile 1 is at slot index 17
        let mut ts2 = make_tileset(WOLF2_TILESET_SLOTS);
        ts2.flags[17] = 0x0F; // blocked base tile 1
        ts2.flags[18] = 0x200; // star pass-through on base tile 2
        ts2.flags[19] = 0x80; // counter tile on base tile 3

        let mut map = sample_map(4, 4, 2, vec![]);
        // Layer 0 tile (1, 1) = base tile 1 (blocked); Layer 1 tile (1, 1) = base tile 2 (star)
        map.tiles.as_mut().unwrap()[5] = 1;
        map.tiles.as_mut().unwrap()[21] = 2;
        // Layer 0 tile (2, 1) = counter tile 3
        map.tiles.as_mut().unwrap()[(2 * 4) + 1] = 3;

        let scene = MapScene::load(0, &map, ts2, None, [0, 1], &world).unwrap();
        // Star on layer 1 defers to layer 0's blocked tile -> impassable
        assert!(!scene.passable_direction(2, 2, false, 0, 2));
        // Empty layer 0 tile (0, 1) is passable
        assert!(scene.passable_direction(0, 2, false, 0, 2));
        // Quadrant-blocked 0x20 tile check: `8=TL, 4=TR, 2=BL, 1=BR` indexed by `(sample_x%2, sample_y%2)`
        // where `sample_y = y2 + 1` selects `ty = sample_y / 2`.
        let mut ts_q = make_tileset(WOLF2_TILESET_SLOTS);
        ts_q.flags[17] = 0x20 | 0x04; // Top-Right quadrant (`sample_x%2=1, sample_y%2=0`) blocked
        let mut map_q = sample_map(4, 4, 1, vec![]);
        map_q.tiles.as_mut().unwrap()[5] = 1;
        let scene_q = MapScene::load(0, &map_q, ts_q, None, [0, 0], &world).unwrap();
        assert!(!scene_q.passable_direction(2, 1, true, 0, 1)); // sample_x=3 (odd), sample_y=2 (even, top of ty=1) -> bit 4 blocked
        assert!(scene_q.passable_direction(2, 2, true, 0, 1)); // sample_y=3 (odd, bottom of ty=1) -> bits 2 & 1 clear -> passable!
        // Counter tile check
        assert!(scene.is_counter_tile(2, 1));
        assert!(!scene.is_counter_tile(0, 1));
    }

    #[test]
    fn tile_242_replaces_rectangle_and_recomputes_autotile_seams() {
        let world = WorldState::new();
        let ts3 = make_tileset(WOLF3_TILESET_SLOTS);
        let mut map = sample_map(4, 3, 2, vec![]);
        map.tiles = Some(vec![100_000; 24]);
        let mut scene = MapScene::load(0, &map, ts3, None, [0, 0], &world).unwrap();

        // Single isolated autotile (group 2 = tile number 1) -> 200_000
        scene.replace_tiles_rect(1, 1, 1, 1, 1, 1).unwrap();
        assert_eq!(scene.tile_word(0, 1, 1), Some(200_000));
        // Place neighbor right at (2, 1) -> seams update both cells
        scene.replace_tiles_rect(1, 2, 1, 1, 1, 1).unwrap();
        assert_eq!(scene.tile_word(0, 1, 1), Some(200_202));
        assert_eq!(scene.tile_word(0, 2, 1), Some(202_020));
        // Fill whole 4x3 map with group 2 -> all interior 204_444 (map edges count as connected)
        scene.replace_tiles_rect(1, 0, 0, 4, 3, 1).unwrap();
        assert!(
            scene.tiles.as_ref().unwrap()[..12]
                .iter()
                .all(|&w| w == 204_444)
        );
        // Carve center (1, 1) with base tile 0 (slot 32) -> (0,0) gets inner corner 204_443
        scene.replace_tiles_rect(1, 1, 1, 1, 1, 32).unwrap();
        assert_eq!(scene.tile_word(0, 1, 1), Some(0));
        assert_eq!(scene.tile_word(0, 0, 0), Some(204_443));
    }

    #[test]
    fn page_reselection_retention_counter_trigger_and_quad_emission() {
        let mut world = WorldState::new();
        let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
        ts.flags[33] = 0x80; // base tile 1 is a counter tile

        let p0 = make_page(0, 0, 0, 0, 2); // always active, down (WOLF numpad 2)
        let mut p1 = make_page(0, (2 << 4) | 1, 2_000_001, 5, 8); // V[1] == 5, up (WOLF numpad 8)
        p1.page_transfer = Some(0x01); // retain direction & frame from previous page!

        let ev = MapEvent {
            span: Span::new(0, 0),
            id: 7,
            name: ws("Shopkeeper"),
            x: 3,
            y: 1,
            pages: vec![p0, p1],
        };
        let mut map = sample_map(6, 4, 1, vec![ev]);
        // Put counter tile at (2, 1) between player (1, 1) facing right (6) and Shopkeeper (3, 1)
        map.tiles.as_mut().unwrap()[(2 * 4) + 1] = 1;

        let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();
        scene.player.direction = 6; // facing right toward counter (2,1) and event (3,1)
        assert_eq!(scene.actor(7).unwrap().active_page, Some(0));
        assert_eq!(scene.actor(7).unwrap().direction, 2);

        // Counter tile reach-over triggers event 7!
        let trig = scene.scan_decide_trigger().unwrap();
        assert_eq!(trig.event_id, 7);
        assert_eq!(trig.page_index, 0);

        // Set V[1] = 5 and reselect -> switches to page 1 while retaining direction 2!
        world.globals.set_number(1, 5);
        scene.reselect_all_pages(&world, true).unwrap();
        assert_eq!(scene.actor(7).unwrap().active_page, Some(1));
        assert_eq!(scene.actor(7).unwrap().direction, 2);

        // Emit pure GPU DrawQuads via tile_actor without CPU pixel blitting
        let quads = scene
            .emit_draw_quads([192, 128], |path| {
                if path.contains("base") {
                    Ok([256, 256])
                } else {
                    Ok([96, 128])
                }
            })
            .unwrap();
        assert!(!quads.is_empty());
    }

    #[test]
    fn route_201_jump_arc_camera_281_and_pathfinding() {
        let mut world = WorldState::new();
        let ts = make_tileset(WOLF3_TILESET_SLOTS);
        let map = sample_map(12, 10, 1, vec![]);
        let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();

        // Jump arc formula check (9F16E0)
        let jump = JumpState {
            total_ticks: 20,
            remaining_ticks: 10,
            from_quarters: [0, 0],
            to_quarters: [128, 0],
        };
        assert_eq!(jump.vertical_offset_pixels(32, 0), 60);

        // 201 route: step right + jump (1, 0) + SE 4
        let route_cmd = RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![PLAYER_ACTOR_ID],
            indent: 0,
            strings: vec![],
            terminator: 1,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags: 0x04, // wait bit
                routes: vec![
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 2, // right
                        args: vec![],
                    },
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 46, // SE row 4 (IDA WOLF route opcode 46)
                        args: vec![4],
                    },
                ],
            })),
            extension: None,
        };
        scene
            .execute_route_command(&route_cmd, &mut world, VarContext::default())
            .unwrap();
        assert!(!scene.wait_for_move_complete());

        let mut saw_se = false;
        for _ in 0..30 {
            let effects = scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
            if effects.contains(&SceneEffect::PlayRouteSe(4)) {
                saw_se = true;
            }
        }
        assert!(saw_se);
        assert!(scene.wait_for_move_complete());
        assert_eq!(scene.player.position, [6, 4]); // moved 1 full tile (+2 half-tiles) right

        // 281 camera lock + scroll
        let lock_cmd = RawCommand {
            span: Span::new(0, 0),
            opcode: 281,
            args: vec![4, 1, 0, 16],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        };
        scene
            .execute_camera_command(&lock_cmd, &world, VarContext::default())
            .unwrap();
        let before_x = scene.camera.position[0];
        scene.update_camera([320, 240]);
        scene.update_camera([320, 240]);
        assert_eq!(scene.camera.position[0], before_x + 32);

        // Bounded A* pathfinding finds clear 3-step path from tile (2,2) -> (5,2)
        let path = scene
            .find_path(PLAYER_ACTOR_ID, [4, 4], [5, 2], false, true, false)
            .unwrap();
        assert_eq!(path.len(), 3);
        assert_eq!(path.back(), Some(&[5, 2]));
    }

    #[test]
    fn game_config_flags_page_direction_and_base_tile_zero_passability() {
        let world = WorldState::new();
        // Configure Game.dat bytes:
        // [0]=32px, [1]=4 dirs, [7]=5 patterns (standing frame 2!),
        // [8]=0 (half-tile step_width=1), [36]=1 (collision checks only layer 0)
        let mut cfg_bytes = vec![0u8; 40];
        cfg_bytes[0] = 32;
        cfg_bytes[1] = 4;
        cfg_bytes[7] = 5;
        cfg_bytes[8] = 0; // half-tile mode!
        cfg_bytes[36] = 1; // collision layer limit = 1
        let cfg = GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: cfg_bytes,
            string_count: 8,
            title: ws("T"),
            decrypt_key_len: 0,
            font: ws(""),
            fallback_fonts: vec![],
            default_character_graphic: ws("CharaChip/p.png"),
            extra_strings: vec![],
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words: vec![0; 48],
            internal_offsets: [0, 0],
            opaque_tail: vec![],
            opaque_tail_span: Span::new(0, 0),
        };

        // Page with direction=4 (left), flags = 0x01 (step_anim) | 0x20 (half_height), NO 0x02 (walk_anim)
        let mut p = make_page(0, 0, 0, 0, 4);
        p.flags = 0x01 | 0x20;
        let ev = MapEvent {
            span: Span::new(0, 0),
            id: 1,
            name: ws("NPC"),
            x: 1,
            y: 1,
            pages: vec![p],
        };
        let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
        // Base tile 0 (word=0 -> slot 32) is passable (0); base tile 1 (word=1 -> slot 33) is blocked (0x0F).
        ts.flags[32] = 0;
        ts.flags[33] = 0x0F;

        let mut map = sample_map(4, 4, 2, vec![ev]);
        // Layer 0 tile (2,2) = base tile 1 (blocked); Layer 1 tile (2,2) = base tile 0 (word=0, opaque passable!)
        map.tiles.as_mut().unwrap()[2 * 4 + 2] = 1;
        map.tiles.as_mut().unwrap()[16 + 2 * 4 + 2] = 0;

        // With GameConfig (collision_layer_limit=1), layer 1 is ignored -> blocked by layer 0!
        let scene_cfg = MapScene::load(0, &map, ts.clone(), Some(&cfg), [0, 0], &world).unwrap();
        assert_eq!(scene_cfg.patterns, 5);
        assert_eq!(scene_cfg.player.frame, 2); // 5-pattern standing frame = 2
        assert_eq!(scene_cfg.player.step_width(), 1); // config[8] == 0 -> half-tile
        assert_eq!(scene_cfg.collision_layer_limit, 1);
        let npc = scene_cfg.actor(1).unwrap();
        assert_eq!(npc.direction, 4); // numpad left preserved (not remapped!)
        assert!(npc.step_anim); // 0x01 = stationary anim
        assert!(!npc.walk_anim); // 0x02 unset = no walk anim
        assert!(npc.half_height); // 0x20 = half_height
        assert_eq!(npc.step_width(), 1); // reset from config[8]
        assert!(!scene_cfg.passable_direction(4, 4, false, 0, 2));

        // Without config (collision_layer_limit=2), layer 1 base tile 0 (word=0, slot=32) does NOT defer down
        // to layer 0's blocked tile (only word=100_000 slot=0 defers down!) -> passable!
        let scene_two_layers = MapScene::load(0, &map, ts.clone(), None, [0, 0], &world).unwrap();
        assert_eq!(scene_two_layers.player.step_width(), 2); // default full-tile
        assert!(scene_two_layers.passable_direction(4, 4, false, 0, 2));

        // Replacing layer 1 tile (2,2) with autotile slot 0 (word=100_000 -> index=0) DOES defer down -> blocked!
        let mut map_transparent = map.clone();
        map_transparent.tiles.as_mut().unwrap()[16 + 2 * 4 + 2] = 100_000;
        let scene_trans = MapScene::load(0, &map_transparent, ts, None, [0, 0], &world).unwrap();
        assert!(!scene_trans.passable_direction(4, 4, false, 0, 2));
    }

    #[test]
    fn milestone2_chip_240_241_party_270_shake_280_camera_281_and_124_queries() {
        let mut world = WorldState::new();
        let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
        // Set terrain tag = 7 on base tile 0 (slot 32)
        ts.tags[32] = 7;
        // Set base tile 1 (slot 33) impassable
        ts.flags[33] = 0x0F;

        let ev = MapEvent {
            span: Span::new(0, 0),
            id: 5,
            name: ws("Guard"),
            x: 3,
            y: 2,
            pages: vec![make_page(0, 0, 0, 0, 2)],
        };
        let mut map = sample_map(8, 8, 2, vec![ev]);
        map.tiles.as_mut().unwrap()[2 * 8 + 4] = 1; // blocked base tile 1 at (4, 2)
        let mut scene = MapScene::load(7, &map, ts, None, [1, 1], &world).unwrap();
        let raw = |opcode: u32, args: Vec<i32>, strings: Vec<&str>| RawCommand {
            span: Span::new(0, 0),
            opcode,
            args,
            indent: 0,
            strings: strings.into_iter().map(ws).collect(),
            terminator: 0,
            movement: None,
            extension: None,
        };

        // 1. 240 Chip override (literal tile 9 -> 9 + (32 - 8) = slot 33) & 241 ChipSet pending swap
        scene
            .execute_chip_override_command(
                &raw(240, vec![9, 0x00, 0], vec![]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.tileset.flags[33] & 0x0F, 0); // now passable
        scene
            .execute_tileset_change_command(
                &raw(241, vec![3], vec![]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.pending_tileset_id, Some(3));

        // 2. 270 Party (mode 2 = replace, 1-based slots: slot 1 -> player, slot 2 -> follower -3)
        scene
            .execute_party_command(
                &raw(270, vec![2, 1], vec!["CharaChip/p1.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        scene
            .execute_party_command(
                &raw(270, vec![2, 2], vec!["CharaChip/p2.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/p1.png");
        assert_eq!(scene.actor(-3).unwrap().graphic, "CharaChip/p2.png");
        // 201 on absent event ID is a safe no-op
        let mut absent_201 = raw(201, vec![999, 0], vec![]);
        absent_201.movement = Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 0,
            routes: vec![],
        }));
        scene
            .execute_route_command(&absent_201, &mut world, VarContext::default())
            .unwrap();

        // 3. 280 MapEffect deterministic screen shake
        scene
            .execute_map_effect_command(
                &raw(280, vec![0, 3, 2, 6], vec![]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        let mut saw_nonzero_shake = false;
        for _ in 0..8 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
            if scene.screen_shake_offset() != [0.0, 0.0] {
                saw_nonzero_shake = true;
            }
        }
        assert!(saw_nonzero_shake);
        assert_eq!(scene.screen_shake_offset(), [0.0, 0.0]); // decayed to 0

        // 4. 281 packed camera lock/unlock modes (lock XY = 2, unlock = 3)
        scene
            .execute_camera_command(&raw(281, vec![0x02], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.camera.lock_mask, 3);
        scene
            .execute_camera_command(&raw(281, vec![0x03], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.camera.lock_mask, 0);

        // 5. IDA query_actor (0..=17) & sync_actor_props_to_world (9_180_000..9_180_009)
        assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 0).unwrap(), 1); // tile X
        assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 1).unwrap(), 1); // tile Y
        assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 8).unwrap(), 0); // shadow_graphic (sel 8)
        assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 26).unwrap(), 255); // opacity (sel 26)
        assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 9).unwrap(), 7); // terrain tag
        assert_eq!(scene.query_actor(5, 10).unwrap(), 5); // event's own ID (CE266@8)
        assert_eq!(scene.query_actor(5, 12).unwrap(), 1); // active page (1-based)
        assert_eq!(scene.query_actor(5, 17).unwrap(), 0); // stationary
        scene.sync_actor_props_to_world(&mut world);
        assert_eq!(
            world
                .resolve_operand(9_180_000, VarContext::default())
                .unwrap(),
            1
        );
        assert_eq!(
            world
                .actor_graphics
                .get(&PLAYER_ACTOR_ID)
                .map(String::as_str),
            Some("CharaChip/p1.png")
        );

        // 6. query_tile_124 selectors (tag, event_at_pos, tile passability, tile+event passability)
        assert_eq!(scene.query_tile_124(0x2000, 1, 1), 7); // selector 0: terrain tag
        assert_eq!(scene.query_tile_124(0x0001_2000, 3, 2), 5); // selector 1: event 5 at (3, 2)
        assert_eq!(scene.query_tile_124(0x0002_2000, 3, 2), 0); // selector 2: tile passable (tiles only per IDA)
        // IDA `0x9FBCFF`: selector 3 returns tile+event passability (`0` = passable, `1` = blocked), NOT event ID!
        assert_eq!(scene.query_tile_124(0x0003_2000, 3, 2), 1); // blocked by solid event 5 at (3, 2)
        assert_eq!(scene.query_tile_124(0x0003_2000, 1, 1), 0); // passable open tile
    }

    #[test]
    fn transfer_130_handles_player_map_change_half_tile_preset_and_event_relocation() {
        use wolf_data::{Database, DatabaseRow, DatabaseType};
        let raw = |opcode: u32, args: Vec<i32>| RawCommand {
            span: Span::new(0, 0),
            opcode,
            args,
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        };

        let mut world = WorldState::new();
        // Populate SysDB type 7 (registered preset places): row 0 = startup, row 3 = (map=4, x=17, y=18)
        let mut types = Vec::new();
        for _ in 0..7 {
            types.push(DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![1000],
                rows: vec![],
            });
        }
        types.push(DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000, 1001, 1002],
            rows: (0..=3)
                .map(|row_idx| DatabaseRow {
                    span: Span::new(0, 0),
                    integers: if row_idx == 3 {
                        vec![4, 17, 18]
                    } else {
                        vec![0, 1, 1]
                    },
                    strings: vec![],
                })
                .collect(),
        });
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();

        let npc = MapEvent {
            span: Span::new(0, 0),
            id: 5,
            name: ws("NPC"),
            x: 3,
            y: 2,
            pages: vec![make_page(0, 0, 0, 0, 2)],
        };
        let map = sample_map(6, 5, 1, vec![npc]);
        let mut scene = MapScene::load(
            0,
            &map,
            make_tileset(WOLF3_TILESET_SLOTS),
            None,
            [1, 1],
            &world,
        )
        .unwrap();

        // 1. Player transfer to map 1 at full tile (7, 4), flags=0 -> half-tiles (14, 8)
        let req = scene
            .execute_transfer_command(
                &raw(130, vec![-1, 7, 4, 1, 0]),
                &world,
                VarContext::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(req.map_id, 1);
        assert_eq!([req.x_half_tiles, req.y_half_tiles], [14, 8]);

        // 2. Player transfer with flags=1 (precise half-tiles) + optional facing direction 8
        let req_half = scene
            .execute_transfer_command(
                &raw(130, vec![-1, 19, 20, 9, 1, 8]),
                &world,
                VarContext::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(req_half.map_id, 9);
        assert_eq!([req_half.x_half_tiles, req_half.y_half_tiles], [19, 20]);
        assert_eq!(req_half.direction, Some(8));

        // 3. Registered preset place (-10001, row 3) -> SysDB type 7 row 3 (map=4, tile 17,18 -> half 34,36)
        let req_preset = scene
            .execute_transfer_command(
                &raw(130, vec![-10_001, 3, 0, 0, 0]),
                &world,
                VarContext::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(req_preset.map_id, 4);
        assert_eq!([req_preset.x_half_tiles, req_preset.y_half_tiles], [34, 36]);

        // 3b. Pre-2.0 / 1.x legacy 2-arg preset teleport (-10001, row 3) without trailing zero args (#51)
        let req_preset_2arg = scene
            .execute_transfer_command(&raw(130, vec![-10_001, 3]), &world, VarContext::default())
            .unwrap()
            .unwrap();
        assert_eq!(req_preset_2arg.map_id, 4);
        assert_eq!(
            [req_preset_2arg.x_half_tiles, req_preset_2arg.y_half_tiles],
            [34, 36]
        );

        // 4. Event relocation (event 5 -> tile 4,3) moves NPC on current map without overwriting pending_transfer
        scene.pending_transfer = None;
        let ev_res = scene
            .execute_transfer_command(
                &raw(130, vec![5, 4, 3, -1, 0]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert!(ev_res.is_none());
        assert!(scene.pending_transfer.is_none());
        assert_eq!(scene.events[&5].actor.position, [8, 6]);

        // 5. 290 Character Effect `0x321` changes player/event graphic; `0x61` updates height_offset
        scene.execute_character_effect_290(
            0x321,
            &[0x321, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
            "CharaChip/chara_aki_f_taiki.png",
            VarContext::default(),
        );
        assert_eq!(scene.player.graphic, "CharaChip/chara_aki_f_taiki.png");
        scene.execute_character_effect_290(
            0x61,
            &[0x61, 0, 5, 0, -14, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&5].actor.height_offset, -14);
    }

    #[test]
    fn stationary_event_touch_trigger_fires_without_movement_and_respects_jump() {
        let world = WorldState::new();
        let mut page = make_page(0, 0, 0, 0, 2);
        page.conditions.trigger = 4; // Event Touch
        let ev = MapEvent {
            span: Span::new(0, 0),
            id: 10,
            name: ws("TouchEv"),
            x: 4,
            y: 4,
            pages: vec![page],
        };
        let map = sample_map(10, 10, 1, vec![ev]);
        let mut scene = MapScene::load(
            1,
            &map,
            make_tileset(WOLF3_TILESET_SLOTS),
            None,
            [4, 4], // standing directly on event 10 (tile 4,4 -> half 8,8)
            &world,
        )
        .unwrap();
        scene.reselect_all_pages(&world, false).unwrap();

        // Stationary player standing directly on stationary trigger-4 event (e.g. after 130 teleport)
        assert!(!scene.player.moved_this_tick);
        assert!(!scene.events[&10].actor.moved_this_tick);
        let touches = scene.scan_touch_triggers();
        assert_eq!(
            touches,
            vec![TriggerEvent {
                event_id: 10,
                page_index: 0,
                trigger: 4,
            }]
        );

        // While player is jumping, touch triggers are suppressed (IDA 9F63E0)
        scene.player.jump = Some(JumpState {
            total_ticks: 10,
            remaining_ticks: 5,
            from_quarters: scene.player.render_quarters,
            to_quarters: scene.player.render_quarters,
        });
        assert!(scene.scan_touch_triggers().is_empty());

        // Trigger expansion on stationary trigger-4 event reaches adjacent tiles
        scene.player.jump = None;
        scene.player.position = [10, 8]; // 2 half-tiles right of (8,8)
        assert!(scene.scan_touch_triggers().is_empty());
        scene.events.get_mut(&10).unwrap().actor.trigger_expansion = [2, 0];
        assert_eq!(scene.scan_touch_triggers().len(), 1);
    }

    #[test]
    fn route_opcodes_match_ida_table_jump_through_turn_and_4dir_facing() {
        let mut world = WorldState::new();
        let map = sample_map(10, 10, 1, vec![]);
        let mut scene = MapScene::load(
            1,
            &map,
            make_tileset(WOLF3_TILESET_SLOTS),
            None,
            [4, 4],
            &world,
        )
        .unwrap();
        // Default 4-direction sheet (`directions == 4`)
        assert_eq!(scene.directions, 4);
        let mk_rc = |opcode: u8, args: Vec<i32>| RouteCommand {
            span: Span::new(0, 0),
            opcode,
            args,
        };
        let route_cmd = RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![PLAYER_ACTOR_ID],
            indent: 0,
            strings: vec![],
            terminator: 1,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags: 0x04,
                routes: vec![
                    mk_rc(38, vec![]),     // Through ON (must set through=true, NOT above_player!)
                    mk_rc(40, vec![]),     // Above player ON
                    mk_rc(45, vec![180]),  // Opacity = 180
                    mk_rc(21, vec![0, 0]), // Jump-in-place (must NOT turn diagonal dir 3!)
                    mk_rc(13, vec![]),     // Face DR (diagonal 3 -> 4-dir fallback 2, never 3!)
                    mk_rc(22, vec![]),     // Turn right 90° (2 -> 4)
                    mk_rc(48, vec![]),     // Half-tile step_width = 1
                    mk_rc(52, vec![]),     // Standing frame = 2
                    mk_rc(28, vec![2_000_005, 10]), // V[5] = 10
                    mk_rc(55, vec![2_000_005, 7]), // V[5] += 7 -> 17
                ],
            })),
            extension: None,
        };
        scene
            .execute_route_command(&route_cmd, &mut world, VarContext::default())
            .unwrap();
        for _ in 0..40 {
            let _ = scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert!(scene.wait_for_move_complete());
        assert!(scene.player.through);
        assert!(scene.player.above_player);
        assert_eq!(scene.player.opacity, 180);
        // 4-dir facing fallback kept cardinal direction (2 -> turn right -> 4), never diagonal 3!
        assert_eq!(scene.player.direction, 4);
        assert_eq!(scene.player.step_width, 1);
        assert_eq!(scene.player.frame, 2);
        assert_eq!(world.globals.number(5), 17);
    }

    #[test]
    fn back_to_back_201_routes_apply_instant_opcodes_immediately_and_wait_flag_blocks() {
        let mut world = WorldState::new();
        let mut page = make_page(0, 0, 0, 0, 2);
        page.flags = 0x04; // direction_fix ON initially (matches Misao HD Ev 33!)
        let ev = MapEvent {
            span: Span::new(0, 0),
            id: 33,
            name: ws("Aki"),
            x: 4,
            y: 4,
            pages: vec![page],
        };
        let map = sample_map(10, 10, 1, vec![ev]);
        let mut scene = MapScene::load(
            3,
            &map,
            make_tileset(WOLF3_TILESET_SLOTS),
            None,
            [1, 1],
            &world,
        )
        .unwrap();
        scene.reselect_all_pages(&world, false).unwrap();
        assert!(scene.events[&33].actor.direction_fix);
        assert_eq!(scene.events[&33].actor.direction, 2);

        let mk_201 = |target: i32, flags: u8, ops: Vec<u8>| RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![target],
            indent: 0,
            strings: vec![],
            terminator: 1,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags,
                routes: ops
                    .into_iter()
                    .map(|opcode| RouteCommand {
                        span: Span::new(0, 0),
                        opcode,
                        args: vec![],
                    })
                    .collect(),
            })),
            extension: None,
        };

        // Same-tick back-to-back 201: `37` (direction_fix OFF) then `23` (TurnLeft90: 2->6)
        let (_, _, wait1) = scene
            .execute_route_command(&mk_201(33, 6, vec![37]), &mut world, VarContext::default())
            .unwrap();
        assert!(!wait1);
        assert!(!scene.events[&33].actor.direction_fix);

        let (_, _, wait2) = scene
            .execute_route_command(&mk_201(33, 6, vec![23]), &mut world, VarContext::default())
            .unwrap();
        assert!(!wait2);
        assert_eq!(scene.events[&33].actor.direction, 6);
        // Live actor_props immediately reflects the new direction (`9_1xx_xx6`) & shadow graphic (`9_1xx_xx5`)!
        assert_eq!(world.actor_props[&33][5], 0);
        assert_eq!(world.actor_props[&33][6], 6);

        // Multi-tick step with wait bit (`flags & 4`) sets `should_wait == true` until finished
        let (_, _, wait3) = scene
            .execute_route_command(
                &mk_201(PLAYER_ACTOR_ID, 4, vec![2]),
                &mut world,
                VarContext::default(),
            )
            .unwrap();
        assert!(wait3);
        assert!(!scene.wait_for_move_complete());

        // 8-direction ring rotation (45° per step for route opcodes 22 CW / 23 CCW):
        // diagonal `3` (DR) turns CCW `3 -> 6 -> 9 -> 8` and CW `8 -> 9 -> 6 -> 3`
        scene.directions = 8;
        scene.events.get_mut(&33).unwrap().actor.direction = 3;
        for expected in [6, 9, 8] {
            scene
                .execute_route_command(&mk_201(33, 6, vec![23]), &mut world, VarContext::default())
                .unwrap();
            assert_eq!(scene.events[&33].actor.direction, expected);
        }
        for expected in [9, 6, 3, 2, 1, 4, 7, 8] {
            scene
                .execute_route_command(&mk_201(33, 6, vec![22]), &mut world, VarContext::default())
                .unwrap();
            assert_eq!(scene.events[&33].actor.direction, expected);
        }
    }

    #[test]
    fn cat1_290_character_effects_and_actor_screen_mask_round_trip() {
        let mut world = WorldState::new();
        let mut page = make_page(0, 0, 0, 0, 2);
        page.graphic.name = ws("CharaChip/npc.png");
        let ev = MapEvent {
            span: Span::new(0, 0),
            id: 5,
            name: ws("Npc5"),
            x: 2,
            y: 2,
            pages: vec![page],
        };
        let map = sample_map(8, 8, 1, vec![ev]);
        let mut scene = MapScene::load(
            1,
            &map,
            make_tileset(WOLF3_TILESET_SLOTS),
            None,
            [1, 1],
            &world,
        )
        .unwrap();
        scene.directions = 8;
        scene.patterns = 3; // 6 cols x 4 rows = 24 cells (for 0x51 cell 16/17 test)
        scene.player.graphic = "CharaChip/aki.png".into();
        scene.reselect_all_pages(&world, false).unwrap();

        // 0x01 Flash (IDA `0x99340B`): clamps RGB to `[-100, 100]` and scales by `2.55` (`cvttsd2si` -> 254), decaying over `dur=4` ticks
        scene.execute_character_effect_290(
            0x01,
            &[0x01, 4, 5, 0, 100, -100, -100],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&5].actor.combined_tint(), [254, -254, -254]);
        for _ in 0..2 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert_eq!(scene.events[&5].actor.combined_tint(), [127, -127, -127]);
        for _ in 0..2 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert_eq!(scene.events[&5].actor.combined_tint(), [0, 0, 0]);

        // 0x21 Auto-Blink (IDA `0x993450`, triangle wave, RGB `[-100,100]*2.55`, period=4):
        // peaks at phase 0 and hits trough `[0,0,0]` at phase == period; `dur <= 0` stops.
        scene.execute_character_effect_290(
            0x21,
            &[0x21, 4, 5, 0, -255, -255, -255],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&5].actor.combined_tint(), [-254, -254, -254]);
        for _ in 0..4 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert_eq!(scene.events[&5].actor.combined_tint(), [0, 0, 0]);
        scene.execute_character_effect_290(
            0x21,
            &[0x21, 0, 5, 0, 0, 0, 0],
            "",
            VarContext::default(),
        );
        assert!(scene.events[&5].actor.auto_flash.is_none());

        // 0x31 Auto-Flash (IDA `0x99347D`, sawtooth wave sharing pulse slot with `0x21`,
        // RGB `[-100,100]*2.55`): starts at `[254, -127, -127]`, decays linearly over 4 ticks; `dur <= 0` clears!
        scene.execute_character_effect_290(
            0x31,
            &[0x31, 4, 5, 0, 150, -50, -50],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&5].actor.combined_tint(), [254, -127, -127]);
        for _ in 0..2 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert_eq!(scene.events[&5].actor.combined_tint(), [127, -63, -63]);
        scene.execute_character_effect_290(
            0x31,
            &[0x31, 0, 5, 0, 150, -50, -50],
            "",
            VarContext::default(),
        );
        assert!(scene.events[&5].actor.auto_flash.is_none());

        // 0x11 Character Shake: [0x11, leg=2, actor=-2, 0, dx=6, dy=0, count=3] produces non-zero offset & count=0 clears
        scene.execute_character_effect_290(
            0x11,
            &[0x11, 2, PLAYER_ACTOR_ID, 0, 6, 0, 3],
            "",
            VarContext::default(),
        );
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
        assert_ne!(scene.player.effect_offset_pixels()[0], 0);
        scene.execute_character_effect_290(
            0x11,
            &[0x11, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.player.effect_offset_pixels(), [0, 0]);

        // 0x61 Instant height offset (IDA `0x993572`: ignores `args[1]` duration) &
        // 0x71 Pixel Movement (IDA `0x9935C6 -> sub_9DB7E0`: collision-checked pixel move)
        let ev5_qx_before = scene.events[&5].actor.render_quarters[0];
        scene.execute_character_effect_290(
            0x61,
            &[0x61, 4, 5, 0, -8, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&5].actor.height_offset, -8); // immediate!
        scene.execute_character_effect_290(
            0x71,
            &[0x71, 4, 5, 0, 12, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(
            scene.events[&5].actor.render_quarters[0],
            ev5_qx_before + 12 * 4
        );

        // 0x51 Force fixed 1-based sprite cell (cell=16 on 6x4=24-cell 192x128 sheet -> idx=15 -> col=3, row=2 -> u=0.5, v=0.5)
        scene.execute_character_effect_290(
            0x51,
            &[0x51, 0, PLAYER_ACTOR_ID, 0, 16, 0, 0],
            "",
            VarContext::default(),
        );
        // 0x331 Overlay CharaChip layers: slot -1 behind, slot +1 front
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, PLAYER_ACTOR_ID, 0, -1, 0, 0],
            "CharaChip/aura_back.png",
            VarContext::default(),
        );
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, PLAYER_ACTOR_ID, 0, 1, 0, 0],
            "CharaChip/akame_front.png",
            VarContext::default(),
        );
        // 0x73 / 0x83 ScreenMask on events 0..=9999
        scene.set_actors_masked(5, 5, true);
        assert!(scene.events[&5].actor.masked);
        assert!(!scene.player.masked);

        // Serde round-trip preserves all active Cat 1 & mask state
        let json = serde_json::to_string(&scene).unwrap();
        let restored: MapScene = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.player.forced_cell, Some(16));
        assert_eq!(restored.player.overlay_graphics.len(), 2);
        assert_eq!(restored.events[&5].actor.height_offset, -8);
        assert_eq!(
            restored.events[&5].actor.render_quarters[0],
            ev5_qx_before + 12 * 4
        );
        assert!(restored.events[&5].actor.masked);

        let quads = restored
            .emit_draw_quads([320, 240], |path| {
                if path.starts_with("MapChip/") {
                    Ok([256, 128])
                } else {
                    Ok([192, 128])
                }
            })
            .unwrap();
        let names: Vec<&str> = quads
            .iter()
            .filter_map(|q| match &q.texture {
                crate::render_scene::TextureRef::ImagePath(p) => Some(p.as_str()),
                _ => None,
            })
            .collect();
        // Behind overlay strictly precedes base player quad, which strictly precedes front overlay!
        let pos_back = names
            .iter()
            .position(|&p| p == "CharaChip/aura_back.png")
            .unwrap();
        let pos_base = names
            .iter()
            .position(|&p| p == "CharaChip/aki.png")
            .unwrap();
        let pos_front = names
            .iter()
            .position(|&p| p == "CharaChip/akame_front.png")
            .unwrap();
        assert!(pos_back < pos_base && pos_base < pos_front);
        // Forced cell 16 (idx 15 on 6x4 grid => col 3, row 2 => u_min=0.5, v_min=0.5)
        let base_quad = quads
            .iter()
            .find(|q| matches!(&q.texture, crate::render_scene::TextureRef::ImagePath(p) if p == "CharaChip/aki.png"))
            .unwrap();
        assert!((base_quad.uv.u_min - 0.5).abs() < 1e-5);
        assert!((base_quad.uv.v_min - 0.5).abs() < 1e-5);
        // Event 5 quad carries masked == true
        let ev5_quad = quads
            .iter()
            .find(|q| matches!(&q.texture, crate::render_scene::TextureRef::ImagePath(p) if p == "CharaChip/npc.png"))
            .unwrap();
        assert!(ev5_quad.masked);

        // Clearing 0x51 with 0 and 0x331 slot 1 with "" restores normal state
        scene.execute_character_effect_290(
            0x51,
            &[0x51, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
            "",
            VarContext::default(),
        );
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, PLAYER_ACTOR_ID, 0, 1, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.player.forced_cell, None);
        assert!(!scene.player.overlay_graphics.contains_key(&1));
        assert!(scene.player.overlay_graphics.contains_key(&-1));
    }

    #[test]
    fn milestone6_move_type_enum_quadrant_y_parity_half_height_125_walk_and_camera_281_clamp() {
        let mut world = WorldState::new();
        let mut ts = make_tileset(WOLF2_TILESET_SLOTS);
        // Base tile 1 (slot 17): 0x20 | 0x0C (Top-Left + Top-Right blocked, Bottom open)
        ts.flags[17] = 0x20 | 0x0C;
        // Base tile 2 (slot 18): 0x122 (Bottom-Left blocked)
        ts.flags[18] = 0x122;
        // Base tile 3 (slot 19): 0x028 (Top-Left blocked)
        ts.flags[19] = 0x028;

        // Event 1: move_type=1 WITH custom route (step UP, repeat, freq=0 continuous)
        let mut p_route = make_page(0, 0, 0, 0, 8);
        p_route.movement.move_type = 1;
        p_route.movement.move_frequency = 0;
        p_route.movement.move_speed = 6;
        p_route.route_flags = 1; // repeat
        p_route.routes = vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 3, // step UP
            args: vec![],
        }];
        // Event 2: move_type=1 WITH EMPTY routes (must stay fixed, NEVER wander!)
        let mut p_empty = make_page(0, 0, 0, 0, 2);
        p_empty.movement.move_type = 1;
        p_empty.movement.move_frequency = 0;
        p_empty.movement.move_speed = 6;
        // Event 3: move_type=3 (Approach Player)
        let mut p_approach = make_page(0, 0, 0, 0, 2);
        p_approach.movement.move_type = 3;
        p_approach.movement.move_frequency = 0;
        p_approach.movement.move_speed = 6;

        let ev1 = MapEvent {
            span: Span::new(0, 0),
            id: 1,
            name: ws("Pedestrian"),
            x: 5,
            y: 5,
            pages: vec![p_route],
        };
        let ev2 = MapEvent {
            span: Span::new(0, 0),
            id: 2,
            name: ws("DeskStudent"),
            x: 7,
            y: 5,
            pages: vec![p_empty],
        };
        let ev3 = MapEvent {
            span: Span::new(0, 0),
            id: 3,
            name: ws("Chaser"),
            x: 9,
            y: 2,
            pages: vec![p_approach],
        };

        let mut map = sample_map(12, 10, 1, vec![ev1, ev2, ev3]);
        let tiles = map.tiles.as_mut().unwrap();
        // Place 0x20|0x0C at (2, 2); 0x122 at (3, 4); 0x028 at (3, 5)
        tiles[2 * 10 + 2] = 1;
        tiles[3 * 10 + 4] = 2;
        tiles[3 * 10 + 5] = 3;

        // GameConfig with cfg[8]=0 (half-tile step), cfg[9]=0 (half-height=false)
        let mut cfg_bytes = vec![0u8; 40];
        cfg_bytes[0] = 32;
        cfg_bytes[1] = 4;
        cfg_bytes[7] = 3;
        cfg_bytes[8] = 0;
        cfg_bytes[9] = 0;
        let cfg = GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: cfg_bytes,
            string_count: 8,
            title: ws("T"),
            decrypt_key_len: 0,
            font: ws("F"),
            fallback_fonts: vec![],
            default_character_graphic: ws("CharaChip/p.png"),
            extra_strings: vec![],
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words: vec![0; 48],
            internal_offsets: [0, 0],
            opaque_tail: vec![],
            opaque_tail_span: Span::new(0, 0),
        };

        let mut scene = MapScene::load(0, &map, ts.clone(), Some(&cfg), [1, 2], &world).unwrap();
        assert!(!scene.player.half_height);
        assert_eq!(scene.player.step_width(), 1);
        // Autonomous custom route installed for Ev 1 (`forced == false`), NOT blocking `202`!
        assert!(
            scene.events[&1]
                .actor
                .route
                .as_ref()
                .is_some_and(|r| !r.forced)
        );
        assert!(scene.events[&2].actor.route.is_none());
        assert!(scene.wait_for_move_complete());

        // 1. Quadrant Y-parity check (`sample_y = y2 + 1`):
        // Tile (2,2) `0x20|0x0C` (TL+TR): top half (`y2=3, sample_y=4`) blocked, bottom (`y2=4, sample_y=5`) open!
        assert!(!scene.passable_direction(4, 3, false, 0, 1));
        assert!(scene.passable_direction(4, 4, false, 0, 1));
        // Seam (3,4) `0x122` (BL) + (3,5) `0x028` (TL): `y2=8` (BL of 3,4) and `y2=9` (TL of 3,5) blocked,
        // `y2=10` (BL of 3,5) open!
        assert!(!scene.passable_direction(6, 8, false, 0, 1));
        assert!(!scene.passable_direction(6, 9, false, 0, 1));
        assert!(scene.passable_direction(6, 10, false, 0, 1));

        // 2. Full-height player (`cfg[9] == 1`) initializes `half_height = true` and checks `to[1] - 1`
        let mut cfg_full = cfg.clone();
        cfg_full.configuration[9] = 1;
        let scene_full = MapScene::load(0, &map, ts, Some(&cfg_full), [1, 2], &world).unwrap();
        assert!(scene_full.player.half_height);
        // Stepping to `(4, 4)` (bottom of tile 2,2) with full height checks `(4, 3)` (top of 2,2 = blocked!)
        assert!(!scene_full.can_step(PLAYER_ACTOR_ID, [4, 5], [4, 4], 8, false, true, 1, false));
        // Whereas half-height (`false`) CAN stand at `(4, 4)`!
        assert!(scene.can_step(PLAYER_ACTOR_ID, [4, 5], [4, 4], 8, false, false, 1, false));

        // 3. Step simulation: Ev 1 walks UP along custom route, Ev 2 stays FIXED, Ev 3 approaches player!
        // Run 6 ticks so fast move_speed=6 Chaser steps noticeably left without yet blocking `[3, 4]`.
        let ev1_start_y = scene.events[&1].actor.position[1];
        let ev2_start = (
            scene.events[&2].actor.position,
            scene.events[&2].actor.direction,
        );
        let ev3_start_x = scene.events[&3].actor.position[0];
        for _ in 0..6 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert!(
            scene.events[&1].actor.position[1] < ev1_start_y,
            "move_type=1 route must step UP"
        );
        assert_eq!(
            (
                scene.events[&2].actor.position,
                scene.events[&2].actor.direction
            ),
            ev2_start,
            "move_type=1 with empty routes must stay fixed"
        );
        assert!(
            scene.events[&3].actor.position[0] < ev3_start_x,
            "move_type=3 must approach player"
        );

        // 4. `125` simulated directional input moves player when `player_mask` allows it,
        //    and is blocked when `op=126` sets `player_mask == 0x00` (`いつか見た夢` modal BanInput).
        let p_start = scene.player.position;
        let inp = InputState::default();
        let masked_with_sim = InputPolicy {
            player_mask: 0x00,
            simulated_buttons: 0x40, // Right
            ..InputPolicy::default()
        };
        scene
            .tick(&mut world, [320, 240], Some(&inp), masked_with_sim, true)
            .unwrap();
        assert_eq!(scene.player.position[0], p_start[0]);
        let allowed_with_sim = InputPolicy {
            simulated_buttons: 0x40, // Right
            ..InputPolicy::default()
        };
        scene
            .tick(&mut world, [320, 240], Some(&inp), allowed_with_sim, true)
            .unwrap();
        assert_eq!(scene.player.position[0], p_start[0] + 1);

        // 5. `281` camera scroll clamps to non-looping map bounds (`12*32 - 320 = 64`)
        let scroll_oob = RawCommand {
            span: Span::new(0, 0),
            opcode: 281,
            args: vec![0xF0, 15, 0], // mode 0, speed 15, +15 tiles (+480px)
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        };
        scene
            .execute_camera_command(&scroll_oob, &world, VarContext::default())
            .unwrap();
        for _ in 0..20 {
            scene.update_camera([320, 240]);
        }
        assert_eq!(scene.camera.position[0], 64);
        assert_eq!(scene.camera.scroll_target, None);

        // 6. Checkpoint backward-compatibility (`#316`): ActiveRoute without `"forced"` deserializes cleanly
        let legacy_route_json = r#"{"commands":[],"cursor":0,"repeat":false,"skip_blocked":false,"wait_frames":0,"path_goal":null,"path_nodes":[]}"#;
        let legacy_route: ActiveRoute = serde_json::from_str(legacy_route_json).unwrap();
        assert!(!legacy_route.forced);
    }

    #[test]
    fn wave2_standing_frame_half_tile_flags_route58_camera281_offset_and_legacy_serde() {
        let mut world = WorldState::new();
        let ts = make_tileset(WOLF3_TILESET_SLOTS);
        // Event 1: page.flags = 0xC0 (0x40 -0.5Y & 0x80 -0.5X) and initial page.graphic.frame = 0
        let mut p0 = make_page(0, 0, 0, 0, 2);
        p0.flags = 0xC0;
        p0.graphic.frame = 0;
        let ev1 = MapEvent {
            span: Span::new(0, 0),
            id: 1,
            name: ws("HalfTile"),
            x: 5,
            y: 4,
            pages: vec![p0],
        };
        let map = sample_map(38, 15, 1, vec![ev1]);
        let mut scene = MapScene::load(6, &map, ts, None, [19, 9], &world).unwrap();

        // 1. Half-tile initial offset from page.flags 0x40/0x80: (5*2 - 1, 4*2 - 1) = (9, 7)
        assert_eq!(scene.events[&1].actor.position, [9, 7]);
        assert_eq!(scene.events[&1].actor.standing_frame, 0);
        assert_eq!(scene.events[&1].actor.frame, 0);

        // 2. Jump (`route 21 [0, 0]`) preserves per-actor `standing_frame == 0` (no forced reset to 1!)
        let mk_rc = |opcode: u8, args: Vec<i32>| RouteCommand {
            span: Span::new(0, 0),
            opcode,
            args,
        };
        let mut route_cmd = RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![1, 0],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags: 0,
                routes: vec![mk_rc(21, vec![0, 0])],
            })),
            extension: None,
        };
        scene
            .execute_route_command(&route_cmd, &mut world, VarContext::default())
            .unwrap();
        scene
            .tick(&mut world, [640, 360], None, InputPolicy::default(), false)
            .unwrap();
        assert_eq!(scene.events[&1].actor.frame, 0);

        // Route 52 updates both `standing_frame` & `frame` to 2; route 58 [9] sets `height_offset = 9`
        for _ in 0..20 {
            scene
                .tick(&mut world, [640, 360], None, InputPolicy::default(), false)
                .unwrap();
        }
        route_cmd.movement.as_mut().unwrap().routes = vec![mk_rc(52, vec![]), mk_rc(58, vec![9])];
        scene
            .execute_route_command(&route_cmd, &mut world, VarContext::default())
            .unwrap();
        assert_eq!(scene.events[&1].actor.standing_frame, 2);
        assert_eq!(scene.events[&1].actor.frame, 2);
        assert_eq!(scene.events[&1].actor.height_offset, 9);

        // 3. `281 mode=0` (`[0x0120, +10, 0]` then `[0x0120, -10, 0]` on 38x15 map, vp 640x360):
        //    NEVER locks `lock_mask`, clamps visual pan at east wall `576`, returns to exact `304` (ZERO overshoot!),
        //    and follows player afterward!
        scene.update_camera([640, 360]);
        assert_eq!(scene.camera.position[0], 304);
        let mk_281 = |flags: i32, dx: i32, dy: i32| RawCommand {
            span: Span::new(0, 0),
            opcode: 281,
            args: vec![flags, dx, dy],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        };
        scene
            .execute_camera_command(&mk_281(0x0120, 10, 0), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.camera.lock_mask, 0);
        assert!(scene.is_camera_scrolling());
        for _ in 0..80 {
            scene.update_camera([640, 360]);
        }
        assert!(!scene.is_camera_scrolling());
        assert_eq!(scene.camera.scroll_offset, [320, 0]);
        assert_eq!(scene.camera.position[0], 576); // clamped to east wall 38*32 - 640 = 576
        scene
            .execute_camera_command(&mk_281(0x0120, -10, 0), &world, VarContext::default())
            .unwrap();
        for _ in 0..80 {
            scene.update_camera([640, 360]);
        }
        assert_eq!(scene.camera.scroll_offset, [0, 0]);
        assert_eq!(scene.camera.position[0], 304); // ZERO overshoot!
        assert_eq!(scene.camera.lock_mask, 0);

        // `mode=2` locks without clobbering `scroll_offset`; `mode=3` unlocks; `mode=1` smoothly returns
        scene
            .execute_camera_command(&mk_281(0x0080, 2, 0), &world, VarContext::default())
            .unwrap(); // instant +64px
        scene.refresh_camera_position([640, 360]);
        assert_eq!(scene.camera.position[0], 368);
        scene
            .execute_camera_command(&mk_281(0x0121, 0, 0), &world, VarContext::default())
            .unwrap(); // smooth return at 4px/tick (16 ticks)
        assert!(scene.is_camera_scrolling());
        for _ in 0..16 {
            scene.update_camera([640, 360]);
        }
        assert!(!scene.is_camera_scrolling());
        assert_eq!(scene.camera.position[0], 304);

        // 4. `Sys[35]` tracks player stepping state (`0` idle, `1` stepping)
        scene.sync_actor_props_to_world(&mut world);
        assert_eq!(world.systems.number(35), 0);
        assert!(scene.try_start_step(PLAYER_ACTOR_ID, 6, false));
        scene.sync_actor_props_to_world(&mut world);
        assert_eq!(world.systems.number(35), 1);

        // 5. Checkpoint backward-compatibility (`#316`): legacy `CameraState` & `ActorState` JSON
        let legacy_cam: CameraState = serde_json::from_str(
            r#"{"position":[100,20],"lock_mask":0,"scroll_target":null,"scroll_speed":4}"#,
        )
        .unwrap();
        assert_eq!(legacy_cam.scroll_offset, [0, 0]);
        assert_eq!(legacy_cam.scroll_offset_target, None);
        assert_eq!(legacy_cam.locked_base, None);

        let actor_json = serde_json::to_string(&scene.player).unwrap();
        let legacy_actor_json = actor_json.replace(r#","standing_frame":1"#, "");
        assert!(!legacy_actor_json.contains("standing_frame"));
        let legacy_actor: ActorState = serde_json::from_str(&legacy_actor_json).unwrap();
        assert_eq!(legacy_actor.standing_frame, 1);
    }

    #[test]
    fn wave3_game_dat_walk_speeds_zero_gap_idle_frame_reset_and_legacy_serde() {
        let mut world = WorldState::new();
        let ts = make_tileset(WOLF2_TILESET_SLOTS);
        // Event 1: step_anim=true (must keep animating while idle)
        let mut p_step = make_page(0, 0, 0, 0, 2);
        p_step.flags = 0x01; // step_anim ON
        let ev_step = MapEvent {
            span: Span::new(0, 0),
            id: 1,
            name: ws("StepAnim"),
            x: 2,
            y: 4,
            pages: vec![p_step],
        };
        // Event 2: custom standing_frame = 0 (must keep pose 0 when idle; step_anim OFF!)
        let mut p_pose0 = make_page(0, 0, 0, 0, 2);
        p_pose0.flags = 0x02; // walk_anim ON, step_anim OFF
        p_pose0.graphic.frame = 0;
        let ev_pose0 = MapEvent {
            span: Span::new(0, 0),
            id: 2,
            name: ws("PoseZero"),
            x: 4,
            y: 4,
            pages: vec![p_pose0],
        };
        let map = sample_map(12, 8, 1, vec![ev_step, ev_pose0]);

        // 16px tile Game.dat (PARANOIAC layout): words[1..=14] = [1,1, 2,2, 4,4, 8,8, 16,16, 32,32, 64,64]
        let mut cfg_bytes = vec![0u8; 40];
        cfg_bytes[0] = 16; // tile_px = 16 -> 1 full tile = 64 qpx
        cfg_bytes[1] = 4;
        cfg_bytes[7] = 3;
        cfg_bytes[8] = 1; // full-tile step (step_w = 2)
        let mut words = [0i16; 24];
        for (i, sp) in [1i16, 2, 4, 8, 16, 32, 64].into_iter().enumerate() {
            words[i * 2 + 1] = sp; // player speed table
            words[i * 2 + 2] = sp; // event speed table
        }
        let unknown_words: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let cfg = GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: cfg_bytes,
            string_count: 8,
            title: ws("Walk16"),
            decrypt_key_len: 0,
            font: ws("F"),
            fallback_fonts: vec![],
            default_character_graphic: ws("CharaChip/p.png"),
            extra_strings: vec![],
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words,
            internal_offsets: [0, 0],
            opaque_tail: vec![],
            opaque_tail_span: Span::new(0, 0),
        };

        let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [1, 2], &world).unwrap();
        assert_eq!(scene.tile_px, 16);
        assert_eq!(scene.player_walking_speeds, [1, 2, 4, 8, 16, 32, 64]);
        assert_eq!(scene.event_walking_speeds, [1, 2, 4, 8, 16, 32, 64]);

        // 1. Player at move_speed=2 (4 qpx/tick) on 16px tile (64 qpx): 16 ticks/tile, ZERO gap tick!
        scene.player.move_speed = 2;
        let mut right_input = InputState::default();
        right_input.logical.directions[0] = 6;
        for t in 1..=32 {
            scene
                .tick(
                    &mut world,
                    [320, 240],
                    Some(&right_input),
                    InputPolicy::default(),
                    true,
                )
                .unwrap();
            if t == 16 {
                assert_eq!(scene.player.position, [4, 4]);
                assert!(scene.player.step.is_none(), "tile 1 must finish on tick 16");
                assert_eq!(scene.player.render_quarters, [128, 128]);
            }
        }
        assert_eq!(
            scene.player.position,
            [6, 4],
            "32 ticks of held Right at 4 qpx/tick on 16px tile must walk 2 full tiles with 0 gap ticks"
        );
        assert!(scene.player.step.is_none());
        assert_eq!(scene.player.render_quarters, [192, 128]);

        // 2. Idle animation reset back to standing_frame after releasing movement mid-stride!
        scene.player.frame = 2; // simulate stopping mid-stride (standing_frame == 1)
        scene.player.anim_counter = 7;
        for _ in 0..5 {
            scene
                .tick(
                    &mut world,
                    [320, 240],
                    Some(&InputState::default()),
                    InputPolicy::default(),
                    true,
                )
                .unwrap();
        }
        assert_eq!(
            scene.player.frame, scene.player.standing_frame,
            "idle player must reset back to standing_frame"
        );
        assert_eq!(scene.player.anim_counter, 0);
        assert_eq!(
            scene.events[&2].actor.frame, 0,
            "actor with custom standing_frame=0 must preserve pose 0 when idle"
        );

        // 3. Forced 201 MoveRoute (2 Right steps at move_speed=2) ALSO finishes in exactly 32 ticks (0 gap)!
        scene.player.position = [2, 4];
        scene.player.render_quarters = [64, 128];
        scene.player.route = Some(ActiveRoute {
            commands: vec![
                RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 2, // step Right
                    args: vec![],
                },
                RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 2, // step Right
                    args: vec![],
                },
            ],
            cursor: 0,
            repeat: false,
            skip_blocked: false,
            wait_frames: 0,
            path_goal: None,
            path_nodes: VecDeque::new(),
            path_avoid_events: true,
            path_allow_diagonal: false,
            forced: true,
        });
        for _ in 0..32 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert_eq!(scene.player.position, [6, 4]);
        assert!(
            scene.player.step.is_none(),
            "2-step 201 route must finish on tick 32 with 0 gap"
        );

        // 4. Checkpoint backward-compatibility (`#316`): legacy MapScene & ActorState JSON without Wave 3 fields
        let mut scene_val = serde_json::to_value(&scene).unwrap();
        let obj = scene_val.as_object_mut().unwrap();
        obj.remove("player_walking_speeds");
        obj.remove("event_walking_speeds");
        obj.remove("diagonal_percent");
        let player_obj = obj.get_mut("player").unwrap().as_object_mut().unwrap();
        player_obj.remove("idle_ticks");
        player_obj.remove("recent_movement");
        let legacy_scene: MapScene = serde_json::from_value(scene_val).unwrap();
        assert_eq!(legacy_scene.player_walking_speeds, DEFAULT_WALKING_SPEEDS);
        assert_eq!(legacy_scene.event_walking_speeds, DEFAULT_WALKING_SPEEDS);
        assert_eq!(legacy_scene.diagonal_percent, [100, 100]);
        assert_eq!(legacy_scene.player.idle_ticks, 0);
        assert_eq!(legacy_scene.player.recent_movement, 0);
    }

    #[test]
    fn wave4_p0a_actor_prop_9100005_to_9100008_shadow_direction_offsets_and_writeback() {
        let mut world = WorldState::new();
        // Doorway event 0 (`shadow_graphic = 0`, `direction = 2` Down) vs Shadow event 13
        // (`shadow_graphic = 2`, `direction = 8` Up): mirrors PARANOIAC CE#42/CE#52/CE#54 scans!
        let mut door_page = make_page(3, 0, 0, 0, 2);
        door_page.graphic.name = ws("Door.png");
        door_page.shadow_graphic = 0;
        let mut shadow_page = make_page(4, 0, 0, 0, 8);
        shadow_page.graphic.name = ws("Shadow.png");
        shadow_page.shadow_graphic = 2;

        let map = sample_map(
            10,
            10,
            1,
            vec![
                MapEvent {
                    span: Span::new(0, 0),
                    id: 0,
                    name: ws("Doorway"),
                    x: 2,
                    y: 2,
                    pages: vec![door_page],
                },
                MapEvent {
                    span: Span::new(0, 0),
                    id: 13,
                    name: ws("Shadow"),
                    x: 5,
                    y: 4,
                    pages: vec![shadow_page],
                },
            ],
        );
        let mut scene = MapScene::load(7, &map, make_tileset(32), None, [4, 4], &world).unwrap();
        scene.events.get_mut(&13).unwrap().actor.height_offset = 14;
        scene.events.get_mut(&13).unwrap().actor.offset_x = 11;
        scene.events.get_mut(&13).unwrap().actor.offset_y = -7;
        scene.sync_actor_props_to_world(&mut world);

        // Doorway ev=0: `9_100_005` MUST be shadow_graphic=0 (NOT direction=2!), `9_100_006` = direction=2!
        assert_eq!(
            world
                .resolve_operand(9_100_005, VarContext::default())
                .unwrap(),
            0
        );
        assert_eq!(
            world
                .resolve_operand(9_100_006, VarContext::default())
                .unwrap(),
            2
        );

        // Shadow ev=13: `9_100_130..=9_100_138` matches GamePro.exe `0x9d034b..0x9d0649`:
        // [0]=x_tile(5), [1]=y_tile(4), [2]=x_half(10), [3]=y_half(8), [4]=height(14),
        // [5]=shadow_graphic(2), [6]=direction(8), [7]=offset_x(11), [8]=offset_y(-7).
        assert_eq!(
            world
                .resolve_operand(9_100_130, VarContext::default())
                .unwrap(),
            5
        );
        assert_eq!(
            world
                .resolve_operand(9_100_131, VarContext::default())
                .unwrap(),
            4
        );
        assert_eq!(
            world
                .resolve_operand(9_100_132, VarContext::default())
                .unwrap(),
            10
        );
        assert_eq!(
            world
                .resolve_operand(9_100_133, VarContext::default())
                .unwrap(),
            8
        );
        assert_eq!(
            world
                .resolve_operand(9_100_134, VarContext::default())
                .unwrap(),
            14
        );
        assert_eq!(
            world
                .resolve_operand(9_100_135, VarContext::default())
                .unwrap(),
            2
        );
        assert_eq!(
            world
                .resolve_operand(9_100_136, VarContext::default())
                .unwrap(),
            8
        );
        assert_eq!(
            world
                .resolve_operand(9_100_137, VarContext::default())
                .unwrap(),
            11
        );
        assert_eq!(
            world
                .resolve_operand(9_100_138, VarContext::default())
                .unwrap(),
            -7
        );

        // `124 0x1000` (`query_actor`) native IDA layout (`sub_45BB90`): 5=dir, 8=shadow_graphic, 26=opacity!
        assert_eq!(scene.query_actor(13, 5).unwrap(), 8);
        assert_eq!(scene.query_actor(13, 8).unwrap(), 2);
        assert_eq!(scene.query_actor(13, 26).unwrap(), 255);

        // Writable `9_100_004..=8` fields update live ActorState & refresh `world.actor_props` immediately
        scene.write_actor_prop(13, 4, -6, &mut world);
        scene.write_actor_prop(13, 5, 5, &mut world);
        scene.write_actor_prop(13, 6, 4, &mut world);
        scene.write_actor_prop(13, 7, -3, &mut world);
        scene.write_actor_prop(13, 8, 9, &mut world);
        assert_eq!(scene.events[&13].actor.height_offset, -6);
        assert_eq!(scene.events[&13].actor.shadow_graphic, 5);
        assert_eq!(scene.events[&13].actor.direction, 4);
        assert_eq!(scene.events[&13].actor.offset_x, -3);
        assert_eq!(scene.events[&13].actor.offset_y, 9);
        assert_eq!(scene.events[&13].actor.effect_offset_pixels(), [-3, 9]);
        assert_eq!(
            world
                .resolve_operand(9_100_135, VarContext::default())
                .unwrap(),
            5
        );
        assert_eq!(
            world
                .resolve_operand(9_100_136, VarContext::default())
                .unwrap(),
            4
        );
        assert_eq!(
            world
                .resolve_operand(9_100_137, VarContext::default())
                .unwrap(),
            -3
        );
        assert_eq!(
            world
                .resolve_operand(9_100_138, VarContext::default())
                .unwrap(),
            9
        );

        // Checkpoint backward-compatibility (`#316`): legacy ActorState JSON without Wave 4 fields
        let mut val = serde_json::to_value(&scene.events[&13].actor).unwrap();
        let obj = val.as_object_mut().unwrap();
        obj.remove("shadow_graphic");
        obj.remove("offset_y");
        obj.remove("page_route");
        let legacy: ActorState = serde_json::from_value(val).unwrap();
        assert_eq!(legacy.shadow_graphic, 0);
        assert_eq!(legacy.offset_y, 0);
        assert!(legacy.page_route.is_none());
    }

    #[test]
    fn wave4_p0b_forced_201_preserves_and_restores_autonomous_page_route_and_resolves_vars() {
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        let mut world = WorldState::new();
        // SysDB type 8 (character graphics): row 5 = "CharaChip/Shadow.png"
        let mut types = Vec::new();
        for _ in 0..8 {
            types.push(DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![1000],
                rows: vec![],
            });
        }
        types.push(DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![2000],
            rows: (0..6)
                .map(|r| DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws(if r == 5 {
                        "CharaChip/Shadow.png"
                    } else {
                        "CharaChip/Blank.png"
                    })],
                })
                .collect(),
        });
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();

        // Shadow ev=13:
        // - Page 0: inactive (`Self[0] == 0`), move_type=0 (Fixed), shadow_graphic=2
        // - Page 1: active (`Self[0] == 1`), move_type=1 (Custom Route, Repeat+Skip, freq=0),
        //           routes=[RouteCommand { opcode: 17 }] (Approach Player), shadow_graphic=2
        let mut p0 = make_page(0, 0, 0, 0, 2);
        p0.graphic.name = ws("CharaChip/Blank.png");
        p0.shadow_graphic = 2;
        let mut p1 = make_page(4, 0x21, 1_100_000, 1, 2); // enabled (0x01) + op=2 (==), Self[0] == 1
        p1.graphic.name = ws("CharaChip/Shadow.png");
        p1.shadow_graphic = 2;
        p1.movement.move_type = 1;
        p1.movement.move_speed = 4;
        p1.movement.move_frequency = 0; // continuous (0 wait)
        p1.route_flags = 3; // Repeat + Skip
        p1.routes = vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 17, // Toward Player
            args: vec![],
        }];

        let map = sample_map(
            12,
            10,
            1,
            vec![MapEvent {
                span: Span::new(0, 0),
                id: 13,
                name: ws("Shadow"),
                x: 8,
                y: 4,
                pages: vec![p0, p1],
            }],
        );
        let mut scene = MapScene::load(7, &map, make_tileset(32), None, [4, 8], &world).unwrap();
        assert_eq!(scene.events[&13].actor.active_page, Some(0));
        assert!(scene.events[&13].actor.page_route.is_none());

        let mk_201 = |target: i32, flags: u8, routes: Vec<RouteCommand>| RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![target],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags,
                routes,
            })),
            extension: None,
        };

        // 1. CE#42-style forced `201` on ev=13 sets Self[0]=1 (`28 [1_100_000, 1]`) + waits 2f (`47 [2]`).
        let (_, _, wait_spawn) = scene
            .execute_route_command(
                &mk_201(
                    13,
                    6, // Skip + Wait
                    vec![
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 28,
                            args: vec![1_100_000, 1],
                        },
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 47,
                            args: vec![2],
                        },
                    ],
                ),
                &mut world,
                VarContext {
                    map_id: Some(7),
                    event_id: None,
                    common_event: Some(42),
                },
            )
            .unwrap();
        assert!(
            wait_spawn,
            "multi-tick wait route must wait until wait_frames drains"
        );
        assert_eq!(
            world
                .read_number(
                    crate::arithmetic::VarAddress::MapEvent { event: 13, slot: 0 },
                    VarContext::default()
                )
                .unwrap(),
            1
        );

        // Reselect pages WHILE forced `201` route is STILL waiting -> page switches 0 -> 1 and
        // stores autonomous `[17]` in `page_route` without clobbering the running forced route!
        scene.reselect_all_pages(&world, true).unwrap();
        assert_eq!(scene.events[&13].actor.active_page, Some(1));
        assert!(scene.events[&13].actor.page_route.is_some());
        assert!(scene.events[&13].actor.route.as_ref().unwrap().forced);

        // Drain the 2-frame wait -> forced route finishes AND automatically restores `page_route` (`[17]`)!
        for _ in 0..3 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert!(
            scene.wait_for_move_complete(),
            "autonomous page_route must not block 202/Wait"
        );
        assert!(
            scene.events[&13]
                .actor
                .route
                .as_ref()
                .is_some_and(|r| !r.forced && r.repeat && r.commands[0].opcode == 17),
            "finishing forced 201 route must restore page 1's autonomous [17] chase route"
        );
        let pos_before_chase = scene.events[&13].actor.position;

        // Tick 16 frames: Shadow actively chases left toward player at [4, 8]!
        for _ in 0..16 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        let pos_mid_chase = scene.events[&13].actor.position;
        assert!(
            pos_mid_chase[0] < pos_before_chase[0],
            "Shadow must advance toward player via restored autonomous [17]: {pos_before_chase:?} -> {pos_mid_chase:?}"
        );

        // 2. Mid-chase CE#54-style forced `201` (`flags=6` Skip+Wait, `44 [5]` graphic + `45 [cself[0]]` opacity):
        //    must bind caller common-self operand, not hang Wait, and restore `[17]` chase route!
        world
            .write_number(
                crate::arithmetic::VarAddress::Common {
                    common_id: 54,
                    slot: 0,
                },
                180,
                VarContext::default(),
            )
            .unwrap();
        let (_, _, wait_flash) = scene
            .execute_route_command(
                &mk_201(
                    13,
                    6,
                    vec![
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 44,
                            args: vec![5],
                        },
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 45,
                            args: vec![1_600_000], // caller CE#54 cself[0] == 180
                        },
                    ],
                ),
                &mut world,
                VarContext {
                    map_id: Some(7),
                    event_id: None,
                    common_event: Some(54),
                },
            )
            .unwrap();
        if scene.events[&13].actor.step.is_none() {
            assert!(
                !wait_flash,
                "instant 44/45 forced route must not wait on restored repeating page_route"
            );
        }
        // Step another 40 ticks -> graphic/opacity applied AND Shadow continues chasing all the way to player!
        for _ in 0..40 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert_eq!(scene.events[&13].actor.graphic, "CharaChip/Shadow.png");
        assert_eq!(scene.events[&13].actor.opacity, 180);
        let pos_after_flash = scene.events[&13].actor.position;
        assert!(
            pos_after_flash[0] < pos_mid_chase[0],
            "Shadow must resume chasing after CE#54 flash 201: {pos_mid_chase:?} -> {pos_after_flash:?}"
        );

        // 3. Variable-resolved `160 [V[10], V[11]]` single-step A* toward dynamic tile coordinates
        world.globals.set_number(10, 9);
        world.globals.set_number(11, 4);
        scene.events.get_mut(&13).unwrap().actor.position = [12, 8]; // tile (6, 4)
        scene.events.get_mut(&13).unwrap().actor.render_quarters = half_to_quarters([12, 8], 32);
        scene.events.get_mut(&13).unwrap().actor.step = None;
        scene
            .execute_route_command(
                &mk_201(
                    13,
                    2,
                    vec![RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 160,
                        args: vec![2_000_010, 2_000_011],
                    }],
                ),
                &mut world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(
            scene.events[&13].actor.position,
            [14, 8],
            "160 [V[10], V[11]] must resolve variables and step 1 tile toward (9,4)"
        );
    }

    #[test]
    fn wave5_p0c_event_touch_fires_on_stationary_player_for_approach_overlap_and_forced_201() {
        let mut world = WorldState::new();
        let make_touch_page = |move_type: u8, through: bool, routes: Vec<RouteCommand>| {
            let mut p = make_page(4, 0, 0, 0, 2);
            p.graphic.name = ws("CharaChip/Shadow.png");
            p.movement.move_speed = 3;
            p.movement.move_frequency = 0;
            p.movement.move_type = move_type;
            p.flags = if through { 0x08 } else { 0x00 };
            p.route_flags = 0x03; // Repeat + Skip
            p.routes = routes;
            p
        };

        let map = sample_map(
            12,
            12,
            1,
            vec![
                // ev=1: move_type=1 `[opcode 17]` Approach Player, solid, 1 tile above stationary player
                MapEvent {
                    span: Span::new(0, 0),
                    id: 1,
                    name: ws("ApproachRoute"),
                    x: 4,
                    y: 3,
                    pages: vec![make_touch_page(
                        1,
                        false,
                        vec![RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 17,
                            args: vec![],
                        }],
                    )],
                },
                // ev=2: move_type=3 Approach Player, solid, 1 tile left of stationary player
                MapEvent {
                    span: Span::new(0, 0),
                    id: 2,
                    name: ws("ApproachType3"),
                    x: 3,
                    y: 4,
                    pages: vec![make_touch_page(3, false, vec![])],
                },
                // ev=3: through=true overlapping stationary player (position overlap, no bump)
                MapEvent {
                    span: Span::new(0, 0),
                    id: 3,
                    name: ws("ThroughOverlap"),
                    x: 4,
                    y: 4,
                    pages: vec![make_touch_page(0, true, vec![])],
                },
                // ev=4: Fixed solid 1 tile right of stationary player; bumped via VM-phase forced `201`
                MapEvent {
                    span: Span::new(0, 0),
                    id: 4,
                    name: ws("Forced201Bump"),
                    x: 5,
                    y: 4,
                    pages: vec![make_touch_page(0, false, vec![])],
                },
            ],
        );

        let mut scene = MapScene::load(
            1,
            &map,
            make_tileset(32),
            None,
            [4, 4], // player stationary at full tile (4, 4) -> half-tile [8, 8]
            &world,
        )
        .unwrap();

        // Execute a VM-phase forced `201` on ev=4 stepping LEFT (opcode 1) into stationary player at [8, 8].
        let cmd_201 = RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![4],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags: 2, // Skip
                routes: vec![RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 1, // step left into [8, 8]
                    args: vec![],
                }],
            })),
            extension: None,
        };
        scene
            .execute_route_command(&cmd_201, &mut world, VarContext::default())
            .unwrap();
        assert_eq!(
            scene.events[&4].actor.pending_vm_bump,
            Some([8, 8]),
            "VM-phase forced 201 collision must latch pending_vm_bump"
        );

        // Tick once with ZERO player input (player remains stationary at [8, 8]).
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), true)
            .unwrap();
        let touches = scene.scan_touch_triggers();
        let ids: Vec<u32> = touches.iter().map(|t| t.event_id).collect();
        assert!(
            ids.contains(&1),
            "move_type=1 [17] bump must trigger Event Touch: {ids:?}"
        );
        assert!(
            ids.contains(&2),
            "move_type=3 bump must trigger Event Touch: {ids:?}"
        );
        assert!(
            ids.contains(&3),
            "through overlap must trigger Event Touch: {ids:?}"
        );
        assert!(
            ids.contains(&4),
            "VM-phase forced 201 pending_vm_bump must trigger Event Touch: {ids:?}"
        );

        // Erased trigger==4 event must NOT trigger.
        scene.execute_erase_event(3).unwrap();
        let touches_after = scene.scan_touch_triggers();
        assert!(
            !touches_after.iter().any(|t| t.event_id == 3),
            "erased event must not fire Event Touch"
        );
    }

    #[test]
    fn wave6_op270_remove_by_graphic_opacity_hide_show_save_restore_compact_and_transfer() {
        let mut world = WorldState::new();
        let map = sample_map(8, 8, 1, vec![]);
        let mut scene = MapScene::load(1, &map, make_tileset(32), None, [3, 3], &world).unwrap();

        let mk_270 = |args: Vec<i32>, strs: Vec<&str>| RawCommand {
            span: Span::new(0, 0),
            opcode: 270,
            args,
            indent: 0,
            strings: strs.into_iter().map(ws).collect(),
            terminator: 0,
            movement: None,
            extension: None,
        };

        // Populate slots 1, 2, 4 (leaving slot 3 empty)
        scene
            .execute_party_command(
                &mk_270(vec![2, 1], vec!["CharaChip/aki.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        scene
            .execute_party_command(
                &mk_270(vec![2, 2], vec!["CharaChip/misao_ghost$.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        scene
            .execute_party_command(
                &mk_270(vec![2, 4], vec!["CharaChip/kudo.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/aki.png");
        assert_eq!(
            scene.actor(-3).unwrap().graphic,
            "CharaChip/misao_ghost$.png"
        );
        assert_eq!(scene.actor(-5).unwrap().graphic, "CharaChip/kudo.png");

        // 0x74 (116): Save all 6 party graphics
        scene
            .execute_party_command(&mk_270(vec![116], vec![]), &world, VarContext::default())
            .unwrap();

        // 0x04 (4): Compact left-shifts slot 4 into slot 3
        scene
            .execute_party_command(&mk_270(vec![4], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.actor(-4).unwrap().graphic, "CharaChip/kudo.png");
        assert_eq!(scene.actor(-5).unwrap().graphic, "");

        // Mode 3 (literal, 1-arg form with backslash/case difference): remove by graphic name
        scene
            .execute_party_command(
                &mk_270(vec![3], vec!["CharaChip\\MISAO_GHOST$.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.actor(-3).unwrap().graphic, "");
        assert_eq!(scene.player.graphic, "CharaChip/aki.png");

        // Mode 3 with flags & 0x100 (string variable): remove kudo from slot 3
        world
            .globals
            .set_string(5, "CharaChip/kudo.png".into())
            .unwrap();
        scene
            .execute_party_command(
                &mk_270(vec![0x103, 3_000_005], vec![]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.actor(-4).unwrap().graphic, "");

        // 0x14 (20): Clear all 6 party graphics (including slot 1 / player)
        scene
            .execute_party_command(&mk_270(vec![20], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.player.graphic, "");

        // 0x84 (132): Restore all 6 saved party graphics
        scene
            .execute_party_command(&mk_270(vec![132], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/aki.png");
        assert_eq!(
            scene.actor(-3).unwrap().graphic,
            "CharaChip/misao_ghost$.png"
        );
        assert_eq!(scene.actor(-5).unwrap().graphic, "CharaChip/kudo.png");

        // Caterpillar ON (52), Align (36), Party flag ON (148)
        scene.actor_mut(-3).unwrap().position = [2, 2];
        scene
            .execute_party_command(&mk_270(vec![52], vec![]), &world, VarContext::default())
            .unwrap();
        scene
            .execute_party_command(&mk_270(vec![36], vec![]), &world, VarContext::default())
            .unwrap();
        scene
            .execute_party_command(&mk_270(vec![148], vec![]), &world, VarContext::default())
            .unwrap();
        assert!(scene.caterpillar_enabled);
        assert!(scene.party_flag);
        assert_eq!(scene.actor(-3).unwrap().position, scene.player.position);

        // 0x54 (84): Hide ALL 6 party actors (`opacity = 0`), preserving graphics!
        scene
            .execute_party_command(&mk_270(vec![84], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.player.opacity, 0);
        assert_eq!(scene.player.graphic, "CharaChip/aki.png");
        for fid in -7..=-3 {
            assert_eq!(scene.actor(fid).unwrap().opacity, 0);
        }

        // Carry over across map transfer preserves opacity=0, saved slots, caterpillar, party_flag
        let mut next = MapScene::load(2, &map, make_tileset(32), None, [4, 4], &world).unwrap();
        next.carry_over_party_from(&scene, [8, 8], Some(2));
        assert_eq!(next.player.opacity, 0);
        assert_eq!(next.actor(-3).unwrap().opacity, 0);
        assert!(next.caterpillar_enabled);
        assert!(next.party_flag);
        assert_eq!(
            next.saved_party_characters.get(&2).map(|(g, _)| g.as_str()),
            Some("CharaChip/misao_ghost$.png")
        );

        // 0x64 (100): Show ALL 6 party actors (`opacity = 255`); 0x44 (68) & 0xA4 (164) clear flags
        next.execute_party_command(&mk_270(vec![100], vec![]), &world, VarContext::default())
            .unwrap();
        next.execute_party_command(&mk_270(vec![68], vec![]), &world, VarContext::default())
            .unwrap();
        next.execute_party_command(&mk_270(vec![164], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(next.player.opacity, 255);
        for fid in -7..=-3 {
            assert_eq!(next.actor(fid).unwrap().opacity, 255);
        }
        assert!(!next.caterpillar_enabled);
        assert!(!next.party_flag);

        // #316 legacy serde compatibility: MapScene JSON without new fields deserializes cleanly
        let mut val = serde_json::to_value(&next).unwrap();
        let obj = val.as_object_mut().unwrap();
        obj.remove("saved_party_characters");
        obj.remove("caterpillar_enabled");
        obj.remove("party_flag");
        let legacy: MapScene = serde_json::from_value(val).unwrap();
        assert!(legacy.saved_party_characters.is_empty());
        assert!(!legacy.caterpillar_enabled);
        assert!(legacy.party_flag);
    }

    #[test]
    fn wave6_autonomous_npc_move_gated_separately_from_forced_201_routes() {
        let mut world = WorldState::new();
        let mut p_auto = make_page(0, 0, 0, 0, 6);
        p_auto.movement.move_type = 1;
        p_auto.movement.move_speed = 4;
        p_auto.movement.move_frequency = 0;
        p_auto.route_flags = 3; // Repeat + Skip
        p_auto.routes = vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 2, // step right
            args: vec![],
        }];
        let mut p_approach = make_page(0, 0, 0, 0, 4);
        p_approach.movement.move_type = 3; // Approach player
        p_approach.movement.move_speed = 4;
        p_approach.movement.move_frequency = 0;
        let p_forced = make_page(0, 0, 0, 0, 2);

        let map = sample_map(
            12,
            8,
            1,
            vec![
                MapEvent {
                    span: Span::new(0, 0),
                    id: 1,
                    name: ws("AutoRoute"),
                    x: 2,
                    y: 2,
                    pages: vec![p_auto],
                },
                MapEvent {
                    span: Span::new(0, 0),
                    id: 2,
                    name: ws("AutoApproach"),
                    x: 8,
                    y: 5,
                    pages: vec![p_approach],
                },
                MapEvent {
                    span: Span::new(0, 0),
                    id: 3,
                    name: ws("ForcedTarget"),
                    x: 2,
                    y: 6,
                    pages: vec![p_forced],
                },
            ],
        );
        let mut scene = MapScene::load(1, &map, make_tileset(32), None, [2, 5], &world).unwrap();

        // Install a forced `201` route on ev=3 stepping right twice.
        let cmd_201 = RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![3],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags: 2,
                routes: vec![
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 2,
                        args: vec![],
                    },
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 2,
                        args: vec![],
                    },
                ],
            })),
            extension: None,
        };
        scene
            .execute_route_command(&cmd_201, &mut world, VarContext::default())
            .unwrap();

        // Hold RIGHT on keyboard while BOTH player control AND autonomous NPC move are OFF
        // (simulates Main event under op=231): player & autonomous NPCs stay frozen, forced 201 runs!
        let mut right_in = InputState::default();
        right_in.logical.directions[0] = 6;
        right_in.logical.directions[5] = 1;
        for _ in 0..24 {
            scene
                .tick_with_options(
                    &mut world,
                    [320, 240],
                    Some(&right_in),
                    InputPolicy::default(),
                    false,
                    false,
                )
                .unwrap();
        }
        assert_eq!(scene.player.position, [4, 10], "player must stay frozen");
        assert_eq!(
            scene.events[&1].actor.position,
            [4, 4],
            "move_type=1 must pause when allow_autonomous_npc_move=false"
        );
        assert_eq!(
            scene.events[&2].actor.position,
            [16, 10],
            "move_type=3 must pause when allow_autonomous_npc_move=false"
        );
        assert_eq!(
            scene.events[&3].actor.position,
            [8, 12],
            "forced 201 route must still finish during Main event"
        );

        // Now enable allow_autonomous_npc_move=true while keeping allow_player_control=false
        // (simulates Main event under op=230): autonomous NPCs move, player STILL stays frozen!
        for _ in 0..16 {
            scene
                .tick_with_options(
                    &mut world,
                    [320, 240],
                    Some(&right_in),
                    InputPolicy::default(),
                    false,
                    true,
                )
                .unwrap();
        }
        assert_eq!(
            scene.player.position,
            [4, 10],
            "op=230 must NEVER unlock player keyboard movement"
        );
        assert!(
            scene.events[&1].actor.position[0] > 4,
            "move_type=1 must advance under op=230"
        );
        assert!(
            scene.events[&2].actor.position[0] < 16,
            "move_type=3 must advance under op=230"
        );
    }

    #[test]
    fn wave6_emit_draw_quads_places_followers_in_player_bucket_not_below() {
        let world = WorldState::new();
        let mut p_through = make_page(0, 0, 0, 0, 2);
        p_through.graphic.name = ws("CharaChip/extinguisher.png");
        p_through.flags = 0x08; // through -> Bucket 0

        let mut p_normal = make_page(0, 0, 0, 0, 2);
        p_normal.graphic.name = ws("CharaChip/normal_ev.png");
        p_normal.flags = 0x00; // normal -> Bucket 1

        let mut p_above = make_page(0, 0, 0, 0, 2);
        p_above.graphic.name = ws("CharaChip/above_ev.png");
        p_above.flags = 0x10; // above_player -> Bucket 2

        let mut map = sample_map(
            2,
            2,
            3,
            vec![
                MapEvent {
                    span: Span::new(0, 0),
                    id: 4,
                    name: ws("Extinguisher"),
                    x: 0,
                    y: 0,
                    pages: vec![p_through],
                },
                MapEvent {
                    span: Span::new(0, 0),
                    id: 5,
                    name: ws("NormalEvent"),
                    x: 0,
                    y: 0,
                    pages: vec![p_normal],
                },
                MapEvent {
                    span: Span::new(0, 0),
                    id: 6,
                    name: ws("AboveEvent"),
                    x: 0,
                    y: 0,
                    pages: vec![p_above],
                },
            ],
        );
        // 3 layers at (0, 0): tile 0 (prio 0), tile 1 (prio 1), tile 2 (prio 2)
        let tiles = map.tiles.as_mut().unwrap();
        tiles[0] = 0; // layer 0 (0,0)
        tiles[4] = 1; // layer 1 (0,0)
        tiles[8] = 2; // layer 2 (0,0)

        let mut ts = make_tileset(32);
        ts.flags[32] = 0x00; // base tile 0 -> prio 0
        ts.flags[33] = 0x100; // base tile 1 -> prio 1
        ts.flags[34] = 0x10; // base tile 2 -> prio 2

        let mut scene = MapScene::load(1, &map, ts, None, [0, 0], &world).unwrap();
        let mk_270 = |args: Vec<i32>, strs: Vec<&str>| RawCommand {
            span: Span::new(0, 0),
            opcode: 270,
            args,
            indent: 0,
            strings: strs.into_iter().map(ws).collect(),
            terminator: 0,
            movement: None,
            extension: None,
        };
        scene
            .execute_party_command(
                &mk_270(vec![2, 1], vec!["CharaChip/player.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        scene
            .execute_party_command(
                &mk_270(vec![2, 2], vec!["CharaChip/follower.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert!(
            scene.actor(-3).unwrap().through,
            "follower retains collision through=true"
        );

        let quads = scene
            .emit_draw_quads([32, 32], |path| {
                if path == "MapChip/base.png" {
                    Ok([256, 32])
                } else {
                    Ok([96, 128])
                }
            })
            .unwrap();
        let order: Vec<(&str, &str)> = quads
            .iter()
            .map(|q| {
                let kind = match q.layer {
                    crate::render_scene::RenderLayer::MapTilePriority0 => "p0",
                    crate::render_scene::RenderLayer::MapActorBelow { .. } => "b0",
                    crate::render_scene::RenderLayer::MapInterleaved { sub_order, .. }
                        if sub_order >= 1_000_000 =>
                    {
                        "p1"
                    }
                    crate::render_scene::RenderLayer::MapInterleaved { .. } => "b1",
                    crate::render_scene::RenderLayer::MapActorAbove { .. } => "b2",
                    crate::render_scene::RenderLayer::MapTilePriority2 => "p2",
                    _ => "other",
                };
                let tex = match &q.texture {
                    crate::render_scene::TextureRef::ImagePath(p) => p.as_str(),
                    _ => "",
                };
                (kind, tex)
            })
            .collect();
        assert_eq!(
            order,
            vec![
                ("p0", "MapChip/base.png"),
                ("b0", "CharaChip/extinguisher.png"),
                ("b1", "CharaChip/normal_ev.png"),
                ("b1", "CharaChip/follower.png"),
                ("b1", "CharaChip/player.png"),
                ("p1", "MapChip/base.png"),
                ("b2", "CharaChip/above_ev.png"),
                ("p2", "MapChip/base.png"),
            ],
            "followers must share Player's Bucket 1 (MapEvent -> Follower -> Player -> Priority-1), not Bucket 0"
        );

        // When Player enters through=true (`route 38`), both Player and Follower move to Bucket 0.
        scene.player.through = true;
        let quads_through = scene
            .emit_draw_quads([32, 32], |path| {
                if path == "MapChip/base.png" {
                    Ok([256, 32])
                } else {
                    Ok([96, 128])
                }
            })
            .unwrap();
        let follower_layer = quads_through
            .iter()
            .find(|q| {
                q.texture
                    == crate::render_scene::TextureRef::ImagePath("CharaChip/follower.png".into())
            })
            .unwrap()
            .layer;
        assert!(matches!(
            follower_layer,
            crate::render_scene::RenderLayer::MapActorBelow { .. }
        ));
    }

    #[test]
    fn wave6_route44_and_290_0x321_keep_party_slot1_synced_across_op270() {
        use wolf_data::database::{Database, DatabaseRow, DatabaseType};

        let mut world = WorldState::new();
        let mut types = Vec::new();
        for _ in 0..8 {
            types.push(DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![1000],
                rows: vec![],
            });
        }
        types.push(DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![2000],
            rows: vec![
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws("CharaChip/aki_f.png")],
                },
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws("CharaChip/aki_m.png")],
                },
            ],
        });
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();

        let map = sample_map(6, 6, 1, vec![]);
        let mut scene = MapScene::load(1, &map, make_tileset(32), None, [2, 2], &world).unwrap();
        let mk_270 = |args: Vec<i32>, strs: Vec<&str>| RawCommand {
            span: Span::new(0, 0),
            opcode: 270,
            args,
            indent: 0,
            strings: strs.into_iter().map(ws).collect(),
            terminator: 0,
            movement: None,
            extension: None,
        };

        // Initial default slot 1 = Aki-F
        scene
            .execute_party_command(
                &mk_270(vec![2, 1], vec!["CharaChip/aki_f.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/aki_f.png");

        // Switch player costume to Aki-M via `201 [-2] (route 44 [1])`
        let cmd_44 = RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            args: vec![PLAYER_ACTOR_ID],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: Some(Box::new(MoveData {
                unknown: [0; 5],
                flags: 2,
                routes: vec![RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 44,
                    args: vec![1],
                }],
            })),
            extension: None,
        };
        scene
            .execute_route_command(&cmd_44, &mut world, VarContext::default())
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/aki_m.png");
        assert_eq!(
            scene.party_characters.get(&1).map(|(g, _)| g.as_str()),
            Some("CharaChip/aki_m.png")
        );

        // Adding & removing a follower via `270 [2, 2]` / `270 [3]` must NOT revert player back to aki_f!
        scene
            .execute_party_command(
                &mk_270(vec![2, 2], vec!["CharaChip/misao_ghost$.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/aki_m.png");
        scene
            .execute_party_command(
                &mk_270(vec![3], vec!["CharaChip/misao_ghost$.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/aki_m.png");
        assert_eq!(scene.actor(-3).unwrap().graphic, "");

        // Switch player graphic via `290 0x321` -> `270 [4]` compact & `270 [3]` see updated slot 1!
        scene.execute_character_effect_290(
            0x321,
            &[0x321, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
            "CharaChip/aki_uniform.png",
            VarContext::default(),
        );
        scene
            .execute_party_command(&mk_270(vec![4], vec![]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.player.graphic, "CharaChip/aki_uniform.png");
        scene
            .execute_party_command(
                &mk_270(vec![3], vec!["CharaChip/aki_uniform.png"]),
                &world,
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(scene.player.graphic, "");
    }

    #[test]
    fn wave7_op280_shake_bitfields_op173_delayed_erase_actor_prop_0_to_3_and_legacy_serde() {
        let mut world = WorldState::new();
        let ev0 = MapEvent {
            span: Span::new(0, 0),
            id: 0,
            name: ws("ev0"),
            x: 2,
            y: 2,
            pages: vec![make_page(0, 0, 0, 0, 2)],
        };
        let map = sample_map(8, 8, 3, vec![ev0]);
        let mut scene = MapScene::load(1, &map, make_tileset(32), None, [1, 1], &world).unwrap();
        let raw = |opcode: u32, args: Vec<i32>| RawCommand {
            span: Span::new(0, 0),
            opcode,
            args,
            indent: 0,
            strings: Vec::new(),
            terminator: 0,
            movement: None,
            extension: None,
        };

        // 1. op=280 native bitfields (`GamePro.exe 0x4bd130`/`0x4a6dd0`):
        //    mode=0 (horiz), speed=4, power=3 (`amp=8`), duration=3 (`remaining=4`).
        scene
            .execute_map_effect_command(&raw(280, vec![0x043, 3]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.screen_shake.power, 8);
        assert_eq!(scene.screen_shake.remaining_ticks, 4);
        let off_h = scene.screen_shake_offset();
        assert_ne!(off_h[0], 0.0);
        assert_eq!(off_h[1], 0.0);

        // Concurrent vertical shake: mode=1, speed=4, power=2 (`amp=4`), duration=4 (`remaining=5`).
        scene
            .execute_map_effect_command(&raw(280, vec![0x142, 4]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.screen_shake.power, 8);
        assert_eq!(scene.screen_shake.vertical_power, 4);
        assert_eq!(scene.screen_shake.vertical_remaining_ticks, 5);
        let off_hv = scene.screen_shake_offset();
        assert_ne!(off_hv[0], 0.0);
        assert_ne!(off_hv[1], 0.0);

        // Mode 2 (`0x200`) immediately stops BOTH horizontal and vertical shakes.
        scene
            .execute_map_effect_command(&raw(280, vec![0x200, 10]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.screen_shake_offset(), [0.0, 0.0]);
        assert!(!scene.screen_shake.is_active());

        // `args=[0, 0]` (`duration == 0`) sets `remaining = 1` (1 tick, NEVER infinite!).
        scene
            .execute_map_effect_command(&raw(280, vec![0, 0]), &world, VarContext::default())
            .unwrap();
        assert_eq!(scene.screen_shake.remaining_ticks, 1);
        assert!(scene.screen_shake.is_active());
        scene.screen_shake.tick();
        assert!(!scene.screen_shake.is_active());
        assert_eq!(scene.screen_shake_offset(), [0.0, 0.0]);

        // 2. op=173 delayed erase (`delay_frames = 3`): stays active for 2 ticks, erases on tick 3.
        assert!(!scene.schedule_erase_event(0, 3).unwrap());
        assert!(!scene.events[&0].actor.erased);
        let eff1 = scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
        assert!(eff1.is_empty());
        assert!(!scene.events[&0].actor.erased);
        let eff2 = scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
        assert!(eff2.is_empty());
        assert!(!scene.events[&0].actor.erased);
        let eff3 = scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
        assert!(scene.events[&0].actor.erased);
        assert!(eff3.contains(&SceneEffect::EventErased {
            map_id: 1,
            event_id: 0
        }));

        // 3. `write_actor_prop` fields 0..=3 (full-tile X/Y and half-tile X/Y).
        scene.write_actor_prop(PLAYER_ACTOR_ID, 0, 4, &mut world);
        scene.write_actor_prop(PLAYER_ACTOR_ID, 1, 5, &mut world);
        assert_eq!(scene.player.position, [8, 10]);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][0], 4);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][1], 5);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][2], 8);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][3], 10);
        scene.write_actor_prop(PLAYER_ACTOR_ID, 2, 7, &mut world);
        scene.write_actor_prop(PLAYER_ACTOR_ID, 3, 9, &mut world);
        assert_eq!(scene.player.position, [7, 9]);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][2], 7);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][3], 9);

        // 4. `#316` legacy JSON deserialization for `ScreenShakeState` and `MapScene`.
        let legacy_shake: ScreenShakeState =
            serde_json::from_str(r#"{"power":4,"remaining_ticks":2,"continuous":false,"speed":1}"#)
                .unwrap();
        assert_eq!(legacy_shake.vertical_power, 0);
        assert_eq!(legacy_shake.vertical_remaining_ticks, 0);
        let mut scene_json = serde_json::to_value(&scene).unwrap();
        scene_json.as_object_mut().unwrap().remove("pending_erases");
        scene_json.as_object_mut().unwrap().remove("parallax");
        let restored: MapScene = serde_json::from_value(scene_json).unwrap();
        assert!(restored.pending_erases.is_empty());
        assert!(restored.parallax.path.is_empty());
        assert_eq!(restored.parallax.parallax_id, -1);
    }

    #[test]
    fn wave8_map_parallax_load_scroll_sync_dynamic_sys66_and_direction_channels() {
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        // 1. Build SysDB[0] (Map settings) + SysDB[13] (遠景 table) covering all 4 modes (-1, -2, -3, >=0)
        let mut world = WorldState::new();
        let make_row = |ints: Vec<i32>, strs: Vec<&str>| DatabaseRow {
            span: Span::new(0, 0),
            integers: ints,
            strings: strs.into_iter().map(ws).collect(),
        };
        let empty_type = || DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![],
            rows: vec![],
        };
        let mut types: Vec<DatabaseType> = (0..14).map(|_| empty_type()).collect();
        // SysDB[0]: fields [2000, 1000, 1001, 1002, 1003, 2001, 2002, 2003]
        types[0] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000, 1000, 1001, 1002, 1003, 2001, 2002, 2003],
            rows: vec![
                // Map 0: -3 inline 4-line spec (`詩穗梨逃亡` pattern)
                make_row(
                    vec![-1, -1, 0, -3],
                    vec!["Map0.mps", "", "", "Picture/bg1.png\r\n8\r\n-16\r\n0"],
                ),
                // Map 1: -2 keep previous
                make_row(vec![-1, -1, 0, -2], vec!["Map1.mps", "", "", ""]),
                // Map 2: row 0 in SysDB[13] (`Imouto! Life` / `ぐれいてすとキャッピー` pattern)
                make_row(vec![-1, -1, 0, 0], vec!["Map2.mps", "", "", ""]),
                // Map 3: -1 none
                make_row(vec![-1, -1, 0, -1], vec!["Map3.mps", "", "", ""]),
            ],
        };
        // SysDB[13]: fields [2000, 1000, 1001, 1002]
        types[13] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000, 1000, 1001, 1002],
            rows: vec![make_row(vec![-8, 0, 2], vec!["cg/bg_001.jpg"])],
        };
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();

        // Load Map 0 (-3 inline)
        let mut p0 = MapParallaxState::load_for_map(0, &world, None);
        assert_eq!(p0.path, "Picture/bg1.png");
        assert_eq!((p0.scroll_x, p0.scroll_y, p0.map_sync), (8, -16, 0));
        p0.image_size = [64, 64];
        p0.sync_to_world(&mut world);
        assert_eq!(world.systems.number(66), -3);
        assert_eq!(world.systems.number(67), 8);
        assert_eq!(world.systems.number(68), -16);
        assert_eq!(world.systems.string(30), "Picture/bg1.png");

        // Tick once -> acc_x = +8 (+1px), acc_y = -16 mod 512 = 496 (62px -> start_y = -2)
        p0.tick();
        let mut quads = Vec::new();
        p0.emit_quads([64, 64], [0, 0], &mut |_| Ok([64, 64]), &mut quads);
        assert_eq!(
            quads.len(),
            4,
            "shifted 64x64 tile covers 2x2 across 64x64 viewport"
        );
        assert!(
            quads
                .iter()
                .all(|q| q.layer == crate::render_scene::RenderLayer::MapParallax)
        );

        // Map 1 (-2) preserves p0 including accumulators!
        let p1 = MapParallaxState::load_for_map(1, &world, Some(&p0));
        assert_eq!(p1, p0);

        // Map 2 (SysDB[13] row 0): map_sync = 2 -> camera X=+20 shifts parallax by -10px!
        let mut p2 = MapParallaxState::load_for_map(2, &world, Some(&p1));
        assert_eq!(p2.path, "cg/bg_001.jpg");
        assert_eq!((p2.scroll_x, p2.scroll_y, p2.map_sync), (-8, 0, 2));
        p2.sync_to_world(&mut world);
        let mut sync_quads = Vec::new();
        p2.emit_quads([64, 64], [20, 0], &mut |_| Ok([64, 64]), &mut sync_quads);
        assert_eq!(sync_quads.len(), 2);
        match sync_quads[0].geometry {
            crate::render_scene::QuadGeometry::Rect { x, y, .. } => {
                assert!(
                    (x - (-10.0)).abs() < 1e-4,
                    "expected -10px half-speed camera sync, got {x}"
                );
                assert!((y - 0.0).abs() < 1e-4);
            }
            _ => panic!("expected rect"),
        }

        // Dynamic runtime Sys[66] = -1 clears parallax cleanly
        world.systems.set_number(66, -1);
        p2.sync_from_world(&mut world);
        assert!(p2.path.is_empty());
        assert_eq!(world.systems.string(30), "");

        // Map 3 (-1) disables parallax
        let p3 = MapParallaxState::load_for_map(3, &world, Some(&p1));
        assert!(p3.path.is_empty());

        // 2. Verify native WOLF cardinal channel order `[2]=Up(8), [3]=Down(2), [4]=Left(4), [5]=Right(6)`
        for (idx, expected) in [(2usize, 8i16), (3, 2), (4, 4), (5, 6)] {
            let mut inp = InputState::default();
            inp.logical.directions[idx] = i32::from(expected);
            assert_eq!(
                desired_player_direction(&inp, InputPolicy::default(), 4),
                expected,
                "directions[{idx}] must map to numpad dir {expected}"
            );
        }
    }

    #[test]
    fn native_map_fog_sys61_to_65_syss31_scroll_blend_and_legacy_serde() {
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        let make_row = |ints: Vec<i32>, strs: Vec<&str>| DatabaseRow {
            span: Span::new(0, 0),
            integers: ints,
            strings: strs.into_iter().map(ws).collect(),
        };
        let empty_type = || DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: Vec::new(),
            rows: Vec::new(),
        };

        let mut world = WorldState::new();
        // Native boot defaults (`imouto_game.exe` `0x471eaf..0x471ee3`)
        world.systems.set_number(61, -1);
        world.systems.set_number(62, 0);
        world.systems.set_number(63, 0);
        world.systems.set_number(64, 0);
        world.systems.set_number(65, 255);

        let mut types: Vec<DatabaseType> = (0..14).map(|_| empty_type()).collect();
        // SysDB[13] (`遠景画像`, shared by Parallax & Fog):
        // row 0: Picture/effect_fog.png, scroll_x=8, scroll_y=-16, map_sync=2
        // row 1: bare_cloud.png (tests Picture/ fallback), scroll_x=1, scroll_y=1, map_sync=0
        // row 2: Data/SystemGraphic/pipo-fog014.png (tests Data/ strip), scroll_x=0, scroll_y=0, map_sync=1
        types[13] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000, 1000, 1001, 1002],
            rows: vec![
                make_row(vec![8, -16, 2], vec!["Picture\\effect_fog.png"]),
                make_row(vec![1, 1, 0], vec!["bare_cloud.png"]),
                make_row(vec![0, 0, 1], vec!["Data/SystemGraphic/pipo-fog014.png"]),
            ],
        };
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();

        // 1. Default state is disabled with native boot opacity=255
        let mut fog = MapFogState::default();
        assert_eq!(fog.fog_id, -1);
        assert_eq!(fog.opacity, 255);
        assert_eq!(fog.blend_mode, 0);
        fog.sync_from_world(&mut world);
        let mut quads = Vec::new();
        fog.emit_quads([64, 64], [0, 0], &mut |_| Ok([64, 64]), &mut quads);
        assert!(quads.is_empty());

        // 2. Same-tick `Sys[61] = 0; Sys[64] = 1; Sys[65] = 150;` (Mermaid Swamp / Askgear pattern):
        // loads SysDB[13][0] into Sys[62..63]/SysS[31] WITHOUT clobbering Sys[64] or Sys[65]!
        world.systems.set_number(61, 0);
        world.systems.set_number(64, 1);
        world.systems.set_number(65, 150);
        fog.sync_from_world(&mut world);
        assert_eq!(fog.fog_id, 0);
        assert_eq!(fog.path, "Picture/effect_fog.png");
        assert_eq!(world.systems.string(31), "Picture/effect_fog.png");
        assert_eq!((fog.scroll_x, fog.scroll_y, fog.map_sync), (8, -16, 2));
        assert_eq!(
            (world.systems.number(62), world.systems.number(63)),
            (8, -16)
        );
        assert_eq!(world.systems.number(64), 1);
        assert_eq!(world.systems.number(65), 150);
        assert_eq!(fog.effective_blend_mode(), BlendMode::Add);
        assert_eq!(fog.effective_opacity(), 150);

        // 3. Scroll tick + map_sync=2 camera offset (`-20/2 = -10px` combined with `+1px` scroll = `-9px` -> `55px` -> `start_x = -9`)
        fog.image_size = [64, 64];
        fog.tick();
        quads.clear();
        fog.emit_quads([64, 64], [20, 0], &mut |_| Ok([64, 64]), &mut quads);
        assert_eq!(quads.len(), 4);
        assert!(quads.iter().all(|q| {
            q.layer == crate::render_scene::RenderLayer::MapFog
                && q.blend == BlendMode::Add
                && q.opacity == 150
        }));
        match quads[0].geometry {
            crate::render_scene::QuadGeometry::Rect { x, y, .. } => {
                assert!((x - (-9.0)).abs() < 1e-4, "expected x=-9.0, got {x}");
                assert!((y - (-2.0)).abs() < 1e-4, "expected y=-2.0, got {y}");
            }
            _ => panic!("expected rect"),
        }

        // 4. All 4 native blend modes (`<=0` Normal, `1` Add, `2` Sub, `>=3` Multiply) & opacity clamping
        for (raw, expected) in [
            (-5, BlendMode::Normal),
            (0, BlendMode::Normal),
            (1, BlendMode::Add),
            (2, BlendMode::Sub),
            (3, BlendMode::Multiply),
            (99, BlendMode::Multiply),
        ] {
            world.systems.set_number(64, raw);
            fog.sync_from_world(&mut world);
            assert_eq!(fog.effective_blend_mode(), expected);
        }
        world.systems.set_number(65, 400);
        fog.sync_from_world(&mut world);
        assert_eq!(fog.effective_opacity(), 255);
        world.systems.set_number(65, 0);
        fog.sync_from_world(&mut world);
        quads.clear();
        fog.emit_quads([64, 64], [0, 0], &mut |_| Ok([64, 64]), &mut quads);
        assert!(quads.is_empty(), "opacity == 0 must skip emitting quads");
        world.systems.set_number(65, -25);
        fog.sync_from_world(&mut world);
        assert_eq!(fog.effective_opacity(), 0);

        // 5. `Picture/` and `Data/` path fallback + 1x1 stretch
        world.systems.set_number(65, 180);
        world.systems.set_number(64, 2);
        world.systems.set_number(61, 1);
        fog.sync_from_world(&mut world);
        quads.clear();
        fog.emit_quads(
            [160, 120],
            [0, 0],
            &mut |p| {
                if p == "Picture/bare_cloud.png" {
                    Ok([1, 1])
                } else {
                    Err("not found".into())
                }
            },
            &mut quads,
        );
        assert_eq!(quads.len(), 1);
        assert_eq!(
            quads[0].texture,
            crate::render_scene::TextureRef::ImagePath("Picture/bare_cloud.png".into())
        );
        assert_eq!(quads[0].blend, BlendMode::Sub);
        assert_eq!(quads[0].opacity, 180);
        assert_eq!(
            quads[0].geometry,
            crate::render_scene::QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 160.0,
                height: 120.0,
            }
        );

        world.systems.set_number(61, 2);
        fog.sync_from_world(&mut world);
        quads.clear();
        fog.emit_quads(
            [64, 64],
            [0, 0],
            &mut |p| {
                if p == "SystemGraphic/pipo-fog014.png" {
                    Ok([64, 64])
                } else {
                    Err("not found".into())
                }
            },
            &mut quads,
        );
        assert_eq!(quads.len(), 1);
        assert_eq!(
            quads[0].texture,
            crate::render_scene::TextureRef::ImagePath("SystemGraphic/pipo-fog014.png".into())
        );

        // 6. Direct `SysS[31]` 1-line write sets `Sys[61] = -2` and preserves Sys[62..=65] & map_sync
        world.systems.set_number(62, 5);
        world.systems.set_number(63, -3);
        world
            .systems
            .set_string(31, "Picture\\mist.png".into())
            .unwrap();
        fog.sync_from_world(&mut world);
        assert_eq!(fog.fog_id, -2);
        assert_eq!(world.systems.number(61), -2);
        assert_eq!(fog.path, "Picture/mist.png");
        assert_eq!(world.systems.string(31), "Picture/mist.png");
        assert_eq!((fog.scroll_x, fog.scroll_y, fog.map_sync), (5, -3, 1));

        // 7. Direct `SysS[31]` 4-line inline spec sets path/scroll/map_sync (clamped -999..=999)
        // and writes normalized line 0 back to `SysS[31]` (`0x4ca187`).
        world
            .systems
            .set_string(31, "Picture\\storm.png\r\n4\r\n-6\r\n1500".into())
            .unwrap();
        fog.sync_from_world(&mut world);
        assert_eq!(fog.fog_id, -2);
        assert_eq!(world.systems.number(61), -2);
        assert_eq!(fog.path, "Picture/storm.png");
        assert_eq!(world.systems.string(31), "Picture/storm.png");
        assert_eq!((fog.scroll_x, fog.scroll_y, fog.map_sync), (4, -6, 999));
        assert_eq!(
            (world.systems.number(62), world.systems.number(63)),
            (4, -6)
        );

        // 8. Clearing via `Sys[61] = -1` clears path & `SysS[31]` while keeping `Sys[64]`/`Sys[65]`
        // (`妹とご主人さま。 CE#258` pattern).
        world.systems.set_number(61, -1);
        world.systems.set_number(64, 1);
        world.systems.set_number(65, 100);
        fog.sync_from_world(&mut world);
        assert!(fog.path.is_empty());
        assert_eq!(world.systems.string(31), "");
        assert_eq!(world.systems.number(64), 1);
        assert_eq!(world.systems.number(65), 100);

        // 9. Clearing custom fog via empty `SysS[31] = ""` resets `Sys[61] = -1`
        world
            .systems
            .set_string(31, "Picture/temp.png".into())
            .unwrap();
        fog.sync_from_world(&mut world);
        assert_eq!(world.systems.number(61), -2);
        world.systems.set_string(31, String::new()).unwrap();
        fog.sync_from_world(&mut world);
        assert_eq!(world.systems.number(61), -1);
        assert!(fog.path.is_empty());

        // 10. `#316` legacy JSON deserialization (empty JSON object defaults to fog_id=-1, opacity=255)
        let legacy_fog: MapFogState = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy_fog, MapFogState::default());

        // Legacy `MapScene` JSON with `"fog"` key removed still deserializes cleanly, and
        // `emit_draw_quads_with_zoom` emits `RenderLayer::MapFog` strictly after tiles!
        let mut map = sample_map(2, 2, 3, Vec::new());
        let tiles = map.tiles.as_mut().unwrap();
        tiles[0] = 0;
        let mut ts = make_tileset(16);
        ts.images[0] = ws("MapChip/base.png");
        let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
        let mut val = serde_json::to_value(&scene).unwrap();
        assert!(val.as_object_mut().unwrap().remove("fog").is_some());
        let restored: MapScene = serde_json::from_value(val).unwrap();
        assert_eq!(restored.fog, MapFogState::default());

        // Enable fog on `scene`, advance 1 tick, and verify `RenderLayer::MapFog` quads emit!
        world.systems.set_number(61, 0);
        world.systems.set_number(64, 1);
        world.systems.set_number(65, 160);
        scene
            .tick_with_options(
                &mut world,
                [64, 64],
                None,
                InputPolicy::default(),
                false,
                false,
            )
            .unwrap();
        let scene_quads = scene
            .emit_draw_quads_with_zoom([64, 64], None, |p| {
                if p == "MapChip/base.png" {
                    Ok([256, 256])
                } else {
                    Ok([64, 64])
                }
            })
            .unwrap();
        let fog_quads: Vec<_> = scene_quads
            .iter()
            .filter(|q| q.layer == crate::render_scene::RenderLayer::MapFog)
            .collect();
        assert!(!fog_quads.is_empty());
        assert!(
            fog_quads
                .iter()
                .all(|q| q.blend == BlendMode::Add && q.opacity == 160)
        );
        // Verify MapFog emits after all tile quads
        let last_tile_idx = scene_quads
            .iter()
            .rposition(|q| {
                matches!(
                    q.layer,
                    crate::render_scene::RenderLayer::MapTilePriority0
                        | crate::render_scene::RenderLayer::MapTilePriority2
                )
            })
            .expect("expected map tile quads");
        let first_fog_idx = scene_quads
            .iter()
            .position(|q| q.layer == crate::render_scene::RenderLayer::MapFog)
            .expect("expected fog quads");
        assert!(first_fog_idx > last_tile_idx);
    }

    #[test]
    fn wave13_op290_character_effects_all_13_new_submodes() {
        let mut world = WorldState::new();
        let map = sample_map(6, 6, 3, Vec::new());
        let ts = make_tileset(16);
        let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();
        scene.player.graphic = "CharaChip/hero.png".into();
        let ctx = VarContext::default();

        // 0x41: Additive opacity offset tween (`-100` over 4 ticks from base opacity 255 -> 155).
        scene.execute_character_effect_290(0x041, &[0x041, 4, PLAYER_ACTOR_ID, 0, -100], "", ctx);
        assert_eq!(scene.player.effective_opacity(), 255);
        for _ in 0..4 {
            scene.player.tick_effects();
        }
        assert_eq!(scene.player.opacity_offset, -100);
        assert_eq!(scene.player.effective_opacity(), 155);
        assert_eq!(scene.player.to_render_input(32).unwrap().opacity, 155);
        // Instant 0x41 clamp to 0
        scene.execute_character_effect_290(0x041, &[0x041, 0, PLAYER_ACTOR_ID, 0, -255], "", ctx);
        assert_eq!(scene.player.effective_opacity(), 0);
        scene.execute_character_effect_290(0x041, &[0x041, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
        assert_eq!(scene.player.effective_opacity(), 255);

        // 0x81: Force walk animation while stationary (`force_walk_anim && walk_anim`).
        scene.player.anim_speed = 5; // period = 3 ticks
        scene.player.frame = 1;
        scene.execute_character_effect_290(0x081, &[0x081, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
        assert!(scene.player.force_walk_anim);
        for _ in 0..3 {
            scene
                .tick_with_options(
                    &mut world,
                    [320, 240],
                    None,
                    InputPolicy::default(),
                    false,
                    false,
                )
                .unwrap();
        }
        assert_eq!(
            scene.player.frame, 2,
            "0x81 with walk_anim=true must advance idle frame"
        );
        // Disabling walk_anim while force_walk_anim=true freezes non-standing pose without resetting
        scene.execute_character_effect_290(0x0b1, &[0x0b1, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
        assert!(!scene.player.walk_anim);
        for _ in 0..6 {
            scene
                .tick_with_options(
                    &mut world,
                    [320, 240],
                    None,
                    InputPolicy::default(),
                    false,
                    false,
                )
                .unwrap();
        }
        assert_eq!(
            scene.player.frame, 2,
            "force_walk_anim must suppress idle reset"
        );
        // Clearing 0x81 restores normal idle reset to standing_frame
        scene.execute_character_effect_290(0x081, &[0x081, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
        for _ in 0..5 {
            scene
                .tick_with_options(
                    &mut world,
                    [320, 240],
                    None,
                    InputPolicy::default(),
                    false,
                    false,
                )
                .unwrap();
        }
        assert_eq!(scene.player.frame, scene.player.standing_frame);

        // 0x91..=0x131 flag/property setters
        scene.execute_character_effect_290(0x091, &[0x091, 0, PLAYER_ACTOR_ID, 0, 8], "", ctx);
        assert_eq!(scene.player.direction, 8);
        scene.execute_character_effect_290(0x091, &[0x091, 0, PLAYER_ACTOR_ID, 0, 5], "", ctx);
        assert_eq!(
            scene.player.direction, 8,
            "invalid direction 5 must be ignored"
        );

        scene.execute_character_effect_290(0x0a1, &[0x0a1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
        scene.execute_character_effect_290(0x0b1, &[0x0b1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
        scene.execute_character_effect_290(0x0c1, &[0x0c1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
        scene.execute_character_effect_290(0x0d1, &[0x0d1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
        scene.execute_character_effect_290(0x0e1, &[0x0e1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
        assert!(scene.player.step_anim);
        assert!(scene.player.walk_anim);
        assert!(scene.player.direction_fix);
        assert!(scene.player.through);
        assert!(scene.player.above_player);

        scene.execute_character_effect_290(0x0f1, &[0x0f1, 0, PLAYER_ACTOR_ID, 0, 99], "", ctx);
        scene.execute_character_effect_290(0x101, &[0x101, 0, PLAYER_ACTOR_ID, 0, 4], "", ctx);
        scene.execute_character_effect_290(0x111, &[0x111, 0, PLAYER_ACTOR_ID, 0, 5], "", ctx);
        scene.execute_character_effect_290(0x121, &[0x121, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
        scene.execute_character_effect_290(0x131, &[0x131, 0, PLAYER_ACTOR_ID, 0, 3], "", ctx);
        assert_eq!(scene.player.move_speed, 6);
        assert_eq!(scene.player.move_frequency, 4);
        assert_eq!(scene.player.anim_speed, 5);
        assert_eq!(scene.player.step_width, 1);
        assert_eq!(scene.player.standing_frame, 2);
        assert_eq!(scene.player.frame, 2);
        scene.execute_character_effect_290(0x121, &[0x121, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
        assert_eq!(scene.player.step_width, 2);
    }

    fn make_wave13_event(id: u32, tx: u32, ty: u32, shadow_graphic: u8) -> MapEvent {
        let mut page = make_page(0, 0, 0, 0, 2);
        page.movement.move_speed = 5;
        page.shadow_graphic = shadow_graphic;
        MapEvent {
            span: Span::new(0, 0),
            id,
            name: ws(&format!("Ev{id}")),
            x: tx,
            y: ty,
            pages: vec![page],
        }
    }

    fn make_wave13_config(cfg_bytes: Vec<u8>) -> GameConfig {
        GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: cfg_bytes,
            string_count: 8,
            title: ws("Wave13"),
            decrypt_key_len: 0,
            font: ws(""),
            fallback_fonts: vec![],
            default_character_graphic: ws("CharaChip/hero.png"),
            extra_strings: vec![],
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words: vec![0; 48],
            internal_offsets: [0, 0],
            opaque_tail: vec![],
            opaque_tail_span: Span::new(0, 0),
        }
    }

    fn make_wave13_route_cmd(target: i32, routes: Vec<RouteCommand>) -> RawCommand {
        RawCommand {
            span: Span::new(0, 0),
            opcode: 201,
            indent: 0,
            args: vec![target],
            strings: vec![],
            movement: Some(Box::new(MoveData {
                flags: 0,
                unknown: [0; 5],
                routes,
            })),
            extension: None,
            terminator: 0,
        }
    }

    fn make_wave13_party_cmd(flag: i32) -> RawCommand {
        RawCommand {
            span: Span::new(0, 0),
            opcode: 270,
            indent: 0,
            args: vec![flag],
            strings: vec![],
            movement: None,
            extension: None,
            terminator: 0,
        }
    }

    #[test]
    fn wave13_route_59_61_62_pathfinding_and_absolute_jump() {
        let mut world = WorldState::new();
        // 6x6 map: row y=1 has solid blocker NPC at tile (2, 1), surrounded by walls at y=0 and y=2
        // except on open lower area for diagonal test.
        let mut map = sample_map(6, 6, 1, Vec::new());
        let mut ts = make_tileset(16);
        // Tile 0 passable (flag 0), tile 1 solid wall (flag 0x0F at base slot 17 for 16-slot tileset)
        ts.flags[17] = 0x0F;
        if let Some(tiles) = map.tiles.as_mut() {
            for x in 0..6 {
                // Map tiles are column-major `(x * height + y)`!
                tiles[x * 6] = 1; // y=0 wall
                tiles[x * 6 + 2] = 1; // y=2 wall
            }
        }
        map.events = vec![
            make_wave13_event(1, 0, 1, 0), // Runner for Route 59
            make_wave13_event(2, 2, 1, 0), // Solid blocker inside 1-tile corridor
            make_wave13_event(3, 0, 3, 0), // Runner for Route 61 (8-way diagonal on 4-dir map!)
            make_wave13_event(4, 0, 4, 0), // Runner for Route 62 (absolute jump)
        ];
        let mut cfg_bytes = vec![0; 42];
        cfg_bytes[0] = 32;
        cfg_bytes[1] = 4; // player 4-dir
        cfg_bytes[2] = 4; // event 4-dir
        cfg_bytes[7] = 3;
        cfg_bytes[8] = 1; // full-tile steps
        let cfg = make_wave13_config(cfg_bytes);
        let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [5, 5], &world).unwrap();
        scene.native_version = Some(358);

        // 1. Route 60 is blocked by solid Event 2 inside corridor, whereas Route 59 ignores Event 2!
        assert!(
            scene
                .find_path_with_options(1, [0, 2], [4, 1], false, true, false, false)
                .is_none(),
            "avoid_events=true must be blocked by solid corridor NPC"
        );
        let route_59 = make_wave13_route_cmd(
            1,
            vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 59,
                args: vec![4, 1],
            }],
        );
        scene
            .execute_route_command(&route_59, &mut world, VarContext::default())
            .unwrap();
        for _ in 0..80 {
            scene
                .tick_with_options(
                    &mut world,
                    [320, 240],
                    None,
                    InputPolicy::default(),
                    false,
                    true,
                )
                .unwrap();
        }
        assert_eq!(
            scene.events[&1].actor.position,
            [8, 2],
            "Route 59 must ignore blocking NPC and reach tile (4,1)"
        );

        // 2. Route 61 uses 8-way diagonal A* even though cfg[1]=cfg[2]=4!
        let diag_path = scene
            .find_path_with_options(3, [0, 6], [2, 5], false, true, false, true)
            .expect("8-way diagonal path should succeed");
        assert_eq!(diag_path.len(), 2, "expected 2 steps with diagonal move");
        let route_61 = make_wave13_route_cmd(
            3,
            vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 61,
                args: vec![2, 5],
            }],
        );
        scene
            .execute_route_command(&route_61, &mut world, VarContext::default())
            .unwrap();
        // First step from (0,3) toward (2,5) must be diagonal DR -> tile (1,4) = half [2,8]!
        assert_eq!(
            scene.events[&3].actor.position,
            [2, 8],
            "Route 61 first step must move diagonally to half-tile [2, 8]"
        );
        for _ in 0..40 {
            scene
                .tick_with_options(
                    &mut world,
                    [320, 240],
                    None,
                    InputPolicy::default(),
                    false,
                    true,
                )
                .unwrap();
        }
        assert_eq!(scene.events[&3].actor.position, [4, 10]);

        // 3. Route 62 jumps directly to absolute tile [4, 4] and resets pixel offsets on v>=358!
        scene.events.get_mut(&4).unwrap().actor.offset_x = 9;
        scene.events.get_mut(&4).unwrap().actor.offset_y = -6;
        let route_62 = make_wave13_route_cmd(
            4,
            vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 62,
                args: vec![4, 4],
            }],
        );
        scene
            .execute_route_command(&route_62, &mut world, VarContext::default())
            .unwrap();
        let ev4 = &scene.events[&4].actor;
        assert!(
            ev4.jump.is_some(),
            "Route 62 must initiate parabolic JumpState"
        );
        assert_eq!(
            ev4.position,
            [8, 8],
            "Route 62 must land on absolute tile (4,4)"
        );
        assert_eq!(
            (ev4.offset_x, ev4.offset_y),
            (0, 0),
            "v>=358 Route 62 resets offsets"
        );
        assert_eq!(ev4.direction, 6);
    }

    #[test]
    fn wave13_event_directions_cfg2_independent_from_player_cfg1() {
        let mut world = WorldState::new();
        let ev = make_wave13_event(1, 3, 3, 0);
        let map = sample_map(8, 8, 3, vec![ev]);
        let ts = make_tileset(16);

        // Native WOLF (`Game.exe` `sub_441780` / `sub_446270` / `sub_475DD0`, e.g. `LiEat`):
        // cfg[1]=4 (4-dir sprite sheets & facing), cfg[2]=8 (8-dir movement for player & events).
        let mut cfg_bytes = vec![0; 42];
        cfg_bytes[0] = 32;
        cfg_bytes[1] = 4;
        cfg_bytes[2] = 8;
        cfg_bytes[7] = 3;
        cfg_bytes[8] = 1;
        let cfg = make_wave13_config(cfg_bytes.clone());
        let mut scene = MapScene::load(0, &map, ts.clone(), Some(&cfg), [1, 1], &world).unwrap();
        assert_eq!(scene.directions, 4);
        assert_eq!(scene.effective_event_directions(), 8);
        assert_eq!(scene.directions_for_actor(PLAYER_ACTOR_ID), 8);
        assert_eq!(scene.directions_for_actor(1), 8);

        // Route 12 = face diagonal DL (1): both player and Event 1 fold facing to cardinal 2
        // on 4-dir sprite sheets (`cfg[1] == 4`) so sprite emission never receives invalid diagonals.
        let face_dl = |target: i32| {
            make_wave13_route_cmd(
                target,
                vec![RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 12,
                    args: vec![],
                }],
            )
        };
        scene
            .execute_route_command(&face_dl(PLAYER_ACTOR_ID), &mut world, VarContext::default())
            .unwrap();
        scene
            .execute_route_command(&face_dl(1), &mut world, VarContext::default())
            .unwrap();
        assert_eq!(
            scene.player.direction, 2,
            "4-dir sprite sheet must fold player DL facing to cardinal"
        );
        assert_eq!(
            scene.events[&1].actor.direction, 2,
            "4-dir sprite sheet must fold event DL facing to cardinal"
        );

        // Diagonal movement step (UR = 9) STILL moves diagonally `[+2, -2]` because `cfg[2] == 8`,
        // while keeping sprite facing cardinal (`8`) and rendering cleanly on 4-dir sheets.
        let ev_start = scene.events[&1].actor.position;
        assert!(scene.try_start_step(1, 9, false));
        assert_eq!(
            scene.events[&1].actor.position,
            [ev_start[0] + 2, ev_start[1] - 2]
        );
        assert!(matches!(scene.events[&1].actor.direction, 2 | 4 | 6 | 8));
        scene.events.get_mut(&1).unwrap().actor.graphic = "CharaChip/chou1.png".into();
        scene
            .emit_draw_quads([320, 240], |p| {
                if p.contains("CharaChip") {
                    Ok([42, 80])
                } else {
                    Ok([256, 256])
                }
            })
            .unwrap();

        // Reverse: cfg[1]=8 (8-dir sprite sheets & facing), cfg[2]=4 (4-dir movement)
        cfg_bytes[1] = 8;
        cfg_bytes[2] = 4;
        let cfg2 = make_wave13_config(cfg_bytes);
        let mut scene2 = MapScene::load(0, &map, ts, Some(&cfg2), [1, 1], &world).unwrap();
        scene2
            .execute_route_command(&face_dl(PLAYER_ACTOR_ID), &mut world, VarContext::default())
            .unwrap();
        scene2
            .execute_route_command(&face_dl(1), &mut world, VarContext::default())
            .unwrap();
        assert_eq!(
            scene2.player.direction, 1,
            "8-dir sprite sheet must keep player diagonal DL"
        );
        assert_eq!(
            scene2.events[&1].actor.direction, 1,
            "8-dir sprite sheet must keep event diagonal DL"
        );
    }

    #[test]
    fn wave13_caterpillar_sys37_spacing_and_align_reset() {
        let mut world = WorldState::new();
        world.systems.set_number(37, 1);
        let map = sample_map(12, 6, 3, Vec::new());
        let ts = make_tileset(16);
        let mut scene = MapScene::load(0, &map, ts, None, [1, 2], &world).unwrap();
        scene.player.move_speed = 6; // fast steps for concise tick loop
        let ctx = VarContext::default();
        // Native WOLF boots with party following active (`party_flag == true`) without needing `270 [148]`.
        assert!(scene.party_flag);
        assert!(!scene.caterpillar_enabled);
        // Verify `270 [164]` pauses and `270 [148]` resumes party following cleanly.
        scene
            .execute_party_command(&make_wave13_party_cmd(164), &world, ctx)
            .unwrap();
        assert!(!scene.party_flag);
        scene
            .execute_party_command(&make_wave13_party_cmd(148), &world, ctx)
            .unwrap();
        assert!(scene.party_flag);

        let step_right_once = |scene: &mut MapScene, world: &mut WorldState| {
            let mut input = InputState::default();
            input.logical.directions[0] = 6;
            scene
                .tick_with_options(
                    world,
                    [320, 240],
                    Some(&input),
                    InputPolicy::default(),
                    true,
                    false,
                )
                .unwrap();
            while scene.player.step.is_some()
                || scene.party_followers.values().any(|f| f.step.is_some())
            {
                scene
                    .tick_with_options(
                        world,
                        [320, 240],
                        None,
                        InputPolicy::default(),
                        false,
                        false,
                    )
                    .unwrap();
            }
        };

        // Spacing = 1: walk 3 steps right ([2,4] -> [4,4] -> [6,4] -> [8,4])
        step_right_once(&mut scene, &mut world);
        assert_eq!(scene.player.position, [4, 4]);
        assert_eq!(scene.party_followers[&-3].position, [2, 4]);
        step_right_once(&mut scene, &mut world);
        assert_eq!(scene.player.position, [6, 4]);
        assert_eq!(scene.party_followers[&-3].position, [4, 4]);
        assert_eq!(scene.party_followers[&-4].position, [2, 4]);
        step_right_once(&mut scene, &mut world);
        assert_eq!(scene.player.position, [8, 4]);
        assert_eq!(scene.party_followers[&-3].position, [6, 4]);
        assert_eq!(scene.party_followers[&-4].position, [4, 4]);

        // Align caterpillar (270 [36]) clears breadcrumb trail and snaps followers to player
        scene
            .execute_party_command(&make_wave13_party_cmd(36), &world, ctx)
            .unwrap();
        assert!(scene.player_trail.is_empty());
        assert_eq!(scene.party_followers[&-3].position, [8, 4]);
        assert_eq!(scene.party_followers[&-4].position, [8, 4]);

        // Spacing = 2 (`Sys[37] = 2`): follower -3 lags 2 full steps behind player!
        world.systems.set_number(37, 2);
        step_right_once(&mut scene, &mut world); // [10, 4]
        assert_eq!(scene.party_followers[&-3].position, [8, 4]);
        step_right_once(&mut scene, &mut world); // [12, 4]
        assert_eq!(scene.party_followers[&-3].position, [8, 4]);
        step_right_once(&mut scene, &mut world); // [14, 4]
        assert_eq!(scene.party_followers[&-3].position, [10, 4]);
        assert_eq!(scene.party_followers[&-4].position, [8, 4]);

        // Parallel formation mode (270 [52]): follower -3 steps in the SAME direction simultaneously!
        scene
            .execute_party_command(&make_wave13_party_cmd(52), &world, ctx)
            .unwrap();
        step_right_once(&mut scene, &mut world); // player [14,4]->[16,4], follower -3 [10,4]->[12,4]
        assert_eq!(scene.player.position, [16, 4]);
        assert_eq!(scene.party_followers[&-3].position, [12, 4]);

        // Disable party following (270 [164]): followers stay stationary when player walks!
        scene
            .execute_party_command(&make_wave13_party_cmd(68), &world, ctx)
            .unwrap();
        scene
            .execute_party_command(&make_wave13_party_cmd(164), &world, ctx)
            .unwrap();
        step_right_once(&mut scene, &mut world); // player [16,4]->[18,4], followers stay put
        assert_eq!(scene.player.position, [18, 4]);
        assert_eq!(scene.party_followers[&-3].position, [12, 4]);
    }

    #[test]
    fn wave13_character_shadows_cfg5_sysdb9_and_camera_center_sys131() {
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        let make_row = |path: &str| DatabaseRow {
            span: Span::new(0, 0),
            integers: Vec::new(),
            strings: vec![ws(path)],
        };
        let empty_type = || DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: Vec::new(),
            rows: Vec::new(),
        };

        let mut world = WorldState::new();
        let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_type()).collect();
        types[9] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: vec![
                make_row(""),
                make_row("CharaChip\\shadow_s.png"),
                make_row("CharaChip\\shadow_l.png"),
            ],
        };
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();
        world.systems.set_number(36, 1); // player shadow = 1
        for slot in 87..=91 {
            world.systems.set_number(slot, -1); // inherit player shadow
        }
        world.systems.set_number(88, 2); // follower -4 explicit shadow = 2

        let ev = make_wave13_event(1, 6, 5, 2);
        let map = sample_map(20, 20, 3, vec![ev]);
        let mut ts = make_tileset(16);
        ts.images[0] = ws("MapChip/base.png");
        let mut cfg_bytes = vec![0; 42];
        cfg_bytes[0] = 32;
        cfg_bytes[1] = 4;
        cfg_bytes[2] = 4;
        cfg_bytes[5] = 1; // shadows enabled!
        cfg_bytes[7] = 3;
        cfg_bytes[8] = 1;
        let cfg = make_wave13_config(cfg_bytes);

        let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [8, 8], &world).unwrap();
        scene.party_followers.get_mut(&-3).unwrap().graphic = "CharaChip/ally1.png".into();
        scene.party_followers.get_mut(&-4).unwrap().graphic = "CharaChip/ally2.png".into();
        scene.update_camera([320, 240]);

        let dims = |p: &str| -> Result<[u32; 2], String> {
            match p {
                "MapChip/base.png" => Ok([256, 256]),
                "CharaChip/shadow_s.png" | "CharaChip/shadow_l.png" => Ok([32, 16]),
                _ => Ok([96, 128]),
            }
        };
        let quads = scene.emit_draw_quads([320, 240], dims).unwrap();
        let small_shadows: Vec<_> = quads
            .iter()
            .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_s.png".into()))
            .collect();
        let large_shadows: Vec<_> = quads
            .iter()
            .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_l.png".into()))
            .collect();
        assert_eq!(
            small_shadows.len(),
            2,
            "player + follower -3 (Sys[87]=-1) must share shadow_s"
        );
        assert_eq!(
            large_shadows.len(),
            2,
            "follower -4 (Sys[88]=2) + event 1 must use shadow_l"
        );
        assert!(
            small_shadows
                .iter()
                .all(|q| matches!(q.layer, RenderLayer::MapInterleaved { sub_order, .. } if sub_order < 0)),
            "shadow quads must render strictly below actors (sub_order < 0)"
        );

        // Lifting player via height_offset shrinks shadow while keeping it grounded
        let base_w = match small_shadows[0].geometry {
            QuadGeometry::Rect { width, .. } => width,
            _ => panic!("expected rect"),
        };
        scene.player.height_offset = 32;
        let lifted_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
        let lifted_shadow = lifted_quads
            .iter()
            .find(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_s.png".into()))
            .unwrap();
        let lifted_w = match lifted_shadow.geometry {
            QuadGeometry::Rect { width, .. } => width,
            _ => panic!("expected rect"),
        };
        assert!(
            lifted_w < base_w,
            "shadow must shrink gently as actor rises ({lifted_w} < {base_w})"
        );

        // Bidirectional ActorProp field 5 sync with Sys[36] / Sys[87]
        scene.write_actor_prop(PLAYER_ACTOR_ID, 5, 2, &mut world);
        scene.write_actor_prop(-3, 5, 2, &mut world);
        assert_eq!(world.systems.number(36), 2);
        assert_eq!(world.systems.number(87), 2);

        // Disabled cfg[5]=0 emits zero shadow quads
        scene.shadows_enabled = false;
        let no_shadow_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
        assert!(
            no_shadow_quads.iter().all(|q| q.texture
                != TextureRef::ImagePath("CharaChip/shadow_s.png".into())
                && q.texture != TextureRef::ImagePath("CharaChip/shadow_l.png".into())),
            "cfg[5]==0 must suppress character shadow quads"
        );

        // Sys[131..=132] camera center X/Y pixel offset
        let base_cam = scene.camera.position;
        world.systems.set_number(131, 24);
        world.systems.set_number(132, -16);
        scene.sync_camera_center_offset(&world);
        scene.refresh_camera_position([320, 240]);
        assert_eq!(scene.camera.position, [base_cam[0] + 24, base_cam[1] - 16]);
    }

    #[test]
    fn wave13_legacy_316_serde_compat_all_new_fields() {
        let world = WorldState::new();
        let map = sample_map(4, 4, 3, vec![make_wave13_event(1, 2, 2, 0)]);
        let ts = make_tileset(16);
        let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();
        scene.shadow_paths.insert(1, "CharaChip/shadow.png".into());
        scene.player_trail.push_front(([2, 2], 6));
        scene.player.route = Some(ActiveRoute {
            commands: vec![],
            cursor: 0,
            repeat: false,
            skip_blocked: false,
            wait_frames: 0,
            path_goal: None,
            path_nodes: VecDeque::new(),
            path_avoid_events: false,
            path_allow_diagonal: true,
            forced: true,
        });
        let mut val = serde_json::to_value(&scene).unwrap();
        let obj = val.as_object_mut().unwrap();
        for key in [
            "event_directions",
            "shadows_enabled",
            "shadow_paths",
            "camera_center_offset",
            "player_trail",
            "last_player_step_dir",
        ] {
            assert!(obj.remove(key).is_some(), "expected MapScene key {key}");
        }
        let player_obj = obj.get_mut("player").unwrap().as_object_mut().unwrap();
        for key in ["opacity_offset", "opacity_offset_tween", "force_walk_anim"] {
            assert!(
                player_obj.remove(key).is_some(),
                "expected ActorState key {key}"
            );
        }
        let route_obj = player_obj
            .get_mut("route")
            .unwrap()
            .as_object_mut()
            .unwrap();
        for key in ["path_avoid_events", "path_allow_diagonal"] {
            assert!(
                route_obj.remove(key).is_some(),
                "expected ActiveRoute key {key}"
            );
        }
        let restored: MapScene = serde_json::from_value(val).unwrap();
        assert_eq!(restored.effective_event_directions(), restored.directions);
        assert!(!restored.shadows_enabled);
        assert!(restored.shadow_paths.is_empty());
        assert_eq!(restored.camera_center_offset, [0, 0]);
        assert!(restored.player_trail.is_empty());
        assert_eq!(restored.player.opacity_offset, 0);
        assert!(!restored.player.force_walk_anim);
        let restored_route = restored.player.route.as_ref().unwrap();
        assert!(restored_route.path_avoid_events);
        assert!(!restored_route.path_allow_diagonal);
    }

    #[test]
    fn wave13b_event_name_by_id_actor_names_sync_and_query_actor_18_to_30() {
        let mut world = WorldState::new();
        let mut ev1 = make_wave13_event(7, 2, 2, 0);
        ev1.name = ws("Helena");
        ev1.pages[0].movement.move_speed = 4;
        ev1.pages[0].movement.move_frequency = 2;
        ev1.pages[0].movement.animation_speed = 5;
        ev1.pages[0].graphic.opacity = 180;
        ev1.pages[0].flags = 0x08; // through = true
        let mut ev2 = make_wave13_event(8, 3, 2, 0);
        ev2.name = ws("Ghost");
        ev2.pages[0].graphic.name = ws(""); // graphicless!
        let map = sample_map(8, 8, 1, vec![ev1, ev2]);
        let ts = make_tileset(16);
        let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();

        // 1. event_name_by_id + world.actor_names sync
        assert_eq!(scene.event_name_by_id(7), Some("Helena"));
        assert_eq!(scene.event_name_by_id(8), Some("Ghost"));
        assert_eq!(scene.event_name_by_id(999), None);
        scene.sync_actor_props_to_world(&mut world);
        assert_eq!(
            world.actor_names.get(&7).map(String::as_str),
            Some("Helena")
        );
        assert_eq!(world.actor_names.get(&8).map(String::as_str), Some("Ghost"));

        // 2. query_actor selectors 18..=30 on graphic-bearing event 7
        {
            let a = &mut scene.events.get_mut(&7).unwrap().actor;
            a.frame = 2;
            a.offset_x = 13;
            a.offset_y = -7;
            a.height_offset = 10;
        }
        assert_eq!(scene.query_actor(7, 18).unwrap(), 3); // patterns
        assert_eq!(scene.query_actor(7, 19).unwrap(), 4); // chara direction rows
        assert_eq!(scene.query_actor(7, 20).unwrap(), 3); // dir=2 (row 0), frame=2 -> cell 3
        // Verify row = direction mapping (`Itsuka Mita Yume` `CE#381` icon replacement, IDA `sub_9B1FE0`):
        scene.events.get_mut(&7).unwrap().actor.direction = 4; // row 1
        assert_eq!(scene.query_actor(7, 20).unwrap(), 6); // 1*3 + 2 + 1 = 6
        scene.events.get_mut(&7).unwrap().actor.direction = 6; // row 2
        scene.events.get_mut(&7).unwrap().actor.frame = 1;
        assert_eq!(scene.query_actor(7, 20).unwrap(), 8); // 2*3 + 1 + 1 = 8
        scene.events.get_mut(&7).unwrap().actor.direction = 8; // row 3
        scene.events.get_mut(&7).unwrap().actor.frame = 0;
        assert_eq!(scene.query_actor(7, 20).unwrap(), 10); // 3*3 + 0 + 1 = 10
        // T.png / TX.png / $.png sheet modes & tile_id >= 0:
        scene.events.get_mut(&7).unwrap().actor.graphic = "CharaChip/HeroT.png".into();
        assert_eq!(scene.query_actor(7, 18).unwrap(), 4); // patterns + 1
        assert_eq!(scene.query_actor(7, 20).unwrap(), 13); // idle standing col 0, row 3 -> 3*4 + 0 + 1
        scene.events.get_mut(&7).unwrap().actor.graphic = "CharaChip/Hero$.png".into();
        assert_eq!(scene.query_actor(7, 18).unwrap(), 1);
        assert_eq!(scene.query_actor(7, 19).unwrap(), 1);
        assert_eq!(scene.query_actor(7, 20).unwrap(), 1);
        scene.events.get_mut(&7).unwrap().actor.graphic = "CharaChip/helena.png".into();
        scene.events.get_mut(&7).unwrap().actor.direction = 2;
        scene.events.get_mut(&7).unwrap().actor.frame = 2;
        scene.events.get_mut(&7).unwrap().actor.forced_cell = Some(9);
        assert_eq!(scene.query_actor(7, 20).unwrap(), 9); // honors forced_cell within cols*rows
        assert_eq!(scene.query_actor(7, 21).unwrap(), 13); // offset_x
        assert_eq!(scene.query_actor(7, 22).unwrap(), -7); // offset_y
        assert_eq!(scene.query_actor(7, 23).unwrap(), 4); // move_speed
        assert_eq!(scene.query_actor(7, 24).unwrap(), 2); // move_frequency
        assert_eq!(scene.query_actor(7, 25).unwrap(), 5); // anim_speed
        assert_eq!(scene.query_actor(7, 26).unwrap(), 180); // opacity
        assert_eq!(scene.query_actor(7, 27).unwrap(), 1); // through

        // Graphicless event 8 returns 0 for graphic-dependent selectors 18..=22
        scene.events.get_mut(&8).unwrap().actor.offset_x = 99;
        scene.events.get_mut(&8).unwrap().actor.offset_y = -44;
        for sel in 18..=22 {
            assert_eq!(
                scene.query_actor(8, sel).unwrap(),
                0,
                "graphicless sel {sel} must be 0"
            );
        }

        // 3. Selectors 28/29 apply zoom around center + screen shake (`GamePro.exe 0xa00408`)
        let raw_x = scene.query_actor(7, 6).unwrap();
        let raw_y = scene.query_actor(7, 7).unwrap() - 10; // minus height_offset
        let zoom = SceneZoom {
            center: [0.0, 0.0],
            scale_percent: 200.0,
        };
        assert_eq!(
            scene.query_actor_with_zoom(7, 28, Some(zoom)).unwrap(),
            raw_x * 2
        );
        assert_eq!(
            scene.query_actor_with_zoom(7, 29, Some(zoom)).unwrap(),
            raw_y * 2
        );

        // 4. Selector 30 directional passability bitmask (all 4 directions open in middle of map)
        assert_eq!(scene.query_actor(7, 30).unwrap(), 0b1111);
    }

    #[test]
    fn sys49_chara_y_offset_and_sys50_immediate_route_bypass() {
        let mut world = WorldState::new();
        let ev1 = make_wave13_event(7, 2, 2, 0);
        let map = sample_map(8, 8, 1, vec![ev1]);
        let ts = make_tileset(16);
        let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();

        let dims = |path: &str| {
            if path.contains("base.png") {
                Ok([256, 256])
            } else {
                Ok([96, 128])
            }
        };
        let base_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
        let base_y = base_quads
            .iter()
            .find_map(|q| match (&q.texture, &q.geometry) {
                (TextureRef::ImagePath(p), QuadGeometry::Rect { y, .. })
                    if p.contains("npc.png") =>
                {
                    Some(*y)
                }
                _ => None,
            })
            .expect("npc quad present");

        world.systems.set_number(49, -8);
        scene.sync_camera_center_offset(&world);
        let shifted_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
        let shifted_y = shifted_quads
            .iter()
            .find_map(|q| match (&q.texture, &q.geometry) {
                (TextureRef::ImagePath(p), QuadGeometry::Rect { y, .. })
                    if p.contains("npc.png") =>
                {
                    Some(*y)
                }
                _ => None,
            })
            .expect("shifted npc quad present");
        assert!(
            (shifted_y - (base_y - 8.0)).abs() < 1e-3,
            "Sys[49]=-8 must shift character quad Y by -8px (base={base_y}, shifted={shifted_y})"
        );
    }

    #[test]
    fn issues27_29_35_small_map_camera_zero_and_actor_query_selectors_8_and_11_to_17() {
        let world = WorldState::new();
        let mut ev = make_wave13_event(5, 2, 2, 4);
        ev.pages[0].conditions.trigger = 3; // PlayerTouch
        ev.pages[0].collision_width = 1;
        ev.pages[0].collision_height = 2;
        // 15x12 map with tile16 = 240x192 inside 1280x720 viewport (Nasu / Kioku small map)
        let map = sample_map(15, 12, 1, vec![ev]);
        let ts = make_tileset(16);
        let mut scene = MapScene::load(0, &map, ts, None, [7, 8], &world).unwrap();
        scene.refresh_camera_position([1280, 720]);
        assert_eq!(scene.camera.position, [0, 0]);

        // #27: `124 0x1000` native selectors 8, 11..=17
        assert_eq!(scene.query_actor(5, 8).unwrap(), 4); // shadow_graphic (NOT opacity 255!)
        assert_eq!(
            scene
                .query_actor_with_context(5, 11, None, Some([1280, 720]))
                .unwrap(),
            1
        ); // on-screen
        assert_eq!(scene.query_actor(5, 12).unwrap(), 1); // 1-based active page
        assert_eq!(scene.query_actor(5, 13).unwrap(), 3); // PlayerTouch trigger
        assert_eq!(scene.query_actor(5, 14).unwrap(), 1); // trigger_expansion[0]
        assert_eq!(scene.query_actor(5, 15).unwrap(), 2); // trigger_expansion[1]
        assert_eq!(scene.query_actor(5, 16).unwrap(), 1); // standing frame
        assert_eq!(scene.query_actor(5, 17).unwrap(), 0); // stationary

        // Party actor returns 0 for event-only selectors 12..=15
        assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 12).unwrap(), 0);
        assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 13).unwrap(), 0);
    }

    #[test]
    fn issue36_make_event_copy_rename_delete_and_find_path_dir() {
        let mut world = WorldState::new();
        let src_ev = make_wave13_event(5, 1, 1, 0);
        let map = sample_map(8, 8, 1, vec![src_ev]);
        let ts = make_tileset(16);
        let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
        let ctx = crate::world::VarContext::default();

        // Double-slash `<<MAKE_EVENT_X=3/Y=2//COPY=5/SHADE=180>>` (Alice treasure tower pattern)
        world
            .execute_string_command_with_context(
                &wolf_data::RawCommand {
                    span: wolf_data::Span { start: 0, end: 0 },
                    opcode: 122,
                    indent: 0,
                    args: vec![3_000_000, 0x40200],
                    strings: vec![wolf_data::WolfString {
                        text: "<<MAKE_EVENT_X=3/Y=2//COPY=5/SHADE=180>>".into(),
                        raw: Vec::new(),
                        encoding: wolf_data::TextEncoding::Utf8,
                        span: wolf_data::Span { start: 0, end: 0 },
                    }],
                    terminator: 0,
                    movement: None,
                    extension: None,
                },
                ctx,
                None,
                None,
                crate::world::SpecialQueryContext {
                    scene: Some(&mut scene),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(world.globals.string(0), "0");
        assert_eq!(scene.program_event_id_for(0), 5);
        assert_eq!(scene.events[&0].actor.position, [6, 4]);
        // IDA `0xa2294b..0xa229de`: `/SHADE=180` sets `shadow_graphic` (`180`), leaving `opacity == 255`.
        assert_eq!(scene.events[&0].actor.shadow_graphic, 180);
        assert_eq!(scene.events[&0].actor.opacity, 255);

        // `/COPY=-1` clones current `ctx.event_id`, `/TR=2` maps to `3` (PlayerTouch),
        // `/1X1SIZE` sets `flags |= 0x20` (`half_height`), and `/HALF` does not set `0x40`.
        let copy_self_ctx = crate::world::VarContext {
            map_id: Some(0),
            event_id: Some(5),
            common_event: None,
        };
        world
            .execute_string_command_with_context(
                &wolf_data::RawCommand {
                    span: wolf_data::Span { start: 0, end: 0 },
                    opcode: 122,
                    indent: 0,
                    args: vec![3_000_002, 0x40200],
                    strings: vec![wolf_data::WolfString {
                        text: "<<MAKE_EVENT_X=5/Y=4/HALF/1X1SIZE/TR=2/COPY=-1>>".into(),
                        raw: Vec::new(),
                        encoding: wolf_data::TextEncoding::Utf8,
                        span: wolf_data::Span { start: 0, end: 0 },
                    }],
                    terminator: 0,
                    movement: None,
                    extension: None,
                },
                copy_self_ctx,
                None,
                None,
                crate::world::SpecialQueryContext {
                    scene: Some(&mut scene),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(world.globals.string(2), "1");
        assert_eq!(scene.program_event_id_for(1), 5);
        assert_eq!(scene.events[&1].actor.position, [5, 4]);
        assert_eq!(scene.events[&1].event.pages[0].conditions.trigger, 3);
        assert_eq!(scene.events[&1].event.pages[0].flags & 0xE0, 0x20);

        // Rename + lookup ID by name
        world
            .execute_string_command_with_context(
                &wolf_data::RawCommand {
                    span: wolf_data::Span { start: 0, end: 0 },
                    opcode: 122,
                    indent: 0,
                    args: vec![3_000_001, 0x40200],
                    strings: vec![wolf_data::WolfString {
                        text: "<<SET_EVENT_NAME_ID=0>>Chest01".into(),
                        raw: Vec::new(),
                        encoding: wolf_data::TextEncoding::Utf8,
                        span: wolf_data::Span { start: 0, end: 0 },
                    }],
                    terminator: 0,
                    movement: None,
                    extension: None,
                },
                ctx,
                None,
                None,
                crate::world::SpecialQueryContext {
                    scene: Some(&mut scene),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(world.globals.string(1), "1 <<OK>>");
        assert_eq!(scene.events[&0].event.name.text, "Chest01");

        // `<<FIND_PATH_DIR4/SX=0/SY=0/EX=2/EY=0>>` -> "66" (right, right)
        assert_eq!(
            scene.find_path_dir_query(PLAYER_ACTOR_ID, 0, 0, 2, 0, false, false, None),
            "66"
        );

        // Delete dynamic event 0 succeeds; static event 5 cannot be deleted!
        assert_eq!(scene.delete_dynamic_event(0), Ok(0));
        assert_eq!(
            scene.delete_dynamic_event(5),
            Err("<<CanNotDelete>> Not <<MAKE_EVENT..>> Event")
        );
    }

    #[test]
    fn owh_sys104_sys105_camera_writes_clamp_and_persist_when_locked() {
        let mut world = WorldState::new();
        let ev = make_wave13_event(3, 5, 5, 0);
        let map = sample_map(40, 30, 1, vec![ev]);
        let ts = make_tileset(32);
        let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();
        scene.update_camera([640, 480]);
        assert_eq!(scene.camera.position, [0, 0]);

        // 1. Lock camera (`281 mode=2`) and write `Sys[104]=500`, `Sys[105]=300`:
        //    clamps into `[0..=40*32-640=640, 0..=30*32-480=480]` and persists across ticks!
        let lock_cmd = RawCommand {
            span: Span::new(0, 0),
            opcode: 281,
            args: vec![2, 0, 0],
            indent: 0,
            strings: Vec::new(),
            terminator: 0,
            movement: None,
            extension: None,
        };
        scene
            .execute_camera_command(&lock_cmd, &world, VarContext::default())
            .unwrap();
        world
            .write_number(
                crate::arithmetic::VarAddress::System(104),
                500,
                VarContext::default(),
            )
            .unwrap();
        world
            .write_number(
                crate::arithmetic::VarAddress::System(105),
                9999,
                VarContext::default(),
            )
            .unwrap();
        scene.apply_pending_world_writes(&mut world);
        assert_eq!(scene.camera.position, [500, 480]);
        assert_eq!(world.systems.number(104), 500);
        assert_eq!(world.systems.number(105), 480);

        // Persists across end-of-tick refresh AND next tick's `update_camera` while locked!
        scene.refresh_camera_position([640, 480]);
        assert_eq!(scene.camera.position, [500, 480]);
        scene.update_camera([640, 480]);
        assert_eq!(scene.camera.position, [500, 480]);

        // 2. Looping axis bounds match `Game.exe` `sub_440F10`:
        //    X in `[-vp/2 + 1 ..= map_px - vp/2]`, Y in `[-vp/2 - 1 ..= map_px - vp/2 + 1]`.
        scene.loop_axes = [true, true];
        scene.write_camera_axis(0, -500, &mut world);
        scene.write_camera_axis(1, -500, &mut world);
        assert_eq!(scene.camera.position, [-319, -241]);

        // 3. `write_actor_graphic` updates map event, clears `tile_id`, syncs `world.actor_graphics`,
        //    and also supports player (`SysS[10]`) & follower slots.
        scene.events.get_mut(&3).unwrap().actor.tile_id = 42;
        scene.write_actor_graphic(3, "CharaChip/King.png".into(), &mut world);
        assert_eq!(scene.events[&3].actor.graphic, "CharaChip/King.png");
        assert_eq!(scene.events[&3].actor.tile_id, -1);
        assert_eq!(
            world.actor_graphics.get(&3).map(String::as_str),
            Some("CharaChip/King.png")
        );
        scene.write_actor_graphic(PLAYER_ACTOR_ID, "CharaChip/Hero.png".into(), &mut world);
        assert_eq!(scene.player.graphic, "CharaChip/Hero.png");
        assert_eq!(world.systems.string(10), "CharaChip/Hero.png");
    }

    #[test]
    fn phase2_query_tile_124_selectors_3_11_to_30_150_to_162() {
        let world = WorldState::new();
        let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
        // Autotile slot 1 (`raw = 200_000..299_999`) lives at `images[1]`
        ts.images[1] = ws("MapChip/water_FRAME=10.png");
        // For WOLF3 (`slots = 32`), base tile `k` uses tileset slot `32 + k`:
        let slot_of = |base: usize| WOLF3_TILESET_SLOTS + base;
        // base 10: passable floor, tag 3, counter (0x80)
        ts.flags[slot_of(10)] = 0x80;
        ts.tags[slot_of(10)] = 3;
        // base 11: blocked wall (0x0F) + above-char bit (0x10 -> sel 17 bit 0 = +1), tag 5
        ts.flags[slot_of(11)] = 0x0F | 0x10;
        ts.tags[slot_of(11)] = 5;
        // base 12: all 5 attribute bits set (0x10 | 0x40 | 0x80 | 0x100 | 0x200) -> 1+8+16+2+4 = 31
        ts.flags[slot_of(12)] = 0x10 | 0x40 | 0x80 | 0x100 | 0x200;
        ts.tags[slot_of(12)] = 9;
        // base 13: star pass-through (0x200) + dir blocks Up(0x08) & Right(0x04)
        ts.flags[slot_of(13)] = 0x200 | 0x08 | 0x04;
        // base 14: quadrant passable tile (0x20) + Down(0x01) blocked
        ts.flags[slot_of(14)] = 0x20 | 0x01;
        // base 15: layer-4 tag 11, 0x40 => bit 3 (+8)
        ts.flags[slot_of(15)] = 0x40;
        ts.tags[slot_of(15)] = 11;

        // Events:
        // ev 2 at full-tile (3, 2) -> half (6, 4), solid, half_height = false (lower half hitbox), collision_width=2, collision_height=2
        let mut ev2 = make_wave13_event(2, 3, 2, 0);
        ev2.pages[0].flags = 0;
        ev2.pages[0].graphic.name = ws("CharaChip/npc.png");
        ev2.pages[0].collision_width = 2;
        ev2.pages[0].collision_height = 2;
        // ev 4 at full-tile (3, 2) as well (higher ID -> ev 2 wins tie-break!)
        let mut ev4 = make_wave13_event(4, 3, 2, 0);
        ev4.pages[0].flags = 0;
        ev4.pages[0].graphic.name = ws("CharaChip/npc.png");
        // ev 6 at full-tile (4, 2) -> half (8, 4), through (0x08) + full-height (0x20)
        let mut ev6 = make_wave13_event(6, 4, 2, 0);
        ev6.pages[0].flags = 0x08 | 0x20;
        ev6.pages[0].graphic.name = ws("CharaChip/npc.png");

        // 5-layer 8x8 map (WOLF `Map.tiles` is column-major: `layer * (w * h) + x * h + y`;
        // upper layers default to `100_000` transparent autotile slot 0 so layer 0 is not masked!)
        let mut map = sample_map(8, 8, 5, vec![ev2, ev4, ev6]);
        let tiles = map.tiles.as_mut().unwrap();
        for t in &mut tiles[64..] {
            *t = 100_000;
        }
        let idx = |layer: usize, x: usize, y: usize| layer * 64 + x * 8 + y;
        // (1, 1): layer0=base 10 (counter), layer1=200_000 (autotile slot 1), layer3=base 12, layer4=base 15
        tiles[idx(0, 1, 1)] = 10;
        tiles[idx(1, 1, 1)] = 200_000;
        tiles[idx(3, 1, 1)] = 12;
        tiles[idx(4, 1, 1)] = 15;
        // (2, 1): wall on layer 0 (base 11)
        tiles[idx(0, 2, 1)] = 11;
        // (5, 5): layer0=base 14 (0x20 quadrant + Down 0x01), layer1=base 13 (star 0x200 + Up 0x08 + Right 0x04)
        tiles[idx(0, 5, 5)] = 14;
        tiles[idx(1, 5, 5)] = 13;

        let mut scene = MapScene::load(1, &map, ts, None, [0, 0], &world).unwrap();
        scene.set_autotile_anim_frames(1, 4);

        // sel 3: tile + solid event passability (0 = passable, 1 = blocked)
        assert_eq!(scene.query_tile_124(0x0003_2000, 1, 1), 0); // open tile
        assert_eq!(scene.query_tile_124(0x0003_2000, 2, 1), 1); // blocked by wall tile
        assert_eq!(scene.query_tile_124(0x0003_2000, 3, 2), 1); // blocked by solid event 2
        assert_eq!(scene.query_tile_124(0x0003_2000, 4, 2), 0); // through event 6 does not block

        // sel 11..=16: autotile queries on (1, 1) (slot 1, 4 frames, _FRAME=10; bit 0x20 = half-tile)
        assert_eq!(scene.query_tile_124(0x000B_2000, 1, 1), 1111); // full-tile pattern (0000 + 1111)
        assert_eq!(scene.query_tile_124(0x000B_2020, 2, 2), 1); // half-tile pattern
        assert_eq!(scene.query_tile_124(0x000C_2000, 1, 1), 1); // tick 0 -> 1-based frame 1
        scene.tick = 10;
        assert_eq!(scene.query_tile_124(0x000C_2000, 1, 1), 2); // tick 10 -> frame 2
        scene.tick = 40;
        assert_eq!(scene.query_tile_124(0x000C_2000, 1, 1), 1); // wraps back to frame 1
        assert_eq!(scene.query_tile_124(0x000D_2000, 1, 1), 4); // frame count
        assert_eq!(scene.query_tile_124(0x000E_2000, 1, 1), -1); // full-tile mode -> -1
        assert!(scene.query_tile_124(0x000E_2020, 2, 2) >= 0); // half-tile sheet cell index
        assert_eq!(scene.query_tile_124(0x000F_2000, 1, 1), 80); // 20 * 4
        assert_eq!(scene.query_tile_124(0x0010_2000, 1, 1), 1); // topmost autotile slot ID = 1
        // Non-autotile coordinate -> -1
        assert_eq!(scene.query_tile_124(0x0010_2000, 0, 0), -1);
        assert_eq!(scene.query_tile_124(0x000D_2000, 0, 0), -1);

        // sel 17, 18, 19, 28, 29: BASE tileset attribute 5-bit mask (immune to op=240!)
        assert_eq!(scene.query_tile_124(0x0011_2000, 1, 1), 16); // layer 0 base 10: 0x80 -> +16
        assert_eq!(scene.query_tile_124(0x0011_2000, 2, 1), 1); // layer 0 base 11: 0x10 -> +1
        assert_eq!(scene.query_tile_124(0x001C_2000, 1, 1), 31); // layer 3 base 12: all 5 bits -> 31
        assert_eq!(scene.query_tile_124(0x001D_2000, 1, 1), 8); // layer 4 base 15: 0x40 -> +8
        // Mutate live tileset flags (op=240 override) — base attribute mask MUST remain unchanged!
        scene.tileset.flags[slot_of(11)] = 0;
        assert_eq!(scene.query_tile_124(0x0011_2000, 2, 1), 1);
        scene.tileset.flags[slot_of(11)] = 0x0F | 0x10;
        // OOB returns -1 for base attribute mask
        assert_eq!(scene.query_tile_124(0x0011_2000, -1, 0), -1);

        // sel 20: 4-dir step passability bitmask (+1 U, +2 L, +4 R, +8 D)
        // Full-tile (1, 1): Right=(2,1) is blocked wall; Up/Left/Down open => 1 + 2 + 8 = 11
        assert_eq!(scene.query_tile_124(0x0014_2000, 1, 1), 1 | 2 | 8);
        // Half-tile at (2, 2) (`sample_x in [2,3] -> tx = 1, sample_y = 3 -> ty = 1`, open tile (1, 1)):
        // stepping Right to (3, 2) overlaps wall at full (2, 1) (`sample_x = 4 -> tx = 2`) -> bit 4 blocked;
        // stepping Left to (1, 2) stays open -> bit 2 set!
        scene.player.half_height = true;
        let mask_half_fullh = scene.query_tile_124(0x0014_2020, 2, 2);
        assert_eq!(mask_half_fullh & 4, 0); // Right into wall blocked
        assert_ne!(mask_half_fullh & 2, 0); // Left open
        scene.player.half_height = false;
        let mask_half_halfh = scene.query_tile_124(0x0014_2020, 2, 2);
        assert_eq!(mask_half_halfh & 4, 0); // Right into wall blocked
        assert_ne!(mask_half_halfh & 2, 0); // Left open

        // sel 21: counter tile (0x80)
        assert_eq!(scene.query_tile_124(0x0015_2000, 1, 1), 1);
        assert_eq!(scene.query_tile_124(0x0015_2000, 0, 0), 0);

        // sel 22, 23: tile center -> logical screen X/Y with camera & zoom (tile_px = 32)
        scene.camera.position = [16, 8];
        let zoom = Some(SceneZoom {
            center: [160.0, 120.0],
            scale_percent: 200.0,
        });
        assert_eq!(scene.query_tile_124_ext(0x0016_2000, 1, 1, None), 32);
        assert_eq!(scene.query_tile_124_ext(0x0017_2000, 1, 1, None), 40);
        assert_eq!(scene.query_tile_124_ext(0x0016_2000, 1, 1, zoom), -96);
        assert_eq!(scene.query_tile_124_ext(0x0017_2000, 1, 1, zoom), -40);

        // sel 24, 25, 26, 27: layers 3 & 4 tile number (external slot) and terrain tag
        assert_eq!(scene.query_tile_124(0x0018_2000, 1, 1), slot_of(12) as i32); // layer 3 tile
        assert_eq!(scene.query_tile_124(0x0019_2000, 1, 1), slot_of(15) as i32); // layer 4 tile
        assert_eq!(scene.query_tile_124(0x001A_2000, 1, 1), 9); // layer 3 tag
        assert_eq!(scene.query_tile_124(0x001B_2000, 1, 1), 11); // layer 4 tag
        // OOB fallback is 0 (NOT -1!)
        assert_eq!(scene.query_tile_124(0x0018_2000, 99, 99), 0);
        assert_eq!(scene.query_tile_124(0x001B_2000, 99, 99), 0);

        // sel 30: in-place stacked directional passability at (5, 5):
        // layer 1 (base 13, 0x200 star): blocks Up (0x08 -> -1) & Right (0x04 -> -4)
        // layer 0 (base 14, 0x20 quadrant + 0x01 BR blocked): full-tile `0x20` clears all 4 dirs to 0!
        // Half-tile at TL quadrant (10, 10) -> bit 8 clear on layer 0, so Up/Right blocked by layer 1, Left(2)+Down(8) remain!
        assert_eq!(scene.query_tile_124(0x001E_2000, 5, 5), 0);
        let stacked_half = scene.query_tile_124(0x001E_2020, 10, 10);
        assert_eq!(stacked_half & 1, 0); // Up blocked by layer 1 (0x08)
        assert_eq!(stacked_half & 4, 0); // Right blocked by layer 1 (0x04)
        assert_ne!(stacked_half & 2, 0); // Left passable
        assert_ne!(stacked_half & 8, 0); // Down passable
        // BR quadrant (11, 11) matches 0x01 on layer 0 -> all blocked (0)!
        assert_eq!(scene.query_tile_124(0x001E_2020, 11, 11), 0);

        // sel 150, 151: screen (x, y) -> event ID
        // ev2 & ev4 are at full (3, 2) => world [96..128, 64..96]; with camera [16, 8] => screen [80..112, 56..88].
        // ev2 has half_height=false => y_min = tile_px/2 = 16 => hit Y is screen [72..88).
        assert_eq!(scene.query_tile_124_ext(0x0096_2000, 90, 60, None), -1); // upper half misses non-full-height ev2
        assert_eq!(scene.query_tile_124_ext(0x0096_2000, 90, 76, None), 2); // lower half hits min(ev2, ev4) == 2
        // sel 151 adds trigger expansion (collision_width=2 => exp_x = 32px, collision_height=2 => exp_y = 32px):
        assert_eq!(scene.query_tile_124_ext(0x0097_2000, 60, 76, None), 2); // 20px left of ev2 hits with expansion!
        assert_eq!(scene.query_tile_124_ext(0x0096_2000, 60, 76, None), -1); // sel 150 does NOT expand!
        // ev6 at (4, 2) => screen [112..144, 56..88), half_height=true => upper half Y=60 hits ev6!
        assert_eq!(scene.query_tile_124_ext(0x0096_2000, 120, 60, None), 6);

        // sel 152..=155, 161, 162: screen (x, y) -> map tile / half-tile / world pixel
        assert_eq!(scene.query_tile_124_ext(0x0098_2000, 32, 40, None), 1); // full X
        assert_eq!(scene.query_tile_124_ext(0x0099_2000, 32, 40, None), 1); // full Y
        assert_eq!(scene.query_tile_124_ext(0x009A_2000, 32, 40, None), 3); // half X
        assert_eq!(scene.query_tile_124_ext(0x009B_2000, 32, 40, None), 3); // half Y
        assert_eq!(scene.query_tile_124_ext(0x00A1_2000, 32, 40, None), 48); // world X
        assert_eq!(scene.query_tile_124_ext(0x00A2_2000, 32, 40, None), 48); // world Y
        // With 2x zoom around (160, 120): screen (-96, -40) maps back to world (48, 48)!
        assert_eq!(scene.query_tile_124_ext(0x00A1_2000, -96, -40, zoom), 48);
        assert_eq!(scene.query_tile_124_ext(0x00A2_2000, -96, -40, zoom), 48);

        // Unknown 0x2000 selectors (31..=149, >= 163) return 0 (NOT -1!)
        assert_eq!(scene.query_tile_124(0x001F_2000, 1, 1), 0);
        assert_eq!(scene.query_tile_124(0x0095_2000, 1, 1), 0);
        assert_eq!(scene.query_tile_124(0x00A3_2000, 1, 1), 0);
    }

    #[test]
    fn phase2_chara_290_pixel_move_overlays_sys34_cfg34_map_mask_and_tile_validation() {
        let mut world = WorldState::new();
        let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
        ts.flags[WOLF3_TILESET_SLOTS + 11] = 0x0F; // solid wall (base tile 11)

        let mut ev1 = make_wave13_event(1, 2, 2, 0);
        ev1.pages[0].graphic.name = ws("CharaChip/npc.png");
        let mut ev_tile = make_wave13_event(2, 6, 2, 0);
        ev_tile.pages[0].graphic.tile_id = 5; // tile event -> "<TILE>37"

        let mut map = sample_map(10, 10, 1, vec![ev1, ev_tile]);
        // Column-major: wall at full (x=4, y=2), leaving 1 open tile (3, 2) to the right of ev1 at (2, 2)
        map.tiles.as_mut().unwrap()[4 * 10 + 2] = 11;
        let mut scene = MapScene::load(1, &map, ts, None, [0, 0], &world).unwrap();
        scene.player.graphic = "CharaChip/hero.png".into();

        // 1. 0x071 collision-checked pixel movement: ev1 at full (2,2) = half (4,4) = px (64,64).
        //    Wall is at full (4,2) = half (8,4) = px 128. Moving +40px moves +32px and stops cleanly before wall!
        let moved = scene.move_actor_pixels(1, 40, 0);
        assert_eq!(
            moved,
            [32, 0],
            "expected exact 32px partial stop before wall at (4,2)"
        );
        assert_eq!(scene.events[&1].actor.render_quarters[0] / 4, 96);
        assert_eq!(scene.events[&1].actor.recent_movement, 4);

        // 2. 0x011 shake: dur=0 clamps leg to 1 (does NOT clear while count > 0); count >= 100_000 loops forever!
        scene.execute_character_effect_290(
            0x11,
            &[0x11, 0, PLAYER_ACTOR_ID, 0, 4, 0, 100_000],
            "",
            VarContext::default(),
        );
        assert!(scene.player.shake.is_some());
        for _ in 0..20 {
            scene
                .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
                .unwrap();
        }
        assert!(scene.player.shake.is_some()); // still oscillating infinitely!
        scene.execute_character_effect_290(
            0x11,
            &[0x11, 2, PLAYER_ACTOR_ID, 0, 4, 0, 0], // count <= 0 clears
            "",
            VarContext::default(),
        );
        assert!(scene.player.shake.is_none());

        // 3. 0x041 unclamped opacity delta (clamped at render in effective_opacity)
        scene.execute_character_effect_290(
            0x41,
            &[0x41, 0, 1, 0, -300, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&1].actor.opacity_offset, -300);
        assert_eq!(scene.events[&1].actor.effective_opacity(), 0);

        // 4. 0x131 sets 1-based standing_frame & frame unconditionally (3 -> 0-based frame 2)
        scene.execute_character_effect_290(
            0x131,
            &[0x131, 0, 1, 0, 3, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&1].actor.standing_frame, 2);
        assert_eq!(scene.events[&1].actor.frame, 2);

        // 5. 0x331 multi-layer overlays + "<CLEAR>" + slot 0 base replace + actor_overlay_layers
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, 1, 0, -1, 0, 0],
            "CharaChip/cape.png",
            VarContext::default(),
        );
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, 1, 0, 2, 0, 0],
            "CharaChip/hat.png",
            VarContext::default(),
        );
        assert_eq!(
            scene.actor_overlay_layers(1),
            Some(vec![
                (-1, "CharaChip/cape.png".into()),
                (0, "CharaChip/npc.png".into()),
                (2, "CharaChip/hat.png".into()),
            ])
        );
        // Tile event emits "<TILE>{tile_id+32}" on layer 0!
        assert_eq!(
            scene.actor_overlay_layers(2),
            Some(vec![(0, "<TILE>37".into())])
        );
        // "<CLEAR>" wipes overlays while preserving base graphic!
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, 1, 0, 0, 0, 0],
            "<CLEAR>",
            VarContext::default(),
        );
        assert_eq!(
            scene.actor_overlay_layers(1),
            Some(vec![(0, "CharaChip/npc.png".into())])
        );
        // slot == 0 replaces base graphic; 0x321 "" clears graphic & overlays when ver >= 340
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, 1, 0, 0, 0, 0],
            "CharaChip/npc2.png",
            VarContext::default(),
        );
        assert_eq!(scene.events[&1].actor.graphic, "CharaChip/npc2.png");
        scene.execute_character_effect_290(
            0x331,
            &[0x331, 0, 1, 0, 1, 0, 0],
            "CharaChip/aura.png",
            VarContext::default(),
        );
        scene.set_behavior_version(350);
        scene.execute_character_effect_290(
            0x321,
            &[0x321, 0, 1, 0, 0, 0, 0],
            "",
            VarContext::default(),
        );
        assert_eq!(scene.events[&1].actor.graphic, "");
        assert!(scene.events[&1].actor.overlay_graphics.is_empty());

        // 6. Sys[34] char_y_offset clamped to `[1 - tile_px, 0]`, applies to non-tile chara only
        let quad_y = |sc: &MapScene, tex: &str| -> f32 {
            let quads = sc
                .emit_draw_quads([320, 240], |path| {
                    if path.starts_with("MapChip/") {
                        Ok([256, 128])
                    } else {
                        Ok([128, 128])
                    }
                })
                .unwrap();
            quads
                .iter()
                .find_map(|q| match (&q.texture, q.geometry) {
                    (
                        crate::render_scene::TextureRef::ImagePath(p),
                        crate::render_scene::QuadGeometry::Rect { y, .. },
                    ) if p == tex => Some(y),
                    _ => None,
                })
                .unwrap()
        };
        let hero_y_default = quad_y(&scene, "CharaChip/hero.png");
        scene.set_char_y_offset(-999); // clamps to 1 - 32 = -31
        let hero_y_shifted = quad_y(&scene, "CharaChip/hero.png");
        assert!((hero_y_shifted - (hero_y_default - 31.0)).abs() < 0.01);
        scene.set_char_y_offset(50); // clamps to 0
        assert!((quad_y(&scene, "CharaChip/hero.png") - hero_y_default).abs() < 0.01);

        // 7. cfg[34] walk_anim_cyclic: ping-pong vs cyclic over 3 patterns
        scene.patterns = 3;
        scene.player.frame = 0;
        scene.player.anim_reverse = false;
        scene.set_walk_anim_cyclic(false);
        let mut ping_pong = Vec::new();
        for _ in 0..4 {
            advance_walk_frame(&mut scene.player, 3, false);
            ping_pong.push(scene.player.frame);
        }
        assert_eq!(ping_pong, vec![1, 2, 1, 0]);
        scene.player.frame = 0;
        scene.set_walk_anim_cyclic(true);
        let mut cyclic = Vec::new();
        for _ in 0..4 {
            advance_walk_frame(&mut scene.player, 3, true);
            cyclic.push(scene.player.frame);
        }
        assert_eq!(cyclic, vec![1, 2, 0, 1]);

        // 8. MAKE_EVENT `<TILE><N>` rejects N < 32 with exact double-space error
        let make_params = |graphic: &str| MakeEventParams {
            x: 0,
            y: 0,
            half: false,
            explicit_id: None,
            trigger: None,
            extend: None,
            copy_from: None,
            shade: None,
            one_by_one: false,
            graphic: graphic.to_owned(),
        };
        assert_eq!(
            scene.make_dynamic_event(make_params("<TILE>31"), &world),
            Err("<<Error>>  <TILE> must be >= 32".to_owned())
        );
        let (made_id, _, _) = scene
            .make_dynamic_event(make_params("<TILE>32"), &world)
            .unwrap();
        assert_eq!(scene.events[&made_id].actor.tile_id, 0);

        // 9. map_masked tags map tile quads without modifying actor.masked
        scene.set_map_masked(true);
        assert!(scene.map_masked());
        let masked_quads = scene
            .emit_draw_quads([320, 240], |path| {
                if path.starts_with("MapChip/") {
                    Ok([256, 128])
                } else {
                    Ok([128, 128])
                }
            })
            .unwrap();
        assert!(masked_quads.iter().any(|q| {
            matches!(q.layer, crate::render_scene::RenderLayer::MapTilePriority0) && q.masked
        }));
        let hero_q = masked_quads
            .iter()
            .find(|q| matches!(&q.texture, crate::render_scene::TextureRef::ImagePath(p) if p == "CharaChip/hero.png"))
            .unwrap();
        assert!(!hero_q.masked);

        // 10. actor_screen_position vs actor_ground_screen_position during jump
        scene.player.jump = Some(JumpState {
            total_ticks: 10,
            remaining_ticks: 5,
            from_quarters: scene.player.render_quarters,
            to_quarters: scene.player.render_quarters,
        });
        let air = scene.actor_screen_position(PLAYER_ACTOR_ID).unwrap();
        let ground = scene.actor_ground_screen_position(PLAYER_ACTOR_ID).unwrap();
        assert_eq!(air[0], ground[0]);
        assert!(
            air[1] < ground[1],
            "jumping actor screen Y ({air:?}) must be above ground ({ground:?})"
        );
    }

    #[test]
    fn issue57_sysdb_map_loop_axes_loaded_and_zoomed_title_map_centered() {
        // IDA `sub_9E4340` (`0x9e4e04..0x9e4e30`): `SysDB[0][map_id][3]` sets map loop axes:
        // 0 = none, 1 = X only, 2 = Y only, 3 = X & Y.
        let mut world = WorldState::new();
        let make_sysdb_with_loop = |loop_val: i32| wolf_data::Database {
            version: 196,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![wolf_data::DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![wolf_data::DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![-1, -1, loop_val],
                    strings: vec![ws("MapData/TitleMap.mps")],
                }],
            }],
            terminator: 0xC1,
        };

        let cfg = GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: vec![16, 8, 8, 1, 60, 1, 1, 3, 1, 1],
            string_count: 8,
            title: ws("Nemorial"),
            decrypt_key_len: 0,
            font: ws(""),
            fallback_fonts: Vec::new(),
            default_character_graphic: ws(""),
            extra_strings: Vec::new(),
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words: Vec::new(),
            internal_offsets: [0, 0],
            opaque_tail: Vec::new(),
            opaque_tail_span: Span::new(0, 0),
        };
        let ts = make_tileset(32);

        // 80x45 map at 16px tiles = 1280x720 (exact viewport size), forest placed at x=0..27, y=0..18.
        let mut tiles = vec![104_444_i32; 80 * 45];
        for x in 0..27usize {
            for y in 0..18usize {
                tiles[x * 45 + y] = 1;
            }
        }
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("Title"),
            tileset: 0,
            width: 80,
            height: 45,
            unknown: Some(3),
            layers: 1,
            tiles: Some(tiles),
            tiles_span: Span::new(0, 0),
            events: Vec::new(),
        };

        for (mode, expected) in [
            (0, [false, false]),
            (1, [true, false]),
            (2, [false, true]),
            (3, [true, true]),
        ] {
            world
                .databases
                .load(DatabaseKind::System, &make_sysdb_with_loop(mode), None)
                .unwrap();
            let scene = MapScene::load(0, &map, ts.clone(), Some(&cfg), [13, 9], &world).unwrap();
            assert_eq!(scene.loop_axes, expected, "SysDB[0][0][3]={mode}");
        }

        // With `SysDB[0][0][3] = 3` (both axes looping, matching `ネモリアール` Map 0),
        // camera centers on player `(13, 9)` at `(-424, -208)` instead of clamping to `(0, 0)`,
        // so 300% zoom centered at `(640, 360)` emits the full forest tile field instead of black.
        world
            .databases
            .load(DatabaseKind::System, &make_sysdb_with_loop(3), None)
            .unwrap();
        let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [13, 9], &world).unwrap();
        scene.refresh_camera_position([1280, 720]);
        assert_eq!(scene.camera.position, [-424, -208]);
        let quads = scene
            .emit_draw_quads_with_zoom(
                [1280, 720],
                Some(SceneZoom {
                    center: [640.0, 360.0],
                    scale_percent: 300.0,
                }),
                |_| Ok([128, 128]),
            )
            .unwrap();
        assert!(
            quads.len() >= 400,
            "300%-zoomed looping TitleMap must emit full visible forest tiles, got {}",
            quads.len()
        );
    }

    #[test]
    fn cmp3x_p0_zoomed_non_looping_map_camera_clamping() {
        // `ネモリアール Map005`: 59×62 @ 16px (`944×992` < `1280×720`) zoomed 300% around `(640, 360)`.
        let zoom = Some(SceneZoom {
            center: [640.0, 360.0],
            scale_percent: 300.0,
        });
        assert_eq!(
            MapScene::zoomed_camera_axis_bounds(944, 1280, zoom, 0),
            (-427, 91)
        );
        assert_eq!(
            MapScene::zoomed_camera_axis_bounds(992, 720, zoom, 1),
            (-240, 512)
        );
        assert_eq!(
            MapScene::zoomed_camera_axis_bounds(944, 1280, None, 0),
            (0, 0)
        );

        let world = WorldState::new();
        let cfg = GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: vec![16, 8, 8, 1, 60, 1, 1, 3, 1, 1],
            string_count: 8,
            title: ws("Nemorial"),
            decrypt_key_len: 0,
            font: ws(""),
            fallback_fonts: Vec::new(),
            default_character_graphic: ws(""),
            extra_strings: Vec::new(),
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words: Vec::new(),
            internal_offsets: [0, 0],
            opaque_tail: Vec::new(),
            opaque_tail_span: Span::new(0, 0),
        };
        let ts = make_tileset(32);
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("Map005"),
            tileset: 0,
            width: 59,
            height: 62,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 59 * 62]),
            tiles_span: Span::new(0, 0),
            events: Vec::new(),
        };
        let mut scene = MapScene::load(5, &map, ts, Some(&cfg), [30, 30], &world).unwrap();
        scene.set_scene_zoom(zoom);
        scene.refresh_camera_position([1280, 720]);
        // Player at tile (30, 30) -> pixel (488, 488) -> centered camera (-152, 128) (NOT pinned to x=0!).
        assert_eq!(scene.camera.position, [-152, 128]);
        // Walking far west to tile (10, 30) clamps to -427 so player stays visible on screen!
        scene.player.render_quarters = [10 * 16 * 4, 30 * 16 * 4];
        scene.refresh_camera_position([1280, 720]);
        assert_eq!(scene.camera.position[0], -427);
    }

    #[test]
    fn cmp3x_commit5a_sliced_sysdb9_shadows_zero_based_and_pixel_trail_followers() {
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        let mut world = WorldState::new();
        let empty_type = || DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: Vec::new(),
            rows: Vec::new(),
        };
        let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_type()).collect();
        types[9] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: Vec::new(),
                strings: vec![ws("CharaChip\\shadow_sheet.png")],
            }],
        };
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();
        // Sys[36] = 0 -> 0-based SysDB[9][0]; Sys[87] = -1 inherits; Sys[88] = -2 hides.
        world.systems.set_number(36, 0);
        world.systems.set_number(87, -1);
        world.systems.set_number(88, -2);
        world.systems.set_number(37, 1);

        let ev_with_shadow = make_wave13_event(1, 6, 5, 0);
        let ev_no_shadow = make_wave13_event(2, 7, 5, 0xFF);
        let map = sample_map(20, 20, 3, vec![ev_with_shadow, ev_no_shadow]);
        let mut ts = make_tileset(16);
        ts.images[0] = ws("MapChip/base.png");
        let mut cfg_bytes = vec![0; 42];
        cfg_bytes[0] = 32;
        cfg_bytes[1] = 4;
        cfg_bytes[2] = 4;
        cfg_bytes[5] = 1;
        cfg_bytes[7] = 3; // 3 patterns -> 3x4 sheet
        cfg_bytes[8] = 1;
        let cfg = make_wave13_config(cfg_bytes);

        let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [8, 8], &world).unwrap();
        scene.party_followers.get_mut(&-3).unwrap().graphic = "CharaChip/ally1.png".into();
        scene.party_followers.get_mut(&-4).unwrap().graphic = "CharaChip/ally2.png".into();
        scene.update_camera([320, 240]);

        let dims = |p: &str| -> Result<[u32; 2], String> {
            match p {
                "MapChip/base.png" => Ok([256, 256]),
                "CharaChip/shadow_sheet.png" => Ok([96, 128]),
                _ => Ok([96, 128]),
            }
        };
        let quads = scene.emit_draw_quads([320, 240], dims).unwrap();
        let shadows: Vec<_> = quads
            .iter()
            .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_sheet.png".into()))
            .collect();
        // Player (Sys[36]=0) + Follower -3 (Sys[87]=-1) + Event 1 (shadow_graphic=0) = 3;
        // Follower -4 (Sys[88]=-2) and Event 2 (shadow_graphic=0xFF) emit NO shadow.
        assert_eq!(shadows.len(), 3);
        for q in &shadows {
            assert!((q.uv.u_max - q.uv.u_min - (1.0 / 3.0)).abs() < 1e-4);
            assert!((q.uv.v_max - q.uv.v_min - 0.25).abs() < 1e-4);
        }

        // Pixel-move caterpillar trail (`move_actor_pixels` -> follower -3 tracks player).
        let start_f3 = scene.party_followers[&-3].render_quarters;
        for _ in 0..8 {
            scene.move_actor_pixels(PLAYER_ACTOR_ID, 2, 0);
            scene.update_caterpillar_followers(&world);
        }
        let end_f3 = scene.party_followers[&-3].render_quarters;
        assert!(
            end_f3[0] > start_f3[0],
            "follower must trail player pixel movement"
        );
    }
}
