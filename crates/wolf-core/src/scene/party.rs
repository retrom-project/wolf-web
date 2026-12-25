use super::actor::{StepMotion, half_to_quarters};
use super::tick::{
    advance_walk_frame, anim_period_ticks, approach_direction_with_dirs, direction_delta,
    map_facing_direction, pixel_delta_facing_direction,
};
use super::{MapScene, PLAYER_ACTOR_ID, SceneError};
use crate::world::{VarContext, WorldState};
use std::collections::BTreeMap;
use wolf_data::{RawCommand, WolfString};

impl MapScene {
    fn execute_party_special_subop(&mut self, flags: u32) -> Result<(), SceneError> {
        let subop = flags >> 4;
        match subop {
            // 0x00 (`4`): compact / left-shift non-empty party graphics & overlays across slots 1..=6.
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
                        let overlays = self
                            .actor(party_slot_actor_id(s))
                            .map(|a| a.overlay_graphics.clone())
                            .unwrap_or_default();
                        compacted.push((entry, overlays));
                    }
                }
                for s in 1..=6 {
                    let (entry, overlays) =
                        compacted.get((s - 1) as usize).cloned().unwrap_or_default();
                    self.party_characters.insert(s, entry);
                    if let Some(a) = self.actor_mut(party_slot_actor_id(s)) {
                        a.overlay_graphics = overlays;
                    }
                }
                self.sync_party_graphics_to_actors();
            }
            // 0x10 (`20`): clear all 6 party graphics and overlays.
            0x01 => {
                for s in 1..=6 {
                    self.party_characters
                        .insert(s, (String::new(), String::new()));
                    self.clear_actor_overlays(party_slot_actor_id(s));
                }
                self.sync_party_graphics_to_actors();
            }
            // 0x20 (`36`): align caterpillar trail to player (`0x4a2f90`).
            0x02 => {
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
            0x03 => {
                self.caterpillar_enabled = true;
                self.last_player_step_dir = 0;
            }
            // 0x40 (`68`): parallel/same-direction formation move OFF -> normal trail (`0x14ed1a1 = 0`).
            0x04 => {
                self.caterpillar_enabled = false;
                self.last_player_step_dir = 0;
            }
            // 0x50 (`84 = 0x54`): hide all 6 party actors (`opacity = 0`).
            0x05 => {
                self.player.opacity = 0;
                for follower in self.party_followers.values_mut() {
                    follower.opacity = 0;
                }
            }
            // 0x60 (`100 = 0x64`): show all 6 party actors (`opacity = 255`).
            0x06 => {
                self.player.opacity = 255;
                for follower in self.party_followers.values_mut() {
                    follower.opacity = 255;
                }
            }
            // 0x70 (`116`): save all 6 party graphics and overlay layers (`0xa3dc00`).
            0x07 => {
                let mut saved = BTreeMap::new();
                let mut saved_overlays = BTreeMap::new();
                let lead_extra = self
                    .party_characters
                    .get(&1)
                    .map_or_else(Default::default, |(_, e)| e.clone());
                saved.insert(1, (self.player.graphic.clone(), lead_extra));
                if !self.player.overlay_graphics.is_empty() {
                    saved_overlays.insert(1, self.player.overlay_graphics.clone());
                }
                for s in 2..=6 {
                    let fid = party_slot_actor_id(s);
                    let entry = self.party_characters.get(&s).cloned().unwrap_or_else(|| {
                        let g = self
                            .party_followers
                            .get(&fid)
                            .map_or_else(Default::default, |f| f.graphic.clone());
                        (g, String::new())
                    });
                    saved.insert(s, entry);
                    if let Some(f) = self.party_followers.get(&fid)
                        && !f.overlay_graphics.is_empty()
                    {
                        saved_overlays.insert(s, f.overlay_graphics.clone());
                    }
                }
                self.saved_party_characters = saved;
                self.saved_party_overlays = saved_overlays;
            }
            // 0x80 (`132`): restore all 6 party graphics and overlay layers (`0xa3e0b0`).
            0x08 => {
                for s in 1..=6 {
                    let entry = self
                        .saved_party_characters
                        .get(&s)
                        .cloned()
                        .unwrap_or_default();
                    self.party_characters.insert(s, entry);
                    let overlays = self
                        .saved_party_overlays
                        .get(&s)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(a) = self.actor_mut(party_slot_actor_id(s)) {
                        a.overlay_graphics = overlays;
                    }
                }
                self.sync_party_graphics_to_actors();
            }
            // 0x90 (`148`): party flag ON (`0x11ad649 = 1`).
            0x09 => {
                self.party_flag = true;
            }
            // 0xA0 (`164`): party flag OFF (`0x11ad649 = 0`).
            0x0A => {
                self.party_flag = false;
            }
            other => {
                return Err(SceneError::InvalidCommand {
                    opcode: 270,
                    reason: format!(
                        "unsupported 270 special subop 0x{other:x} (flags=0x{flags:x})"
                    ),
                });
            }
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
                    resolve_party_var_graphic(cmd, mode, world, ctx)
                } else {
                    let raw_s = cmd.strings.first().map_or("", WolfString::as_str);
                    normalize_party_graphic(raw_s)
                };
                match mode {
                    0 | 2 => {
                        self.party_characters.insert(slot, (graphic, String::new()));
                        self.clear_actor_overlays(party_slot_actor_id(slot));
                    }
                    1 => {
                        // IDA A2A9A3..A2AAF5 / 0xa3d1c1..0xa3d222: shift slots 5->6 down to
                        // slot->slot+1 along with overlay graphics; clear overlays on inserted slot.
                        for dest in ((slot + 1)..=6).rev() {
                            let prev = self
                                .party_characters
                                .get(&(dest - 1))
                                .cloned()
                                .unwrap_or_default();
                            self.party_characters.insert(dest, prev);
                            let prev_overlays = self
                                .actor(party_slot_actor_id(dest - 1))
                                .map(|a| a.overlay_graphics.clone())
                                .unwrap_or_default();
                            if let Some(a) = self.actor_mut(party_slot_actor_id(dest)) {
                                a.overlay_graphics = prev_overlays;
                            }
                        }
                        self.party_characters.insert(slot, (graphic, String::new()));
                        self.clear_actor_overlays(party_slot_actor_id(slot));
                    }
                    _ => {}
                }
                self.sync_party_graphics_to_actors();
            }
            3 => {
                // `GamePro.exe` `0xa3d066..0xa3d49b`: remove matching base graphic AND matching
                // overlay entries across all 6 party slots.
                let target = if (flags & 0x100) != 0 {
                    resolve_party_var_graphic(cmd, 3, world, ctx)
                } else {
                    let raw_s = cmd.strings.first().map_or("", WolfString::as_str);
                    normalize_party_graphic(raw_s)
                };
                for s in 1..=6 {
                    let current = if s == 1 {
                        self.party_characters
                            .get(&1)
                            .map_or(self.player.graphic.as_str(), |(g, _)| g.as_str())
                    } else {
                        self.party_characters
                            .get(&s)
                            .map_or("", |(g, _)| g.as_str())
                    };
                    if eq_party_graphic(current, &target) {
                        self.party_characters
                            .insert(s, (String::new(), String::new()));
                    }
                    if let Some(a) = self.actor_mut(party_slot_actor_id(s)) {
                        a.overlay_graphics
                            .retain(|_, ov| !eq_party_graphic(ov, &target));
                    }
                }
                self.sync_party_graphics_to_actors();
            }
            4 => self.execute_party_special_subop(flags)?,
            other => {
                return Err(SceneError::InvalidCommand {
                    opcode: 270,
                    reason: format!("unsupported 270 party mode {other}"),
                });
            }
        }
        Ok(())
    }

    fn sync_party_graphics_to_actors(&mut self) {
        if let Some((lead, _)) = self.party_characters.get(&1) {
            self.player.graphic.clone_from(lead);
        }
        for s in 2..=6 {
            let follower_id = -(s + 1);
            let g = self
                .party_characters
                .get(&s)
                .map_or_else(Default::default, |(p, _)| p.clone());
            if let Some(f) = self.party_followers.get_mut(&follower_id) {
                f.graphic = g;
            }
        }
    }

    pub(super) fn sync_actor_graphic_to_party(&mut self, actor_id: i32, graphic: &str) {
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
                .map_or_else(Default::default, |(_, e)| e.clone());
            self.party_characters
                .insert(slot, (graphic.to_owned(), extra));
        }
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
        dst.graphic.clone_from(&src.graphic);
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
        dst.overlay_graphics.clone_from(&src.overlay_graphics);
        dst.forced_cell = src.forced_cell;
        dst.masked = src.masked;

        self.party_characters.clone_from(&prev.party_characters);
        self.saved_party_characters
            .clone_from(&prev.saved_party_characters);
        self.saved_party_overlays
            .clone_from(&prev.saved_party_overlays);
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

    pub(super) fn record_player_trail(&mut self, prev_pos: [i32; 2], dir: i16) {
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

    fn update_pixel_trail_followers(&mut self, world: &WorldState) {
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

    fn update_formation_followers(&mut self, step_ticks: i32) {
        let dir = self.last_player_step_dir;
        self.last_player_step_dir = 0;
        if !(1..=9).contains(&dir) || dir == 5 {
            return;
        }
        let tile_px = self.tile_px;
        let dirs = self.directions;
        let player_speed = self.player.move_speed;
        let player_step_w = self.player.step_width();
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
    }

    fn update_tile_trail_followers(&mut self, world: &WorldState, step_ticks: i32) {
        if self.player_trail.is_empty() {
            return;
        }
        let tile_px = self.tile_px;
        let dirs = self.directions;
        let player_speed = self.player.move_speed;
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

    pub(super) fn update_caterpillar_followers(&mut self, world: &WorldState) {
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
            self.update_pixel_trail_followers(world);
        }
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
            self.update_formation_followers(step_ticks);
        } else {
            self.update_tile_trail_followers(world, step_ticks);
        }
    }
}

