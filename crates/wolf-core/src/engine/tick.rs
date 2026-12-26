//! Deterministic per-frame simulation step (`step_tick` / `step_tick_with_metrics`) for
//! [`WolfEngine`].

use super::{EngineError, TickOutput, WolfEngine};
use crate::host::{
    AssetHost, Diagnostic, DiagnosticSeverity, ExecutionMode, InputState, SaveStore,
    TextMetricsProvider, push_diagnostic_dedup,
};
use crate::native_sav::NativeSavImportOutcome;
use crate::render_scene::RenderScene;
use crate::save::{
    SaveRequest, SaveSlotRef, load_snapshot, read_slot_bytes_with_assets, save_snapshot,
};
use crate::scene::{SceneEffect, resolve_fog_image_dimensions};
use crate::vm::{ProgramId, VmSubsystems, apply_system_button_bindings};

struct TickHostContext<'in_, 'a, 's, 'm, 'd> {
    input: &'in_ InputState,
    assets: &'a mut dyn AssetHost,
    saves: &'s mut dyn SaveStore,
    text_metrics: Option<&'m mut dyn TextMetricsProvider>,
    diagnostics: &'d mut Vec<Diagnostic>,
}

const MAX_SEEN_DIAGNOSTICS: usize = 512;

impl WolfEngine {
    /// Executes one deterministic 60Hz frame tick using `assets.measure_text` (or proportional
    /// fallback) for rich-text layout.
    pub fn step_tick(
        &mut self,
        input: &InputState,
        assets: &mut dyn AssetHost,
        saves: &mut dyn SaveStore,
    ) -> Result<TickOutput, EngineError> {
        self.step_tick_with_metrics(input, assets, saves, None)
    }

