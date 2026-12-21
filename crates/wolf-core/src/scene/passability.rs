use super::tick::{advance_walk_frame, anim_period_ticks};
use super::{MapScene, PLAYER_ACTOR_ID};

/// Collision and passability options for [`MapScene::can_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepCheckOptions {
    pub through: bool,
    pub half_height: bool,
    pub step_width: i32,
    pub avoid_events: bool,
}

struct PixelMoveCursor {
    actor_id: i32,
    through: bool,
    half_h: bool,
    half_px: i32,
    mw2: i32,
    mh2: i32,
    x2: i32,
    y2: i32,
    intra_x: i32,
    intra_y: i32,
    moved_x: i32,
    moved_y: i32,
    bumped: Option<[i32; 2]>,
}

impl MapScene {
    /// Reads the raw tile word at `(layer, x, y)` in native WOLF column-major storage order.
    pub fn tile_word(&self, layer: usize, x: i32, y: i32) -> Option<i32> {
        let tiles = self.tiles.as_ref()?;
        if layer >= self.layers as usize || self.width == 0 || self.height == 0 {
            return None;
        }
        let wx = self.wrap_tile_axis(x, 0)?;
        let wy = self.wrap_tile_axis(y, 1)?;
        let idx = (layer * self.width as usize + wx) * self.height as usize + wy;
        tiles.get(idx).copied()
    }

    fn wrap_tile_axis(&self, coord: i32, axis: usize) -> Option<usize> {
        let limit = if axis == 0 { self.width } else { self.height } as i32;
        if limit <= 0 {
            return None;
        }
        if self.loop_axes[axis] {
            Some(coord.rem_euclid(limit) as usize)
        } else if (0..limit).contains(&coord) {
            Some(coord as usize)
        } else {
            None
        }
    }

    /// Reads the raw `.mps` tile word at wrapped half-tile `(x2, y2)` on 0-based `layer`
    /// matching native `sub_9E52C0` unconditional modulo wrap (`(w2 + x2 % w2) % w2`).
    pub(super) fn raw_tile_word_wrapped(&self, layer: usize, x2: i32, y2: i32) -> Option<i32> {
        let tiles = self.tiles.as_ref()?;
        if layer >= self.layers as usize || self.width == 0 || self.height == 0 {
            return None;
        }
        let w2 = (self.width as i32).saturating_mul(2);
        let h2 = (self.height as i32).saturating_mul(2);
        let wx = (x2.rem_euclid(w2) / 2) as usize;
        let wy = (y2.rem_euclid(h2) / 2) as usize;
        let idx = (layer * self.width as usize + wx) * self.height as usize + wy;
        tiles.get(idx).copied()
    }

    /// Returns the topmost non-empty tile's flat tileset slot index at half-tile `(x2, y2)`.
    pub fn top_tile_number(&self, x2: i32, y2: i32) -> Option<i32> {
        if self.tiles.is_none() {
            return Some(0);
        }
        let tx = x2.div_euclid(2);
        let ty = y2.div_euclid(2);
        for layer in (0..self.layers as usize).rev() {
            let word = self.tile_word(layer, tx, ty)?;
            if let Some(slot) = self.tileset.tile_slot_index(word) {
                if slot == 0 && layer > 0 {
                    continue;
                }
                return Some(slot as i32);
            }
        }
        Some(0)
    }

    /// Returns the topmost non-empty tile's terrain tag at half-tile `(x2, y2)`.
    pub fn tile_tag(&self, x2: i32, y2: i32) -> u8 {
        let tx = x2.div_euclid(2);
        let ty = y2.div_euclid(2);
        for layer in (0..self.layers as usize).rev() {
            if let Some(word) = self.tile_word(layer, tx, ty)
                && let Some(slot) = self.tileset.tile_slot_index(word)
            {
                if slot == 0 && layer > 0 {
                    continue;
                }
                if let Some(&tag) = self.tileset.tags.get(slot) {
                    return tag;
                }
            }
        }
        0
    }

    /// Returns `true` if any layer at tile `(tx, ty)` has the WOLF counter flag (`0x80`).
    pub fn is_counter_tile(&self, tx: i32, ty: i32) -> bool {
        for layer in 0..self.layers as usize {
            if let Some(word) = self.tile_word(layer, tx, ty)
                && self
                    .tileset
                    .tile_flag(word)
                    .is_some_and(|flag| (flag & 0x80) != 0)
            {
                return true;
            }
        }
        false
    }

