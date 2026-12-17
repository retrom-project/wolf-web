//! Map loading, transfer commit, and cross-map VM program hydration for [`WolfEngine`].

use super::{EngineError, WolfEngine};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::audio::AudioError;
use crate::host::{AssetHost, ExecutionMode};
use crate::scene::{MapParallaxState, MapScene, MapTransferRequest, resolve_fog_image_dimensions};
use crate::world::{WorldError, WorldState};
use wolf_data::{ParseOptions, parse_map};
use wolf_vfs::unprotect_map_data;

impl WolfEngine {
    /// Loads `map_id` from `assets`, swaps map-scoped event variables, registers map event pages,
    /// constructs [`MapScene`], centers camera, and triggers automatic map BGM/BGS.
    pub fn load_map(
        &mut self,
        map_id: u32,
        start_half_tiles: [i32; 2],
        direction: Option<i16>,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        let map_path = resolve_map_path(&self.world, map_id)?;
        let raw_map_bytes = assets.read_bytes(&map_path)?;
        let map_bytes = unprotect_map_data(&raw_map_bytes);
        let parsed = parse_map(&map_bytes, &ParseOptions::default()).map_err(|source| {
            EngineError::Data {
                path: map_path.clone(),
                source,
            }
        })?;
        let map = parsed.value;
        let tileset = self
            .tilesets
            .tilesets
            .get(map.tileset as usize)
            .cloned()
            .ok_or_else(|| {
                EngineError::Boot(format!(
                    "map {map_id} references missing tileset {}",
                    map.tileset
                ))
            })?;

        self.world.set_active_map(map_id);
        self.pending_triggered_events.clear();
        self.vm.clear_reserved_map_events();
        self.library.register_map_events(map_id, &map);

        let mut scene = MapScene::load(
            map_id,
            &map,
            tileset,
            Some(&self.game_config),
            [
                start_half_tiles[0].div_euclid(2),
                start_half_tiles[1].div_euclid(2),
            ],
            &self.world,
        )?;
        // Apply exact half-tile coordinate, carry over persistent player & party visuals across
        // transfers (preserving `201 route 44` / `270` graphics when Game.dat default is empty),
        // and honor any explicit transfer direction override.
        scene.player.position = start_half_tiles;
        let q_scale = (scene.tile_px as i32) * 2;
        scene.player.render_quarters = [
            start_half_tiles[0].saturating_mul(q_scale),
            start_half_tiles[1].saturating_mul(q_scale),
        ];
        if let Some(prev) = self.scene.as_ref() {
            if prev.map_id != map_id {
                self.pictures.mark_map_event_attachments_orphaned();
            }
            scene.carry_over_party_from(prev, start_half_tiles, direction);
        } else if let Some(dir) = direction {
            scene.player.direction = dir;
        }
        let mut parallax = MapParallaxState::load_for_map(
            map_id,
            &self.world,
            self.scene.as_ref().map(|prev| &prev.parallax),
        );
        if !parallax.path.is_empty() {
            if let Ok(dims) = assets.image_dimensions(&parallax.path) {
                parallax.image_size = dims;
            } else if parallax
                .path
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
            {
                let stripped = parallax.path[5..].to_owned();
                if let Ok(dims) = assets.image_dimensions(&stripped) {
                    parallax.path = stripped;
                    parallax.image_size = dims;
                }
            }
        }
        parallax.sync_to_world(&mut self.world);
        scene.parallax = parallax;
        // Native `LoadMap` (`0x4498c0`) never resets foreground Fog; carry over across transfers
        // and reconcile any pending `Sys[61..=65]` / `SysS[31]` writes before rendering.
        let mut fog = self
            .scene
            .as_ref()
            .map_or_else(Default::default, |prev| prev.fog.clone());
        fog.sync_from_world(&mut self.world);
        if !fog.path.is_empty()
            && fog.image_size == [0, 0]
            && let Some((_, dims)) = resolve_fog_image_dimensions(&fog.path, &mut |p| {
                assets.image_dimensions(p).map_err(|e| e.to_string())
            })
        {
            fog.image_size = dims;
        }
        scene.fog = fog;
        let prev_camera_lock_mask = self.scene.as_ref().map_or(0, |prev| prev.camera.lock_mask);
        scene.set_behavior_version(self.world.effective_behavior_version().max(0) as u16);
        scene.set_char_y_offset(self.world.systems.number(34));
        scene.set_walk_anim_cyclic(
            self.game_config.configuration.get(34).copied().unwrap_or(0) != 0,
        );
        scene.set_map_masked(self.pictures.map_masked());
        scene.sync_autotile_dimensions(|p| assets.image_dimensions(p).map_err(|e| e.to_string()));
        scene.sync_shadows_from_world(&self.world);
        scene.sync_camera_center_offset(&self.world);
        scene.set_scene_zoom(self.pictures.current_scene_zoom());
        scene.update_camera(self.viewport);
        // Native `Game.exe` centers the camera on the new map (`sub_447680`) while preserving
        // global camera lock (`dword_A8C930`) across map transfers so script-driven `Sys[104]`/`Sys[105]`
        // scrolling remains locked after transfer without resetting on `LoadMap`.
        if prev_camera_lock_mask != 0 {
            scene.camera.lock_mask = prev_camera_lock_mask;
            scene.camera.locked_base = Some(scene.camera.position);
        }
        scene.sync_actor_props_to_world(&mut self.world);
        self.scene = Some(scene);

        // Apply SysDB type 0 automatic map audio if audio columns exist
        if let Err(err) = self.audio.apply_map_audio(&self.world, map_id)
            && !matches!(
                err,
                AudioError::World(WorldError::InvalidField { .. } | WorldError::MissingCell(_))
            )
            && self.config.execution_mode == ExecutionMode::Strict
        {
            return Err(EngineError::Audio(err));
        }
        self.audio.sync_to_world(&mut self.world);

        Ok(())
    }

