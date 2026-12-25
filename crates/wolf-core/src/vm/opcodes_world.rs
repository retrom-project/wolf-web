//! World, scene, picture, audio, save, database, XY-array, party, and camera opcodes.

use super::picture_cmd::exec_picture_command;
use super::step::{StepContext, StepFrame};
use super::{FiberKind, FiberWait, ProgramId, Vm, VmError, write_numeric_with_scene};
use crate::arithmetic::VarAddress;
use crate::host::{Diagnostic, DiagnosticSeverity, ExecutionMode, push_diagnostic_dedup};
use crate::picture::{MediaOutcome, PictureError, PictureManager};
use crate::save::{
    SaveError, SaveWrite222Env, execute_read_save_var_221_with_assets,
    execute_write_save_var_222_with_ctx, parse_save_command_220,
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
            if let Err(err) = audio.execute_command(frame.cmd, step.world, frame.ctx) {
                if self.config.execution_mode == ExecutionMode::Compat {
                    match &err {
                        crate::audio::AudioError::Unsupported(msg) => {
                            return self.handle_fault(
                                frame.fiber_idx,
                                "UNSUPPORTED_AUDIO_COMMAND",
                                msg.clone(),
                                format!("{:?}@{}", frame.prog_id, frame.pc),
                                step.report,
                            );
                        }
                        crate::audio::AudioError::InvalidArgs(msg) => {
                            return self.handle_fault(
                                frame.fiber_idx,
                                "INVALID_140_ARGS",
                                msg.clone(),
                                format!("{:?}@{}", frame.prog_id, frame.pc),
                                step.report,
                            );
                        }
                        _ => {}
                    }
                }
                return Err(err.into());
            }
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
        if frame.cmd.opcode == 290
            && let Some(reason) = unsupported_290_submode_reason(frame.cmd.args.first().copied())
        {
            return self.handle_fault(
                frame.fiber_idx,
                "UNSUPPORTED_290_SUBMODE",
                reason,
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            );
        }
        let exec_result = if let Some(pictures) = step.subs.pictures.as_deref_mut() {
            Some(exec_picture_command(
                frame.cmd,
                pictures,
                step.subs.scene.as_deref_mut(),
                step.world,
                frame.ctx,
                step.subs.assets.as_deref_mut(),
                step.subs.text_metrics.as_deref_mut(),
            ))
        } else {
            None
        };
        if let Some(result) = exec_result {
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(VmError::Picture(PictureError::AssetLookup(msg))) => {
                    if frame.cmd.opcode == 160
                        && self.config.execution_mode == ExecutionMode::Compat
                    {
                        // Native WOLF / Browser Woditor (`#67`): degrade unresolved `op=160`
                        // mask images to fade (`kind = -1`, preserving duration & gate).
                        return self.degrade_transition_160_to_fade(
                            frame,
                            step,
                            "MISSING_TRANSITION_MASK",
                            msg,
                        );
                    }
                    return self.handle_fault(
                        frame.fiber_idx,
                        "MISSING_PICTURE_ASSET",
                        msg,
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
                Err(VmError::Picture(PictureError::Unsupported(msg)))
                    if self.config.execution_mode == ExecutionMode::Compat =>
                {
                    if frame.cmd.opcode == 160 {
                        // Consistent with `#67` (`#85`): degrade unsupported `op=160` kinds
                        // (such as `kind = -2` resource reuse) to fade (`kind = -1`).
                        return self.degrade_transition_160_to_fade(
                            frame,
                            step,
                            "UNSUPPORTED_TRANSITION_KIND",
                            msg,
                        );
                    }
                    return self.handle_fault(
                        frame.fiber_idx,
                        "UNSUPPORTED_PICTURE_COMMAND",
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
            if frame.cmd.opcode == 162
                && step
                    .subs
                    .pictures
                    .as_deref()
                    .is_some_and(PictureManager::vm_blocked)
            {
                transition_gated = true;
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if transition_gated {
            self.fibers[frame.fiber_idx].wait = FiberWait::Retry;
        }
        Ok(())
    }

    fn degrade_transition_160_to_fade(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
        code: &'static str,
        msg: String,
    ) -> Result<(), VmError> {
        if let Some(pictures) = step.subs.pictures.as_deref_mut() {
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
            );
        }
        push_diagnostic_dedup(
            &mut step.report.diagnostics,
            Diagnostic::new(
                DiagnosticSeverity::Warning,
                code,
                format!("{msg}; degrading op=160 to fade"),
                Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
            ),
        );
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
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
                match eff {
                    SceneEffect::PlayRouteSe(se_row) => {
                        if let Some(audio) = step.subs.audio.as_deref_mut()
                            && let Err(err) = audio.play_route_se(step.world, se_row)
                            && self.config.execution_mode == ExecutionMode::Strict
                        {
                            return Err(VmError::Audio(err));
                        }
                    }
                    SceneEffect::UnsupportedRouteOpcode { actor_id, opcode } => {
                        let msg =
                            format!("unsupported move route opcode {opcode} on actor {actor_id}");
                        if self.config.execution_mode == ExecutionMode::Strict {
                            return Err(VmError::StrictFault {
                                code: "UNSUPPORTED_ROUTE_OPCODE".into(),
                                message: msg,
                                source_context: Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                            });
                        }
                        push_diagnostic_dedup(
                            &mut step.report.diagnostics,
                            Diagnostic::new(
                                DiagnosticSeverity::Warning,
                                "UNSUPPORTED_ROUTE_OPCODE",
                                msg,
                                Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                            ),
                        );
                    }
                    _ => {}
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
        let req = match parse_save_command_220(frame.cmd, step.world, frame.ctx) {
            Ok(req) => req,
            Err(SaveError::InvalidCommand {
                opcode: 220,
                reason,
            }) if self.config.execution_mode == ExecutionMode::Compat => {
                return self.handle_fault(
                    frame.fiber_idx,
                    "UNSUPPORTED_SAVE_MODE",
                    reason,
                    format!("{:?}@{}", frame.prog_id, frame.pc),
                    step.report,
                );
            }
            Err(SaveError::InvalidTarget(target))
                if self.config.execution_mode == ExecutionMode::Compat =>
            {
                // On Load (`mode == 1`), mark Sys[24] = 0 (load failed) before degrading (#97).
                if frame.cmd.args.first().copied().unwrap_or(0) == 1 {
                    step.world.systems.set_number(24, 0);
                }
                return self.handle_fault(
                    frame.fiber_idx,
                    "INVALID_220_TARGET",
                    format!("220 rejected illegal save target {target:?} in compat mode"),
                    format!("{:?}@{}", frame.prog_id, frame.pc),
                    step.report,
                );
            }
            Err(err) => return Err(err.into()),
        };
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
        match execute_read_save_var_221_with_assets(
            frame.cmd,
            step.world,
            frame.ctx,
            step.subs.save_store.as_deref(),
            step.subs.assets.as_deref_mut(),
            step.subs.game_identity,
            step.subs.save_read_cache.as_deref_mut(),
        ) {
            Ok(Some(warning)) => {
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
            Ok(None) => {}
            Err(SaveError::InvalidTarget(target))
                if self.config.execution_mode == ExecutionMode::Compat =>
            {
                return self.handle_fault(
                    frame.fiber_idx,
                    "INVALID_221_TARGET",
                    format!("221 rejected illegal save target {target:?} in compat mode"),
                    format!("{:?}@{}", frame.prog_id, frame.pc),
                    step.report,
                );
            }
            Err(err) => return Err(err.into()),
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
        match execute_write_save_var_222_with_ctx(
            frame.cmd,
            step.world,
            frame.ctx,
            SaveWrite222Env {
                store: step.subs.save_store.as_deref_mut(),
                assets: step.subs.assets.as_deref_mut(),
                import_ctx: step.subs.native_sav_import_ctx.as_ref(),
                game_identity: step.subs.game_identity,
                cache: step.subs.save_read_cache.as_deref_mut(),
            },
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
            Err(SaveError::InvalidTarget(target))
                if self.config.execution_mode == ExecutionMode::Compat =>
            {
                return self.handle_fault(
                    frame.fiber_idx,
                    "INVALID_222_TARGET",
                    format!("222 rejected illegal save target {target:?} in compat mode"),
                    format!("{:?}@{}", frame.prog_id, frame.pc),
                    step.report,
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
        if let Err(err) = self.exec_database_and_xy_inner(frame, step) {
            if self.config.execution_mode == ExecutionMode::Compat {
                if let VmError::World(crate::world::WorldError::InvalidCommand { opcode, reason }) =
                    &err
                {
                    return self.handle_fault(
                        frame.fiber_idx,
                        "UNSUPPORTED_DB_COMMAND",
                        format!("opcode {opcode}: {reason}"),
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
                if let VmError::World(crate::world::WorldError::ProtectedPath(path)) = &err {
                    return self.handle_fault(
                        frame.fiber_idx,
                        "ILLEGAL_FILE_PATH",
                        format!(
                            "opcode {} rejected illegal or protected path {path:?} in compat mode",
                            frame.cmd.opcode
                        ),
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
                if let VmError::World(werr) = &err
                    && crate::world::is_db_compat_degradable_error(werr)
                {
                    return self.handle_fault(
                        frame.fiber_idx,
                        "DB_COMPAT_DEGRADED",
                        format!(
                            "opcode {} degraded in compat mode: {werr}",
                            frame.cmd.opcode
                        ),
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
            }
            return Err(err);
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    fn exec_database_and_xy_inner(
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
            256 => {
                let outcome = step.world.execute_xy_array_csv_256(
                    cmd,
                    frame.ctx,
                    step.subs.save_store.as_deref_mut(),
                    step.subs.assets.as_deref_mut(),
                )?;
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
            257 => {
                let outcome = step.world.execute_xy_array_row_op_257(cmd, frame.ctx)?;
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
            _ => {}
        }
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
            if let Err(err) = scene.execute_party_command(frame.cmd, step.world, frame.ctx) {
                if let SceneError::InvalidCommand {
                    opcode: 270,
                    reason,
                } = &err
                    && self.config.execution_mode == ExecutionMode::Compat
                {
                    return self.handle_fault(
                        frame.fiber_idx,
                        "UNSUPPORTED_PARTY_MODE",
                        reason.clone(),
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
                return Err(err.into());
            }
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
        if let Some(scene) = step.subs.scene.as_deref_mut()
            && let Err(err) = scene.execute_map_effect_command(frame.cmd, step.world, frame.ctx)
        {
            if let SceneError::InvalidCommand {
                opcode: 280,
                reason,
            } = &err
                && self.config.execution_mode == ExecutionMode::Compat
            {
                return self.handle_fault(
                    frame.fiber_idx,
                    "UNSUPPORTED_MAP_EFFECT_MODE",
                    reason.clone(),
                    format!("{:?}@{}", frame.prog_id, frame.pc),
                    step.report,
                );
            }
            return Err(err.into());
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
}

/// Returns a diagnostic reason when `op=290` carries an unrecognized submode or target (`#86`, `#101`).
fn unsupported_290_submode_reason(raw_flags: Option<i32>) -> Option<String> {
    let flags = raw_flags?;
    let target_kind = flags & 0x0F;
    let mode = ((flags as u32) >> 4) & 0xFF;
    let chara_submode = ((flags as u32) >> 4) & 0xFFF;
    match target_kind {
        0 if mode > 28 => Some(format!(
            "unsupported 290 picture effect submode {mode} (flags=0x{:x})",
            flags as u32
        )),
        1 if !matches!(chara_submode, 0x00..=0x13 | 0x32 | 0x33 | 0x34) => Some(format!(
            "unsupported 290 character effect submode 0x{chara_submode:x} (flags=0x{:x})",
            flags as u32
        )),
        2 if !matches!(
            flags,
            0x02 | 0xA2 | 0xB2 | 0xC2 | 0xD2 | 0x102 | 0x112 | 0x122
        ) =>
        {
            Some(format!(
                "unsupported 290 map/screen effect submode 0x{:x}",
                flags as u32
            ))
        }
        3 if mode > 10 => Some(format!(
            "unsupported 290 screen-mask submode {mode} (flags=0x{:x})",
            flags as u32
        )),
        0..=3 => None,
        other => Some(format!(
            "unsupported 290 target kind {other} (flags=0x{:x})",
            flags as u32
        )),
    }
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