    /// Returns `true` if any active, non-erased, solid (non-through, non-above_player, non-jumping,
    /// graphic/tile-bearing) map event blocks footprint `[x2, y2]` (`sub_9D68A0`).
    pub(super) fn has_blocking_solid_event(&self, x2: i32, y2: i32, full_h: bool) -> bool {
        for rt in self.events.values() {
            let a = &rt.actor;
            if a.erased
                || a.active_page.is_none()
                || a.through
                || a.above_player
                || a.jump.is_some()
            {
                continue;
            }
            if a.tile_id < 0 && a.graphic.is_empty() && a.overlay_graphics.is_empty() {
                continue;
            }
            if self.footprints_overlap([x2, y2], full_h, a.position, a.half_height) {
                return true;
            }
        }
        false
    }

    /// Tests tile terrain passability at half-tile `(x2, y2)` following GamePro `9FEDE0`:
    /// 2-point horizontal foot sampling (`sample_x = x2 + dx, sample_y = y2 + 1`),
    /// `0x20` quadrant-blocked tiles, directional bitmasks + half-grid edge rules, `0x200` star
    /// pass-through, and cross-version 16-slot (2.x) / 32-slot (3.x) tilesets.
    pub fn passable_direction(
        &self,
        x2: i32,
        y2: i32,
        half_height: bool,
        direction: i16,
        step: i32,
    ) -> bool {
        let mw2 = (self.width as i32) * 2;
        let mh2 = (self.height as i32) * 2;
        if mw2 <= 0 || mh2 <= 0 {
            return false;
        }
        // 9FED80 validates the full two-point footprint before wrapping samples.
        if (!self.loop_axes[0] && !(0..mw2 - 1).contains(&x2))
            || (!self.loop_axes[1] && !(-i32::from(half_height)..mh2 - 1).contains(&y2))
        {
            return false;
        }
        let limit = self.collision_layer_limit.min(self.layers as usize);
        if limit == 0 || self.tiles.is_none() {
            return true;
        }
        let dir_mask = match direction {
            2 => 0x01,
            4 => 0x02,
            6 => 0x04,
            8 => 0x08,
            _ => 0,
        };
        for dx in 0..2 {
            let sample_x = x2.wrapping_add(dx);
            let sample_y = y2.wrapping_add(1);
            let tx = sample_x.rem_euclid(mw2) / 2;
            let ty = sample_y.rem_euclid(mh2) / 2;
            let mut layer = (limit as i32) - 1;
            while layer >= 0 {
                let property = loop {
                    let Some(word) = self.tile_word(layer as usize, tx, ty) else {
                        return false;
                    };
                    let Some(index) = self.tileset.tile_slot_index(word) else {
                        return false;
                    };
                    // Only autotile slot 0 (word == 100_000 -> index == 0) on upper layers defers down
                    // (native_scene.rs:788-796); base tile 0 (word == 0 -> index == slots) is opaque.
                    if index == 0 && layer > 0 {
                        layer -= 1;
                        continue;
                    }
                    let Some(&prop) = self.tileset.flags.get(index) else {
                        return false;
                    };
                    break prop;
                };
                if (property & 0x20) != 0 {
                    if step == 2 && (property & 0x0F) != 0 {
                        return false;
                    }
                    // Quadrant bits in WOLF TileSetData (`8=TL, 4=TR, 2=BL, 1=BR`) correspond to
                    // `(sample_x % 2, sample_y % 2)` inside the tile selected by `ty = sample_y / 2`.
                    let blocked = match (sample_x.rem_euclid(2), sample_y.rem_euclid(2)) {
                        (0, 0) => 8,
                        (0, 1) => 2,
                        (1, 0) => 4,
                        (1, 1) => 1,
                        _ => 0,
                    };
                    if (property & blocked) != 0 {
                        return false;
                    }
                } else {
                    let side_overlap = x2.rem_euclid(2) == 1
                        && ((direction == 6 && dx == 0 && (property & 0x04) != 0)
                            || (direction == 4 && dx == 1 && (property & 0x02) != 0));
                    let edge = match direction {
                        4 | 6 => dx == 0 && x2.rem_euclid(2) == 0,
                        2 => y2.rem_euclid(2) == 0,
                        8 => y2.rem_euclid(2) == 1,
                        _ => false,
                    };
                    if (property & 0x0F) == 0x0F
                        || side_overlap
                        || ((property & dir_mask) != 0 && (step == 2 || (step == 1 && edge)))
                    {
                        return false;
                    }
                }
                // 0x200 = star pass-through (`☆`): continue downward to lower layers.
                if (property & 0x200) != 0 && layer > 0 {
                    layer -= 1;
                    continue;
                }
                break;
            }
        }
        true
    }