    /// Executes one deterministic 60Hz frame tick with an explicit [`TextMetricsProvider`]
    /// (e.g., `wolf-media::FontBank`) for pixel-accurate rich-text layout and box sizing.
    pub fn step_tick_with_metrics(
        &mut self,
        input: &InputState,
        assets: &mut dyn AssetHost,
        saves: &mut dyn SaveStore,
        mut text_metrics: Option<&mut dyn TextMetricsProvider>,
    ) -> Result<TickOutput, EngineError> {
        self.tick_count = self.tick_count.saturating_add(1);
        if self.pro_freeze_remaining_ticks > 0 {
            self.pro_freeze_remaining_ticks -= 1;
            let mut diagnostics = Vec::new();
            let render_scene = self.build_render_scene(assets, text_metrics, &mut diagnostics)?;
            self.dedup_session_diagnostics(&mut diagnostics);
            return Ok(TickOutput {
                tick: self.tick_count,
                render_scene,
                audio_commands: Vec::new(),
                video_commands: Vec::new(),
                diagnostics,
                exit_requested: self.exit_requested,
                return_to_title_requested: self.return_to_title_requested,
                active_map_id: self.scene.as_ref().map(|s| s.map_id),
                stuck_report: None,
                pro_screenshots: Vec::new(),
                haptic_commands: Vec::new(),
            });
        }
        let step_i32 = self.frame_step.max(1);
        let (eff_confirm_input, confirm_edge) =
            self.advance_frame_clocks_and_inputs(input, step_i32);

        let mut diagnostics = Vec::new();

        // Gated `160` (`0x10000`) / black-backdrop transitions pause map & VM simulation
        // until the transition finishes (`wolf-rs` game.rs `vm_blocked()`).
        if !self.pictures.vm_blocked() {
            let mut host = TickHostContext {
                input,
                assets,
                saves,
                text_metrics: match text_metrics {
                    Some(ref mut m) => Some(&mut **m),
                    None => None,
                },
                diagnostics: &mut diagnostics,
            };
            self.step_unblocked_simulation(&eff_confirm_input, confirm_edge, step_i32, &mut host)?;
        }

        // 6. Advance pictures/transitions & audio fades (scaled by `cfg[4]` `frame_step`)
        self.pictures.tick(step_i32)?;
        self.audio.sync_master_volumes(&self.world)?;
        for _ in 0..step_i32 {
            self.audio.tick()?;
        }
        self.audio.sync_to_world(&mut self.world);

        let freeze_ms = self.vm.take_pro_freeze_ms();
        if freeze_ms > 0 {
            let freeze_ticks = ((freeze_ms.saturating_mul(60) + 999) / 1000) as u32;
            self.pro_freeze_remaining_ticks =
                self.pro_freeze_remaining_ticks.saturating_add(freeze_ticks);
        }

        // 7. Emit GPU-ready RenderScene (map + actors + pictures + tone/flash/transition + built-in 101/102 UI)
        let render_scene = self.build_render_scene(assets, text_metrics, &mut diagnostics)?;

        let audio_commands = self.audio.drain_commands();
        let video_commands = if self.exit_requested || self.return_to_title_requested {
            self.pictures.close_all_videos()
        } else {
            self.pictures.sync_video_commands()
        };
        let active_map_id = self.scene.as_ref().map(|s| s.map_id);
        let stuck_report = self
            .stuck_detector
            .observe_tick(&crate::stuck::StuckTickObservation {
                tick: self.tick_count,
                map_id: active_map_id,
                fibers: self.vm.fibers(),
                library: &self.library,
                world: &self.world,
                policy: self.vm.input_policy,
                current_input: input,
                prev_input: self.vm.prev_input_before_tick(),
                main_spawned_this_tick: self.vm.main_spawned_this_tick(),
                polled_123_edge_this_tick: self.vm.polled_123_edge_this_tick(),
                polled_input_device_mask_this_tick: self.vm.polled_input_device_mask_this_tick(),
                input_wait_resumed_this_tick: self.vm.input_wait_resumed_this_tick(),
                recent_events: &self.vm.recent_stuck_events(),
                picture_count: self.pictures.picture_count(),
                render_scene: &render_scene,
            });
        if let Some(ref rep) = stuck_report {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Warning,
                "STUCK_DETECTED",
                rep.summary_line().to_owned(),
                None,
            ));
        }

        // Cross-tick diagnostic deduplication: emit each unique diagnostic key once per session
        // (reset on restore/title reboot) so 60Hz parallel polls cannot flood output (#92).
        self.dedup_session_diagnostics(&mut diagnostics);

        let pro_screenshots = self.vm.take_pro_screenshots();
        let mut haptic_commands = self.vm.take_haptic_commands();
        if self.exit_requested || self.return_to_title_requested {
            haptic_commands.clear();
            haptic_commands.push(crate::host::HapticCommand::Stop);
        }

        Ok(TickOutput {
            tick: self.tick_count,
            render_scene,
            audio_commands,
            video_commands,
            diagnostics,
            exit_requested: self.exit_requested,
            return_to_title_requested: self.return_to_title_requested,
            active_map_id,
            stuck_report,
            pro_screenshots,
            haptic_commands,
        })
    }

    fn advance_frame_clocks_and_inputs(
        &mut self,
        input: &InputState,
        step_i32: i32,
    ) -> (InputState, bool) {
        let step = step_i32 as u64;
        // Sys[28] (`9_000_028`, IDA `0x14AD598`): writable elapsed frame counter incremented in
        // place `(cur + 1) % 10_000_000` each frame so script writes take effect.
        let next_frame_counter =
            (self.world.systems.number(28).wrapping_add(1)).rem_euclid(10_000_000);
        self.world.systems.set_number(28, next_frame_counter);
        // Sys[29] (`9_000_029`): play time in seconds; Sys[30] (`9_000_030`): play time in ms.
        let prev_frames = self.tick_count.saturating_sub(1).saturating_mul(step);
        let cur_frames = self.tick_count.saturating_mul(step);
        let prev_elapsed_ms = (prev_frames.saturating_mul(1000)) / 60;
        let cur_elapsed_ms = (cur_frames.saturating_mul(1000)) / 60;
        let prev_secs = prev_frames / 60;
        let cur_secs = cur_frames / 60;
        if cur_secs > prev_secs {
            let play_secs = self.world.systems.number(29);
            self.world
                .systems
                .set_number(29, play_secs.saturating_add((cur_secs - prev_secs) as i32));
        }
        let delta_ms = cur_elapsed_ms.saturating_sub(prev_elapsed_ms) as i32;
        let play_ms = self
            .world
            .systems
            .number(30)
            .saturating_add(delta_ms)
            .min(crate::arithmetic::WOLF_INT_MAX);
        self.world.systems.set_number(30, play_ms);
        // Sys[31]/[32]: deterministic target internal/draw FPS (`60 / frame_step`).
        let target_fps = (60 / step_i32).clamp(15, 60);
        self.world.systems.set_number(31, target_fps);
        self.world.systems.set_number(32, target_fps);
        // Sys[71]/[72]: live mouse X/Y in logical viewport coordinates; preserve script writes
        // until the host actually reports a changed pointer coordinate (`SetMousePoint` parity).
        let host_ptr = [
            input.pointer.position[0].round() as i32,
            input.pointer.position[1].round() as i32,
        ];
        if self.last_host_pointer_pos != Some(host_ptr) {
            self.last_host_pointer_pos = Some(host_ptr);
            self.world.script_mouse_override = None;
            self.world.systems.set_number(71, host_ptr[0]);
            self.world.systems.set_number(72, host_ptr[1]);
        }
        // Sys[77..=82]: deterministic calendar/clock derived strictly from frame count.
        self.world.sync_deterministic_clock(cur_frames);
        // Reset `124 0x3000 sel 28` (player/touch-triggered map event ID) at frame start.
        self.vm.set_last_triggered_event_id(-1);
        // Sys[111] (`9_000_111`): game window active/focused flag (`1` when focused, `0` when blocked).
        self.world
            .systems
            .set_number(111, i32::from(!input.blocked));
        // SysS[70] (`[読]ゲームパッドデバイス名`) and SysS[71] (`[読]ゲームパッドの種別`):
        // empty when no gamepad is connected; populated when a gamepad is connected.
        let (pad_name, pad_type) = if input.pad_connected {
            ("XBOX 360 Controller", "XBOX_360")
        } else {
            ("", "")
        };
        if self.world.systems.string(70) != pad_name {
            let _ = self.world.systems.set_string(70, pad_name.to_owned());
        }
        if self.world.systems.string(71) != pad_type {
            let _ = self.world.systems.set_string(71, pad_type.to_owned());
        }
        self.audio.sync_to_world(&mut self.world);
        self.world.execution_mode = self.config.execution_mode;
        self.vm.config.execution_mode = self.config.execution_mode;

        let eff_confirm_input =
            apply_system_button_bindings(input, &self.world, self.vm.input_policy);
        let confirm_down = !eff_confirm_input.blocked
            && (self
                .vm
                .input_policy
                .effective_logical_buttons(eff_confirm_input.logical.buttons)
                & 0x01)
                != 0;
        let confirm_edge = confirm_down && !self.prev_confirm_down;
        self.prev_confirm_down = confirm_down;
        (eff_confirm_input, confirm_edge)
    }

    fn step_unblocked_simulation(
        &mut self,
        eff_confirm_input: &InputState,
        confirm_edge: bool,
        step_i32: i32,
        host: &mut TickHostContext<'_, '_, '_, '_, '_>,
    ) -> Result<(), EngineError> {
        // 0. Refresh map event pages from the latest world state and run WOLF `A05DB0`
        // priority event scheduling (`211` reserved -> Auto Map -> Auto Common) BEFORE player
        // input & touch triggers.
        if let Some(scene) = self.scene.as_mut() {
            scene.reselect_all_pages_mut(&mut self.world, true)?;
        }
        self.vm
            .schedule_events_for_scene(&self.library, &mut self.world, self.scene.as_ref())?;

        // 1. Step map scene (unless paused by `177` StopNonPic) and collect Decide/Touch trigger.
        let triggered_events = self.step_scene_and_collect_trigger(
            eff_confirm_input,
            confirm_edge,
            step_i32,
            host.diagnostics,
        )?;
        for trig in triggered_events {
            if !self.pending_triggered_events.contains(&trig) {
                self.pending_triggered_events.push_back(trig);
            }
        }

        // Re-run priority scheduling after `scene.tick` / `reselect_all_pages` before spawning
        // any Decide/PlayerTouch/EventTouch trigger onto `Main`.
        self.vm
            .schedule_events_for_scene(&self.library, &mut self.world, self.scene.as_ref())?;

        while !self.vm.is_main_active() {
            let Some(trigger) = self.pending_triggered_events.pop_front() else {
                break;
            };
            let is_valid = self.scene.as_ref().is_some_and(|sc| {
                sc.map_id == trigger.0
                    && sc.events.get(&trigger.1).is_some_and(|rt| {
                        !rt.actor.erased && rt.actor.active_page == Some(trigger.2)
                    })
            });
            if !is_valid {
                continue;
            }
            self.spawn_triggered_map_event(trigger)?;
            if self.vm.is_main_active() {
                break;
            }
        }

        // 2. Ensure any cross-map caller programs on restored VM fibers are loaded, then step VM.
        if let Some(sc) = self.scene.as_mut() {
            sc.sync_autotile_dimensions(|p| {
                host.assets.image_dimensions(p).map_err(|e| e.to_string())
            });
        }
        self.ensure_fiber_map_programs_loaded(host.assets)?;
        self.save_read_cache.begin_tick();
        let native_sav_import_ctx =
            super::boot::resolve_effective_text_encoding(&self.game_config, &self.parse_opts);
        let tick_res = {
            let mut subs = VmSubsystems {
                scene: self.scene.as_mut(),
                pictures: Some(&mut self.pictures),
                audio: Some(&mut self.audio),
                save_store: Some(host.saves),
                save_read_cache: Some(&mut self.save_read_cache),
                assets: Some(host.assets),
                text_metrics: match host.text_metrics {
                    Some(ref mut m) => Some(&mut **m),
                    None => None,
                },
                game_identity: &self.game_identity,
                native_sav_import_ctx: Some(crate::native_sav::NativeSavImportCtx {
                    game_identity: &self.game_identity,
                    parse_opts: &self.parse_opts,
                    game_config: &self.game_config,
                    tilesets: &self.tilesets,
                    viewport: self.viewport,
                    base_screen_scale: super::boot::resolve_base_screen_scale(&self.game_config),
                    boot_static_databases: &self.boot_static_databases,
                    vm_config: self.vm.config,
                    text_encoding: native_sav_import_ctx,
                    text_hook: self.world.text_hook.clone(),
                }),
            };
            self.vm
                .tick(&self.library, &mut self.world, host.input, &mut subs)
        };
        self.save_read_cache.end_tick();
        let report = tick_res?;
        for diag in report.diagnostics {
            push_diagnostic_dedup(host.diagnostics, diag);
        }

        if self.vm.is_exit_requested() {
            self.exit_requested = true;
        }
        if self.vm.is_return_to_title_requested() {
            self.return_to_title_requested = true;
        }

        // 3–5. Commit save/load, chipset switch, map transfer, and post-tick scene sync.
        self.commit_post_vm_requests(host.assets, host.saves, host.diagnostics)
    }

    fn step_scene_and_collect_trigger(
        &mut self,
        eff_confirm_input: &InputState,
        confirm_edge: bool,
        step_i32: i32,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<Vec<(u32, u32, usize)>, EngineError> {
        let non_pic_paused = self.vm.is_non_pic_paused();
        let main_active = self.vm.is_main_active();
        let allow_player_control = !non_pic_paused
            && !main_active
            && !self.pictures.transition_blocks_player_control()
            && self.vm.active_message().is_none()
            && self.vm.active_choice().is_none();
        let allow_autonomous_npc_move = !main_active || self.vm.allows_move_during_event();

        let Some(scene) = self.scene.as_mut() else {
            return Ok(Vec::new());
        };
        let mut triggered: Vec<(u32, u32, usize)> = Vec::new();
        let mut substep_touches = Vec::new();
        scene.set_char_y_offset(self.world.systems.number(34));
        if !non_pic_paused {
            for _ in 0..step_i32 {
                let effects = scene.tick_with_options(
                    &mut self.world,
                    self.viewport,
                    Some(eff_confirm_input),
                    self.vm.input_policy,
                    allow_player_control,
                    allow_autonomous_npc_move,
                )?;
                for eff in effects {
                    match eff {
                        SceneEffect::PlayRouteSe(se_row) => {
                            if let Err(err) = self.audio.play_route_se(&self.world, se_row)
                                && self.config.execution_mode == ExecutionMode::Strict
                            {
                                return Err(EngineError::Audio(err));
                            }
                        }
                        SceneEffect::EventErased { map_id, event_id } => {
                            self.vm.cancel_parallel_map_event(map_id, event_id);
                        }
                        SceneEffect::UnsupportedRouteOpcode { actor_id, opcode } => {
                            let msg = format!(
                                "unsupported move route opcode {opcode} on actor {actor_id}"
                            );
                            if self.config.execution_mode == ExecutionMode::Strict {
                                return Err(EngineError::Vm(crate::vm::VmError::StrictFault {
                                    code: "UNSUPPORTED_ROUTE_OPCODE".into(),
                                    message: msg,
                                    source_context: Some(format!("actor:{actor_id}")),
                                }));
                            }
                            push_diagnostic_dedup(
                                diagnostics,
                                Diagnostic::new(
                                    DiagnosticSeverity::Warning,
                                    "UNSUPPORTED_ROUTE_OPCODE",
                                    msg,
                                    Some(format!("actor:{actor_id}")),
                                ),
                            );
                        }
                        SceneEffect::UpdateEventSelfVar { .. }
                        | SceneEffect::TransferRequested(_) => {}
                    }
                }
                if allow_player_control {
                    for ev in scene.scan_touch_triggers() {
                        if !substep_touches.contains(&ev) {
                            substep_touches.push(ev);
                        }
                    }
                }
            }
            if allow_player_control {
                let push_candidates =
                    |candidates: &[crate::scene::TriggerEvent],
                     out: &mut Vec<(u32, u32, usize)>| {
                        for ev in candidates {
                            let prog = ProgramId::MapPage {
                                map_id: scene.map_id,
                                event_id: scene.program_event_id_for(ev.event_id),
                                page_index: ev.page_index,
                            };
                            if self
                                .library
                                .get(&prog)
                                .is_some_and(|p| p.commands.iter().any(|c| c.opcode != 0))
                            {
                                out.push((scene.map_id, ev.event_id, ev.page_index));
                            }
                        }
                        if out.is_empty()
                            && let Some(ev) = candidates.first()
                        {
                            out.push((scene.map_id, ev.event_id, ev.page_index));
                        }
                    };
                if confirm_edge
                    && (self.vm.input_policy.player_allows_confirm()
                        || (self.vm.input_policy.simulated_buttons & 0x01) != 0)
                {
                    let decide_hits = scene.scan_decide_triggers();
                    if !decide_hits.is_empty() {
                        push_candidates(&decide_hits, &mut triggered);
                    }
                }
                if triggered.is_empty() && !substep_touches.is_empty() {
                    push_candidates(&substep_touches, &mut triggered);
                }
            }
            scene.reselect_all_pages_mut(&mut self.world, true)?;
        }
        // Synchronize live camera offset and actor properties into PictureManager & WorldState before VM tick.
        self.pictures.set_camera_offset(scene.camera.position);
        self.pictures
            .sync_attached_actor_positions_ext(|aid, ground| {
                if ground {
                    scene.actor_ground_screen_position(aid)
                } else {
                    scene.actor_screen_position(aid)
                }
            });
        self.world.systems.set_number(104, scene.camera.position[0]);
        self.world.systems.set_number(105, scene.camera.position[1]);
        scene.sync_actor_props_to_world(&mut self.world);
        Ok(triggered)
    }

    fn spawn_triggered_map_event(
        &mut self,
        triggered: (u32, u32, usize),
    ) -> Result<(), EngineError> {
        let (map_id, event_id, page_index) = triggered;
        let prog_event_id = self
            .scene
            .as_ref()
            .map_or(event_id, |s| s.program_event_id_for(event_id));
        let prog = ProgramId::MapPage {
            map_id,
            event_id: prog_event_id,
            page_index,
        };
        let has_commands = self
            .library
            .get(&prog)
            .is_some_and(|p| !p.commands.is_empty());
        if has_commands {
            let ctx = crate::world::VarContext {
                map_id: Some(map_id),
                event_id: Some(event_id),
                common_event: None,
            };
            if self
                .vm
                .spawn_main_if_idle(prog, ctx, &self.library)?
                .is_some()
            {
                // IDA `kalwud_372` `sub_9FAD60`: `124 0x3000 sel 28` reports the map event
                // ID started by trigger `0` (Decision), `3` (PlayerTouch), or `4` (EventTouch).
                self.vm.set_last_triggered_event_id(event_id as i32);
            }
        } else if !self.vm.is_main_active() {
            // Command-less Decide/PlayerTouch/EventTouch events still report their event ID
            // via `124 0x3000 sel 28` so parallel CEs can react.
            self.vm.set_last_triggered_event_id(event_id as i32);
        }
        Ok(())
    }

    fn commit_post_vm_requests(
        &mut self,
        assets: &mut dyn AssetHost,
        saves: &mut dyn SaveStore,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<(), EngineError> {
        // 3. Commit any pending 220 Save / Load request atomically
        if let Some(save_req) = self.vm.take_save_request() {
            match save_req {
                SaveRequest::Save { target } => {
                    if let SaveSlotRef::Numbered(slot) = target {
                        self.world.systems.set_number(25, slot as i32);
                    }
                    let snapshot = self.create_snapshot();
                    save_snapshot(saves, &target, &snapshot)?;
                    self.save_read_cache.invalidate_slot(&target);
                }
                SaveRequest::Load { target } => {
                    if let Some(snapshot) = load_snapshot(saves, &target, &self.game_identity)? {
                        if snapshot.header.variable_patch_only
                            || (snapshot.header.tick_count == 0
                                && snapshot.scene.is_none()
                                && self.scene.is_some())
                        {
                            push_diagnostic_dedup(
                                diagnostics,
                                Diagnostic::new(
                                    DiagnosticSeverity::Warning,
                                    "SAVE_SLOT_PATCH_ONLY",
                                    format!(
                                        "220 load rejected variable-patch-only save shell {}",
                                        target.canonical_path()
                                    ),
                                    None,
                                ),
                            );
                        } else {
                            self.restore_snapshot_with_assets(snapshot, Some(assets))?;
                            if let SaveSlotRef::Numbered(slot) = target {
                                self.world.systems.set_number(25, slot as i32);
                            }
                        }
                    } else {
                        let native_outcome = if let Some(raw) =
                            read_slot_bytes_with_assets(Some(saves), &target, Some(assets))?
                        {
                            self.import_native_sav_snapshot(&raw, assets)?
                        } else {
                            NativeSavImportOutcome::NotNativeOrInvalid
                        };
                        match native_outcome {
                            NativeSavImportOutcome::Imported(snapshot) => {
                                self.restore_snapshot_with_assets(*snapshot, Some(assets))?;
                                if let SaveSlotRef::Numbered(slot) = target {
                                    self.world.systems.set_number(25, slot as i32);
                                }
                            }
                            NativeSavImportOutcome::VariableOnly(title) => {
                                push_diagnostic_dedup(
                                    diagnostics,
                                    Diagnostic::new(
                                        DiagnosticSeverity::Warning,
                                        "SAVE_SLOT_PATCH_ONLY",
                                        format!(
                                            "220 load rejected mapless native save {} ({title:?})",
                                            target.canonical_path()
                                        ),
                                        None,
                                    ),
                                );
                            }
                            NativeSavImportOutcome::CorruptCdb(cdb_diags) => {
                                for diag in cdb_diags {
                                    push_diagnostic_dedup(diagnostics, diag);
                                }
                                push_diagnostic_dedup(
                                    diagnostics,
                                    Diagnostic::new(
                                        DiagnosticSeverity::Warning,
                                        "SAVE_SLOT_MISSING",
                                        format!(
                                            "220 load rejected native save {} with corrupt Sec 7 CDB",
                                            target.canonical_path()
                                        ),
                                        None,
                                    ),
                                );
                            }
                            NativeSavImportOutcome::NotNativeOrInvalid => {
                                push_diagnostic_dedup(
                                    diagnostics,
                                    Diagnostic::new(
                                        DiagnosticSeverity::Warning,
                                        "SAVE_SLOT_MISSING",
                                        format!(
                                            "220 load skipped missing save slot {}",
                                            target.canonical_path()
                                        ),
                                        None,
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }

        // 3b. Commit any pending 241 ChipSet tileset switch
        if let Some(scene) = self.scene.as_mut()
            && let Some(new_ts_id) = scene.pending_tileset_id.take()
            && let Some(new_ts) = self.tilesets.tilesets.get(new_ts_id as usize)
        {
            scene.tileset = new_ts.clone();
            scene.tileset_id = new_ts_id;
            scene.sync_autotile_dimensions(|p| {
                assets.image_dimensions(p).map_err(|e| e.to_string())
            });
        }

        // 4. Commit any pending 130 Map Transfer
        let transfer = self.scene.as_mut().and_then(|s| s.pending_transfer.take());
        if let Some(req) = transfer {
            self.commit_map_transfer(req, assets)?;
        }

        // 5. Reselect map pages so variable mutations from this tick reflect immediately
        if let Some(scene) = self.scene.as_mut() {
            scene.reselect_all_pages_mut(&mut self.world, true)?;
            scene.parallax.sync_from_world(&mut self.world);
            scene.fog.sync_from_world(&mut self.world);
            if !scene.fog.path.is_empty()
                && scene.fog.image_size == [0, 0]
                && let Some((_, dims)) = resolve_fog_image_dimensions(&scene.fog.path, &mut |p| {
                    assets.image_dimensions(p).map_err(|e| e.to_string())
                })
            {
                scene.fog.image_size = dims;
            }
            scene.apply_pending_world_writes(&mut self.world);
            scene.set_char_y_offset(self.world.systems.number(34));
            scene.set_map_masked(self.pictures.map_masked());
            scene.sync_shadows_from_world(&self.world);
            scene.sync_camera_center_offset(&self.world);
            scene.set_scene_zoom(self.pictures.current_scene_zoom());
            scene.refresh_camera_position(self.viewport);
            scene.sync_actor_props_to_world(&mut self.world);
            self.pictures.set_camera_offset(scene.camera.position);
            self.pictures
                .sync_attached_actor_positions_ext(|aid, ground| {
                    if ground {
                        scene.actor_ground_screen_position(aid)
                    } else {
                        scene.actor_screen_position(aid)
                    }
                });
            self.pictures.set_screen_shake(scene.screen_shake_offset());
            self.world.systems.set_number(104, scene.camera.position[0]);
            self.world.systems.set_number(105, scene.camera.position[1]);
        }
        Ok(())
    }

    fn dedup_session_diagnostics(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        diagnostics.retain(|diag| {
            if diag.code == "STUCK_DETECTED" {
                return true;
            }
            let key = (
                diag.severity,
                diag.code.clone(),
                diag.message.clone(),
                diag.source_context.clone(),
            );
            if self.seen_diagnostics.contains(&key) {
                false
            } else {
                if self.seen_diagnostics.len() < MAX_SEEN_DIAGNOSTICS {
                    self.seen_diagnostics.insert(key);
                }
                true
            }
        });
    }

    fn build_render_scene(
        &mut self,
        assets: &mut dyn AssetHost,
        text_metrics: Option<&mut dyn TextMetricsProvider>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<RenderScene, EngineError> {
        let active_scene_zoom = self.pictures.current_scene_zoom();
        let strict_mode = self.config.execution_mode == ExecutionMode::Strict;
        let (map_quads, camera_pos) = match &self.scene {
            Some(scene) => {
                let map_id = scene.map_id;
                let mut strict_missing: Option<(String, String)> = None;
                let quads = scene.emit_draw_quads_with_zoom_and_missing(
                    self.viewport,
                    active_scene_zoom,
                    |path| assets.image_dimensions(path).map_err(|e| e.to_string()),
                    |path, err| {
                        if strict_mode {
                            if strict_missing.is_none() {
                                strict_missing = Some((path.to_owned(), err.to_owned()));
                            }
                        } else {
                            push_diagnostic_dedup(
                                diagnostics,
                                Diagnostic::new(
                                    DiagnosticSeverity::Warning,
                                    "MISSING_SCENE_IMAGE",
                                    format!("missing map/actor image {path:?}: {err}"),
                                    Some(format!("Map{map_id}")),
                                ),
                            );
                        }
                    },
                )?;
                if let Some((path, err)) = strict_missing {
                    return Err(EngineError::Scene(crate::scene::SceneError::TileActor(
                        crate::tile_actor::TileActorError::DimensionLookup(format!(
                            "missing map/actor image {path:?}: {err}"
                        )),
                    )));
                }
                (
                    quads,
                    [
                        scene.camera.position[0] as f32,
                        scene.camera.position[1] as f32,
                    ],
                )
            }
            None => (Vec::new(), [0.0, 0.0]),
        };

        let mut render_scene = self.pictures.emit_render_scene(map_quads)?;
        render_scene.capture_requests = self.pictures.take_pending_captures();
        render_scene.render_scale = self.render_scale;
        render_scene.cursor_visible = self.world.systems.number(74) != 0;
        render_scene.font_weight = self.world.systems.number(125).clamp(1, 10) as u8;
        render_scene.smooth_scaling = self.world.systems.number(140) != 0;
        render_scene.map_smooth_zoom = self.world.systems.number(122) != 0;
        render_scene.premultiplied_alpha =
            self.game_config.configuration.get(38).copied().unwrap_or(0) != 0;
        // Advance `964370` transition completion once the frame has been emitted so completed
        // transitions clear `active` and release `vm_blocked()` / subsequent `161`/`162` calls.
        self.pictures.complete_transition_frame();
        render_scene.camera = camera_pos;
        self.emit_builtin_ui_overlays(&mut render_scene, assets, text_metrics);
        render_scene.sort_quads();
        Ok(render_scene)
    }
}
