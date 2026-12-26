use std::collections::HashMap;

use super::actor::ActorState;
use super::{MapScene, PLAYER_ACTOR_ID, SceneError};
use crate::render_scene::{
    BlendMode, DrawQuad, QuadGeometry, RenderLayer, SceneZoom, TextureRef, UvRect,
};
use crate::tile_actor::{MapActorRenderInput, MapViewportInput, emit_map_scene_quads_with_missing};

impl MapScene {
    /// Emits pure-data GPU [`DrawQuad`]s for this map scene (unzoomed viewport culling).
    pub fn emit_draw_quads(
        &self,
        viewport: [u32; 2],
        dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<Vec<DrawQuad>, SceneError> {
        self.emit_draw_quads_with_zoom(viewport, None, dimensions)
    }

    /// Emits pure-data GPU [`DrawQuad`]s for this map scene, expanding tile culling bounds when
    /// `scene_zoom` is active (`scale_percent < 100.0`) so zoomed-out terrain never clips to the
    /// unzoomed viewport rectangle (and emitting zero map quads when `scale_percent <= 0.0`).
    pub fn emit_draw_quads_with_zoom(
        &self,
        viewport: [u32; 2],
        scene_zoom: Option<SceneZoom>,
        dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<Vec<DrawQuad>, SceneError> {
        self.emit_draw_quads_with_zoom_and_missing(viewport, scene_zoom, dimensions, |_, _| {})
    }

    /// Same as [`Self::emit_draw_quads_with_zoom`], invoking `on_missing_image(path, err)` only
    /// when a scene image (actor/overlay, actor shadow, parallax, or fog) genuinely fails after
    /// all fallback path probes are exhausted.
    pub fn emit_draw_quads_with_zoom_and_missing(
        &self,
        viewport: [u32; 2],
        scene_zoom: Option<SceneZoom>,
        mut dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
        mut on_missing_image: impl FnMut(&str, &str),
    ) -> Result<Vec<DrawQuad>, SceneError> {
        if scene_zoom.is_some_and(|z| z.scale_percent <= 0.0) {
            return Ok(Vec::new());
        }
        // Per-frame zero-hit-allocation dimension memoization so tile-heavy maps do not invoke
        // host `image_dimensions` (and path normalization/hashing) once per visible tile cell.
        let mut frame_dim_cache: HashMap<String, Result<[u32; 2], String>> = HashMap::new();
        let mut cached_dimensions = |path: &str| -> Result<[u32; 2], String> {
            if let Some(cached) = frame_dim_cache.get(path) {
                return cached.clone();
            }
            let resolved = dimensions(path);
            frame_dim_cache.insert(path.to_owned(), resolved.clone());
            resolved
        };
        let mut quads = Vec::new();
        if let Some(err) = self.parallax.emit_quads_checked(
            viewport,
            self.camera.position,
            &mut cached_dimensions,
            &mut quads,
        ) {
            on_missing_image(&self.parallax.path, &err);
        }
        let tiles = self.tiles.as_deref().unwrap_or(&[]);
        let images: Vec<String> = self
            .tileset
            .images
            .iter()
            .map(|s| s.as_str().to_owned())
            .collect();
        let mut actors = Vec::with_capacity(self.events.len() + self.party_followers.len() + 1);
        let apply_y_offsets = |input: &mut MapActorRenderInput, sys49: i32, sys34: i32| {
            // `Sys[34]` applies only to non-tile character sprites (`tile_id < 0`).
            let char_off = if input.tile_id < 0 { sys34 } else { 0 };
            input.offset_pixels[1] = input.offset_pixels[1]
                .saturating_add(sys49)
                .saturating_add(char_off);
        };
        if let Some(mut p) = self.player.to_render_input(self.tile_px) {
            apply_y_offsets(&mut p, self.chara_y_offset, self.sys_char_y_offset);
            actors.push(p);
        }
        for follower in self.party_followers.values() {
            if let Some(mut f) = follower.to_render_input(self.tile_px) {
                // `GamePro.exe` `0x4c07d0..0x4c12c3`: party followers share Player's render bucket
                // (follower `ActorState::through = true` is collision pass-through only).
                f.through = self.player.through;
                f.above_player = follower.above_player || self.player.above_player;
                apply_y_offsets(&mut f, self.chara_y_offset, self.sys_char_y_offset);
                actors.push(f);
            }
        }
        for rt in self.events.values() {
            if let Some(mut a) = rt.actor.to_render_input(self.tile_px) {
                apply_y_offsets(&mut a, self.chara_y_offset, self.sys_char_y_offset);
                actors.push(a);
            }
        }
        let input = MapViewportInput {
            viewport,
            camera: self.camera.position,
            map_size: [self.width, self.height],
            layers: if tiles.is_empty() { 0 } else { self.layers },
            loop_axes: self.loop_axes,
            tile_px: self.tile_px,
            tiles,
            tileset_images: &images,
            tileset_flags: &self.tileset.flags,
            tileset_slots: self.tileset.slot_count(),
            tick: self.tick,
            directions: self.directions,
            patterns: self.patterns,
            actors: &actors,
            scene_zoom,
            map_masked: self.map_masked,
        };
        quads.extend(emit_map_scene_quads_with_missing(
            &input,
            &mut cached_dimensions,
            &mut on_missing_image,
        )?);
        self.emit_all_shadow_quads(&mut quads, &mut cached_dimensions, &mut on_missing_image);
        if let Some(err) = self.fog.emit_quads_checked(
            viewport,
            self.camera.position,
            &mut cached_dimensions,
            &mut quads,
        ) {
            on_missing_image(&self.fog.path, &err);
        }
        Ok(quads)
    }

    fn emit_all_shadow_quads(
        &self,
        quads: &mut Vec<DrawQuad>,
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
        on_missing_image: &mut impl FnMut(&str, &str),
    ) {
        if !self.shadows_enabled || self.shadow_paths.is_empty() {
            return;
        }
        let mut shadow_idx = 0_i32;
        if let Some((path, err)) =
            self.emit_actor_shadow_quad(quads, &self.player, false, shadow_idx, dimensions)
        {
            on_missing_image(path, &err);
        }
        shadow_idx += 1;
        for follower in self.party_followers.values() {
            if let Some((path, err)) =
                self.emit_actor_shadow_quad(quads, follower, true, shadow_idx, dimensions)
            {
                on_missing_image(path, &err);
            }
            shadow_idx += 1;
        }
        for rt in self.events.values() {
            if let Some((path, err)) =
                self.emit_actor_shadow_quad(quads, &rt.actor, false, shadow_idx, dimensions)
            {
                on_missing_image(path, &err);
            }
            shadow_idx += 1;
        }
    }

    fn emit_actor_shadow_quad<'a>(
        &'a self,
        quads: &mut Vec<DrawQuad>,
        actor: &ActorState,
        is_follower: bool,
        shadow_idx: i32,
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Option<(&'a str, String)> {
        if actor.erased || (actor.id >= 0 && actor.active_page.is_none()) {
            return None;
        }
        if actor.graphic.is_empty() && actor.tile_id < 0 {
            return None;
        }
        let opacity = actor.effective_opacity();
        if opacity == 0 {
            return None;
        }
        // Native WOLF (`sub_9B6490` `0x9b701a` / `sub_9DF5F0`):
        // - Player uses `Sys[36]` (0-based `SysDB[9]` row; `< 0` = no shadow).
        // - Followers `-3..=-7` use `Sys[87..=91]` (`-1` inherits player, `<= -2` = none, `>= 0` = 0-based row).
        // - Map events pass `.mps` `page.shadow_graphic` directly as 0-based `SysDB[9][v]` (`0xFF` = none;
        //   when `SysDB[9][0]` is empty `""`, row `0` naturally resolves to no shadow).
        let shadow_row = if actor.id == PLAYER_ACTOR_ID {
            self.player_shadow_row
        } else if (-7..=-3).contains(&actor.id) {
            self.follower_shadow_rows[(-3 - actor.id) as usize]
        } else if actor.shadow_graphic == u8::MAX {
            None
        } else {
            Some(actor.shadow_graphic)
        };
        let shadow_row = shadow_row?;
        let path = self.shadow_paths.get(&shadow_row)?;
        let [sw, sh] = match dimensions(path) {
            Ok(dims) => dims,
            Err(err) => return Some((path.as_str(), err)),
        };
        if sw == 0 || sh == 0 {
            return None;
        }
        // IDA `sub_9B6490` (`0x9b701a..0x9b7197`) & `sub_9B1FE0`:
        // Every `SysDB[9]` shadow image is a character spritesheet sliced into `(cols, 4)`, where
        // `cols = patterns * (if is_8dir { 2 } else { 1 })` and bottom-center pivot is `(cell_w/2, cell_h)`.
        let patterns = u32::from(self.patterns.max(1));
        let is_8dir = self.directions == 8;
        let cols = if is_8dir { patterns * 2 } else { patterns };
        let cell_w = sw / cols;
        let cell_h = sh / 4;
        if cell_w == 0 || cell_h == 0 {
            return None;
        }
        let pat = actor.frame.rem_euclid(patterns as i16) as u32;
        let (col, row) = if is_8dir && matches!(actor.direction, 1 | 3 | 7 | 9) {
            let r = match actor.direction {
                1 => 0u32,
                3 => 1,
                7 => 2,
                _ => 3,
            };
            (patterns + pat, r)
        } else {
            let r = match actor.direction {
                1..=3 => 0u32,
                4 => 1,
                6 => 2,
                _ => 3,
            };
            (pat, r)
        };
        let uv = UvRect {
            u_min: (col as f32) / (cols as f32),
            u_max: ((col + 1) as f32) / (cols as f32),
            v_min: (row as f32) / 4.0,
            v_max: ((row + 1) as f32) / 4.0,
        };
        let tile = self.tile_px as i32;
        let lift = actor
            .jump_offset_pixels(self.tile_px)
            .saturating_add(actor.height_offset)
            .max(0);
        // IDA `sub_9B34F0` (`0x9b38bc..0x9b39f0`): bottom-center aligned to ground feet `(cx, fy)`
        // with jump/height lift shrink (`shrink_x = min(4*half_w/5, lift/4)`, `shrink_y = min(half_w/2, lift/8)`).
        let half_w = (cell_w as f32) * 0.5;
        let shrink_x = (half_w * 0.8).min((lift as f32) * 0.25);
        let shrink_y = (half_w * 0.5).min((lift as f32) * 0.125);
        let w = ((cell_w as f32) - shrink_x * 2.0).max(1.0);
        let h = ((cell_h as f32) - shrink_y * 2.0).max(1.0);
        let raw_cx = actor.render_quarters[0] / 4 + tile / 2 - self.camera.position[0];
        let raw_fy = actor.render_quarters[1] / 4 + tile - self.camera.position[1];
        let wrapped_cx = self.wrap_loop_screen_coord(0, raw_cx);
        let wrapped_fy = self.wrap_loop_screen_coord(1, raw_fy);
        let cx = (wrapped_cx + actor.offset_x) as f32;
        let fy =
            (wrapped_fy + actor.offset_y + self.chara_y_offset + self.sys_char_y_offset) as f32;
        let x = cx - half_w + shrink_x;
        let y = fy - (cell_h as f32) + shrink_y;
        let depth_y = self.wrap_loop_screen_coord(
            1,
            actor.position[1] * tile / 2 + tile - self.camera.position[1],
        );
        let sub_order = -1000_i32 + shadow_idx;
        let above = if is_follower {
            actor.above_player || self.player.above_player
        } else {
            actor.above_player
        };
        let through = if is_follower {
            self.player.through
        } else {
            actor.through
        };
        let layer = if above {
            RenderLayer::MapActorAbove { depth_y, sub_order }
        } else if through {
            RenderLayer::MapActorBelow { depth_y, sub_order }
        } else {
            RenderLayer::MapInterleaved { depth_y, sub_order }
        };
        quads.push(DrawQuad {
            layer,
            texture: TextureRef::ImagePath(path.clone()),
            uv,
            geometry: QuadGeometry::Rect {
                x,
                y,
                width: w,
                height: h,
            },
            rotation: 0.0,
            opacity,
            rgb_tint: [100, 100, 100],
            blend: BlendMode::Normal,
            masked: actor.masked,
        });
        None
    }
}
