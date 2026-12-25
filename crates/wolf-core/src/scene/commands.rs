use super::actor::{
    ActiveRoute, ActorAutoFlash, ActorFlash, ActorToneTween, ScalarTween, half_to_quarters,
};
use super::{
    MapScene, MapTransferRequest, PLAYER_ACTOR_ID, SceneEffect, SceneError, ScreenShakeState,
    THIS_EVENT_ACTOR_ID,
};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::picture::SwingState;
use crate::world::{VarContext, WorldState};
use std::collections::VecDeque;
use wolf_data::{MoveData, RawCommand, RouteCommand};

impl MapScene {
    fn execute_transfer_preset(
        &mut self,
        raw_preset_row: i32,
        flags: i32,
        direction: Option<i16>,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<Option<MapTransferRequest>, SceneError> {
        let preset_row = world.resolve_operand(raw_preset_row, ctx)?;
        if preset_row < 0 {
            return Ok(None);
        }
        let row_idx = preset_row as usize;
        let read_preset = |field: usize| -> Result<i32, SceneError> {
            let raw = world.databases.read_number(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 7,
                row: row_idx,
                field,
            })?;
            // Native `GamePro.exe` `0xa2a100..0xa2a173`: SysDB[7] preset map_id/x/y fields
            // pass through variable resolution (`resolve_operand`), and x/y are always full
            // tiles (`* 2`, ignoring `flags & 1`).
            Ok(world.resolve_operand(raw, ctx)?)
        };
        let target_map = read_preset(0)?;
        let px = read_preset(1)?;
        let py = read_preset(2)?;
        let map_id = if target_map < 0 {
            self.map_id
        } else {
            target_map as u32
        };
        let req = MapTransferRequest {
            map_id,
            x_half_tiles: px.saturating_mul(2),
            y_half_tiles: py.saturating_mul(2),
            direction,
            transition: flags,
        };
        if map_id == self.map_id {
            self.player.position = [req.x_half_tiles, req.y_half_tiles];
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
        Ok(Some(req))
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
            return self.execute_transfer_preset(cmd.args[1], flags, direction, world, ctx);
        }

        let x = world.resolve_operand(cmd.args[1], ctx)?;
        let y = world.resolve_operand(cmd.args[2], ctx)?;
        let factor = 2 - (flags & 1);
        let x_half_tiles = x.saturating_mul(factor);
        let y_half_tiles = y.saturating_mul(factor);

        // Native `GamePro.exe` `0xa29eb1..0xa29f60`:
        // - Literal `-1`: Player transfer using `args[3]` (`map_id`, or `-1` = current map).
        // - Literal `-2`: ThisEvent relocation (`THIS_EVENT_ACTOR_ID == -1`) on current map.
        // - Other (event ID, follower `-7..=-3`, or variable `>= 1_000_000`): resolve via
        //   `resolve_operand`, using standard WOLF character IDs (`<= -1000` no-op, `-2` = Player
        //   forced on current map, `-1` = ThisEvent, `-7..=-3` = follower, `>= 0` = map event).
        let (is_player_transfer, force_current_map, mapped_actor_selector) = match raw_target {
            -1 => (true, false, PLAYER_ACTOR_ID),
            -2 => (false, true, THIS_EVENT_ACTOR_ID),
            _ => {
                let resolved = world.resolve_operand(raw_target, ctx)?;
                if resolved <= -1000 {
                    return Ok(None);
                }
                if resolved == PLAYER_ACTOR_ID {
                    (true, true, PLAYER_ACTOR_ID)
                } else {
                    (false, true, resolved)
                }
            }
        };
        if is_player_transfer {
            let map_id = if force_current_map {
                self.map_id
            } else {
                match cmd.args.get(3).copied() {
                    None | Some(-1) => self.map_id,
                    Some(raw_map) => {
                        let resolved = world.resolve_operand(raw_map, ctx)?;
                        if resolved < 0 {
                            self.map_id
                        } else {
                            resolved as u32
                        }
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

        // Non-player actor relocation (`-1` = ThisEvent, `-3..=-7` = follower, `>= 0` = MapEvent)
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
            0x05 => actor.forced_cell = (p0 > 0).then_some(p0 as u32),
            // `0x061`: Actor Y height offset (`args[4]`, INSTANT — ignores `args[1]` duration; IDA `0xA1328F`).
            0x06 => {
                actor.height_offset = p0;
                actor.height_tween = None;
            }
            // `0x081`: Force walking animation while stationary (`0xa2cabd`, `0x9f1010`).
            0x08 => actor.force_walk_anim = p0.clamp(0, 1) != 0,
            // `0x091`: Set facing direction (`1..=9`, excluding `5`; `0xa2cae7`).
            0x09 => {
                if (1..=9).contains(&p0) && p0 != 5 {
                    actor.direction = p0 as i16;
                }
            }
            // `0x0A1`: Toggle idle stepping animation (`step_anim`; `0xa2cb0f`).
            0x0a => actor.step_anim = p0.clamp(0, 1) != 0,
            // `0x0B1`: Toggle walking animation (`walk_anim`; `0xa2cb43`).
            0x0b => actor.walk_anim = p0.clamp(0, 1) != 0,
            // `0x0C1`: Toggle direction lock (`direction_fix`; `0xa2cb77`).
            0x0c => actor.direction_fix = p0.clamp(0, 1) != 0,
            // `0x0D1`: Toggle pass-through (`through`; `0xa2cbab`).
            0x0d => actor.through = p0.clamp(0, 1) != 0,
            // `0x0E1`: Toggle draw above player (`above_player`; `0xa2cbd9`).
            0x0e => actor.above_player = p0.clamp(0, 1) != 0,
            // `0x0F1`: Set movement speed (`0..=6`; `0xa2cc0d`).
            0x0f => actor.move_speed = p0.clamp(0, 6) as u8,
            // `0x101`: Set autonomous movement frequency (`0..=6`; `0xa2cc7d`).
            0x10 => actor.move_frequency = p0.clamp(0, 6) as u8,
            // `0x111`: Set animation cadence speed (`0..=6`; `0xa2cced`).
            0x11 => actor.anim_speed = p0.clamp(0, 6) as u8,
            // `0x121`: Set step width (`0` -> half-tile `1`, `1` -> full-tile `2`; `0xa2cd5d`).
            0x12 => actor.step_width = p0.saturating_add(1).clamp(1, 2),
            // `0x131`: Set 1-based standing pattern frame (`1..=5` -> `0..=4`; unconditionally sets BOTH standing & current frame!).
            0x13 => {
                let frame = p0.saturating_sub(1).clamp(0, 4) as i16;
                actor.standing_frame = frame;
                actor.frame = frame;
            }
            // `0x321`: Change actor character graphic (`sub_9DB1B0`: accepts `""` to clear graphic & clears overlays when `ver >= 340`).
            0x32 => {
                text.clone_into(&mut actor.graphic);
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
                    text.clone_into(&mut actor.graphic);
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
        let Ok(actor_id) = self.resolve_actor_id(raw_target, ctx) else {
            return Ok((raw_target, Vec::new(), false));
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
        let still_busy = self.is_actor_forced_route_busy(actor_id);
        let should_wait = (movement.flags & 4) != 0 && still_busy;
        if should_wait && !self.waited_actors.contains(&actor_id) {
            self.waited_actors.push(actor_id);
        }
        Ok((actor_id, effects, should_wait))
    }

    /// Returns `true` when `actor_id` currently has an active non-repeating forced `201` route
    /// (used by per-fiber `op=201` `flags & 4` waits, matching `Game.exe` `sub_4521D0`).
    pub fn is_actor_forced_route_busy(&self, actor_id: i32) -> bool {
        self.actor(actor_id)
            .is_some_and(|a| a.route.as_ref().is_some_and(|r| r.forced && !r.repeat))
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

    /// Executes WOLF opcode `280` (`MapEffect` — deterministic screen shake per `GamePro.exe`
    /// `0xa3e400..0xa3e479` / `0xa0d190..0xa0d3b1`).
    ///
    /// Wire args: `[flags, duration?]`:
    /// - `power_nibble = flags & 0x0F` -> `amplitude = 1 << power_nibble.min(10)`
    /// - `speed_nibble = (flags >> 4) & 0x0F` -> `speed = 1 << speed_nibble.min(10)` (`pow(2.0, nibble)`)
    /// - `mode = (flags >> 8) & 0x0F`:
    ///   - `0` = Horizontal shake (`remaining_ticks = duration + 1`; `>= 100_000` is infinite)
    ///   - `1` = Vertical shake (`vertical_remaining_ticks = duration + 1`; `>= 100_000` is infinite)
    ///   - `2` = Stop both horizontal and vertical shakes immediately (`0xa0d228`)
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
        let speed = 1_i32 << speed_nibble.min(10);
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
            other => {
                return Err(SceneError::InvalidCommand {
                    opcode: 280,
                    reason: format!("unsupported 280 map effect mode {other}"),
                });
            }
        }
        Ok(())
    }
}

fn remap_route_target_addr(arg: i32, target: i32) -> i32 {
    if (1_100_000..1_200_000).contains(&arg) && (0..10_000).contains(&target) {
        1_000_000_i32
            .wrapping_add(target.wrapping_mul(10))
            .wrapping_add(arg % 10)
    } else if (9_190_000..=9_199_999).contains(&arg) {
        // Native `GamePro.exe` `0xa102b5` / `0xa103e4` / `0xa10834`: bind "This Event"
        // `ActorProp` (`9_190_000..=9_199_999`) to the route's target actor.
        // Map event slots are strictly `0..8_000`; `>= 8_000` must not alias Player
        // (`9_180_000`), Followers (`9_180_010..=9_180_059`), or ThisEvent (`9_190_000`).
        let prop = arg % 10;
        if (0..8_000).contains(&target) {
            9_100_000_i32
                .wrapping_add(target.wrapping_mul(10))
                .wrapping_add(prop)
        } else if target == PLAYER_ACTOR_ID {
            9_180_000 + prop
        } else if (-7..=-3).contains(&target) {
            9_180_000 + (-(target + 2)).wrapping_mul(10) + prop
        } else {
            arg
        }
    } else {
        arg
    }
}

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
                *arg = remap_route_target_addr(*arg, target);
                continue;
            }
            if (1_100_000..1_200_000).contains(arg) || (9_190_000..=9_199_999).contains(arg) {
                *arg = remap_route_target_addr(*arg, target);
            } else if *arg >= 1_000_000
                && !(1_000_000..1_100_000).contains(arg)
                && !(2_000_000..3_000_000).contains(arg)
                && !(9_100_000..=9_189_999).contains(arg)
                && let Ok(v) = world.resolve_operand(*arg, ctx)
            {
                *arg = v;
            }
        }
    }
    out
}