const fn party_slot_actor_id(slot: i32) -> i32 {
    -(slot + 1)
}

/// Resolves a variable-addressed `op=270` (`flags & 0x100`) party graphic path matching
/// `GamePro.exe` `0xa3d066..0xa3d0d3`: reads `args[2]` (with 2-arg `args[1]` fallback for
/// synthetic mode-3 commands) and supports indirect string-variable pointers stored in numeric vars.
fn resolve_party_var_graphic(
    cmd: &RawCommand,
    mode: u32,
    world: &WorldState,
    ctx: VarContext,
) -> String {
    let raw_addr = cmd
        .args
        .get(2)
        .copied()
        .or_else(|| (mode == 3).then(|| cmd.args.get(1).copied()).flatten())
        .unwrap_or(0);
    let is_direct_string = crate::arithmetic::decode_string_address(raw_addr, ctx.common_event)
        .is_ok()
        || crate::arithmetic::DatabaseAddress::decode(raw_addr).is_some_and(|db| {
            matches!(
                world.databases.read_value(db),
                Ok(crate::world::DatabaseValue::Text(_))
            )
        });
    let resolved = if is_direct_string {
        world
            .read_encoded_as_text(raw_addr, ctx)
            .unwrap_or_default()
    } else {
        world
            .resolve_operand(raw_addr, ctx)
            .ok()
            .and_then(|ptr| world.read_encoded_as_text(ptr, ctx).ok())
            .unwrap_or_default()
    };
    normalize_party_graphic(&resolved)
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
