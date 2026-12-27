//! Deterministic save snapshot creation and restoration for [`WolfEngine`].

use super::boot::{
    BootSysInitMode, apply_boot_system_defaults, apply_game_config_world_flags,
    resolve_base_screen_scale, resolve_effective_text_encoding, sync_readonly_config_sys_vars,
};
use super::map::resolve_map_path;
use super::{EngineError, WolfEngine};
use crate::host::{AssetHost, SaveStore};
use crate::native_sav::{
    NativeSavImportCtx, NativeSavImportOutcome, import_native_sav_to_snapshot,
};
use crate::rich_text::resolve_rich_text_cursor_scale;
use crate::save::{
    EngineSnapshot, SAVE_FORMAT_VERSION, SAVE_MAGIC, SaveError, SaveHeader, SaveOrigin,
    SaveSlotRef, load_snapshot, read_slot_bytes_with_assets,
};
use crate::vm::ProgramId;
use wolf_data::{ParseOptions, parse_map};
use wolf_vfs::unprotect_map_data;

impl WolfEngine {
    /// Creates a complete deterministic [`EngineSnapshot`] of the live runtime state.
    pub fn create_snapshot(&self) -> EngineSnapshot {
        let (map_id, player_tile) = match &self.scene {
            Some(sc) => (
                sc.map_id,
                [
                    sc.player.position[0].div_euclid(2),
                    sc.player.position[1].div_euclid(2),
                ],
            ),
            None => (self.world.active_map_id.unwrap_or(0), [0, 0]),
        };
        let mut audio = self.audio.clone();
        // Never persist un-drained current-tick AudioCommands into a save snapshot.
        audio.clear_pending_commands();
        let scene = if self.world.systems.number(127) != 0 {
            self.scene.as_ref().map(|sc| {
                let mut stripped = sc.clone();
                stripped.tiles = None;
                stripped
            })
        } else {
            self.scene.clone()
        };
        let mut pictures = self.pictures.clone();
        // Native WOLF `220` Save never persists transient `op=161` transition freeze captures (#78).
        pictures.clear_transient_transitions();
        EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: self.game_identity.clone(),
                origin: SaveOrigin::WolfWeb,
                sav_title: None,
                map_id,
                tick_count: self.tick_count,
                player_tile,
                variable_patch_only: false,
            },
            world: self.world.clone_for_snapshot(),
            vm: self.vm.clone(),
            scene,
            pictures,
            audio,
        }
    }

    /// Restores the engine from a previously captured [`EngineSnapshot`], re-hydrating static
    /// `System`/`User` database overlays onto the clean boot baseline and re-registering the
    /// restored map's event programs into `self.library`.
    pub fn restore_snapshot(&mut self, snapshot: EngineSnapshot) -> Result<(), EngineError> {
        self.restore_snapshot_with_assets(snapshot, None)
    }

    /// Restores the engine from `snapshot`, clearing active VM fibers & reservations per official
    /// WOLF `220` Load semantics so Save-Menu call stacks never resume on top of the loaded map
    /// while allowing auto/parallel events on the restored map to respawn naturally.
    pub fn restore_snapshot_with_assets(
        &mut self,
        mut snapshot: EngineSnapshot,
        assets: Option<&mut dyn AssetHost>,
    ) -> Result<(), EngineError> {
        if snapshot.header.variable_patch_only
            || (snapshot.header.tick_count == 0 && snapshot.scene.is_none() && self.scene.is_some())
        {
            return Err(EngineError::Save(SaveError::CorruptSnapshot(
                "cannot load variable-patch-only save shell as live gameplay state".into(),
            )));
        }
        if !self.game_identity.is_empty()
            && !snapshot.header.game_identity.is_empty()
            && snapshot.header.game_identity != self.game_identity
        {
            return Err(EngineError::Save(SaveError::MissingOrForeignSlot(
                snapshot.header.game_identity,
            )));
        }
        snapshot
            .world
            .databases
            .hydrate_from_boot_static(&self.boot_static_databases);
        let prev_input_policy = self.vm.input_policy;
        let prev_icon_table = std::mem::take(&mut self.world.icon_table);
        let prev_common_event_names = std::mem::take(&mut self.world.common_event_names);
        let prev_text_hook = self.world.text_hook.clone();
        let persists_input_policy = self.persists_input_policy_in_saves();
        self.save_read_cache.clear();
        self.pending_triggered_events.clear();
        self.pro_freeze_remaining_ticks = 0;
        self.stuck_detector.reset();
        self.tick_count = snapshot.header.tick_count;
        self.world = snapshot.world;
        self.world.icon_table = prev_icon_table;
        self.world.common_event_names = prev_common_event_names;
        self.reapply_config_to_restored_world();
        self.world.set_text_hook(prev_text_hook);

        self.vm = snapshot.vm;
        self.vm.set_frame_step(self.frame_step);
        self.last_host_pointer_pos = Some([0, 0]);
        if !persists_input_policy {
            // WOLF 2.x–3.2x (`save_ver < 0x8D`, `GamePro.exe` `0x47d2d0`): `220` Save/Load never
            // persists `126` input locks, so keep the live `InputPolicy` untouched on load.
            self.vm.input_policy = prev_input_policy;
        }
        self.vm.clear_for_game_load();
        self.vm
            .sync_ui_and_event_status(&mut self.world, true, true);

        let prev_pictures = std::mem::replace(&mut self.pictures, snapshot.pictures);
        // Clear any transient `op=161` screen-transition freeze/capture state on load (including
        // saves recorded before transient transitions were stripped at snapshot time, #78).
        self.pictures.clear_transient_transitions();
        self.pictures.ensure_monotonic_revisions(&prev_pictures);
        self.pictures
            .set_base_screen_scale(prev_pictures.base_screen_scale());
        self.pictures.set_allow_text_picture_rotation(
            self.game_config.is_utf8
                || self
                    .game_config
                    .native_version_word()
                    .is_some_and(|ver| ver >= 230),
        );
        self.pictures.set_snap_text_coords(
            self.game_config.configuration.get(14).copied().unwrap_or(0) >= 1,
        );
        let prev_audio = std::mem::replace(&mut self.audio, snapshot.audio);
        self.audio
            .set_zero_is_default(self.game_config.audio_zero_volume_is_default());
        self.audio.emit_restore_sync_commands(&prev_audio);
        self.scene = snapshot.scene;
        if let Some(sc) = self.scene.as_mut() {
            sc.waited_actors.clear();
            sc.set_behavior_version(self.world.effective_behavior_version().max(0) as u16);
            sc.set_char_y_offset(self.world.systems.number(34));
            sc.set_walk_anim_cyclic(
                self.game_config.configuration.get(34).copied().unwrap_or(0) != 0,
            );
            sc.set_map_masked(self.pictures.map_masked());
        }
        self.exit_requested = false;
        self.return_to_title_requested = false;
        self.ui_text_revision = self.ui_text_revision.saturating_add(1);
        self.last_message_visible.clear();
        self.last_choice_signature.clear();
        self.seen_diagnostics.clear();

        self.rehydrate_restored_scene_and_programs(assets)
    }

    fn reapply_config_to_restored_world(&mut self) {
        let base_screen_scale = resolve_base_screen_scale(&self.game_config);
        let native_draw_scale =
            resolve_rich_text_cursor_scale(self.viewport, base_screen_scale).max(1);
        apply_game_config_world_flags(&mut self.world, &self.game_config);
        self.world.text_encoding =
            resolve_effective_text_encoding(&self.game_config, &self.parse_opts);
        self.world.systems.set_number(119, native_draw_scale);
        apply_boot_system_defaults(
            &mut self.world,
            &self.game_config,
            &self.game_ini,
            self.viewport,
            native_draw_scale as u32,
            self.frame_step,
            BootSysInitMode::RestoreBackfill,
        );
        sync_readonly_config_sys_vars(&mut self.world, &self.game_config);
    }

    fn rehydrate_restored_scene_and_programs(
        &mut self,
        assets: Option<&mut dyn AssetHost>,
    ) -> Result<(), EngineError> {
        // Re-register all pages of the restored map's events into `self.library` so subsequent
        // triggers and auto/parallel map events on that map run immediately after restore.
        if let Some(sc) = &self.scene {
            let map_id = sc.map_id;
            for (&event_id, rt) in &sc.events {
                for (page_index, page) in rt.event.pages.iter().enumerate() {
                    let id = ProgramId::MapPage {
                        map_id,
                        event_id,
                        page_index,
                    };
                    let label = format!("map/{map_id}/event/{event_id}/page/{page_index}");
                    self.library
                        .register_program(id, label, page.commands.clone());
                }
            }
        }
        if let Some(assets) = assets {
            // `Sys[127]` (`Mapﾀｲﾙ非ｾｰﾌﾞﾌﾗｸﾞ`): snapshots saved with `Sys[127] != 0` omit map
            // tile grids (`scene.tiles == None`), so rehydrate fresh map tiles from `.mps` on load.
            if let Some(map_id) = self
                .scene
                .as_ref()
                .filter(|sc| sc.tiles.is_none())
                .map(|sc| sc.map_id)
                && let Ok(map_path) = resolve_map_path(&self.world, map_id)
                && let Ok(raw_map_bytes) = assets.read_bytes(&map_path)
            {
                let map_bytes = unprotect_map_data(&raw_map_bytes);
                if let Ok(parsed) = parse_map(&map_bytes, &ParseOptions::default())
                    && let Some(sc) = self.scene.as_mut()
                {
                    sc.tiles = parsed.value.tiles;
                }
            }
            if let Some(sc) = self.scene.as_mut() {
                sc.sync_autotile_dimensions(|p| {
                    assets.image_dimensions(p).map_err(|e| e.to_string())
                });
            }
            self.ensure_fiber_map_programs_loaded(assets)?;
        }
        Ok(())
    }

    /// Restores engine state directly from a [`SaveSlotRef`] inside `saves`.
    pub fn load_from_save_slot(
        &mut self,
        saves: &dyn SaveStore,
        target: &SaveSlotRef,
    ) -> Result<(), EngineError> {
        let snapshot = load_snapshot(saves, target, &self.game_identity)?
            .ok_or_else(|| SaveError::MissingOrForeignSlot(target.canonical_path()))?;
        self.restore_snapshot(snapshot)
    }

    /// Constructs a borrowed [`NativeSavImportCtx`] for full one-way PC `.sav` hydration.
    pub(super) fn native_sav_import_ctx(&self) -> NativeSavImportCtx<'_> {
        NativeSavImportCtx {
            game_identity: &self.game_identity,
            parse_opts: &self.parse_opts,
            game_config: &self.game_config,
            tilesets: &self.tilesets,
            viewport: self.viewport,
            base_screen_scale: resolve_base_screen_scale(&self.game_config),
            boot_static_databases: &self.boot_static_databases,
            vm_config: self.vm.config,
            text_encoding: resolve_effective_text_encoding(&self.game_config, &self.parse_opts),
            text_hook: self.world.text_hook.clone(),
        }
    }

    /// Attempts one-way import of raw bytes from a PC native WOLF `.sav` file into a full
    /// [`EngineSnapshot`] hydrated against this engine's `Game.dat`, `TileSetData`, and `assets`.
    pub(super) fn import_native_sav_snapshot(
        &self,
        raw: &[u8],
        assets: &mut dyn AssetHost,
    ) -> Result<NativeSavImportOutcome, EngineError> {
        if raw.starts_with(SAVE_MAGIC) {
            return Ok(NativeSavImportOutcome::NotNativeOrInvalid);
        }
        let ctx = self.native_sav_import_ctx();
        import_native_sav_to_snapshot(raw, &ctx, assets)
    }

    /// Restores engine state directly from a [`SaveSlotRef`] inside `saves`, eagerly loading
    /// any cross-map caller event programs referenced by restored VM fibers from `assets`,
    /// and supporting one-way full import of PC native WOLF `.sav` files (from `saves` or VFS).
    pub fn load_from_save_slot_with_assets(
        &mut self,
        saves: &dyn SaveStore,
        target: &SaveSlotRef,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        if let Some(snapshot) = load_snapshot(saves, target, &self.game_identity)? {
            return self.restore_snapshot_with_assets(snapshot, Some(assets));
        }
        if let Some(raw) = read_slot_bytes_with_assets(Some(saves), target, Some(assets))? {
            match self.import_native_sav_snapshot(&raw, assets)? {
                NativeSavImportOutcome::Imported(snapshot) => {
                    return self.restore_snapshot_with_assets(*snapshot, Some(assets));
                }
                NativeSavImportOutcome::VariableOnly(title) => {
                    return Err(EngineError::Save(SaveError::CorruptSnapshot(format!(
                        "native save slot {} ({title:?}) has no active map (variable/system-only save)",
                        target.canonical_path()
                    ))));
                }
                NativeSavImportOutcome::CorruptCdb(cdb_diags) => {
                    let detail = cdb_diags
                        .iter()
                        .find(|d| d.code == "NATIVE_SAV_CDB_LOAD_FAILED")
                        .map_or("corrupt Sec 7 CDB payload", |d| d.message.as_str())
                        .to_owned();
                    self.world.pending_compat_diagnostics.extend(cdb_diags);
                    return Err(EngineError::Save(SaveError::CorruptSnapshot(format!(
                        "native save slot {} failed CDB load (NATIVE_SAV_CDB_LOAD_FAILED): {detail}",
                        target.canonical_path()
                    ))));
                }
                NativeSavImportOutcome::NotNativeOrInvalid => {}
            }
        }
        Err(EngineError::Save(SaveError::MissingOrForeignSlot(
            target.canonical_path(),
        )))
    }
}