    pub(super) fn commit_map_transfer(
        &mut self,
        req: MapTransferRequest,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        let same_map = self
            .scene
            .as_ref()
            .is_some_and(|sc| sc.map_id == req.map_id);
        if same_map {
            if let Some(sc) = self.scene.as_mut() {
                sc.update_camera(self.viewport);
            }
            return Ok(());
        }
        let inherited_dir = req
            .direction
            .or_else(|| self.scene.as_ref().map(|s| s.player.direction));
        self.load_map(
            req.map_id,
            [req.x_half_tiles, req.y_half_tiles],
            inherited_dir,
            assets,
        )
    }

    /// Loads and registers map event programs for any suspended cross-map `ProgramId::MapPage`
    /// frames on active VM fibers that are not yet present in `self.library`.
    pub(super) fn ensure_fiber_map_programs_loaded(
        &mut self,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        let missing_maps = self.vm.missing_fiber_map_ids(&self.library);
        for map_id in missing_maps {
            let map_path = resolve_map_path(&self.world, map_id)?;
            let raw_map_bytes = assets.read_bytes(&map_path)?;
            let map_bytes = unprotect_map_data(&raw_map_bytes);
            let parsed = parse_map(&map_bytes, &ParseOptions::default()).map_err(|source| {
                EngineError::Data {
                    path: map_path,
                    source,
                }
            })?;
            self.library.register_map_events(map_id, &parsed.value);
        }
        Ok(())
    }
}

pub(super) fn resolve_map_path(world: &WorldState, map_id: u32) -> Result<String, EngineError> {
    let raw = world.databases.read_text(DatabaseAddress {
        kind: DatabaseKind::System,
        type_id: 0,
        row: map_id as usize,
        field: 0,
    })?;
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty()
        || normalized.starts_with('/')
        || normalized.contains(':')
        || normalized.contains('\0')
        || normalized.split('/').any(|p| p == "..")
    {
        return Err(EngineError::Boot(format!(
            "unsafe or empty map path for map {map_id}: {raw:?}"
        )));
    }
    Ok(normalized)
}
