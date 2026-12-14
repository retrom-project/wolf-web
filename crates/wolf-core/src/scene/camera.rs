use super::{MapScene, SceneError};
use crate::picture::SwingState;
use crate::render_scene::SceneZoom;
use crate::world::{VarContext, WorldState};
use wolf_data::RawCommand;

impl MapScene {
    /// Synchronizes `Sys[131]` / `Sys[132]` (`主人公 中心X/Y補正`) camera center pixel offsets
    /// and `Sys[49]` (`イベントの縦位置補正`, `Game.exe` `0x4c48c2`) character vertical Y offset.
    pub fn sync_camera_center_offset(&mut self, world: &WorldState) {
        self.camera_center_offset = [
            world.systems.number(131).clamp(-99_999, 99_999),
            world.systems.number(132).clamp(-99_999, 99_999),
        ];
        self.chara_y_offset = world.systems.number(49).clamp(-9_999, 9_999);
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

    pub(super) fn wrap_loop_screen_coord(&self, axis: usize, rel: i32) -> i32 {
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
        let (sx, sy) = actor.shake.map_or((0, 0), SwingState::offset);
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
        let (sx, sy) = actor.shake.map_or((0, 0), SwingState::offset);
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
}