    /// Checks whether `mover_id` can step from `from` to `to` in `direction`, checking map bounds,
    /// directional exit/entry terrain passability, and solid actor footprints.
    pub fn can_step(
        &self,
        mover_id: i32,
        from: [i32; 2],
        to: [i32; 2],
        direction: i16,
        options: StepCheckOptions,
    ) -> bool {
        let StepCheckOptions {
            through,
            half_height,
            step_width,
            avoid_events,
        } = options;
        let max_x2 = (self.width as i32) * 2 - 1;
        let max_y2 = (self.height as i32) * 2 - 1;
        if (!self.loop_axes[0] && !(0..max_x2).contains(&to[0]))
            || (!self.loop_axes[1] && !(-i32::from(half_height)..max_y2).contains(&to[1]))
        {
            return false;
        }
        if through {
            return true;
        }
        // Directional check on orthogonal axes (diagonals require both cardinal axes clear).
        let single_axis = [direction];
        let axes: &[i16] = match direction {
            1 => &[2, 4],
            3 => &[2, 6],
            7 => &[8, 4],
            9 => &[8, 6],
            _ => &single_axis,
        };
        let step = step_width.clamp(1, 2);
        for &axis in axes {
            if !self.passable_direction(from[0], from[1], half_height, axis, step)
                || !self.passable_direction(to[0], to[1], half_height, 10 - axis, step)
            {
                return false;
            }
        }
        if !self.passable_direction(to[0], to[1], half_height, 0, step) {
            return false;
        }
        // GamePro 9EFD50 / Game.exe `sub_445390`: the second pass (`--a3`, checking `to[1] - 1`
        // for both terrain and actor footprints) ONLY runs for full-height actors (`half_height`)
        // moving in half-tile steps (`step == 1`). In full-tile movement (`step == 2`), an event
        // shifted up by 1 half-tile (`flags & 0x40`, sitting at `to[1] - 1`) must NOT block
        // stepping onto `to[1]` (e.g. Chevalier Historie Map010 Ev#21 KABEJIRI above Ev#17).
        let check_upper_half = half_height && step == 1;
        if check_upper_half && !self.passable_direction(to[0], to[1] - 1, half_height, 0, step) {
            return false;
        }
        if !avoid_events {
            return true;
        }
        // Check solid events (and player if mover is an event)
        if mover_id != PLAYER_ACTOR_ID
            && !self.player.through
            && self.player.jump.is_none()
            && self.footprints_overlap(
                to,
                check_upper_half,
                self.player.position,
                self.player.half_height,
            )
        {
            return false;
        }
        for rt in self.events.values() {
            let a = &rt.actor;
            if a.id == mover_id
                || a.erased
                || a.active_page.is_none()
                || a.through
                || a.above_player
                || a.jump.is_some()
            {
                continue;
            }
            if a.tile_id < 0 && a.graphic.is_empty() {
                continue;
            }
            if self.footprints_overlap(to, check_upper_half, a.position, a.half_height) {
                return false;
            }
        }
        true
    }

    pub(super) fn footprints_overlap(
        &self,
        a: [i32; 2],
        a_half: bool,
        b: [i32; 2],
        b_half: bool,
    ) -> bool {
        let mut candidates = vec![b];
        if self.loop_axes[0] {
            let span = (self.width as i32) * 2;
            candidates.push([b[0] - span, b[1]]);
            candidates.push([b[0] + span, b[1]]);
        }
        if self.loop_axes[1] {
            let span = (self.height as i32) * 2;
            let base = candidates.clone();
            for p in base {
                candidates.push([p[0], p[1] - span]);
                candidates.push([p[0], p[1] + span]);
            }
        }
        candidates.iter().any(|p| {
            (a[0] - 1..=a[0] + 1).contains(&p[0])
                && (p[1] == a[1] || (b_half && p[1] == a[1] + 1) || (a_half && p[1] == a[1] - 1))
        })
    }

    fn can_step_pixel_x(&self, cur: &PixelMoveCursor, next_x2: i32, dir: i16) -> bool {
        let opts = StepCheckOptions {
            through: cur.through,
            half_height: cur.half_h,
            step_width: 1,
            avoid_events: true,
        };
        let mut ok = self.can_step(cur.actor_id, [cur.x2, cur.y2], [next_x2, cur.y2], dir, opts);
        if ok && cur.intra_y > 0 {
            let mut corner_y = cur.y2 + 1;
            if self.loop_axes[1] {
                corner_y = corner_y.rem_euclid(cur.mh2);
            }
            ok = self.can_step(
                cur.actor_id,
                [cur.x2, corner_y],
                [next_x2, corner_y],
                dir,
                opts,
            );
        }
        ok
    }

