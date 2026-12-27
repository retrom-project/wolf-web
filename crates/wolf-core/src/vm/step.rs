//! Core per-instruction fiber dispatcher, loop/label control flow, frame return, and fault handling.

use super::compat_degrade::{CompatDegradeRisk, classify_compat_opcode_error, classify_fault_risk};
use super::{
    FiberKind, FiberWait, LoopFrame, Program, ProgramId, ProgramLibrary, TickReport, Vm, VmError,
    VmSubsystems, decode_write_numeric_compat_logged, write_numeric_with_scene,
};
use crate::arithmetic::{ArithmeticError, DatabaseAddress, WolfInteger, decode_string_address};
use crate::host::{
    Diagnostic, DiagnosticSeverity, ExecutionMode, InputPolicy, InputState, push_diagnostic_dedup,
};
use crate::scene::MapScene;
use crate::world::{DatabaseValue, VarContext, WorldState};
use std::collections::BTreeMap;
use wolf_data::{RawCommand, WolfString};

/// Tick-latched `125` simulated inputs and message cancel-suppression flag.
#[derive(Clone, Copy)]
pub(super) struct TickInputLatch {
    pub(super) simulated_buttons: u8,
    pub(super) simulated_keys: [u64; 4],
    pub(super) simulated_mouse_buttons: u8,
    pub(super) simulated_mouse_pos: Option<[i32; 2]>,
    pub(super) simulated_mouse_wheel: Option<i16>,
    pub(super) suppress_cancel_poll: bool,
}

/// Mutable execution context shared across all opcode handlers in a single VM tick.
pub(super) struct StepContext<'a, 'b> {
    pub(super) world: &'a mut WorldState,
    pub(super) input: &'a InputState,
    pub(super) latch: TickInputLatch,
    pub(super) subs: &'a mut VmSubsystems<'b>,
    pub(super) report: &'a mut TickReport,
}

/// Immutable per-instruction execution frame resolved at the top of `step_fiber`.
pub(super) struct StepFrame<'a> {
    pub(super) fiber_idx: usize,
    pub(super) prog_id: &'a ProgramId,
    pub(super) program: &'a Program,
    pub(super) pc: usize,
    pub(super) cmd: &'a RawCommand,
    pub(super) ctx: VarContext,
    pub(super) tick_policy: InputPolicy,
}

