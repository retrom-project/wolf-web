use super::actor::ActiveRoute;
use super::tick::{approach_direction_with_dirs, map_facing_direction};
use super::{MapScene, SceneEffect, SceneError};
use crate::arithmetic::{DatabaseAddress, DatabaseKind, VarAddress, decode_numeric_address};
use crate::world::{VarContext, WorldState};
use wolf_data::RouteCommand;

impl MapScene {
    fn advance_route_wait(&mut self, actor_id: i32, mut route: ActiveRoute) {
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
            return;
        }
        if let Some(a) = self.actor_mut(actor_id) {
            a.route = Some(route);
        }
    }

    fn advance_route_path_goal(&mut self, actor_id: i32, mut route: ActiveRoute, goal: [i32; 2]) {
        let Some(pos) = self.actor(actor_id).map(|a| a.position) else {
            return;
        };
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
                    return;
                } else if route.skip_blocked {
                    route.path_goal = None;
                    route.path_nodes.clear();
                    route.cursor += 1;
                } else {
                    if let Some(a) = self.actor_mut(actor_id) {
                        a.route = Some(route);
                    }
                    return;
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
    }

    fn exec_route_var_op(
        &mut self,
        cmd: &RouteCommand,
        world: &mut WorldState,
        route_ctx: VarContext,
    ) {
        if cmd.args.len() >= 2
            && let Ok(dst) = decode_numeric_address(cmd.args[0], route_ctx.common_event)
        {
            let rhs = cmd.args[1];
            if let VarAddress::ActorProp { actor_slot, field } = dst {
                if let Some(target_actor) = crate::world::resolve_actor_slot(actor_slot, route_ctx)
                {
                    let old = self
                        .actor_prop_array(target_actor)
                        .get(usize::from(field))
                        .copied()
                        .unwrap_or(0);
                    let val = if cmd.opcode == 55 {
                        old.wrapping_add(rhs)
                    } else {
                        rhs
                    };
                    self.write_actor_prop(target_actor, field, val, world);
                }
                return;
            }
            let val = if cmd.opcode == 55 {
                world
                    .read_number(dst, route_ctx)
                    .unwrap_or(0)
                    .wrapping_add(rhs)
            } else {
                rhs
            };
            let _ = world.write_number(dst, val, route_ctx);
            if dst == VarAddress::System(34) {
                self.set_char_y_offset(world.systems.number(34));
            }
            self.apply_pending_world_writes(world);
        }
    }

    fn exec_route_actor_prop_or_flag(
        &mut self,
        actor_id: i32,
        cmd: &RouteCommand,
        world: &WorldState,
        effects: &mut Vec<SceneEffect>,
    ) {
        match cmd.opcode {
            // 29: Move speed, 30: Move frequency, 31: Anim speed
            29 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.move_speed = cmd.args.first().copied().unwrap_or(3).clamp(0, 6) as u8;
                }
            }
            30 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.move_frequency = cmd.args.first().copied().unwrap_or(3).clamp(0, 6) as u8;
                }
            }
            31 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.anim_speed = cmd.args.first().copied().unwrap_or(2).clamp(0, 6) as u8;
                }
            }
            // 32/33: step_anim ON/OFF
            32 | 33 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.step_anim = cmd.opcode == 32;
                }
            }
            // 34/35: walk_anim ON/OFF
            34 | 35 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.walk_anim = cmd.opcode == 34;
                }
            }
            // 36/37: direction_fix ON/OFF
            36 | 37 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.direction_fix = cmd.opcode == 36;
                }
            }
            // 38/39: through ON/OFF
            38 | 39 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.through = cmd.opcode == 38;
                }
            }
            // 40/41: above_player ON/OFF
            40 | 41 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.above_player = cmd.opcode == 40;
                }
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
                        a.graphic.clone_from(&path);
                        a.tile_id = -1;
                    }
                    self.sync_actor_graphic_to_party(actor_id, &path);
                }
            }
            // 45: Opacity (`0..=255`, `A03651..A03719`)
            45 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.opacity = cmd.args.first().copied().unwrap_or(255).clamp(0, 255) as u8;
                }
            }
            // 46: Play route SE (SysDB type 3 row)
            46 => {
                if let Some(&se_row) = cmd.args.first() {
                    effects.push(SceneEffect::PlayRouteSe(se_row));
                }
            }
            // 48/49: step_width = 1 (half-tile) / 2 (full-tile)
            48 | 49 => {
                if let Some(a) = self.actor_mut(actor_id) {
                    a.step_width = if cmd.opcode == 48 { 1 } else { 2 };
                }
            }
            // 50..=52 | 56..=57: Standing pattern frame (0..=4; updates both `standing_frame` & `frame`)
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
            }
            // 58: WOLF 3.x actor height offset in pixels (`高さ変更`)
            58 => {
                let h = cmd.args.first().copied().unwrap_or(0);
                if let Some(a) = self.actor_mut(actor_id) {
                    a.height_offset = h;
                    a.height_tween = None;
                }
            }
            _ => {}
        }
    }

    fn finish_or_store_route(&mut self, actor_id: i32, mut route: ActiveRoute) {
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
    }

    pub(super) fn advance_actor_route(
        &mut self,
        actor_id: i32,
        world: &mut WorldState,
        tile_px: u32,
        effects: &mut Vec<SceneEffect>,
    ) -> Result<(), SceneError> {
        let Some(mut route) = self.actor_mut(actor_id).and_then(|a| a.route.take()) else {
            return Ok(());
        };

        if route.wait_frames > 0 {
            self.advance_route_wait(actor_id, route);
            return Ok(());
        }

        // Continue active A* path queue (`60`) if present
        if let Some(goal) = route.path_goal {
            self.advance_route_path_goal(actor_id, route, goal);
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
                if (idx != 0 || !matches!(cmd.opcode, 28 | 55)) && *arg >= 1_000_000 {
                    if (9_100_000..=9_199_999).contains(arg)
                        && let Ok(VarAddress::ActorProp { actor_slot, field }) =
                            decode_numeric_address(*arg, route_ctx.common_event)
                        && let Some(target_actor) =
                            crate::world::resolve_actor_slot(actor_slot, route_ctx)
                    {
                        *arg = self
                            .actor_prop_array(target_actor)
                            .get(usize::from(field))
                            .copied()
                            .unwrap_or(0);
                    } else if let Ok(resolved) = world.resolve_operand(*arg, route_ctx) {
                        *arg = resolved;
                    }
                }
            }
            let should_break = match cmd.opcode {
                // IDA wolf-rs route.rs:780-1040 exact WOLF 201 route opcode table:
                // 0..=7: Directional movement steps: 0=down, 1=left, 2=right, 3=up, 4=DL, 5=DR, 6=UL, 7=UR
                0..=7 => {
                    let dir = [2i16, 4, 6, 8, 1, 3, 7, 9][usize::from(cmd.opcode)];
                    if self.try_start_step_with_facing(actor_id, dir, true, true) {
                        route.cursor += 1;
                        true
                    } else if route.skip_blocked {
                        route.cursor += 1;
                        false
                    } else {
                        true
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
                    true
                }
                16..=20 | 53 | 54 => {
                    self.exec_route_step_relative(actor_id, &cmd, &mut route, world)
                }
                21 | 62 => self.exec_route_jump(actor_id, &cmd, &mut route, tile_px),
                22..=27 => self.exec_route_turn_or_face(actor_id, &cmd, &mut route, world),
                28 | 55 => {
                    self.exec_route_var_op(&cmd, world, route_ctx);
                    route.cursor += 1;
                    false
                }
                29..=41 | 44..=46 | 48..=52 | 56..=58 => {
                    self.exec_route_actor_prop_or_flag(actor_id, &cmd, world, effects);
                    route.cursor += 1;
                    false
                }
                // 47: Wait `args[0]` frames
                47 => {
                    let wait = cmd.args.first().copied().unwrap_or(0).max(0);
                    route.wait_frames = wait.saturating_sub(1);
                    route.cursor += 1;
                    wait > 0
                }
                59..=61 | 159..=161 => self.exec_route_pathfind(actor_id, &cmd, &mut route),
                // Unrecognized or unsupported route opcodes (e.g. 42/43): advance with diagnostic.
                other => {
                    effects.push(SceneEffect::UnsupportedRouteOpcode {
                        actor_id,
                        opcode: other,
                    });
                    route.cursor += 1;
                    false
                }
            };
            if should_break {
                break;
            }
        }

        self.finish_or_store_route(actor_id, route);
        Ok(())
    }
}