    fn can_step_pixel_y(&self, cur: &PixelMoveCursor, next_y2: i32, dir: i16) -> bool {
        let opts = StepCheckOptions {
            through: cur.through,
            half_height: cur.half_h,
            step_width: 1,
            avoid_events: true,
        };
        let mut ok = self.can_step(cur.actor_id, [cur.x2, cur.y2], [cur.x2, next_y2], dir, opts);
        if ok && cur.intra_x > 0 {
            let mut corner_x = cur.x2 + 1;
            if self.loop_axes[0] {
                corner_x = corner_x.rem_euclid(cur.mw2);
            }
            ok = self.can_step(
                cur.actor_id,
                [corner_x, cur.y2],
                [corner_x, next_y2],
                dir,
                opts,
            );
        }
        ok
    }

    fn move_pixel_cursor_x(&self, cur: &mut PixelMoveCursor, dx: i32) {
        let mut rem_x = dx;
        while rem_x > 0 {
            let mut next_x2 = cur.x2 + 1;
            if self.loop_axes[0] {
                next_x2 = next_x2.rem_euclid(cur.mw2);
            }
            if cur.intra_x == 0 && !self.can_step_pixel_x(cur, next_x2, 6) {
                cur.bumped = Some([next_x2, cur.y2]);
                break;
            }
            let step_px = rem_x.min(cur.half_px - cur.intra_x);
            cur.intra_x += step_px;
            rem_x -= step_px;
            cur.moved_x = cur.moved_x.saturating_add(step_px);
            if cur.intra_x >= cur.half_px {
                cur.intra_x = 0;
                cur.x2 = next_x2;
            }
        }
        while rem_x < 0 {
            if cur.intra_x > 0 {
                let step_px = (-rem_x).min(cur.intra_x);
                cur.intra_x -= step_px;
                rem_x += step_px;
                cur.moved_x = cur.moved_x.saturating_sub(step_px);
            } else {
                let mut prev_x2 = cur.x2 - 1;
                if self.loop_axes[0] {
                    prev_x2 = prev_x2.rem_euclid(cur.mw2);
                }
                if !self.can_step_pixel_x(cur, prev_x2, 4) {
                    cur.bumped = Some([prev_x2, cur.y2]);
                    break;
                }
                cur.x2 = prev_x2;
                let step_px = (-rem_x).min(cur.half_px);
                cur.intra_x = cur.half_px - step_px;
                rem_x += step_px;
                cur.moved_x = cur.moved_x.saturating_sub(step_px);
            }
        }
    }

    fn move_pixel_cursor_y(&self, cur: &mut PixelMoveCursor, dy: i32) {
        let mut rem_y = dy;
        while rem_y > 0 {
            let mut next_y2 = cur.y2 + 1;
            if self.loop_axes[1] {
                next_y2 = next_y2.rem_euclid(cur.mh2);
            }
            if cur.intra_y == 0 && !self.can_step_pixel_y(cur, next_y2, 2) {
                if cur.bumped.is_none() {
                    cur.bumped = Some([cur.x2, next_y2]);
                }
                break;
            }
            let step_px = rem_y.min(cur.half_px - cur.intra_y);
            cur.intra_y += step_px;
            rem_y -= step_px;
            cur.moved_y = cur.moved_y.saturating_add(step_px);
            if cur.intra_y >= cur.half_px {
                cur.intra_y = 0;
                cur.y2 = next_y2;
            }
        }
        while rem_y < 0 {
            if cur.intra_y > 0 {
                let step_px = (-rem_y).min(cur.intra_y);
                cur.intra_y -= step_px;
                rem_y += step_px;
                cur.moved_y = cur.moved_y.saturating_sub(step_px);
            } else {
                let mut prev_y2 = cur.y2 - 1;
                if self.loop_axes[1] {
                    prev_y2 = prev_y2.rem_euclid(cur.mh2);
                }
                if !self.can_step_pixel_y(cur, prev_y2, 8) {
                    if cur.bumped.is_none() {
                        cur.bumped = Some([cur.x2, prev_y2]);
                    }
                    break;
                }
                cur.y2 = prev_y2;
                let step_px = (-rem_y).min(cur.half_px);
                cur.intra_y = cur.half_px - step_px;
                rem_y += step_px;
                cur.moved_y = cur.moved_y.saturating_sub(step_px);
            }
        }
    }

