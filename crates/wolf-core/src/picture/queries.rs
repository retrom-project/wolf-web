//! Picture state queries (`124 0x4000`), actor attachments (`290[chara] 0x341`),
//! free-corner mutation, and screen-space hit-testing for [`PictureManager`].

use super::entry::PictureEntry;
use super::tweens::{FrameAnimation, ScalePulse, SwingState};
use super::{PictureError, PictureManager, PictureSource, anchor_factors, validate_duration};
use crate::render_scene::DrawQuad;
use std::ops::Bound;

impl PictureManager {
    pub fn picture_count(&self) -> usize {
        self.pictures.values().filter(|p| !p.deleted()).count()
    }

    pub fn picture_exists(&self, id: i32) -> bool {
        self.pictures.get(&id).is_some_and(|p| !p.deleted())
    }

    pub fn picture_path(&self, id: i32) -> Option<&str> {
        self.pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())
            .map(|p| p.path.as_str())
    }

    pub fn picture_dimensions(&self, id: i32) -> Option<[u32; 2]> {
        self.pictures.get(&id).and_then(|p| {
            if p.deleted() {
                None
            } else if p.pending {
                Some([0, 0])
            } else {
                Some(p.logical_dimensions())
            }
        })
    }

    /// Returns the base screen position `[x, y]` of picture `id` (after camera offset if map-relative).
    ///
    /// Preserves position reads for pictures marked deleted (`dur == 0`) on the same tick
    /// before `PictureManager::tick()` purges them (matching native WOLF `sub_996790`/`sub_996B80`).
    pub fn picture_position(&self, id: i32) -> Result<Option<[i32; 2]>, PictureError> {
        let Some(entry) = self.pictures.get(&id).filter(|p| !p.pending) else {
            return Ok(None);
        };
        let mut cur = entry.current();
        if entry.attached_actor.is_some() {
            cur.x = cur.x.saturating_add(entry.attached_offset[0]);
            cur.y = cur.y.saturating_add(entry.attached_offset[1]);
        }
        if entry.map_relative && entry.attached_actor.is_none() {
            Ok(Some([
                cur.x
                    .checked_sub(self.camera_offset[0])
                    .ok_or_else(|| PictureError::Overflow("map-relative X overflow".into()))?,
                cur.y
                    .checked_sub(self.camera_offset[1])
                    .ok_or_else(|| PictureError::Overflow("map-relative Y overflow".into()))?,
            ]))
        } else {
            Ok(Some([cur.x, cur.y]))
        }
    }

    /// Computes effective `[scale_x%, scale_y%]` combining base scale tween, `0xC0` scale multiplier,
    /// and `0x70` additive scale pulse.
    pub(super) fn entry_effective_scales(entry: &PictureEntry) -> [f64; 2] {
        let effect = entry.scale_effect.current();
        let interp_scale = |from: i32, to: i32| {
            if !entry.deleting && entry.duration > 0 && entry.remaining > 0 {
                f64::from(to)
                    + (f64::from(from) - f64::from(to)) * f64::from(entry.remaining)
                        / f64::from(entry.duration)
            } else {
                f64::from(to)
            }
        };
        let scale_x = interp_scale(entry.from.scale, entry.to.scale);
        let scale_y = interp_scale(entry.from.scale_y, entry.to.scale_y);
        let pulse = entry.scale_pulse.map_or([0.0; 2], ScalePulse::current);
        [
            scale_x * f64::from(effect[0]) / 100.0 + f64::from(pulse[0]),
            scale_y * f64::from(effect[1]) / 100.0 + f64::from(pulse[1]),
        ]
    }

    /// Computes the `290[pic] 0x0B0` rotation+scale-aware local offset delta `[dx, dy]`
    /// (`dec_97E880.c` L1353..1422):
    /// `dx = (cos(theta) * ox * sx - sin(theta) * oy * sy) / 100.0`,
    /// `dy = (sin(theta) * ox * sx + cos(theta) * oy * sy) / 100.0`.
    pub(super) fn rot_scale_offset_delta(
        &self,
        entry: &PictureEntry,
        eff_rot: i32,
        eff_scales: [f64; 2],
    ) -> [f64; 2] {
        let [ox, oy] = entry.rot_scale_offset.current();
        if ox == 0.0 && oy == 0.0 {
            return [0.0, 0.0];
        }
        let theta = f64::from(DrawQuad::wolf_tenths_to_radians(eff_rot));
        let (sin_t, cos_t) = theta.sin_cos();
        let sx = eff_scales[0];
        let sy = eff_scales[1];
        [
            (cos_t * f64::from(ox) * sx - sin_t * f64::from(oy) * sy) / 100.0,
            (sin_t * f64::from(ox) * sx + cos_t * f64::from(oy) * sy) / 100.0,
        ]
    }

    /// Applies actor attachment offset and optional map-zoom scaling to a base `[x, y]` coordinate,
    /// returning `(x, y, attached_zoom_multiplier)`.
    pub(super) fn apply_attached_actor_xy(
        &self,
        entry: &PictureEntry,
        x: i32,
        y: i32,
    ) -> (i32, i32, f64) {
        if entry.attached_actor.is_none() {
            return (x, y, 1.0);
        }
        if let Some(z) = self.current_scene_zoom() {
            let mz = f64::from(z.scale_percent) / 100.0;
            let zcx = f64::from(z.center[0]);
            let zcy = f64::from(z.center[1]);
            if !entry.ignore_map_zoom {
                let nx = (zcx + (f64::from(x.saturating_add(entry.attached_offset[0])) - zcx) * mz)
                    as i32;
                let ny = (zcy + (f64::from(y.saturating_add(entry.attached_offset[1])) - zcy) * mz)
                    as i32;
                (nx, ny, mz)
            } else {
                let ax = (zcx + (f64::from(entry.attached_offset[0]) - zcx) * mz) as i32;
                let ay = (zcy + (f64::from(entry.attached_offset[1]) - zcy) * mz) as i32;
                (x.saturating_add(ax), y.saturating_add(ay), 1.0)
            }
        } else {
            (
                x.saturating_add(entry.attached_offset[0]),
                y.saturating_add(entry.attached_offset[1]),
                1.0,
            )
        }
    }

    /// Transforms free-deform corner vertices `[TL, TR, BR, BL]` into final screen coordinates.
    pub(super) fn transform_free_corners(
        &self,
        entry: &PictureEntry,
        mut corners: [[i32; 2]; 4],
        zoom: [f32; 3],
        factor: f64,
        screen_shift: [f64; 2],
    ) -> [[f64; 2]; 4] {
        if entry.map_relative {
            for pt in &mut corners {
                pt[0] = pt[0].saturating_sub(self.camera_offset[0]);
                pt[1] = pt[1].saturating_sub(self.camera_offset[1]);
            }
        }
        let attached_zoom_opt = entry.attached_actor.and_then(|_| self.current_scene_zoom());
        corners.map(|[cx, cy]| {
            let (mut bx, mut by) = (f64::from(cx), f64::from(cy));
            if entry.attached_actor.is_some() {
                if let Some(z) = attached_zoom_opt {
                    let mz = f64::from(z.scale_percent) / 100.0;
                    let zcx = f64::from(z.center[0]);
                    let zcy = f64::from(z.center[1]);
                    if !entry.ignore_map_zoom {
                        bx = zcx + (bx + f64::from(entry.attached_offset[0]) - zcx) * mz;
                        by = zcy + (by + f64::from(entry.attached_offset[1]) - zcy) * mz;
                    } else {
                        let ax = zcx + (f64::from(entry.attached_offset[0]) - zcx) * mz;
                        let ay = zcy + (f64::from(entry.attached_offset[1]) - zcy) * mz;
                        bx += ax;
                        by += ay;
                    }
                } else {
                    bx += f64::from(entry.attached_offset[0]);
                    by += f64::from(entry.attached_offset[1]);
                }
            }
            let zx = f64::from(zoom[0]) + (bx - f64::from(zoom[0])) * factor;
            let zy = f64::from(zoom[1]) + (by - f64::from(zoom[1])) * factor;
            [zx + screen_shift[0], zy + screen_shift[1]]
        })
    }

    /// Returns the effective screen position including swing, screen offset, and `0x0B0` local offset.
    pub fn picture_effect_position(&self, id: i32) -> Result<Option<[i32; 2]>, PictureError> {
        let Some(mut pos) = self.picture_position(id)? else {
            return Ok(None);
        };
        let entry = &self.pictures[&id];
        let swing = entry.swing.map_or((0, 0), SwingState::offset);
        let offset = entry.offset_effect.current();
        let cur_rot = entry
            .current()
            .rotation
            .wrapping_add(entry.rotation_effect.current()[0] as i32);
        let eff_rot = self.effective_rotation(entry, cur_rot);
        let eff_scales = Self::entry_effective_scales(entry);
        let rso = self.rot_scale_offset_delta(entry, eff_rot, eff_scales);
        pos[0] = (f64::from(pos[0]) + f64::from(swing.0) + f64::from(offset[0]) + rso[0]) as i32;
        pos[1] = (f64::from(pos[1]) + f64::from(swing.1) + f64::from(offset[1]) + rso[1]) as i32;
        Ok(Some(pos))
    }

    /// Returns `1` if picture `id`'s text reveal is finished, `0` while still revealing,
    /// or `-1` if the picture is absent, pending, or not a text picture (`993B90` selector 10).
    pub fn picture_text_finished(&self, id: i32) -> i32 {
        self.pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())
            .and_then(|p| p.text_reveal.as_ref())
            .map_or(-1, |text| i32::from(text.finished()))
    }

    /// Returns the current interpolated opacity (`0..=255`) of picture `id`, if active.
    pub fn picture_opacity(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let cur = entry.current();
        Some((cur.opacity as f32 + entry.opacity_effect.current()[0]).clamp(0.0, 255.0) as i32)
    }

    /// Returns the current interpolated `[scale_x, scale_y]` percentages of picture `id`, if active.
    pub fn picture_scale(&self, id: i32) -> Option<[i32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let cur = entry.current();
        Some([cur.scale, cur.scale_y])
    }

    /// Returns the current interpolated rotation (tenth-degrees, including `290 0x0D0` additive
    /// rotation offset) of picture `id`, if active.
    pub fn picture_rotation(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(
            entry
                .current()
                .rotation
                .wrapping_add(entry.rotation_effect.current()[0] as i32),
        )
    }

    /// Returns the current 1-based sprite sheet cell index of picture `id`.
    pub fn picture_pattern_cell(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(
            entry
                .frames
                .as_ref()
                .map_or(entry.pattern, FrameAnimation::active_cell_one_based),
        )
    }

    /// Returns the current interpolated screen-space `[x, y]` of free-deform corner `corner_index`
    /// in WOLF wire order (`0 = TL`, `1 = TR`, `2 = BL`, `3 = BR`).
    pub fn picture_free_corner(&self, id: i32, corner_index: usize) -> Option<[i32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let corners = entry.current_corners()?;
        // `current_corners()` stores clockwise `[TL, TR, BR, BL]`; map WOLF wire index `[TL, TR, BL, BR]`.
        let cw_idx = match corner_index {
            0 => 0,
            1 => 1,
            2 => 3,
            3 => 2,
            _ => return None,
        };
        let mut pt = corners[cw_idx];
        if entry.map_relative {
            pt[0] = pt[0].saturating_sub(self.camera_offset[0]);
            pt[1] = pt[1].saturating_sub(self.camera_offset[1]);
        }
        Some(pt)
    }

    /// Returns the current interpolated RGB color tone `[R, G, B]` in WOLF `0..=200` scale
    /// (`100` = neutral, `0` = `-255`, `200` = `+255`) for `124 0x4000` selectors `27/28/29`.
    pub fn picture_color_rgb(&self, id: i32) -> Option<[i32; 3]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let cur = entry.current();
        Some(
            cur.color
                .map(|c| (f64::from(c as f32 / 2.55_f32) + 0.5 + 100.0).clamp(0.0, 200.0) as i32),
        )
    }

    /// Returns picture `id`'s draw priority (`290` `0x1c0`) for `124 0x4000` selector `23`.
    pub fn picture_draw_priority(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.draw_priority)
    }

    /// Returns picture `id`'s `[div_x, div_y]` sprite-sheet divisions (`[1, 1]` if undivided)
    /// for `124 0x4000` selectors `25/26`.
    pub fn picture_divisions(&self, id: i32) -> Option<[i32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(
            entry
                .frames
                .as_ref()
                .map_or([1, 1], |f| [f.columns.max(1), f.rows.max(1)]),
        )
    }

    /// Returns whether picture `id` is map-relative (`124 0x4000` selector `31`).
    pub fn picture_map_relative(&self, id: i32) -> Option<bool> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.map_relative)
    }

    /// Returns picture `id`'s remaining move/fade frames (`124 0x4000` selector `32`).
    pub fn picture_remaining_frames(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.remaining)
    }

    /// Returns whether picture `id` was created with `Sys[123]` sharp scaling enabled.
    pub fn picture_sharp(&self, id: i32) -> Option<bool> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.sharp)
    }

    /// Returns movie playback position in milliseconds for `124 0x4000` selector `21`
    /// (`0` for non-video pictures; IDA `kalwud_372` `sub_97AC90`).
    pub fn picture_movie_position_ms(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        match &entry.source {
            PictureSource::Video { position_ms, .. } => Some(*position_ms),
            _ => Some(0),
        }
    }

    /// Returns movie total duration in milliseconds for `124 0x4000` selector `22`
    /// (`0` for non-video pictures; IDA `kalwud_372` `sub_97AC90`).
    pub fn picture_movie_duration_ms(&self, id: i32) -> Option<i32> {
        let _entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(0)
    }

    /// Returns native WOLF `10*horiz + vert` anchor code for `124 0x4000` selector `24`
    /// (`sub_97AC90` `0x97CEC9`: `0=>0 [TL], 1=>11 [Center], 2=>2 [BL], 3=>20 [TR], 4=>22 [BR], 5=>10 [TC], 6=>12 [BC]`).
    pub fn picture_anchor_code(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let code = match entry.anchor {
            1 => 11,
            2 => 2,
            3 => 20,
            4 => 22,
            5 => 10,
            6 => 12,
            _ => 0,
        };
        Some(code)
    }

    /// Returns elapsed visible frames for `124 0x4000` selector `33`.
    pub fn picture_elapsed_frames(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.elapsed_frames.min(i32::MAX as u32) as i32)
    }

    /// Returns the stored source filename or text of active picture `id` for
    /// `op=122 0x40200 <<GET_FILENAME_FROM_PICTURE>>` (`sub_A14BB0` L1967).
    pub fn picture_filename_for_query(&self, id: i32) -> Option<&str> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.path.as_str())
    }

    /// Returns `true` iff `id` exists, is not pending delayed creation, and is not deleted.
    pub fn picture_exists_active(&self, id: i32) -> bool {
        self.pictures
            .get(&id)
            .is_some_and(|p| !p.pending && !p.deleted())
    }

    /// Returns the native blend mode (`0..=3`) of active picture `id` (`124 0x4000 sel 30`).
    pub fn picture_blend_mode(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.blend.to_wolf_code() as i32)
    }

    /// Returns the total move/transition duration frames of active picture `id` (`124 0x4000 sel 32`).
    pub fn picture_move_duration(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.duration)
    }

    /// Returns minimum remaining delay frames (`>= 1`) queued on existing picture `id`
    /// (including pending delayed-Show slots per `GamePro.exe 3.73`, `124 0x4000 sel 34`), or `-1`.
    pub fn picture_min_delay_frames(&self, id: i32) -> i32 {
        if !self.picture_exists(id) {
            return -1;
        }
        self.queued
            .iter()
            .filter(|q| q.delay >= 1 && q.overlaps_cancel_range(id, id))
            .map(|q| q.delay)
            .min()
            .unwrap_or(-1)
    }

    /// Returns maximum remaining delay frames (`>= 1`) queued on existing picture `id`
    /// (including pending delayed-Show slots per `GamePro.exe 3.73`, `124 0x4000 sel 35`), or `-1`.
    pub fn picture_max_delay_frames(&self, id: i32) -> i32 {
        if !self.picture_exists(id) {
            return -1;
        }
        self.queued
            .iter()
            .filter(|q| q.delay >= 1 && q.overlaps_cancel_range(id, id))
            .map(|q| q.delay)
            .max()
            .unwrap_or(-1)
    }

    /// Returns largest existing picture ID strictly `< id`, or `id` if none (`124 0x4000 sel 36`).
    pub fn prev_picture_id(&self, id: i32) -> i32 {
        self.pictures
            .range(..id)
            .next_back()
            .map_or(id, |(&k, _)| k)
    }

    /// Returns smallest existing picture ID strictly `> id`, or `id` if none (`124 0x4000 sel 37`).
    pub fn next_picture_id(&self, id: i32) -> i32 {
        self.pictures
            .range((Bound::Excluded(id), Bound::Unbounded))
            .next()
            .map_or(id, |(&k, _)| k)
    }

    /// Returns frontmost (`by_priority == true`, sel 156) or highest-ID (`false`, sel 157)
    /// active picture ID containing logical screen point `(x, y)`, or `-2_000_000_000` if none
    /// (IDA `sub_98FD80`).
    pub fn frontmost_picture_at(&self, x: f32, y: f32, by_priority: bool) -> i32 {
        let mut best: Option<(i32, i32)> = None;
        for (&id, entry) in &self.pictures {
            if entry.pending || entry.deleted() {
                continue;
            }
            if !self.picture_contains_point(id, [x, y]) {
                continue;
            }
            if by_priority {
                let key = (entry.draw_priority, id);
                if best.is_none_or(|b| key >= b) {
                    best = Some(key);
                }
            } else {
                best = Some((0, id));
            }
        }
        best.map_or(-2_000_000_000, |(_, id)| id)
    }

    /// Extended `op=290[chara] 0x341` attach/detach honoring `ignore_map_zoom` (`args[6] != 0`).
    pub fn execute_actor_picture_attach_ext(
        &mut self,
        actor_id: i32,
        pic_id: i32,
        layer_mode: i32,
        ignore_map_zoom: bool,
    ) {
        match layer_mode {
            -100 => {
                for entry in self.pictures.values_mut() {
                    if entry.attached_actor.is_some_and(|(aid, _)| aid == actor_id) {
                        entry.attached_actor = None;
                        entry.attached_offset = [0, 0];
                        entry.ignore_map_zoom = false;
                    }
                }
            }
            -99 => {
                if let Some(entry) = self.pictures.get_mut(&pic_id) {
                    entry.attached_actor = None;
                    entry.attached_offset = [0, 0];
                    entry.ignore_map_zoom = false;
                }
            }
            -1..=2 => {
                if let Some(entry) = self.pictures.get_mut(&pic_id) {
                    entry.attached_actor = Some((actor_id, layer_mode));
                    entry.ignore_map_zoom = ignore_map_zoom;
                    entry.attached_actor_present = true;
                    entry.attached_actor_orphaned = false;
                }
            }
            _ => {}
        }
    }

    /// Marks pictures attached to map events (`actor_id >= 0`) as orphaned after a cross-map
    /// transfer so old-map icons never re-bind to unrelated event IDs or leak at `[0, 0]`.
    pub fn mark_map_event_attachments_orphaned(&mut self) {
        for entry in self.pictures.values_mut() {
            if let Some((actor_id, _)) = entry.attached_actor
                && actor_id >= 0
            {
                entry.attached_actor_orphaned = true;
                entry.attached_actor_present = false;
            }
        }
    }

    /// Attaches or detaches pictures to/from a map actor (`op=290[chara] 0x341`, default `ignore_map_zoom = false`).
    pub fn execute_actor_picture_attach(&mut self, actor_id: i32, pic_id: i32, layer_mode: i32) {
        self.execute_actor_picture_attach_ext(actor_id, pic_id, layer_mode, false);
    }

    /// Synchronizes screen-space positions of actor-attached pictures (`290[chara] 0x341`),
    /// passing `ground_only = (layer_mode == -1)` so ground-layer attachments (`sub_9D6FA0`)
    /// exclude actor jump & height offset.
    pub fn sync_attached_actor_positions_ext<F>(&mut self, mut actor_screen_pos: F)
    where
        F: FnMut(i32, bool) -> Option<[i32; 2]>,
    {
        for entry in self.pictures.values_mut() {
            if let Some((actor_id, layer_mode)) = entry.attached_actor {
                if entry.attached_actor_orphaned {
                    entry.attached_actor_present = false;
                } else if let Some(pos) = actor_screen_pos(actor_id, layer_mode == -1) {
                    entry.attached_offset = pos;
                    entry.attached_actor_present = true;
                } else {
                    entry.attached_actor_present = false;
                }
            }
        }
    }

    /// Synchronizes screen-space positions of any actor-attached pictures (`290[chara] 0x341`).
    pub fn sync_attached_actor_positions<F>(&mut self, mut actor_screen_pos: F)
    where
        F: FnMut(i32) -> Option<[i32; 2]>,
    {
        self.sync_attached_actor_positions_ext(|actor_id, _ground_only| actor_screen_pos(actor_id));
    }

    /// Returns `true` if screen-space pointer `point` (`[x, y]`) lies inside active picture `id`'s
    /// current screen bounds (`124 0x4000` selector `8`, matching WOLF mouse-on-picture hit testing).
    pub fn picture_contains_point(&self, id: i32, point: [f32; 2]) -> bool {
        let Some(entry) = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())
        else {
            return false;
        };
        let px = f64::from(point[0]);
        let py = f64::from(point[1]);
        if !px.is_finite() || !py.is_finite() {
            return false;
        }
        let mut current = entry.current();
        current.rotation = current
            .rotation
            .wrapping_add(entry.rotation_effect.current()[0] as i32);
        if entry.map_relative {
            let (Some(cx), Some(cy)) = (
                current.x.checked_sub(self.camera_offset[0]),
                current.y.checked_sub(self.camera_offset[1]),
            ) else {
                return false;
            };
            current.x = cx;
            current.y = cy;
        }
        let (ax, ay, attached_zoom) = self.apply_attached_actor_xy(entry, current.x, current.y);
        current.x = ax;
        current.y = ay;

        let (sx, sy) = entry.swing.map_or((0, 0), SwingState::offset);
        let offset = entry.offset_effect.current();
        let zoom = entry.zoom.current();
        let factor = f64::from(zoom[2]) / 100.0;
        let effective_rot = self.effective_rotation(entry, current.rotation);
        let eff_scales = Self::entry_effective_scales(entry);
        let rso = self.rot_scale_offset_delta(
            entry,
            effective_rot,
            [eff_scales[0] * attached_zoom, eff_scales[1] * attached_zoom],
        );
        let screen_shift = [
            f64::from(sx) + f64::from(offset[0]) + rso[0],
            f64::from(sy) + f64::from(offset[1]) + rso[1],
        ];

        if let Some(corners) = entry.current_corners() {
            let pts = self.transform_free_corners(entry, corners, zoom, factor, screen_shift);
            let min_x = pts.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
            let max_x = pts.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max);
            let min_y = pts.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
            let max_y = pts.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
            return px >= min_x && px < max_x && py >= min_y && py < max_y;
        }

        let [w, h] = entry.logical_dimensions();
        if w == 0 || h == 0 {
            return false;
        }
        let size_x = (f64::from(w) * eff_scales[0] / 100.0 * factor * attached_zoom).abs();
        let size_y = (f64::from(h) * eff_scales[1] / 100.0 * factor * attached_zoom).abs();
        if size_x < 0.0001 || size_y < 0.0001 {
            return false;
        }
        let pos_x = f64::from(zoom[0])
            + (f64::from(current.x) - f64::from(zoom[0])) * factor
            + screen_shift[0];
        let pos_y = f64::from(zoom[1])
            + (f64::from(current.y) - f64::from(zoom[1])) * factor
            + screen_shift[1];
        let (fx, fy) = anchor_factors(entry.anchor);
        if effective_rot == 0 {
            let left_f = pos_x - size_x * fx;
            let top_f = pos_y - size_y * fy;
            let x0 = left_f.floor();
            let y0 = top_f.floor();
            let x1 = (left_f + size_x).floor().max(x0 + 1.0);
            let y1 = (top_f + size_y).floor().max(y0 + 1.0);
            px >= x0 && px < x1 && py >= y0 && py < y1
        } else {
            let cx = pos_x + (0.5 - fx) * size_x;
            let cy = pos_y + (0.5 - fy) * size_y;
            let angle = -f64::from(DrawQuad::wolf_tenths_to_radians(effective_rot));
            let (sin_a, cos_a) = angle.sin_cos();
            let dx = px - cx;
            let dy = py - cy;
            let lx = dx * cos_a - dy * sin_a;
            let ly = dx * sin_a + dy * cos_a;
            lx.abs() <= size_x * 0.5 && ly.abs() <= size_y * 0.5
        }
    }

    /// Returns the remaining interpolation frames of picture `id`, if active.
    pub fn picture_remaining_ticks(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.remaining)
    }

    /// Returns the currently scaled logical `[width, height]` of picture `id`, if active.
    pub fn picture_scaled_dimensions(&self, id: i32) -> Option<[u32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let [w, h] = entry.logical_dimensions();
        let cur = entry.current();
        let sx = (f64::from(w) * f64::from(cur.scale.unsigned_abs()) / 100.0).round() as u32;
        let sy = (f64::from(h) * f64::from(cur.scale_y.unsigned_abs()) / 100.0).round() as u32;
        Some([sx, sy])
    }

    /// Updates 4-corner free-transform vertices `[TL, TR, BR, BL]` on an existing picture `id`.
    pub fn set_picture_free_corners(
        &mut self,
        id: i32,
        corners: [[i32; 2]; 4],
        duration: i32,
    ) -> Result<(), PictureError> {
        validate_duration(duration)?;
        let entry = self
            .pictures
            .get_mut(&id)
            .ok_or_else(|| PictureError::InvalidArgs(format!("absent picture {id}")))?;
        let from = entry.current_corners().unwrap_or(corners);
        entry.from_corners = Some(from);
        entry.to_corners = Some(corners);
        entry.duration = duration;
        entry.remaining = duration;
        Ok(())
    }
}
