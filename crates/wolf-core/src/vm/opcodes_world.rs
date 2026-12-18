//! World, scene, picture, audio, save, database, XY-array, party, and camera opcodes.

use super::picture_cmd::exec_picture_command;
use super::step::{StepContext, StepFrame};
use super::{FiberKind, FiberWait, ProgramId, Vm, VmError, write_numeric_with_scene};
use crate::arithmetic::VarAddress;
use crate::host::{Diagnostic, DiagnosticSeverity, ExecutionMode, push_diagnostic_dedup};
use crate::picture::{MediaOutcome, PictureError, PictureManager};
use crate::save::{
    SaveError, execute_read_save_var_221_with_assets, execute_write_save_var_222_with_assets,
    parse_save_command_220,
};
use crate::scene::{MapScene, SceneEffect, SceneError};

impl Vm {
    /// `130`: Map transfer.
    pub(super) fn exec_transfer_130(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let cmd = frame.cmd;
        // Pre-check active transition before mutating scene on player transfers with mode 1/2
        // so same-map transfers never relocate the player prematurely while retrying `130`.
        if let Some(&raw_target) = cmd.args.first() {
            let is_player_transfer = raw_target == -10_001
                || (if raw_target < 0 {
                    raw_target
                } else {
                    step.world.resolve_operand(raw_target, frame.ctx)?
                } == -1);
            let flags = cmd.args.get(4).copied().unwrap_or(0);
            let mode = (flags >> 4) & 0x0F;
            if is_player_transfer
                && matches!(mode, 1 | 2)
                && step
                    .subs
                    .pictures
                    .as_deref()
                    .is_some_and(PictureManager::transition_active)
            {
                self.fibers[frame.fiber_idx].wait = FiberWait::Retry;
                return Ok(());
            }
        }
        let (transferred, departing_map_id) = if let Some(scene) = step.subs.scene.as_deref_mut() {
            let prev_map_id = scene.map_id;
            let req = scene.execute_transfer_command(cmd, step.world, frame.ctx)?;
            if let Some(ref transfer_req) = req
                && let Some(pictures) = step.subs.pictures.as_deref_mut()
            {
                pictures.map_transition(transfer_req.transition)?;
            }
            if req.is_none() || req.as_ref().is_some_and(|r| r.map_id == prev_map_id) {
                scene.sync_actor_props_to_world(step.world);
            }
            let departing = req
                .as_ref()
                .filter(|r| r.map_id != prev_map_id)
                .map(|_| prev_map_id);
            (req.is_some(), departing)
        } else {
            (false, None)
        };
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if let Some(old_map_id) = departing_map_id {
            // Terminate departing-map parallel fibers immediately so they cannot run a
            // post-transfer zombie pass on the same tick (e.g. redrawing title pictures
            // deleted just before `130` in `LiEat`).
            for f in &mut self.fibers {
                if matches!(f.kind, FiberKind::ParallelMapEvent { map_id, .. } if map_id == old_map_id)
                {
                    f.wait = FiberWait::Done;
                }
            }
        }
        if transferred {
            // IDA `A18560`: yield once on an accepted Player transfer so
            // `WolfEngine::commit_map_transfer` commits the new map before tail opcodes run.
            self.fibers[frame.fiber_idx].wait = FiberWait::Retry;
        }
        Ok(())
    }