    /// Collision-checked relative pixel movement for `op=290[chara] 0x071` (IDA `sub_9DB7E0` `0x9DB7E0..0x9DBD13`).
    ///
    /// Steps X then Y in units up to one half-tile (`tile_px / 2`), validating half-tile passability
    /// (plus orthogonal corner checks when mid-tile), updating logical tile coordinates, quarter-pixel
    /// render coordinates, walk-animation grace (`recent_movement = 4`), and player camera scroll.
    /// Returns `[actual_dx, actual_dy]` moved in pixels.
    pub fn move_actor_pixels(&mut self, actor_id: i32, dx: i32, dy: i32) -> [i32; 2] {
        if dx == 0 && dy == 0 {
            return [0, 0];
        }
        let Some((pos, render_q, through, half_h)) = self
            .actor(actor_id)
            .map(|a| (a.position, a.render_quarters, a.through, a.half_height))
        else {
            return [0, 0];
        };
        let tile_px = (self.tile_px as i32).max(2);
        let half_px = (tile_px / 2).max(1);
        let mw2 = (self.width as i32).saturating_mul(2);
        let mh2 = (self.height as i32).saturating_mul(2);
        if mw2 <= 0 || mh2 <= 0 {
            return [0, 0];
        }

        let mut x2 = pos[0];
        let mut y2 = pos[1];
        // Normalize current subpixel offset inside `[0, half_px)` relative to `(x2, y2)`.
        let mut intra_x = render_q[0].div_euclid(4) - x2.saturating_mul(half_px);
        let mut intra_y = render_q[1].div_euclid(4) - y2.saturating_mul(half_px);
        if !(0..half_px).contains(&intra_x) {
            x2 = x2.wrapping_add(intra_x.div_euclid(half_px));
            if self.loop_axes[0] {
                x2 = x2.rem_euclid(mw2);
            }
            intra_x = intra_x.rem_euclid(half_px);
        }
        if !(0..half_px).contains(&intra_y) {
            y2 = y2.wrapping_add(intra_y.div_euclid(half_px));
            if self.loop_axes[1] {
                y2 = y2.rem_euclid(mh2);
            }
            intra_y = intra_y.rem_euclid(half_px);
        }

        let mut cur = PixelMoveCursor {
            actor_id,
            through,
            half_h,
            half_px,
            mw2,
            mh2,
            x2,
            y2,
            intra_x,
            intra_y,
            moved_x: 0,
            moved_y: 0,
            bumped: None,
        };
        self.move_pixel_cursor_x(&mut cur, dx);
        self.move_pixel_cursor_y(&mut cur, dy);

        let patterns = i16::from(self.patterns.max(1));
        let cyclic = self.walk_anim_cyclic;
        if let Some(actor) = self.actor_mut(actor_id) {
            if cur.moved_x != 0 || cur.moved_y != 0 {
                actor.position = [cur.x2, cur.y2];
                actor.render_quarters = [
                    cur.x2
                        .saturating_mul(tile_px * 2)
                        .saturating_add(cur.intra_x.saturating_mul(4)),
                    cur.y2
                        .saturating_mul(tile_px * 2)
                        .saturating_add(cur.intra_y.saturating_mul(4)),
                ];
                actor.step = None;
                actor.moved_this_tick = true;
                actor.idle_ticks = 0;
                actor.recent_movement = 4;
                if actor.walk_anim {
                    actor.anim_counter += 1;
                    let period = anim_period_ticks(actor.anim_speed);
                    if actor.anim_counter >= period {
                        actor.anim_counter = 0;
                        advance_walk_frame(actor, patterns, cyclic);
                    }
                }
            }
            if let Some(b) = cur.bumped {
                actor.bumped_target = Some(b);
            }
        }
        if actor_id == PLAYER_ACTOR_ID && (cur.moved_x != 0 || cur.moved_y != 0) {
            // IDA `sub_9DF430`: prepend pixel-move delta to `player_pixel_trail` so
            // `update_caterpillar_followers` trails party followers behind pixel-moved players.
            self.player_pixel_trail
                .push_front([cur.moved_x, cur.moved_y]);
            while self.player_pixel_trail.len() > 256 {
                self.player_pixel_trail.pop_back();
            }
            self.pending_pixel_move = true;
            let vp = self.last_viewport;
            self.refresh_camera_position(vp);
        }
        [cur.moved_x, cur.moved_y]
    }
}
