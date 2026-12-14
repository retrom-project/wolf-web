use super::{MapScene, SceneError};
use crate::render_scene::SceneZoom;
use crate::world::{VarContext, WorldState};
use wolf_data::RawCommand;

impl MapScene {
    fn query_tile_autotile_124(&self, selector: u32, x2: i32, y2: i32, half: bool) -> i32 {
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

    fn query_tile_base_flag_124(&self, selector: u32, x2: i32, y2: i32) -> i32 {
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

    fn query_tile_step_mask_124(&self, x: i32, y: i32, x2: i32, y2: i32, half: bool) -> i32 {
        let (bx, by, half_h, step, up_from_y, up_to_y) = if !half {
            (x2, y2, true, 2, y2, y2 - 2)
        } else if self.player.half_height {
            (x, y, true, 1, y - 1, y - 2)
        } else {
            (x, y, false, 1, y, y - 1)
        };
        let mut mask = 0_i32;
        if self.passable_direction(bx, up_from_y, half_h, 8, step)
            && self.passable_direction(bx, up_to_y, half_h, 2, step)
        {
            mask += 1;
        }
        if self.passable_direction(bx, by, half_h, 4, step)
            && self.passable_direction(bx - step, by, half_h, 6, step)
        {
            mask += 2;
        }
        if self.passable_direction(bx, by, half_h, 6, step)
            && self.passable_direction(bx + step, by, half_h, 4, step)
        {
            mask += 4;
        }
        if self.passable_direction(bx, by, half_h, 2, step)
            && self.passable_direction(bx, by + step, half_h, 8, step)
        {
            mask += 8;
        }
        mask
    }

    fn query_tile_stack_mask_124(&self, x2: i32, y2: i32, half: bool) -> i32 {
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

    fn query_tile_screen_pixel_124(
        &self,
        selector: u32,
        x: i32,
        y: i32,
        scene_zoom: Option<SceneZoom>,
    ) -> i32 {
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
                let wrap_offsets = [(0, 0), (map_px_w, 0), (0, map_px_h), (map_px_w, map_px_h)];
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

    fn layer_terrain_tag_124(&self, layer: usize, x2: i32, y2: i32, half: bool) -> i32 {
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
                i32::from(!self.passable_direction(x2, y2, false, 0, 1))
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
            8..=10 => self.layer_terrain_tag_124((selector - 8) as usize, x2, y2, half),
            // `11..=16`: Autotile queries via `sub_9B81F0` (`0x9FC37D..0x9FC4A5`).
            11..=16 => self.query_tile_autotile_124(selector, x2, y2, half),
            // `17, 18, 19, 28, 29`: Layer 0..=4 BASE tileset attribute 5-bit mask (`0x9FC282..0x9FC378`).
            17..=19 | 28..=29 => self.query_tile_base_flag_124(selector, x2, y2),
            // `20`: 4-directional step passability bitmask (`0..=15`: +1 U, +2 L, +4 R, +8 D; `0x9FC4AA`).
            20 => self.query_tile_step_mask_124(x, y, x2, y2, half),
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
                self.layer_terrain_tag_124(layer, x2, y2, half)
            }
            // `30`: In-place stacked tile directional passability bitmask (`0..=15`; `0x9FC933..0x9FCC77`).
            30 => self.query_tile_stack_mask_124(x2, y2, half),
            // `150..=155, 161, 162`: Logical screen-pixel queries (`0x9FCCAB..0x9FD1F8`; `half` ignored).
            150..=155 | 161..=162 => self.query_tile_screen_pixel_124(selector, x, y, scene_zoom),
            // IDA `0x9FCC77`: unknown `0x2000` selectors (`31..=149`, `>= 163`) return `0`, NOT `-1`.
            _ => 0,
        }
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
            self.base_tileset_flags.clone_from(&self.tileset.flags);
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
