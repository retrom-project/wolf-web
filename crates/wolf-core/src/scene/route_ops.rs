use super::actor::{ActiveRoute, JumpState, half_to_quarters};
use super::passability::StepCheckOptions;
use super::pathfind::PathSearchOptions;
use super::tick::{approach_direction_with_dirs, map_facing_direction, reverse_direction};
use super::{MapScene, PLAYER_ACTOR_ID};
use crate::world::WorldState;
use wolf_data::RouteCommand;

impl MapScene {
    /// Route opcodes `16..=20 | 53 | 54`: random step, toward/away player, step forward/backward,
    /// step toward event `args[0]`, step toward tile `(args[0], args[1])`.
    pub(super) fn exec_route_step_relative(
        &mut self,
        actor_id: i32,
        cmd: &RouteCommand,
        route: &mut ActiveRoute,
        world: &mut WorldState,
    ) -> bool {
        let dirs = self.directions_for_actor(actor_id);
        let Some((actor_pos, actor_dir)) = self.actor(actor_id).map(|a| (a.position, a.direction))
        else {
            return true;
        };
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
                    return true;
                };
                let mut d = [target[0] - actor_pos[0], target[1] - actor_pos[1]];
                if cmd.opcode == 18 {
                    d = [-d[0], -d[1]];
                }
                if d == [0, 0] {
                    if matches!(cmd.opcode, 53 | 54) || route.skip_blocked {
                        route.cursor += 1;
                    }
                    return true;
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
                if self.try_start_step_with_facing(actor_id, candidate, true, !keep_facing) {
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
                a.half_height && a.step_width() == 1,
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
        true
    }

    /// Route opcode `21` (relative jump) and `62` (absolute jump to full tile `[gx, gy]`).
    pub(super) fn exec_route_jump(
        &mut self,
        actor_id: i32,
        cmd: &RouteCommand,
        route: &mut ActiveRoute,
        tile_px: u32,
    ) -> bool {
        let Some((
            pos,
            step_w,
            half_h,
            through,
            move_speed,
            dir_fix,
            from_q,
            anim_active,
            prev_dir,
        )) = self.actor(actor_id).map(|a| {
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
        })
        else {
            return true;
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
                    actor_id,
                    pos,
                    wrapped,
                    0,
                    StepCheckOptions {
                        through,
                        half_height: half_h,
                        step_width: step_w,
                        avoid_events: true,
                    },
                ));
        if !clear {
            if route.skip_blocked {
                route.cursor += 1;
            }
            return true;
        }
        let to_q = half_to_quarters(wrapped, tile_px);
        // IDA 9F2C8D..9F2CE9: peak = (floor(sqrt(dx^2 + dy^2)) - speed + 15) / 2
        let dist = (f64::from(dx).powi(2) + f64::from(dy).powi(2)).sqrt() as i32;
        let peak = ((dist - i32::from(move_speed) + 15) / 2).max(1);
        let total = peak * 2;
        let reset_offsets = cmd.opcode == 62 && self.native_version.is_some_and(|v| v >= 358);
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
        true
    }

    /// Route opcodes `22..=27`: turn right/left/random 90°, face random/toward/away player.
    pub(super) fn exec_route_turn_or_face(
        &mut self,
        actor_id: i32,
        cmd: &RouteCommand,
        route: &mut ActiveRoute,
        world: &mut WorldState,
    ) -> bool {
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
                    let d = approach_direction_with_dirs(a.position, player_pos, facing_dirs);
                    if d != 0 { d } else { a.direction }
                }
                _ => {
                    let d = approach_direction_with_dirs(a.position, player_pos, facing_dirs);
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
        true
    }

    /// Route opcodes `59..=61 | 159..=161`: bounded A* grid pathfinding steps
    /// (`GamePro.exe` `0xa1130e..0xa1133a` / `0xa00cc0`):
    /// - `59`/`159`: short budget, `avoid_events = false`
    /// - `60`/`160`: short budget, `avoid_events = true`
    /// - `61`/`161`: deep budget (`+15_000` nodes), `avoid_events = true`
    /// - `allow_diagonal` always follows `directions_for_actor(actor_id) == 8` (`cfg[2] != 4`).
    pub(super) fn exec_route_pathfind(
        &mut self,
        actor_id: i32,
        cmd: &RouteCommand,
        route: &mut ActiveRoute,
    ) -> bool {
        let gx = cmd.args.first().copied().unwrap_or(0);
        let gy = cmd.args.get(1).copied().unwrap_or(0);
        let avoid_events = !matches!(cmd.opcode, 59 | 159);
        let deep_search = matches!(cmd.opcode, 61 | 161);
        let allow_diagonal = self.directions_for_actor(actor_id) == 8;
        let Some((pos, half_h)) = self.actor(actor_id).map(|a| (a.position, a.half_height)) else {
            return true;
        };
        if pos == [gx.saturating_mul(2), gy.saturating_mul(2)] {
            route.cursor += 1;
            return true;
        }
        if let Some(mut nodes) = self.find_path_with_search_options(
            actor_id,
            pos,
            [gx, gy],
            PathSearchOptions {
                half_height: half_h,
                avoid_events,
                local: false,
                allow_diagonal,
                deep_search,
            },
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
            true
        } else if route.skip_blocked {
            route.cursor += 1;
            false
        } else {
            true
        }
    }
}
