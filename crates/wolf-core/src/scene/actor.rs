use super::PLAYER_ACTOR_ID;
use crate::picture::SwingState;
use crate::render_scene::BlendMode;
use crate::tile_actor::MapActorRenderInput;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use wolf_data::{MapEvent, Page, RouteCommand};

/// Active jump parabola state attached to an actor.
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

pub(super) fn default_true() -> bool {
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
    /// Target half-tile of a player-initiated step attempt (`sub_4808A0..sub_480B00` -> `sub_4486C0`),
    /// recorded whether or not the step is blocked.
    #[serde(skip)]
    pub step_attempt_target: Option<[i32; 2]>,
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
    pub(super) fn new_player(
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
            step_attempt_target: None,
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

    pub(super) fn new_follower(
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

    pub(super) fn new_event(event: &MapEvent, tile_px: u32, step_width: i32) -> Self {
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
            step_attempt_target: None,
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
        let f = self.flash.map_or([0; 3], ActorFlash::current);
        let t = self.color_tone.current();
        let a = self.auto_flash.map_or([0; 3], ActorAutoFlash::current);
        std::array::from_fn(|i| {
            (f[i] + t[i] + a[i]).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        })
    }

    /// Returns `[dx, dy]` screen-pixel offsets combining `0x71`/`9_1xx_xx7..8` offsets and `0x11` shake.
    pub fn effect_offset_pixels(&self) -> [i32; 2] {
        let (sx, sy) = self.shake.map_or((0, 0), SwingState::offset);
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
    pub(super) fn apply_page(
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
        page.graphic.name.as_str().clone_into(&mut self.graphic);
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

    pub(super) fn jump_offset_pixels(&self, tile_px: u32) -> i32 {
        self.jump.map_or(self.height_offset, |j| {
            j.vertical_offset_pixels(tile_px, self.height_offset)
        })
    }

    /// Returns whether this actor selects the walking columns on `T.png` (`1..=patterns`) and
    /// `TX.png` (`patterns..2*patterns`) spritesheets.
    ///
    /// Native `Game.exe` (`sub_4AF240` `0x4af37c..0x4af7cb` -> `sub_4907E0` -> `sub_471050`)
    /// selects the walking half strictly when the actor is physically in motion (with 1-tick
    /// completion hysteresis via `moved_this_tick`), plus WOLF 3.x `op=290 0x081` forced walk
    /// animation (`force_walk_anim && walk_anim`). Stationary `step_anim` (`待機アニメ`,
    /// `page.flags & 0x01`, route `32`, `290 0xA1`) cycles `frame` across the idle half
    /// (`0..patterns` on `TX.png`) and must NOT switch into the walking half.
    pub(super) fn is_moving_for_sheet(&self) -> bool {
        self.step.is_some()
            || self.jump.is_some_and(|j| j.from_quarters != j.to_quarters)
            || self.moved_this_tick
            || (self.force_walk_anim && self.walk_anim)
    }

    pub(super) fn to_render_input(&self, tile_px: u32) -> Option<MapActorRenderInput> {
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
            animated: self.is_moving_for_sheet(),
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

pub(super) fn half_to_quarters(pos_half: [i32; 2], tile_px: u32) -> [i32; 2] {
    // 1 tile = 2 half-tiles = 4 * tile_px quarters => 1 half-tile = 2 * tile_px quarters.
    let scale = (tile_px as i32) * 2;
    [
        pos_half[0].saturating_mul(scale),
        pos_half[1].saturating_mul(scale),
    ]
}

/// Decodes `.mps` `page.graphic.direction` (`native_scene.rs:292-298`), which already stores
/// WOLF numpad directions (`1,2,3,4,6,7,8,9`; defaults to `2` = down if zero/invalid).
pub(super) fn decode_page_direction(raw: u8) -> i16 {
    match raw {
        1..=4 | 6..=9 => i16::from(raw),
        _ => 2,
    }
}

pub(super) fn decode_page_blend(render_mode: u8) -> BlendMode {
    match render_mode {
        1 => BlendMode::Add,
        2 => BlendMode::Sub,
        3 => BlendMode::Multiply,
        _ => BlendMode::Normal,
    }
}
