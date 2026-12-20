use super::actor::{ActorState, half_to_quarters};
use super::passability::StepCheckOptions;
use super::tick::direction_delta;
use super::{MapScene, PLAYER_ACTOR_ID, SceneError};
use crate::render_scene::SceneZoom;
use crate::tile_actor::{ActorSpec, resolve_actor_sheet_grid_cell};
use crate::world::{VarContext, WorldState};

impl MapScene {
    /// Queries actor attributes for WOLF opcode `124` (category `0x1000`, `GamePro.exe` `0x9fff4f`).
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

    fn query_actor_on_screen(&self, actor: &ActorState, viewport: Option<[u32; 2]>) -> i32 {
        let tile = self.tile_px as i32;
        let w = self.width as i32;
        let h = self.height as i32;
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

    fn query_actor_sheet_cell(&self, actor: &ActorState, selector: i32) -> i32 {
        let has_graphic = !actor.graphic.is_empty() || actor.tile_id >= 0;
        if !has_graphic {
            return 0;
        }
        let spec = ActorSpec {
            graphic: actor.graphic.as_str(),
            tile_id: actor.tile_id,
            direction: actor.direction,
            frame: actor.frame,
            animated: actor.step.is_some()
                || actor.step_anim
                || (actor.force_walk_anim && actor.walk_anim),
        };
        let (cols, rows, cell) =
            resolve_actor_sheet_grid_cell(spec, actor.forced_cell, self.directions, self.patterns);
        match selector {
            18 => cols,
            19 => rows,
            _ => cell,
        }
    }

    fn query_actor_zoomed_coord(
        &self,
        actor: &ActorState,
        axis: usize,
        scene_zoom: Option<SceneZoom>,
    ) -> i32 {
        let tile = self.tile_px as i32;
        let base = if axis == 0 {
            actor.render_quarters[0] / 4 - self.camera.position[0] + tile / 2
        } else {
            actor.render_quarters[1] / 4 - self.camera.position[1] + tile
                - actor.jump_offset_pixels(self.tile_px)
                - actor.height_offset
        };
        let shake = self.screen_shake_offset();
        let coord = base.saturating_add(shake[axis].round() as i32);
        if let Some(zoom) = scene_zoom {
            let center = zoom.center[axis].round() as i32;
            let pct = zoom.scale_percent.round() as i32;
            coord.saturating_add((i64::from(coord - center) * i64::from(pct - 100) / 100) as i32)
        } else {
            coord
        }
    }

    fn query_actor_passability_mask(&self, actor_id: i32, actor: &ActorState) -> i32 {
        let w = self.width as i32;
        let h = self.height as i32;
        let [x2, y2] = actor.position;
        let step = actor.step_width().clamp(1, 2);
        let opts = StepCheckOptions {
            through: actor.through,
            half_height: actor.half_height,
            step_width: step,
            avoid_events: true,
        };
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
            if self.can_step(actor_id, [x2, y2], next, dir, opts) {
                mask |= 1 << bit;
            }
        }
        mask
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
            // Native `Game.exe` (`sub_45DE60` `case 8`): reads `actor->features[0]` (`+288`,
            // initialized to length 1 in `sub_444D20` and preserved across `op=173` / page
            // deactivation in `sub_44B530`) without gating on `erased` or `active_page`.
            8 => i32::from(actor.shadow_graphic),
            9 => i32::from(self.tile_tag(x2, y2)),
            10 => actor.id,
            11 => self.query_actor_on_screen(actor, viewport),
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
            18..=20 => self.query_actor_sheet_cell(actor, selector),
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
            28 => self.query_actor_zoomed_coord(actor, 0, scene_zoom),
            29 => self.query_actor_zoomed_coord(actor, 1, scene_zoom),
            30 => self.query_actor_passability_mask(actor_id, actor),
            _ => -1,
        })
    }

    /// Resolves a raw actor selector (`-1` ThisEvent, `-2` Player, `-3..=-7` Party, `>= 0` Event ID).
    pub fn resolve_actor_id_for_context(&self, raw_target: i32, ctx: VarContext) -> Option<i32> {
        self.resolve_actor_id(raw_target, ctx).ok()
    }

    /// Writes a character/event graphic filename from `9_100_000..=9_199_999` field `9`
    /// (`StringVarAddress::ActorGraphic`, `Game.exe` `sub_43C920` `0x43d324..0x43d3f0` + `sub_47E790`).
    pub fn write_actor_graphic(&mut self, actor_id: i32, graphic: String, world: &mut WorldState) {
        self.sync_actor_graphic_to_party(actor_id, &graphic);
        if let Some(actor) = self.actor_mut(actor_id) {
            actor.graphic.clone_from(&graphic);
            actor.tile_id = -1;
        }
        if actor_id == PLAYER_ACTOR_ID {
            let _ = world.systems.set_string(10, graphic.clone());
        } else if (-7..=-3).contains(&actor_id) {
            let sys_slot = 10 + (-(actor_id + 2));
            let _ = world.systems.set_string(sys_slot, graphic.clone());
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
        // SysS[10..=15] (`主人公` & `仲間1..5` キャラ画像名): keep active party graphics synced live.
        let _ = world.systems.set_string(10, self.player.graphic.clone());
        for member_slot in 2..=6i32 {
            let follower_id = -(member_slot + 1);
            let graphic = self
                .party_followers
                .get(&follower_id)
                .map(|f| f.graphic.as_str())
                .or_else(|| {
                    self.party_characters
                        .get(&member_slot)
                        .map(|(g, _)| g.as_str())
                })
                .unwrap_or("");
            let sys_slot = 10 + (member_slot - 1);
            if world.systems.string(sys_slot) != graphic {
                let _ = world.systems.set_string(sys_slot, graphic.to_owned());
            }
        }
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
}
