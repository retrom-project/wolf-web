use super::actor::ActorState;
use super::tick::direction_delta;
use super::{MakeEventParams, MapEventRuntime, MapScene, SceneError, TriggerEvent};
use crate::world::WorldState;
use wolf_data::{
    MapEvent, Page, PageConditions, PageGraphic, PageMovement, Span, TextEncoding, WolfString,
};

fn parse_dynamic_event_tile_override(trimmed_gfx: &str) -> Result<Option<i32>, String> {
    let Some(rest) = trimmed_gfx
        .strip_prefix("<TILE>")
        .or_else(|| trimmed_gfx.strip_prefix("<tile>"))
    else {
        return Ok(None);
    };
    // IDA `sub_A21E90` (`0xC81280`): `<TILE><N>` rejects `N < 32` with double-spaced error!
    let n = rest.trim().parse::<i32>().unwrap_or(0);
    if n < 32 {
        return Err("<<Error>>  <TILE> must be >= 32".to_owned());
    }
    Ok(Some(n - 32))
}

fn build_dynamic_event_pages(
    params: &MakeEventParams,
    copy_src: Option<&MapEventRuntime>,
    mapped_trigger: Option<u8>,
    tile_override: Option<i32>,
    trimmed_gfx: &str,
) -> Vec<Page> {
    let mut pages = if let Some(src) = copy_src {
        src.event.pages.clone()
    } else {
        let mut raw_cond = vec![0u8; 37];
        raw_cond[0] = mapped_trigger.unwrap_or(0);
        vec![Page {
            span: Span { start: 0, end: 0 },
            graphic: PageGraphic {
                tile_id: tile_override.unwrap_or(-1),
                name: WolfString {
                    text: if tile_override.is_some() {
                        String::new()
                    } else {
                        trimmed_gfx.to_owned()
                    },
                    raw: Vec::new(),
                    encoding: TextEncoding::Utf8,
                    span: Span { start: 0, end: 0 },
                },
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions::from_bytes(raw_cond),
            movement: PageMovement::from_bytes([2, 3, 2, 0]),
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
            trimmed_gfx.clone_into(&mut first.graphic.name.text);
        }
    }
    pages
}

impl MapScene {
    /// Executes WOLF opcode `173` (`EraseEvent`): hides and disables `event_id` until map reload.
    pub fn execute_erase_event(&mut self, event_id: u32) -> Result<(), SceneError> {
        let rt = self
            .events
            .get_mut(&event_id)
            .ok_or(SceneError::UnknownActor(event_id as i32))?;
        rt.actor.erased = true;
        rt.actor.active_page = None;
        // Native `Game.exe` (`sub_44B530` when `*(this + 190) == 1` -> `active_page = -1`):
        // preserves `shadow_graphic` (`+288`), which scripts query via `op=124 (0x1000, sel=8)`
        // after `op=173` to identify & clean up defeated enemy UI (e.g. `竜姫ははらぺこなので`
        // CE#180). Rendering (`render.rs`) already suppresses shadows when `actor.erased` is set.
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

    fn allocate_dynamic_event_id(&self, explicit_id: Option<i32>) -> Result<u32, String> {
        if let Some(id) = explicit_id {
            if id < 0 || self.events.contains_key(&(id as u32)) {
                return Err("<<Error>> Invalid ID".to_owned());
            }
            Ok(id as u32)
        } else {
            let mut candidate = 0u32;
            while self.events.contains_key(&candidate) {
                candidate = candidate
                    .checked_add(1)
                    .ok_or_else(|| "<<Error>> Invalid ID".to_owned())?;
            }
            Ok(candidate)
        }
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
        let new_id = self.allocate_dynamic_event_id(params.explicit_id)?;

        let copy_src = match params.copy_from {
            Some(src_id) if src_id >= 0 => self.events.get(&(src_id as u32)).cloned(),
            _ => None,
        };
        let program_event_id = copy_src.as_ref().map(MapEventRuntime::program_event_id);

        let trimmed_gfx = params.graphic.trim();
        let tile_override = parse_dynamic_event_tile_override(trimmed_gfx)?;

        // IDA `sub_A21E90` (`0xa22710..0xa2272f`): `/TR=1 -> 0 (Decide)`, `/TR=2 -> 3 (PlayerTouch)`,
        // `/TR=3 -> 4 (EventTouch)` (official WOLF dynamic-event trigger codes).
        let mapped_trigger = params.trigger.map(|tr| match tr {
            1 => 0,
            2 => 3,
            3 => 4,
            other => other,
        });

        let pages = build_dynamic_event_pages(
            &params,
            copy_src.as_ref(),
            mapped_trigger,
            tile_override,
            trimmed_gfx,
        );
        let name = copy_src
            .as_ref()
            .map_or_else(|| format!("Ev{new_id}"), |s| s.event.name.text.clone());
        let tile_x = params.x.max(0) as u32;
        let tile_y = params.y.max(0) as u32;
        let ev = MapEvent {
            span: Span { start: 0, end: 0 },
            id: new_id,
            name: WolfString {
                text: name.clone(),
                raw: Vec::new(),
                encoding: TextEncoding::Utf8,
                span: Span { start: 0, end: 0 },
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
            .map_or(graphic, |rt| rt.actor.graphic.clone());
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

    /// Scans for decide-key triggers (`trigger == 0`), matching native WOLF `sub_449FA0`
    /// (`0x44aa6a..0x44aaa5`), `sub_448F50` (under-player overlap), and `sub_4492B0` (solid event
    /// directly in front of the player, or one full tile across a counter tile `0x80`).
    ///
    /// Native `sub_449FA0` invokes `sub_448F50` AND unconditionally invokes `sub_4492B0` on the
    /// same Confirm press, then dispatches queued events in ascending event ID order (`sub_453700`).
    /// Returning all candidates ensures an under-player floor/placeholder event never shadows a
    /// solid door/NPC directly in front of the player.
    pub fn scan_decide_triggers(&self) -> Vec<TriggerEvent> {
        let mut out = Vec::new();
        if self.player.jump.is_some() {
            return out;
        }
        let p_pos = self.player.position;
        let player_hh = i32::from(self.player.half_height);

        // 1. Under-player overlap check (`Game.exe` `sub_448F50` `0x448f91..0x4491b8`):
        // collects all active non-jumping `trigger == 0` events overlapping `player.position`
        // (`|ev.x - p.x| <= ex`, `ev.y in [p.y - ey - player_hh, p.y + ey + ev_hh]`).
        for (&event_id, rt) in &self.events {
            let Some(page_idx) = rt.actor.active_page else {
                continue;
            };
            if rt.actor.erased || rt.actor.jump.is_some() {
                continue;
            }
            if rt.event.pages[page_idx].conditions.trigger != 0 {
                continue;
            }
            let [ex, ey] = rt.actor.trigger_expansion;
            let ev_hh = i32::from(rt.actor.half_height);
            let ev_x = rt.actor.position[0];
            let ev_y = rt.actor.position[1];
            let x_hit = (ev_x - p_pos[0]).abs() <= ex;
            let y_hit = ev_y >= p_pos[1] - ey - player_hh && ev_y <= p_pos[1] + ey + ev_hh;
            if x_hit && y_hit {
                out.push(TriggerEvent {
                    event_id,
                    page_index: page_idx,
                    trigger: 0,
                });
            }
        }

        // 2. Front-of-player & counter-tile check (`Game.exe` `sub_4492B0` `0x4492b0..0x4499c6`):
        // runs unconditionally after `sub_448F50` and matches only non-passable (`!sub_44B4A0`)
        // `trigger == 0` events.
        let dir = self.player.direction;
        let step = self.player.step_width();
        let d = direction_delta(dir);
        let dx_step = d[0] * step;
        let dy_step = if d[1] < 0 && self.player.half_height {
            -2
        } else {
            d[1] * step
        };
        let mut front = [p_pos[0] + dx_step, p_pos[1] + dy_step];
        if self.loop_axes[0] && self.width > 0 {
            front[0] = front[0].rem_euclid(self.width as i32 * 2);
        }
        if self.loop_axes[1] && self.height > 0 {
            front[1] = front[1].rem_euclid(self.height as i32 * 2);
        }
        let horiz_hh = if (4..=6).contains(&dir) { player_hh } else { 0 };

        let mut matched_front = false;
        for (&event_id, rt) in &self.events {
            let Some(page_idx) = rt.actor.active_page else {
                continue;
            };
            if rt.actor.erased
                || rt.actor.jump.is_some()
                || rt.event.pages[page_idx].conditions.trigger != 0
                || self.is_passable_for_step_touch(&rt.actor)
            {
                continue;
            }
            let [ex, ey] = rt.actor.trigger_expansion;
            let ev_hh = i32::from(rt.actor.half_height);
            let ev_x = rt.actor.position[0];
            let ev_y = rt.actor.position[1];
            let x_hit = (ev_x - front[0]).abs() <= ex + 1;
            let y_hit = ev_y >= front[1] - ey - horiz_hh && ev_y <= front[1] + ey + ev_hh;
            if x_hit && y_hit {
                let trig = TriggerEvent {
                    event_id,
                    page_index: page_idx,
                    trigger: 0,
                };
                if !out.contains(&trig) {
                    out.push(trig);
                }
                matched_front = true;
                break;
            }
        }

        // 3. Counter-tile reach-over (`0x80`, `sub_4492B0` `0x4496f9..0x4499c6`): when no solid
        // event matched at `front` and `front` is a counter tile, check one full tile beyond.
        if !matched_front && self.is_counter_tile(front[0].div_euclid(2), front[1].div_euclid(2)) {
            let mut over = [front[0] + d[0] * 2, front[1] + d[1] * 2];
            if self.loop_axes[0] && self.width > 0 {
                over[0] = over[0].rem_euclid(self.width as i32 * 2);
            }
            if self.loop_axes[1] && self.height > 0 {
                over[1] = over[1].rem_euclid(self.height as i32 * 2);
            }
            for (&event_id, rt) in &self.events {
                let Some(page_idx) = rt.actor.active_page else {
                    continue;
                };
                if rt.actor.erased
                    || rt.actor.jump.is_some()
                    || rt.event.pages[page_idx].conditions.trigger != 0
                    || self.is_passable_for_step_touch(&rt.actor)
                {
                    continue;
                }
                let [ex, ey] = rt.actor.trigger_expansion;
                let ev_hh = i32::from(rt.actor.half_height);
                let ev_x = rt.actor.position[0];
                let ev_y = rt.actor.position[1];
                let x_hit = (ev_x - over[0]).abs() <= ex + 1;
                let y_hit = ev_y >= over[1] - ey && ev_y <= over[1] + ey + ev_hh;
                if x_hit && y_hit {
                    let trig = TriggerEvent {
                        event_id,
                        page_index: page_idx,
                        trigger: 0,
                    };
                    if !out.contains(&trig) {
                        out.push(trig);
                    }
                    break;
                }
            }
        }

        out.sort_by_key(|t| t.event_id);
        out
    }

    /// Convenience wrapper returning the first decide-key trigger candidate, if any.
    pub fn scan_decide_trigger(&self) -> Option<TriggerEvent> {
        self.scan_decide_triggers().into_iter().next()
    }

    /// Scans for player-touch (`trigger == 3`) and event-touch (`trigger == 4`) triggers based
    /// on the current tick's movement, step-attempt/bump targets, and stationary event-touch
    /// overlap (`Game.exe` `sub_4486C0` / `sub_447900` / `sub_480760`, `GamePro` `9F63E0`).
    pub fn scan_touch_triggers(&self) -> Vec<TriggerEvent> {
        let mut out = Vec::new();
        if self.player.jump.is_some() {
            return out;
        }
        let player_hh = i32::from(self.player.half_height);

        // 1. Player step-start / bump check (`sub_4486C0`): runs on the target cell of every
        // player directional step attempt (both passable and blocked) for all non-jumping, solid
        // (`!sub_449E50`) trigger-3 and trigger-4 events, collecting every matching event.
        if let Some(dest) = self
            .player
            .step_attempt_target
            .or(self.player.bumped_target)
        {
            for (&event_id, rt) in &self.events {
                let Some(page_idx) = rt.actor.active_page else {
                    continue;
                };
                if rt.actor.erased || rt.actor.jump.is_some() {
                    continue;
                }
                let trigger = rt.event.pages[page_idx].conditions.trigger;
                if !matches!(trigger, 3 | 4) {
                    continue;
                }
                if self.is_passable_for_step_touch(&rt.actor) {
                    continue;
                }
                let [ex, ey] = rt.actor.trigger_expansion;
                let ev_hh = i32::from(rt.actor.half_height);
                let ev_x = rt.actor.position[0];
                let ev_y = rt.actor.position[1];
                let x_hit = (dest[0] - ev_x).abs() <= ex + 1;
                let y_hit = ev_y >= dest[1] - ey - player_hh && ev_y <= dest[1] + ey + ev_hh;
                if x_hit && y_hit {
                    let trig = TriggerEvent {
                        event_id,
                        page_index: page_idx,
                        trigger,
                    };
                    if !out.contains(&trig) {
                        out.push(trig);
                    }
                }
            }
        }

        // 2. Player step-end overlap check (`sub_447900`): runs when a player step/jump completes
        // for all non-jumping trigger-3 and trigger-4 events (including passable floor events).
        if self.player.moved_this_tick {
            let p_pos = self.player.position;
            for (&event_id, rt) in &self.events {
                let Some(page_idx) = rt.actor.active_page else {
                    continue;
                };
                if rt.actor.erased || rt.actor.jump.is_some() {
                    continue;
                }
                let trigger = rt.event.pages[page_idx].conditions.trigger;
                if !matches!(trigger, 3 | 4) {
                    continue;
                }
                let [ex, ey] = rt.actor.trigger_expansion;
                let ev_hh = i32::from(rt.actor.half_height);
                let ev_x = rt.actor.position[0];
                let ev_y = rt.actor.position[1];
                let x_reach = if trigger == 4 { ex + 1 } else { ex };
                let x_hit = (p_pos[0] - ev_x).abs() <= x_reach;
                let y_hit = ev_y >= p_pos[1] - ey - player_hh && ev_y <= p_pos[1] + ey + ev_hh;
                if x_hit && y_hit {
                    let trig = TriggerEvent {
                        event_id,
                        page_index: page_idx,
                        trigger,
                    };
                    if !out.contains(&trig) {
                        out.push(trig);
                    }
                }
            }
        }

        // 3. Event-touch triggers (`trigger == 4`, `sub_480760` / IDA 9F63E0): fires whenever a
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

    /// Native WOLF `sub_449E50`: returns `true` when an event has no solid graphic (or `through`)
    /// AND stands on a passable tile, meaning `sub_4486C0` defers its touch trigger to step-end
    /// overlap (`sub_447900`) instead of firing on step-start.
    fn is_passable_for_step_touch(&self, actor: &ActorState) -> bool {
        let non_solid = (actor.tile_id < 0 && actor.graphic.is_empty()) || actor.through;
        non_solid
            && self.passable_direction(
                actor.position[0],
                actor.position[1],
                false,
                0,
                self.player.step_width(),
            )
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
}
