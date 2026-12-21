use super::actor::{ActorState, StepMotion, half_to_quarters};
use super::passability::StepCheckOptions;
use super::{MapScene, PLAYER_ACTOR_ID, SceneEffect, SceneError};
use crate::host::{InputPolicy, InputState};
use crate::world::WorldState;

impl MapScene {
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
        self.player.step_attempt_target = None;
        self.player.tick_effects();
        for follower in self.party_followers.values_mut() {
            follower.moved_this_tick = false;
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
                let delta = direction_delta(dir);
                let step_w = self.player.step_width();
                let mut target = [
                    self.player.position[0] + delta[0] * step_w,
                    self.player.position[1] + delta[1] * step_w,
                ];
                if self.loop_axes[0] && self.width > 0 {
                    target[0] = target[0].rem_euclid((self.width as i32) * 2);
                }
                if self.loop_axes[1] && self.height > 0 {
                    target[1] = target[1].rem_euclid((self.height as i32) * 2);
                }
                self.player.step_attempt_target = Some(target);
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
            let Some((move_type, freq, active, erased)) = self.actor(actor_id).map(|a| {
                (
                    a.move_type,
                    a.move_frequency,
                    a.active_page.is_some(),
                    a.erased,
                )
            }) else {
                return Ok(());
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
                        3 => self.actor(actor_id).map_or(0, |a| {
                            approach_direction_with_dirs(a.position, self.player.position, ev_dirs)
                        }),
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

    /// Attempts to begin a half-tile or full-tile step for `actor_id` in `direction`.
    pub fn try_start_step(&mut self, actor_id: i32, direction: i16, avoid_events: bool) -> bool {
        self.try_start_step_with_facing(actor_id, direction, avoid_events, true)
    }

    pub(super) fn try_start_step_with_facing(
        &mut self,
        actor_id: i32,
        direction: i16,
        avoid_events: bool,
        update_facing: bool,
    ) -> bool {
        let Some((pos, step_w, through, half_h, move_speed, dir_fix)) =
            self.actor(actor_id).map(|a| {
                (
                    a.position,
                    a.step_width(),
                    a.through,
                    a.half_height,
                    a.move_speed,
                    a.direction_fix,
                )
            })
        else {
            return false;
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
            StepCheckOptions {
                through,
                half_height: half_h,
                step_width: step_w,
                avoid_events,
            },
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

    pub(super) fn compute_step_duration_ticks(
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
}

pub(super) fn direction_delta(direction: i16) -> [i32; 2] {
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

pub(super) fn reverse_direction(direction: i16) -> i16 {
    match direction {
        1..=9 if direction != 5 => 10 - direction,
        other => other,
    }
}

/// Maps a diagonal direction (`1`/`3`/`7`/`9`) onto a cardinal facing when `directions != 8`
/// (IDA `9F2E30`/`9F2E70`/`9F2EB0`/`9F2EF0`), preventing invalid diagonal facing on 4-dir sheets.
pub(super) fn map_facing_direction(directions: u8, direction: i16, old: i16) -> i16 {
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

pub(super) fn approach_direction_with_dirs(from: [i32; 2], to: [i32; 2], directions: u8) -> i16 {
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

pub(super) fn desired_player_direction(
    input: &InputState,
    policy: InputPolicy,
    directions: u8,
) -> i16 {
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

pub(super) fn anim_period_ticks(anim_speed: u8) -> i32 {
    match anim_speed {
        0 => 32,
        1 => 20,
        2 => 12,
        3 => 8,
        4 => 5,
        _ => 3,
    }
}

pub(super) fn pixel_delta_facing_direction(dx: i32, dy: i32, dirs: u8, fallback: i16) -> i16 {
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

/// Advances an actor's walk animation pattern frame (`sub_9D7120` `0x9D73BA`, `Game.dat cfg[34]`):
/// `cyclic == false`: ping-pong (`[0,1,2,1]` for 3-pat, `[0,1,2,3,4,3,2,1]` for 5-pat);
/// `cyclic == true`: cyclic (`(frame + 1) % patterns`).
pub(super) fn advance_walk_frame(actor: &mut ActorState, patterns: i16, cyclic: bool) {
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

pub(super) fn retire_completed_route_if_idle(actor: &mut ActorState) {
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

pub(super) fn auto_move_cooldown(freq: u8) -> i32 {
    // IDA WOLF `route.rs:633`: `frequency == 0` is fastest (continuous, 0 wait), scaling as `freq^2 * 20`.
    i32::from(freq.min(6)).pow(2) * 20
}