    /// `140`: Sound command.
    pub(super) fn exec_sound_140(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if let Some(audio) = step.subs.audio.as_deref_mut() {
            audio.execute_command(frame.cmd, step.world, frame.ctx)?;
            audio.sync_to_world(step.world);
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `150` / `151` / `160..=162` / `290`: Pictures / Screen tone / Transitions.
    pub(super) fn exec_picture_opcodes(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let mut transition_gated = false;
        if let Some(pictures) = step.subs.pictures.as_deref_mut() {
            let outcome = match exec_picture_command(
                frame.cmd,
                pictures,
                step.subs.scene.as_deref_mut(),
                step.world,
                frame.ctx,
                step.subs.assets.as_deref_mut(),
                step.subs.text_metrics.as_deref_mut(),
            ) {
                Ok(outcome) => outcome,
                Err(VmError::Picture(PictureError::AssetLookup(msg))) => {
                    if frame.cmd.opcode == 160
                        && self.config.execution_mode == ExecutionMode::Compat
                    {
                        // Native WOLF / Browser Woditor (`#67`): when `op=160` references an
                        // unresolved or missing SystemDB type 11 mask image, degrade cleanly to
                        // fade (`kind = -1`, preserving duration & gate) with a non-fatal warning
                        // instead of aborting the VM.
                        let mut fallback_cmd = frame.cmd.clone();
                        if let Some(first) = fallback_cmd.args.first_mut() {
                            *first = -1;
                        }
                        let _ = exec_picture_command(
                            &fallback_cmd,
                            pictures,
                            step.subs.scene.as_deref_mut(),
                            step.world,
                            frame.ctx,
                            step.subs.assets.as_deref_mut(),
                            step.subs.text_metrics.as_deref_mut(),
                        )?;
                        push_diagnostic_dedup(
                            &mut step.report.diagnostics,
                            Diagnostic::new(
                                DiagnosticSeverity::Warning,
                                "MISSING_TRANSITION_MASK",
                                format!("{msg}; degrading op=160 to fade"),
                                Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                            ),
                        );
                        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
                        return Ok(());
                    }
                    return self.handle_fault(
                        frame.fiber_idx,
                        "MISSING_PICTURE_ASSET",
                        msg,
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
                Err(err) => return Err(err),
            };
            if outcome == MediaOutcome::Retry {
                self.fibers[frame.fiber_idx].wait = FiberWait::Retry;
                return Ok(());
            }
            if frame.cmd.opcode == 162 && pictures.vm_blocked() {
                transition_gated = true;
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if transition_gated {
            self.fibers[frame.fiber_idx].wait = FiberWait::Retry;
        }
        Ok(())
    }

    /// `173`: Erase map event (`args = [target_ev, delay_frames]`, `-2` = ThisEvent, `>= 0` = explicit/var event ID).
    pub(super) fn exec_erase_event_173(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let raw_target = frame.cmd.args.first().copied().unwrap_or(-2);
        let resolved_target = if raw_target < 0 {
            raw_target
        } else {
            step.world.resolve_operand(raw_target, frame.ctx)?
        };
        let delay_frames = frame
            .cmd
            .args
            .get(1)
            .map(|&a| step.world.resolve_operand(a, frame.ctx))
            .transpose()?
            .unwrap_or(0)
            .max(0);
        let mut erased_target: Option<(u32, u32)> = None;
        if let Some(scene) = step.subs.scene.as_deref_mut() {
            let target_ev = if resolved_target == -2 {
                // Guard against trailing `173 [-2, 0]` after a `130` map transfer inside a callee:
                // only erase `this event` if the active scene is still the event's owning map.
                if frame.ctx.map_id == Some(scene.map_id) {
                    frame.ctx.event_id
                } else {
                    None
                }
            } else if resolved_target >= 0 {
                Some(resolved_target as u32)
            } else {
                // Skip player (`-1`) or other negative non-event sentinels.
                None
            };
            if let Some(ev_id) = target_ev {
                match scene.schedule_erase_event(ev_id, delay_frames) {
                    Ok(true) => {
                        erased_target = Some((scene.map_id, ev_id));
                    }
                    Ok(false) => {
                        // Scheduled for future tick; parallel fiber cancels when countdown expires.
                    }
                    Err(SceneError::UnknownActor(_)) => {
                        return self.handle_fault(
                            frame.fiber_idx,
                            "UNKNOWN_ERASE_EVENT",
                            format!(
                                "173 erase target event {ev_id} does not exist on map {}",
                                scene.map_id
                            ),
                            format!("{:?}@{}", frame.prog_id, frame.pc),
                            step.report,
                        );
                    }
                    Err(err) => return Err(VmError::Scene(err)),
                }
            }
        }
        if let Some((map_id, ev_id)) = erased_target {
            self.cancel_parallel_map_event_except(map_id, ev_id, Some(frame.fiber_idx));
        }
        // Native `Game.exe` (`sub_460E20` -> `sub_4556E0`): self-erasing (`target == -2`) inside a
        // map event immediately terminates the executing map-event frame (even inside a loop or
        // after a cross-map transfer), whereas explicit `target >= 0` continues to `pc + 1`.
        if resolved_target == -2 && matches!(frame.prog_id, ProgramId::MapPage { .. }) {
            self.finish_current_frame(frame.fiber_idx, step.world, step.subs.scene.as_deref_mut())?;
        } else {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        }
        Ok(())
    }

    /// `201`: Set move route (`Game.exe` `sub_461180`: step immediately + honor per-fiber wait bit `flags & 4`).
    pub(super) fn exec_move_route_201(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let mut wait_actor: Option<i32> = None;
        if let Some(scene) = step.subs.scene.as_deref_mut() {
            let (actor_id, effects, should_wait) =
                scene.execute_route_command(frame.cmd, step.world, frame.ctx)?;
            for eff in effects {
                if let SceneEffect::PlayRouteSe(se_row) = eff
                    && let Some(audio) = step.subs.audio.as_deref_mut()
                    && let Err(err) = audio.play_route_se(step.world, se_row)
                    && self.config.execution_mode == ExecutionMode::Strict
                {
                    return Err(VmError::Audio(err));
                }
            }
            if should_wait {
                wait_actor = Some(actor_id);
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if let Some(actor_id) = wait_actor {
            self.fibers[frame.fiber_idx].wait = FiberWait::MoveRouteActor(actor_id);
        }
        Ok(())
    }

    /// `202`: Wait for move route.
    pub(super) fn exec_wait_move_202(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) {
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        let done = step
            .subs
            .scene
            .as_deref_mut()
            .is_none_or(MapScene::wait_for_move_complete);
        if !done {
            self.fibers[frame.fiber_idx].wait = FiberWait::MoveRoute;
        }
    }

    /// `220`: Save / Load engine snapshot (yields immediately for atomic engine commit).
    pub(super) fn exec_save_220(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let req = parse_save_command_220(frame.cmd, step.world, frame.ctx)?;
        // Advance PC before yielding: for Save, restored snapshots resume after 220;
        // for Load, a successful restore overwrites `self` while a missing slot continues
        // cleanly past 220 instead of re-executing forever.
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        self.pending_save_request = Some(req);
        self.fibers[frame.fiber_idx].wait = FiberWait::Retry;
        Ok(())
    }

    /// `221`: Read variable/string from a saved slot.
    pub(super) fn exec_read_save_221(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if let Some(warning) = execute_read_save_var_221_with_assets(
            frame.cmd,
            step.world,
            frame.ctx,
            step.subs.save_store.as_deref(),
            step.subs.assets.as_deref_mut(),
            step.subs.game_identity,
            step.subs.save_read_cache.as_deref_mut(),
        )? {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "SAVE_221_EMPTY_TARGET",
                    warning,
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `222`: Write variable/string directly into a saved slot (auto-creates absent slots).
    pub(super) fn exec_write_save_222(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        match execute_write_save_var_222_with_assets(
            frame.cmd,
            step.world,
            frame.ctx,
            step.subs.save_store.as_deref_mut(),
            step.subs.assets.as_deref_mut(),
            step.subs.game_identity,
            step.subs.save_read_cache.as_deref_mut(),
        ) {
            Ok(()) => {}
            Err(SaveError::MissingOrForeignSlot(slot_path)) => {
                // Absent slots are auto-created above; foreign-game or corrupt slots
                // remain protected as non-fatal warnings.
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "SAVE_SLOT_MISSING",
                        format!("222 skipped foreign or corrupt save slot {slot_path}"),
                        Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                    ),
                );
            }
            Err(other) => return Err(other.into()),
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `240` (chip override), `241` (tileset change), `242` (map tile replacement).
    pub(super) fn exec_map_chip_240_242(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if let Some(scene) = step.subs.scene.as_deref_mut() {
            match frame.cmd.opcode {
                240 => scene.execute_chip_override_command(frame.cmd, step.world, frame.ctx)?,
                241 => scene.execute_tileset_change_command(frame.cmd, step.world, frame.ctx)?,
                242 => scene.execute_tile_replace_command(frame.cmd, step.world, frame.ctx)?,
                _ => {}
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `250..=252` (database ops) and `255..=257` (dynamic 2D XY array ops).
    pub(super) fn exec_database_and_xy_opcodes(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let cmd = frame.cmd;
        match cmd.opcode {
            250 => {
                let outcome = step
                    .world
                    .execute_database_command_with_outcome(cmd, frame.ctx)?;
                if let Some((code, warning)) = outcome.warning {
                    push_diagnostic_dedup(
                        &mut step.report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            code,
                            warning,
                            Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                        ),
                    );
                }
                if let Some((actor_slot, field, value)) = outcome.actor_write {
                    write_numeric_with_scene(
                        step.world,
                        step.subs.scene.as_deref_mut(),
                        VarAddress::ActorProp { actor_slot, field },
                        value,
                        frame.ctx,
                    )?;
                }
            }
            251 => {
                let ok = step.world.execute_database_csv_251(
                    cmd,
                    frame.ctx,
                    step.subs.assets.as_deref_mut(),
                    step.subs.save_store.as_deref_mut(),
                )?;
                if cmd.args.first().is_some_and(|&f| (f & 0x1000) != 0)
                    && let Some(cache) = step.subs.save_read_cache.as_deref_mut()
                {
                    cache.clear();
                }
                if !ok {
                    push_diagnostic_dedup(
                        &mut step.report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "IMPORT_DATABASE_MISSING_CSV",
                            "251 CSV import target not found in VFS or SaveStore; skipped",
                            Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                        ),
                    );
                }
            }
            252 => {
                let outcome = step.world.execute_database_row_op_252(cmd, frame.ctx)?;
                if let Some((code, warning)) = outcome.warning {
                    push_diagnostic_dedup(
                        &mut step.report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            code,
                            warning,
                            Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                        ),
                    );
                }
            }
            255 => {
                let outcome = step.world.execute_xy_array_255(cmd, frame.ctx)?;
                if let Some((actor_slot, field, value)) = outcome.actor_write {
                    write_numeric_with_scene(
                        step.world,
                        step.subs.scene.as_deref_mut(),
                        VarAddress::ActorProp { actor_slot, field },
                        value,
                        frame.ctx,
                    )?;
                }
            }
            256 => {
                let _ = step.world.execute_xy_array_csv_256(
                    cmd,
                    frame.ctx,
                    step.subs.save_store.as_deref_mut(),
                    step.subs.assets.as_deref_mut(),
                )?;
            }
            257 => {
                let _ = step.world.execute_xy_array_row_op_257(cmd, frame.ctx)?;
            }
            _ => {}
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `260`: Download File (offline browser runtime has no raw WinINet HTTP download).
    /// Native WOLF (`Game.exe` `sub_4BDDA0` / `sub_4BCFF0`): `Sys[48]` (`9_000_048`) holds
    /// download status (`0` = in progress, `1` = complete, `-1` = failed), while `Sys[43]`
    /// and `Sys[44]` track downloaded/total bytes. Writing `-1` / `0` / `0` immediately
    /// lets offline callers exit `Sys[48] == 0` wait loops on tick 1 instead of hanging
    /// until a multi-second timeout.
    pub(super) fn exec_download_260(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        step.world.systems.set_number(48, -1);
        step.world.systems.set_number(43, 0);
        step.world.systems.set_number(44, 0);
        self.handle_fault(
            frame.fiber_idx,
            "OPTIONAL_EXTERNAL_OPCODE",
            "optional external/extension opcode 260 skipped (offline fast-fail: Sys[48]=-1)"
                .to_owned(),
            format!("{:?}@{}", frame.prog_id, frame.pc),
            step.report,
        )
    }

    /// `270`: Party graphic slots 1..=6 (IDA A2A570).
    pub(super) fn exec_party_270(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if let Some(scene) = step.subs.scene.as_deref_mut() {
            let prev_graphics: [String; 6] = std::array::from_fn(|idx| {
                let actor_id = -2 - (idx as i32);
                scene
                    .actor(actor_id)
                    .map_or_else(Default::default, |a| a.graphic.clone())
            });
            let flags = frame.cmd.args.first().copied().unwrap_or(0) as u32;
            let mode = flags & 0x0F;
            let target_slot = if matches!(mode, 0..=2) {
                frame
                    .cmd
                    .args
                    .get(1)
                    .and_then(|&raw| step.world.resolve_operand(raw, frame.ctx).ok())
            } else {
                None
            };
            scene.execute_party_command(frame.cmd, step.world, frame.ctx)?;
            clear_mutated_party_overlays(scene, flags, mode, target_slot, &prev_graphics);
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `280`: MapEffect (screen shake).
    pub(super) fn exec_map_effect_280(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if let Some(scene) = step.subs.scene.as_deref_mut() {
            scene.execute_map_effect_command(frame.cmd, step.world, frame.ctx)?;
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `281`: Camera lock / scroll (flags & 0x100 waits for active scroll completion).
    pub(super) fn exec_camera_281(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let mut wait_scroll = false;
        if let Some(scene) = step.subs.scene.as_deref_mut() {
            scene.execute_camera_command(frame.cmd, step.world, frame.ctx)?;
            if let Some(pics) = step.subs.pictures.as_deref_mut() {
                pics.set_camera_offset(scene.camera.position);
            }
            let flags = frame
                .cmd
                .args
                .first()
                .map(|&a| step.world.resolve_operand(a, frame.ctx))
                .transpose()?
                .unwrap_or(0) as u32;
            if (flags & 0x100) != 0 && scene.is_camera_scrolling() {
                wait_scroll = true;
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if wait_scroll {
            self.fibers[frame.fiber_idx].wait = FiberWait::CameraScroll;
        }
        Ok(())
    }

    /// `1000`: WOLF Pro extended operations (`GamePro.exe` `sub_6F4020`, `args[0]` = submode):
    /// - `2`: Copy file (`strings[0]` -> `strings[1]`) backed by virtual [`crate::host::SaveStore`]
    ///   (with VFS read fallback for pre-bundled sources).
    /// - `3`: Delete file (`strings[0]`) from [`crate::host::SaveStore`] (rejecting `Data/` &
    ///   `BasicData/` per native `GamePro.exe` `0x6f49f2`).
    /// - `5`: Millisecond processing-stop wait (`args[1]`, `処理停止ウェイト`), accumulated into
    ///   `pending_pro_freeze_ms` matching `dword_1048964 = (dword_1048964 + delta).max(0)`.
    /// - `0 | 1 | 4 | 6 | _`: Desktop-only screenshot-to-disk / mkdir / exe-restart submodes,
    ///   degraded cleanly via `OPTIONAL_EXTERNAL_OPCODE`.
    pub(super) fn exec_pro_feature_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let submode = frame.cmd.args.first().copied().unwrap_or(-1);
        match submode {
            2 => self.exec_pro_copy_file_1000(frame, step)?,
            3 => self.exec_pro_delete_file_1000(frame, step)?,
            5 => {
                let raw_delta = frame.cmd.args.get(1).copied().unwrap_or(0);
                let delta_ms = step.world.resolve_operand(raw_delta, frame.ctx)?;
                self.pending_pro_freeze_ms = self
                    .pending_pro_freeze_ms
                    .saturating_add(i64::from(delta_ms))
                    .clamp(0, 60_000);
                self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            }
            _ => {
                return self.handle_fault(
                    frame.fiber_idx,
                    "OPTIONAL_EXTERNAL_OPCODE",
                    format!("optional external/extension opcode 1000 (submode={submode}) skipped"),
                    format!("{:?}@{}", frame.prog_id, frame.pc),
                    step.report,
                );
            }
        }
        Ok(())
    }

    fn exec_pro_copy_file_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let src_raw = frame.cmd.strings.first().map_or("", |s| s.text.as_str());
        let dst_raw = frame.cmd.strings.get(1).map_or("", |s| s.text.as_str());
        let src_expanded = step.world.expand_text(src_raw, frame.ctx)?;
        let dst_expanded = step.world.expand_text(dst_raw, frame.ctx)?;
        let (Some(src_norm), Some(dst_norm)) = (
            normalize_pro_file_path(&src_expanded),
            normalize_pro_file_path(&dst_expanded),
        ) else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_INVALID_PATH",
                    format!(
                        "1000 copy rejected invalid path ({src_expanded:?} -> {dst_expanded:?})"
                    ),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        if is_protected_pro_write_path(&dst_norm) {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_COPY_PROTECTED",
                    format!("1000 copy rejected protected destination path {dst_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        }
        let Some(store) = step.subs.save_store.as_deref_mut() else {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        let bytes = read_pro_file_bytes(
            store,
            match step.subs.assets.as_mut() {
                Some(h) => Some(&mut **h),
                None => None,
            },
            &src_norm,
        )?;
        if let Some(data) = bytes {
            if let Some(slot) = parse_pro_numbered_save_slot(&dst_norm) {
                store.write_slot(slot, &data).map_err(SaveError::Host)?;
            } else {
                store
                    .write_named(&dst_norm, &data)
                    .map_err(SaveError::Host)?;
            }
            if let Some(cache) = step.subs.save_read_cache.as_deref_mut() {
                cache.clear();
            }
        } else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_COPY_MISSING_SOURCE",
                    format!("1000 copy source file not found: {src_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    fn exec_pro_delete_file_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let target_raw = frame.cmd.strings.first().map_or("", |s| s.text.as_str());
        let target_expanded = step.world.expand_text(target_raw, frame.ctx)?;
        let Some(target_norm) = normalize_pro_file_path(&target_expanded) else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_INVALID_PATH",
                    format!("1000 delete rejected invalid path {target_expanded:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        if is_protected_pro_delete_path(&target_norm) {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_DELETE_PROTECTED",
                    format!("1000 delete rejected protected path {target_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        }
        if let Some(store) = step.subs.save_store.as_deref_mut() {
            if let Some(slot) = parse_pro_numbered_save_slot(&target_norm) {
                store.delete_slot(slot).map_err(SaveError::Host)?;
            }
            store.delete_named(&target_norm).map_err(SaveError::Host)?;
            if let Some(stripped) = strip_save_prefix_ci(&target_norm) {
                store.delete_named(stripped).map_err(SaveError::Host)?;
            }
            if let Some(cache) = step.subs.save_read_cache.as_deref_mut() {
                cache.clear();
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }
}

/// Normalizes a relative path for WOLF Pro `op=1000` file operations, rejecting traversal (`..`),
/// absolute paths, drive letters (`:`), Windows `%` env expansion, and NUL bytes (`sub_4075E0`).
fn normalize_pro_file_path(raw: &str) -> Option<String> {
    let cleaned = raw.trim().replace('\\', "/");
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains(':')
        || cleaned.contains('%')
        || cleaned.contains('\0')
    {
        return None;
    }
    let mut parts = Vec::new();
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn is_protected_pro_write_path(normalized: &str) -> bool {
    let lower = normalized.to_ascii_lowercase();
    lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.ends_with(".project")
}

/// Native `GamePro.exe` `0x6f49f2` refuses deleting any path inside `Data/` (or `BasicData/`).
fn is_protected_pro_delete_path(normalized: &str) -> bool {
    let lower = normalized.to_ascii_lowercase();
    lower == "data"
        || lower.starts_with("data/")
        || lower == "basicdata"
        || lower.starts_with("basicdata/")
}

fn strip_save_prefix_ci(normalized: &str) -> Option<&str> {
    let (head, rest) = normalized.split_once('/')?;
    if head.eq_ignore_ascii_case("save") && !rest.is_empty() {
        Some(rest)
    } else {
        None
    }
}

/// Matches root numbered save slot files (`Save/SaveData01.sav` or `SaveData01.sav`, slot `>= 1`).
fn parse_pro_numbered_save_slot(normalized: &str) -> Option<u32> {
    let lower = normalized.to_ascii_lowercase();
    let filename = lower.strip_prefix("save/").unwrap_or(&lower);
    if filename.contains('/') {
        return None;
    }
    let stem = filename.strip_prefix("savedata")?.strip_suffix(".sav")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok().filter(|&slot| slot > 0)
}

fn read_pro_file_bytes(
    store: &dyn crate::host::SaveStore,
    assets: Option<&mut dyn crate::host::AssetHost>,
    normalized: &str,
) -> Result<Option<Vec<u8>>, SaveError> {
    if let Some(slot) = parse_pro_numbered_save_slot(normalized)
        && let Some(bytes) = store.read_slot(slot)?
    {
        return Ok(Some(bytes));
    }
    if let Some(bytes) = store.read_named(normalized)? {
        return Ok(Some(bytes));
    }
    if let Some(stripped) = strip_save_prefix_ci(normalized)
        && let Some(bytes) = store.read_named(stripped)?
    {
        return Ok(Some(bytes));
    }
    if !normalized.to_ascii_lowercase().starts_with("save/") {
        let prefixed = format!("Save/{normalized}");
        if let Some(bytes) = store.read_named(&prefixed)? {
            return Ok(Some(bytes));
        }
    }
    if let Some(host) = assets {
        if host.exists(normalized) {
            return Ok(Some(host.read_bytes(normalized)?));
        }
        let lower = normalized.to_ascii_lowercase();
        if !lower.starts_with("data/") {
            let data_prefixed = format!("Data/{normalized}");
            if host.exists(&data_prefixed) {
                return Ok(Some(host.read_bytes(&data_prefixed)?));
            }
        }
    }
    Ok(None)
}

/// IDA `sub_9DB510` / §4.5.2: clear character overlay layers on mutated/shifted party slots.
fn clear_mutated_party_overlays(
    scene: &mut MapScene,
    flags: u32,
    mode: u32,
    target_slot: Option<i32>,
    prev_graphics: &[String; 6],
) {
    let clear_changed = |scene: &mut MapScene| {
        for s in 1..=6i32 {
            let actor_id = -(s + 1);
            let now_g = scene.actor(actor_id).map_or("", |a| a.graphic.as_str());
            if now_g != prev_graphics[(s - 1) as usize] {
                scene.clear_actor_overlays(actor_id);
            }
        }
    };
    match mode {
        0 | 2 => {
            if let Some(slot) = target_slot.filter(|s| (1..=6).contains(s)) {
                scene.clear_actor_overlays(-(slot + 1));
            }
        }
        1 => {
            if let Some(slot) = target_slot.filter(|s| (1..=6).contains(s)) {
                for s in slot..=6 {
                    scene.clear_actor_overlays(-(s + 1));
                }
            }
        }
        3 => clear_changed(scene),
        4 => match flags & 0xF0 {
            0x00 => clear_changed(scene),
            0x10 | 0x80 => {
                for s in 1..=6i32 {
                    scene.clear_actor_overlays(-(s + 1));
                }
            }
            _ => {}
        },
        5 => {
            for s in 1..=6i32 {
                scene.clear_actor_overlays(-(s + 1));
            }
        }
        _ => {}
    }
}