impl Vm {
    pub(super) fn step_fiber(
        &mut self,
        fiber_idx: usize,
        library: &ProgramLibrary,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let mut tick_policy = self.input_policy;
        tick_policy.simulated_buttons = step.latch.simulated_buttons;
        tick_policy.simulated_keys = step.latch.simulated_keys;
        tick_policy.simulated_mouse_buttons = step.latch.simulated_mouse_buttons;
        tick_policy.simulated_mouse_pos = step.latch.simulated_mouse_pos;
        tick_policy.simulated_mouse_wheel = step.latch.simulated_mouse_wheel;
        let Some(top_frame) = self.fibers[fiber_idx].stack.last() else {
            self.fibers[fiber_idx].wait = FiberWait::Done;
            return Ok(());
        };
        let prog_id = top_frame.program.clone();
        let pc = top_frame.pc;
        let ctx = top_frame.ctx;

        let program = library
            .get(&prog_id)
            .ok_or_else(|| VmError::MissingProgram(prog_id.clone()))?;

        if pc >= program.commands.len() {
            return self.finish_current_frame(
                fiber_idx,
                step.world,
                step.subs.scene.as_deref_mut(),
            );
        }

        if !program.index.structural_errors.is_empty()
            && let Some(err_msg) = program.index.structural_errors.get(&pc)
        {
            return self.handle_fault(
                fiber_idx,
                "STRUCTURAL_BLOCK_ERROR",
                err_msg.clone(),
                format!("{prog_id:?}@{pc}"),
                step.report,
            );
        }

        let cmd = &program.commands[pc];
        if cmd.opcode != 102 {
            self.fibers[fiber_idx].attached_message = None;
        }
        let frame = StepFrame {
            fiber_idx,
            prog_id: &prog_id,
            program,
            pc,
            cmd,
            ctx,
            tick_policy,
        };
        step.world.current_exec_location = Some(match &prog_id {
            ProgramId::MapPage {
                map_id,
                event_id,
                page_index,
            } => crate::world::ExecLocation::MapPage {
                map_id: *map_id,
                event_id: *event_id,
                page_index: *page_index,
                pc,
            },
            ProgramId::Common(common_id) => crate::world::ExecLocation::Common {
                common_id: *common_id,
                pc,
            },
            ProgramId::Named(name) => crate::world::ExecLocation::Named {
                name: name.clone(),
                pc,
            },
        });

        match self.dispatch_opcode(&frame, library, step) {
            Ok(()) => Ok(()),
            Err(err) if self.config.execution_mode == ExecutionMode::Compat => {
                let Some(deg) = classify_compat_opcode_error(cmd.opcode, &err) else {
                    return Err(err);
                };
                self.compat_counts.record(deg.risk);
                if deg.risk == CompatDegradeRisk::LogicHazard {
                    self.record_stuck_event(
                        "compat_logic_hazard",
                        &prog_id,
                        pc,
                        format!("code={} {}", deg.code, deg.message),
                    );
                }
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        deg.code,
                        deg.message,
                        Some(format!("{prog_id:?}@{pc}")),
                    ),
                );
                if let Some(call_frame) = self.fibers[fiber_idx].stack.last_mut()
                    && call_frame.program == prog_id
                    && call_frame.pc == pc
                {
                    call_frame.pc = pc + 1;
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn dispatch_opcode(
        &mut self,
        frame: &StepFrame<'_>,
        library: &ProgramLibrary,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let StepFrame {
            fiber_idx,
            prog_id,
            program,
            pc,
            cmd,
            ctx,
            ..
        } = *frame;

        match cmd.opcode {
            // Static no-ops (0=blank, 99=checkpoint, 103=comment,
            // 141=ObsoleteVoice1x, 212=label, 499=branch end, 10001=editor folder comment)
            0 | 99 | 103 | 141 | 212 | 499 | 10001 => {
                self.set_frame_pc(fiber_idx, pc + 1);
            }
            // Branch case markers: falling into a sibling marker exits the enclosing block
            401 | 402 | 420 | 421 => {
                let exit = program
                    .index
                    .marker_exit
                    .get(&pc)
                    .copied()
                    .unwrap_or(pc + 1);
                self.set_frame_pc(fiber_idx, exit);
            }
            101 => self.exec_message_101(frame, step)?,
            102 => self.exec_choice_102(frame, step)?,
            104 => self.exec_force_stop_choice_104(frame),
            105 => self.exec_force_stop_message_105(frame),
            106 => self.exec_debug_message_106(frame, step)?,
            107 => {
                let _ = step.world.systems.set_string(54, String::new());
                self.set_frame_pc(fiber_idx, pc + 1);
            }
            111 => {
                let next_pc = self.eval_numeric_branch_111(frame, step)?;
                self.set_frame_pc(fiber_idx, next_pc);
            }
            112 => {
                let next_pc = self.eval_string_branch_112(frame, step)?;
                self.set_frame_pc(fiber_idx, next_pc);
            }
            121 => {
                self.exec_compute_121(cmd, step.world, step.subs.scene.as_deref_mut(), ctx)?;
                self.set_frame_pc(fiber_idx, pc + 1);
            }
            122 => self.exec_string_122(frame, step)?,
            123 => self.exec_input_123(frame, step)?,
            124 => {
                self.exec_query_124(frame, step)?;
                if matches!(self.fibers[fiber_idx].wait, FiberWait::Ready) {
                    self.set_frame_pc(fiber_idx, pc + 1);
                }
            }
            125 => self.exec_simulate_input_125(frame, step)?,
            126 => self.exec_input_policy_126(frame, step)?,
            130 => self.exec_transfer_130(frame, step)?,
            140 => self.exec_sound_140(frame, step)?,
            150 | 151 | 160..=162 | 290 => self.exec_picture_opcodes(frame, step)?,
            170 => self.exec_loop_170(frame)?,
            179 => self.exec_loop_179(frame, step)?,
            498 => self.exec_loop_end_498(frame),
            171 => self.exec_break_171(frame),
            176 => self.exec_continue_176(frame),
            172 => {
                self.finish_current_frame(fiber_idx, step.world, step.subs.scene.as_deref_mut())?;
            }
            173 => self.exec_erase_event_173(frame, step)?,
            174 => self.exec_return_to_title_174(frame),
            175 => {
                self.exit_requested = true;
                self.fibers[fiber_idx].wait = FiberWait::Done;
            }
            177 | 178 => {
                self.non_pic_paused = cmd.opcode == 177;
                self.set_frame_pc(fiber_idx, pc + 1);
            }
            180 => self.exec_wait_ticks_180(frame, step)?,
            201 => self.exec_move_route_201(frame, step)?,
            202 => self.exec_wait_move_202(frame, step),
            210 | 300 => self.exec_call_210_300(frame, library, step)?,
            211 => self.exec_reserve_event_211(frame, library, step)?,
            213 => self.exec_jump_label_213(frame, step)?,
            220 => self.exec_save_220(frame, step)?,
            221 => self.exec_read_save_221(frame, step)?,
            222 => self.exec_write_save_222(frame, step)?,
            230 | 231 => {
                self.allow_move_during_event = cmd.opcode == 230;
                self.set_frame_pc(fiber_idx, pc + 1);
            }
            240..=242 => self.exec_map_chip_240_242(frame, step)?,
            250..=252 | 255..=257 => self.exec_database_and_xy_opcodes(frame, step)?,
            270 => self.exec_party_270(frame, step)?,
            280 => self.exec_map_effect_280(frame, step)?,
            281 => self.exec_camera_281(frame, step)?,
            260 => self.exec_download_260(frame, step)?,
            1000 => self.exec_pro_feature_1000(frame, step)?,
            1002 => self.exec_force_abort_main_1002(frame),
            // Optional external / Pro / system-menu extension opcodes
            4 | 1001 => {
                self.handle_fault(
                    fiber_idx,
                    "OPTIONAL_EXTERNAL_OPCODE",
                    format!("optional external/extension opcode {} skipped", cmd.opcode),
                    format!("{prog_id:?}@{pc}"),
                    step.report,
                )?;
            }
            // Unrecognized opcode: Strict faults, Compat records warning Diagnostic and skips
            other => {
                self.handle_fault(
                    fiber_idx,
                    "UNSUPPORTED_OPCODE",
                    format!("unsupported WOLF opcode {other}"),
                    format!("{prog_id:?}@{pc}"),
                    step.report,
                )?;
            }
        }

        Ok(())
    }

    /// `170`: Infinite loop.
    fn exec_loop_170(&mut self, frame: &StepFrame<'_>) -> Result<(), VmError> {
        let Some(call_frame) = self.fibers[frame.fiber_idx].stack.last_mut() else {
            return Ok(());
        };
        if call_frame.loops.len() >= self.config.max_loop_depth {
            return Err(VmError::LoopDepthExceeded(self.config.max_loop_depth));
        }
        call_frame.loops.push(LoopFrame {
            start_pc: frame.pc,
            remaining: 2_000_000_001,
            entered_by_label: false,
        });
        call_frame.pc = frame.pc + 1;
        Ok(())
    }

    /// `179`: Counted loop.
    fn exec_loop_179(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let raw_count = frame.cmd.args.first().copied().unwrap_or(0);
        let count = step.world.resolve_operand(raw_count, frame.ctx)?;
        let exit_pc = frame
            .program
            .index
            .block_end
            .get(&frame.pc)
            .map_or(frame.pc + 1, |&end| end + 1);
        let Some(call_frame) = self.fibers[frame.fiber_idx].stack.last_mut() else {
            return Ok(());
        };
        if count <= 0 {
            call_frame.pc = exit_pc;
        } else {
            if call_frame.loops.len() >= self.config.max_loop_depth {
                return Err(VmError::LoopDepthExceeded(self.config.max_loop_depth));
            }
            call_frame.loops.push(LoopFrame {
                start_pc: frame.pc,
                remaining: i64::from(count),
                entered_by_label: false,
            });
            call_frame.pc = frame.pc + 1;
        }
        Ok(())
    }

    /// `498`: Loop end.
    fn exec_loop_end_498(&mut self, frame: &StepFrame<'_>) {
        let start_pc = frame
            .program
            .index
            .loop_start
            .get(&frame.pc)
            .copied()
            .unwrap_or(0);
        let Some(call_frame) = self.fibers[frame.fiber_idx].stack.last_mut() else {
            return;
        };
        if let Some(pos) = call_frame
            .loops
            .iter()
            .rposition(|l| l.start_pc == start_pc)
        {
            call_frame.loops.truncate(pos + 1);
            if let Some(top) = call_frame.loops.last_mut() {
                top.remaining -= 1;
                if top.remaining > 0 {
                    call_frame.pc = start_pc + 1;
                } else {
                    call_frame.loops.pop();
                    call_frame.pc = frame.pc + 1;
                }
            }
        } else {
            call_frame.pc = frame.pc + 1;
        }
    }

    /// `171`: Break loop (`GamePro.exe 0xa2cf50 -> 0xa2ce90`: clean PC+1 no-op when outside loop).
    fn exec_break_171(&mut self, frame: &StepFrame<'_>) {
        let Some(&start_pc) = frame.program.index.enclosing_loop.get(&frame.pc) else {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return;
        };
        let Some(&end_pc) = frame.program.index.block_end.get(&start_pc) else {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return;
        };
        let exit_pc = end_pc + 1;
        if let Some(call_frame) = self.fibers[frame.fiber_idx].stack.last_mut() {
            if let Some(pos) = call_frame
                .loops
                .iter()
                .rposition(|l| l.start_pc == start_pc)
            {
                call_frame.loops.truncate(pos);
            }
            call_frame.pc = exit_pc;
        }
    }

    /// `176`: Continue loop (jump to matching `498`; `GamePro.exe 0xa2cf60 -> 0xa2cdf0`: clean
    /// PC+1 no-op when outside loop).
    fn exec_continue_176(&mut self, frame: &StepFrame<'_>) {
        let Some(&start_pc) = frame.program.index.enclosing_loop.get(&frame.pc) else {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return;
        };
        let Some(&end_pc) = frame.program.index.block_end.get(&start_pc) else {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return;
        };
        self.set_frame_pc(frame.fiber_idx, end_pc);
    }

    /// `174`: Return to Title.
    fn exec_return_to_title_174(&mut self, frame: &StepFrame<'_>) {
        self.record_stuck_event(
            "op174_return_to_title",
            frame.prog_id,
            frame.pc,
            "ReturnToTitle requested".into(),
        );
        self.return_to_title_requested = true;
        self.fibers[frame.fiber_idx].wait = FiberWait::Done;
    }

    /// `180`: Wait ticks.
    fn exec_wait_ticks_180(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let raw_ticks = frame.cmd.args.first().copied().unwrap_or(0);
        let ticks = step.world.resolve_operand_mut(raw_ticks, frame.ctx)?;
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if ticks > 0 {
            self.fibers[frame.fiber_idx].wait = FiberWait::Ticks(ticks);
        }
        Ok(())
    }

    /// `211`: Reserve common event or map event.
    ///
    /// Native WOLF (`Game.exe` `sub_461F40` / `dword_A8CC08`, `GamePro.exe` `sub_6EBC70` /
    /// `dword_1048634`) stores a **single scalar slot** for the reserved common event (each
    /// `op=211` overwrites the slot rather than pushing onto an unbounded queue) and a per-event
    /// boolean flag (`sub_4804D0` / `sub_6D6FA0`) for map events. Overwriting/deduplicating here
    /// prevents parallel events (e.g. `HP <= 0` status monitors during a multi-second defeat
    /// cutscene) from piling up hundreds of duplicate reservations that later starve player input
    /// one tick at a time after returning to free control.
    fn exec_reserve_event_211(
        &mut self,
        frame: &StepFrame<'_>,
        library: &ProgramLibrary,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let raw_target = frame.cmd.args.first().copied().unwrap_or(0);
        let target = step.world.resolve_operand(raw_target, frame.ctx)?;
        if target >= 600_000 {
            if let Some(cur_common) = frame.ctx.common_event {
                let mut rel = (i64::from(cur_common) + i64::from(target) - 600_100).max(0);
                if let Some(max_id) = library.commons().map(|m| i64::from(m.id)).max() {
                    rel = rel.min(max_id);
                }
                self.reserved_commons.clear();
                self.reserved_commons.push_back(rel as u32);
            }
        } else if target >= 500_000 {
            self.reserved_commons.clear();
            self.reserved_commons.push_back((target - 500_000) as u32);
        } else if target >= 0 {
            let map_ev = target as u32;
            if !self.reserved_map_events.contains(&map_ev) {
                self.reserved_map_events.push_back(map_ev);
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `213`: Jump to label (static O(1) or runtime variable-expanded ascending scan per A1E230).
    fn exec_jump_label_213(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let raw_target = frame.cmd.strings.first().map_or("", WolfString::as_str);
        let target_name = step.world.expand_text(raw_target, frame.ctx)?;
        let target_pc = if !frame.program.index.has_dynamic_labels {
            frame.program.index.static_labels.get(&target_name).copied()
        } else {
            let mut matched = None;
            for &label_pc in &frame.program.index.all_labels {
                let candidate_raw = frame.program.commands[label_pc]
                    .strings
                    .first()
                    .map_or("", WolfString::as_str);
                let candidate = step.world.expand_text(candidate_raw, frame.ctx)?;
                if candidate == target_name {
                    matched = Some(label_pc);
                    break;
                }
            }
            matched
        };
        let Some(dest_pc) = target_pc else {
            return self.handle_fault(
                frame.fiber_idx,
                "UNRESOLVED_LABEL",
                format!("label {target_name:?} not found in {:?}", frame.prog_id),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            );
        };
        // Rebuild loop stack across cross-loop label jumps
        let src_loops = frame.program.index.enclosing_loops(frame.pc);
        let dst_loops = frame.program.index.enclosing_loops(dest_pc);
        if let Some(call_frame) = self.fibers[frame.fiber_idx].stack.last_mut() {
            if src_loops != dst_loops {
                let existing: BTreeMap<usize, LoopFrame> =
                    call_frame.loops.iter().map(|l| (l.start_pc, *l)).collect();
                let mut rebuilt = Vec::with_capacity(dst_loops.len());
                for (start, op) in dst_loops {
                    if let Some(prev) = existing.get(&start) {
                        rebuilt.push(*prev);
                    } else {
                        rebuilt.push(LoopFrame {
                            start_pc: start,
                            remaining: if op == 170 { 2_000_000_000 } else { 0 },
                            entered_by_label: true,
                        });
                    }
                }
                call_frame.loops = rebuilt;
            }
            call_frame.pc = dest_pc + 1;
        }
        Ok(())
    }

    pub(super) fn finish_current_frame(
        &mut self,
        fiber_idx: usize,
        world: &mut WorldState,
        scene: Option<&mut MapScene>,
    ) -> Result<(), VmError> {
        let Some(popped) = self.fibers[fiber_idx].stack.pop() else {
            self.fibers[fiber_idx].wait = FiberWait::Done;
            return Ok(());
        };
        if let (Some(dst_raw), Some(ret_var)) = (popped.output_dst, popped.return_var)
            && dst_raw != 0
            && ret_var >= 0
            && let Some(caller) = self.fibers[fiber_idx].stack.last()
        {
            let caller_ctx = caller.ctx;
            // Native `CommonTail.return_var` stores a `0..=99` cself slot index (`-1` = none;
            // `5..=9` = string `cself[5..=9]`, others = numeric `cself[slot]`). Also accept
            // full encoded addresses (`>= 1_000_000`) when supplied directly.
            let encoded_ret = if (0..=99).contains(&ret_var) {
                1_600_000 + ret_var
            } else {
                ret_var
            };
            if let Ok(ret_str_addr) = decode_string_address(encoded_ret, popped.ctx.common_event) {
                let ret_translated = world.is_string_var_translated(ret_str_addr);
                let text = world.read_string_with_ctx(ret_str_addr, popped.ctx)?;
                if let Some(db_dst) = DatabaseAddress::decode(dst_raw) {
                    let target = match world.databases.value_before_mutable_write(db_dst)? {
                        DatabaseValue::Text(_) => DatabaseValue::Text(text),
                        DatabaseValue::Number(_) => {
                            DatabaseValue::Number(WolfInteger::parse_native_integer(&text)?)
                        }
                    };
                    world.databases.write_mutable(db_dst, target)?;
                } else {
                    match decode_string_address(dst_raw, caller_ctx.common_event) {
                        Ok(dst_str_addr) => {
                            world.write_string_with_ctx(dst_str_addr, text, caller_ctx)?;
                            if ret_translated {
                                world.mark_string_var_translated(dst_str_addr);
                            }
                        }
                        Err(ArithmeticError::MissingCommonContext(_))
                            if self.config.execution_mode == ExecutionMode::Compat => {}
                        Err(_) => {
                            if let Some(dst_num) = decode_write_numeric_compat_logged(
                                dst_raw,
                                caller_ctx,
                                self.config.execution_mode,
                                world,
                            )? {
                                let parsed = WolfInteger::parse_native_integer(&text)?;
                                write_numeric_with_scene(
                                    world, scene, dst_num, parsed, caller_ctx,
                                )?;
                            }
                        }
                    }
                }
            } else {
                let val = world.resolve_operand(encoded_ret, popped.ctx)?;
                match decode_string_address(dst_raw, caller_ctx.common_event) {
                    Ok(dst_str_addr) => {
                        world.write_string_with_ctx(dst_str_addr, val.to_string(), caller_ctx)?;
                    }
                    Err(ArithmeticError::MissingCommonContext(_))
                        if self.config.execution_mode == ExecutionMode::Compat => {}
                    Err(_) => {
                        if let Some(dst_num) = decode_write_numeric_compat_logged(
                            dst_raw,
                            caller_ctx,
                            self.config.execution_mode,
                            world,
                        )? {
                            write_numeric_with_scene(world, scene, dst_num, val, caller_ctx)?;
                        }
                    }
                }
            }
        }
        if self.fibers[fiber_idx].stack.is_empty() {
            self.fibers[fiber_idx].wait = FiberWait::Done;
        }
        Ok(())
    }

    /// `1002`: Force-abort active `Main` event (`GamePro.exe` `sub_6F5090` -> `sub_6DE280`
    /// `0x6de426..0x6de679`, WOLF Pro `イベント強制終了`).
    ///
    /// Unwinds the `Main` fiber's entire call stack, dismisses any message/choice/text/move/timer
    /// wait owned by `Main`, and marks it `FiberWait::Done` so Auto-run recovery events (e.g.
    /// `戦令姫レイシアと失落の要塞` CE#600 -> CE#601 skip resume) can immediately schedule.
    fn exec_force_abort_main_1002(&mut self, frame: &StepFrame<'_>) {
        let mut cleared_text_input = false;
        let mut cleared_choice = false;
        for fiber in &mut self.fibers {
            if fiber.kind == FiberKind::Main && !matches!(fiber.wait, FiberWait::Done) {
                if matches!(fiber.wait, FiberWait::TextInput { .. }) {
                    cleared_text_input = true;
                }
                if matches!(fiber.wait, FiberWait::Choice(_)) {
                    cleared_choice = true;
                }
                fiber.stack.clear();
                fiber.attached_message = None;
                fiber.wait = FiberWait::Done;
            }
        }
        if cleared_text_input {
            self.pending_text_input_submission = None;
            self.pending_typed_text.clear();
        }
        if cleared_choice {
            self.choice_row_rects.clear();
        }
        if self.fibers[frame.fiber_idx].kind != FiberKind::Main {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        }
    }

    pub(super) fn handle_fault(
        &mut self,
        fiber_idx: usize,
        code: &str,
        message: String,
        source_context: String,
        report: &mut TickReport,
    ) -> Result<(), VmError> {
        match self.config.execution_mode {
            ExecutionMode::Strict => {
                push_diagnostic_dedup(
                    &mut report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Error,
                        code,
                        message.clone(),
                        Some(source_context.clone()),
                    ),
                );
                self.fibers[fiber_idx].wait = FiberWait::Fault(message.clone());
                Err(VmError::StrictFault {
                    code: code.to_owned(),
                    message,
                    source_context: Some(source_context),
                })
            }
            ExecutionMode::Compat => {
                let risk = classify_fault_risk(code);
                self.compat_counts.record(risk);
                if risk == CompatDegradeRisk::LogicHazard
                    && let Some(top) = self.fibers[fiber_idx].stack.last()
                {
                    let prog_id = top.program.clone();
                    let pc = top.pc;
                    self.record_stuck_event(
                        "compat_logic_hazard",
                        &prog_id,
                        pc,
                        format!("code={code} {message}"),
                    );
                }
                push_diagnostic_dedup(
                    &mut report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        code,
                        message,
                        Some(source_context),
                    ),
                );
                if let Some(frame) = self.fibers[fiber_idx].stack.last_mut() {
                    frame.pc += 1;
                }
                Ok(())
            }
        }
    }
}
