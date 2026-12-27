//! Conditional branches (`111`/`112`), numeric compute (`121`), and event calls (`210`/`300`).

use super::step::{StepContext, StepFrame};
use super::{
    CallFrame, ProgramId, ProgramLibrary, Vm, VmError, decode_write_numeric_compat_logged,
    write_numeric_with_scene,
};
use crate::arithmetic::{
    ArithmeticError, BinaryOp, DatabaseAddress, StringVarAddress, UpdateOp, VarAddress,
    WolfInteger, WolfRng, decode_address, decode_string_address, is_unmapped_numeric_address,
};
use crate::host::{Diagnostic, DiagnosticSeverity, ExecutionMode, push_diagnostic_dedup};
use crate::scene::MapScene;
use crate::world::{VarContext, WorldState};
use wolf_data::{RawCommand, WolfString};

enum CommonCallTarget {
    ByResolved210(i32),
    ByName300,
}

#[derive(Clone, Copy)]
struct Compute121Ops {
    binary_op: BinaryOp,
    update_op: UpdateOp,
    clamp_999999: bool,
    real_mode: bool,
    literal_lhs: bool,
    literal_rhs: bool,
    indirect_dst: bool,
    indirect_lhs: bool,
    indirect_rhs: bool,
    ranged: bool,
}

impl Vm {
    fn resolve_111_clause_count(
        &self,
        cmd: &RawCommand,
        program_id: &ProgramId,
        pc: usize,
        step: &mut StepContext<'_, '_>,
    ) -> Result<Option<usize>, VmError> {
        let count = (cmd.args.first().copied().unwrap_or(0) & 15) as usize;
        let invalid_msg = || {
            format!(
                "invalid 111 condition count {count} / args {}",
                cmd.args.len()
            )
        };
        if !(1..=4).contains(&count) {
            if self.config.execution_mode == ExecutionMode::Compat {
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "INVALID_111",
                        invalid_msg(),
                        Some(format!("{program_id:?}@{pc}")),
                    ),
                );
                return Ok(None);
            }
            return Err(VmError::StrictFault {
                code: "INVALID_111".into(),
                message: invalid_msg(),
                source_context: Some(format!("{program_id:?}@{pc}")),
            });
        }
        if cmd.args.len() < 1 + count * 3 {
            let available = cmd.args.len().saturating_sub(1) / 3;
            if self.config.execution_mode == ExecutionMode::Compat && available >= 1 {
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "SHORT_111_CLAUSES",
                        format!(
                            "111 declares {count} clauses but only {available} fit in {} args; evaluating available clauses",
                            cmd.args.len()
                        ),
                        Some(format!("{program_id:?}@{pc}")),
                    ),
                );
                return Ok(Some(available));
            }
            if self.config.execution_mode == ExecutionMode::Compat {
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "INVALID_111",
                        invalid_msg(),
                        Some(format!("{program_id:?}@{pc}")),
                    ),
                );
                return Ok(None);
            }
            return Err(VmError::StrictFault {
                code: "INVALID_111".into(),
                message: invalid_msg(),
                source_context: Some(format!("{program_id:?}@{pc}")),
            });
        }
        Ok(Some(count))
    }

    pub(super) fn eval_numeric_branch_111(
        &self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<usize, VmError> {
        let cmd = frame.cmd;
        let pc = frame.pc;
        let program = frame.program;
        let exit_pc = program
            .index
            .block_end
            .get(&pc)
            .map_or(pc + 1, |&end| end + 1);
        let markers = program
            .index
            .block_markers
            .get(&pc)
            .map_or(&[][..], Vec::as_slice);
        let default_target = markers
            .iter()
            .copied()
            .find(|&m| program.commands[m].opcode == 420)
            .map_or(exit_pc, |m| m + 1);
        let Some(effective_count) = self.resolve_111_clause_count(cmd, &program.id, pc, step)?
        else {
            return Ok(default_target);
        };
        for n in 0..effective_count {
            let raw_lhs = cmd.args[1 + n * 3];
            let raw_rhs = cmd.args[2 + n * 3];
            let flags = cmd.args[3 + n * 3];
            if self.config.execution_mode == ExecutionMode::Compat
                && is_unmapped_numeric_address(raw_lhs)
            {
                let bank = raw_lhs / 1_000_000;
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "UNMAPPED_NUMERIC_ADDRESS",
                        format!(
                            "unmapped WOLF numeric address bank {bank}M (read) ignored in compat mode"
                        ),
                        None,
                    ),
                );
            }
            let lhs = step.world.resolve_operand_mut(raw_lhs, frame.ctx)?;
            let rhs = if (flags & 0x10) != 0 {
                raw_rhs
            } else {
                if self.config.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(raw_rhs)
                {
                    let bank = raw_rhs / 1_000_000;
                    push_diagnostic_dedup(
                        &mut step.report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "UNMAPPED_NUMERIC_ADDRESS",
                            format!(
                                "unmapped WOLF numeric address bank {bank}M (read) ignored in compat mode"
                            ),
                            None,
                        ),
                    );
                }
                step.world.resolve_operand_mut(raw_rhs, frame.ctx)?
            };
            let op = flags & 15;
            let matched = match op {
                0 => lhs > rhs,
                1 => lhs >= rhs,
                2 => lhs == rhs,
                3 => lhs <= rhs,
                4 => lhs < rhs,
                5 => lhs != rhs,
                6 => (lhs & rhs) == rhs,
                other => {
                    let msg = format!("unsupported 111 numeric branch operator {other}");
                    if self.config.execution_mode == ExecutionMode::Strict {
                        return Err(VmError::StrictFault {
                            code: "UNSUPPORTED_111_OPERATOR".into(),
                            message: msg,
                            source_context: Some(format!("{:?}@{pc}", program.id)),
                        });
                    }
                    push_diagnostic_dedup(
                        &mut step.report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "UNSUPPORTED_111_OPERATOR",
                            msg,
                            Some(format!("{:?}@{pc}", program.id)),
                        ),
                    );
                    false
                }
            };
            if matched {
                let target = markers
                    .iter()
                    .copied()
                    .find(|&m| {
                        program.commands[m].opcode == 401
                            && program.commands[m].args.first() == Some(&(n as i32 + 1))
                    })
                    .map_or(exit_pc, |m| m + 1);
                return Ok(target);
            }
        }
        let default_target = markers
            .iter()
            .copied()
            .find(|&m| program.commands[m].opcode == 420)
            .map_or(exit_pc, |m| m + 1);
        Ok(default_target)
    }

    pub(super) fn eval_string_branch_112(
        &self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<usize, VmError> {
        let cmd = frame.cmd;
        let pc = frame.pc;
        let program = frame.program;
        let count = (cmd.args.first().copied().unwrap_or(0) & 15) as usize;
        let exit_pc = program
            .index
            .block_end
            .get(&pc)
            .map_or(pc + 1, |&end| end + 1);
        let markers = program
            .index
            .block_markers
            .get(&pc)
            .map_or(&[][..], Vec::as_slice);
        let default_target = markers
            .iter()
            .copied()
            .find(|&m| program.commands[m].opcode == 420)
            .map_or(exit_pc, |m| m + 1);
        if !(1..=4).contains(&count) || cmd.args.len() < 1 + count {
            let msg = format!(
                "invalid 112 condition count {count} / args {}",
                cmd.args.len()
            );
            if self.config.execution_mode == ExecutionMode::Compat {
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "INVALID_112",
                        msg,
                        Some(format!("{:?}@{pc}", program.id)),
                    ),
                );
                return Ok(default_target);
            }
            return Err(VmError::StrictFault {
                code: "INVALID_112".into(),
                message: msg,
                source_context: Some(format!("{:?}@{pc}", program.id)),
            });
        }
        for n in 0..count {
            let packed = cmd.args[1 + n] as u32;
            let op = packed >> 28;
            let rhs_mode = (packed >> 24) & 15;
            let lhs_raw = (packed & 0x00FF_FFFF) as i32;
            // Native GamePro `0x9f8750..0x9f9637`:
            // - LHS is a 24-bit variable address read via `VarBank::GetString` (`0x9d0870`)
            //   WITHOUT re-expanding (string vars are already expanded on `122` mode 0 / `250` read).
            // - RHS (`rhs_mode == 0` literal or `rhs_mode == 1` full 32-bit address including
            //   `UserDB` `1_0xx`, `CDataBase` `1_1xx`, `SysDB` `1_3xx` via `0x9d0870`) ALWAYS
            //   passes through `expand_text` (`0x949060` at `0x9f8e00` & `0x9f8fba`, matching
            //   `wolf-rs` `native_values.rs:914` `A0D541..54D` and `A0D73D..753`).
            let lhs = step.world.read_encoded_as_text_mut(lhs_raw, frame.ctx)?;
            let rhs_raw = match rhs_mode {
                0 => cmd.strings.get(n).map_or("", WolfString::as_str).to_owned(),
                1 => {
                    let Some(&addr_raw) = cmd.args.get(1 + count + n) else {
                        if self.config.execution_mode == ExecutionMode::Compat {
                            push_diagnostic_dedup(
                                &mut step.report.diagnostics,
                                Diagnostic::new(
                                    DiagnosticSeverity::Warning,
                                    "INVALID_112",
                                    "missing 112 string RHS address".to_owned(),
                                    Some(format!("{:?}@{pc}", program.id)),
                                ),
                            );
                            return Ok(default_target);
                        }
                        return Err(VmError::StrictFault {
                            code: "INVALID_112".into(),
                            message: "missing 112 string RHS address".into(),
                            source_context: Some(format!("{:?}@{pc}", program.id)),
                        });
                    };
                    step.world.read_encoded_as_text_mut(addr_raw, frame.ctx)?
                }
                _ => {
                    let msg = format!("unsupported 112 string RHS mode {rhs_mode}");
                    if self.config.execution_mode == ExecutionMode::Compat {
                        push_diagnostic_dedup(
                            &mut step.report.diagnostics,
                            Diagnostic::new(
                                DiagnosticSeverity::Warning,
                                "INVALID_112",
                                msg,
                                Some(format!("{:?}@{pc}", program.id)),
                            ),
                        );
                        return Ok(default_target);
                    }
                    return Err(VmError::StrictFault {
                        code: "INVALID_112".into(),
                        message: msg,
                        source_context: Some(format!("{:?}@{pc}", program.id)),
                    });
                }
            };
            let rhs = step.world.expand_text(&rhs_raw, frame.ctx)?;
            let matched = match op {
                0 => lhs == rhs,
                1 => lhs != rhs,
                // Native WOLF (`GamePro.exe 3.73`): empty needle never matches contains /
                // starts_with / ends_with (and therefore not-contains is true); op==6 uses
                // full-string `std::regex_match`.
                2 => crate::world::wolf_find_substring(&lhs, &rhs).is_some(),
                3 => !rhs.is_empty() && lhs.starts_with(&rhs),
                4 => crate::world::wolf_find_substring(&lhs, &rhs).is_none(),
                5 => !rhs.is_empty() && lhs.ends_with(&rhs),
                6 => crate::world::wolf_regex_matches(&lhs, &rhs),
                other => {
                    let msg = format!("unsupported 112 string branch operator {other}");
                    if self.config.execution_mode == ExecutionMode::Strict {
                        return Err(VmError::StrictFault {
                            code: "UNSUPPORTED_112_OPERATOR".into(),
                            message: msg,
                            source_context: Some(format!("{:?}@{pc}", program.id)),
                        });
                    }
                    push_diagnostic_dedup(
                        &mut step.report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "UNSUPPORTED_112_OPERATOR",
                            msg,
                            Some(format!("{:?}@{pc}", program.id)),
                        ),
                    );
                    false
                }
            };
            if matched {
                let target = markers
                    .iter()
                    .copied()
                    .find(|&m| {
                        program.commands[m].opcode == 401
                            && program.commands[m].args.first() == Some(&(n as i32 + 1))
                    })
                    .map_or(exit_pc, |m| m + 1);
                return Ok(target);
            }
        }
        let default_target = markers
            .iter()
            .copied()
            .find(|&m| program.commands[m].opcode == 420)
            .map_or(exit_pc, |m| m + 1);
        Ok(default_target)
    }

    pub(super) fn exec_compute_121(
        &self,
        cmd: &RawCommand,
        world: &mut WorldState,
        mut scene: Option<&mut MapScene>,
        ctx: VarContext,
    ) -> Result<(), VmError> {
        if !matches!(cmd.args.len(), 4 | 5 | 7) {
            return Err(VmError::StrictFault {
                code: "INVALID_121".into(),
                message: format!("121 expected 4, 5, or 7 args, got {}", cmd.args.len()),
                source_context: None,
            });
        }
        let ops = decode_compute_121_ops(cmd.args[3], cmd.args.len())?;
        let exec_mode = self.config.execution_mode;

        // 7-arg dynamic database destination (`args[0]` = DB bank base, `args[4..=6]` = type/row/field).
        if cmd.args.len() == 7 {
            let db_base = DatabaseAddress::decode(cmd.args[0])
                .ok_or(ArithmeticError::InvalidAddress(cmd.args[0]))?;
            let type_id = world.resolve_operand(cmd.args[4], ctx)?;
            let row = world.resolve_operand(cmd.args[5], ctx)?;
            let field = world.resolve_operand(cmd.args[6], ctx)?;
            if type_id < 0 || row < 0 || field < 0 {
                return Ok(());
            }
            let dst = VarAddress::Database(DatabaseAddress {
                kind: db_base.kind,
                type_id: type_id as usize,
                row: row as usize,
                field: field as usize,
            });
            let lhs = eval_compute_121_side(
                world,
                cmd.args[1],
                ops.literal_lhs,
                ops.indirect_lhs,
                ctx,
                exec_mode,
            )?;
            let rhs = eval_compute_121_side(
                world,
                cmd.args[2],
                ops.literal_rhs,
                ops.indirect_rhs,
                ctx,
                exec_mode,
            )?;
            let old = world.read_number(dst, ctx).unwrap_or(0);
            let final_val = apply_compute_121_update(old, lhs, rhs, ops, &mut world.rng)?;
            world.write_number(dst, final_val, ctx)?;
            return Ok(());
        }

        if ops.indirect_dst {
            let ptr = world.resolve_operand_mut(cmd.args[0], ctx)?;
            let Some(dst) = decode_write_numeric_compat_logged(ptr, ctx, exec_mode, world)? else {
                return Ok(());
            };
            let lhs = eval_compute_121_side(
                world,
                cmd.args[1],
                ops.literal_lhs,
                ops.indirect_lhs,
                ctx,
                exec_mode,
            )?;
            let rhs = eval_compute_121_side(
                world,
                cmd.args[2],
                ops.literal_rhs,
                ops.indirect_rhs,
                ctx,
                exec_mode,
            )?;
            let old = world.read_number(dst, ctx)?;
            let final_val = apply_compute_121_update(old, lhs, rhs, ops, &mut world.rng)?;
            write_numeric_with_scene(world, scene.as_deref_mut(), dst, final_val, ctx)?;
            return Ok(());
        }

        let range_max = if ops.ranged {
            let m = cmd.args.get(4).copied().unwrap_or(0).max(0);
            if m >= 10_000 {
                return Err(VmError::StrictFault {
                    code: "INVALID_121".into(),
                    message: format!("121 range {m} exceeds 10_000 limit"),
                    source_context: None,
                });
            }
            m
        } else {
            0
        };

        // A101C4 re-evaluates lhs/rhs per iteration; A0EF75 skips string addresses when range > 0.
        for offset in 0..=range_max {
            let raw_dst = cmd.args[0]
                .checked_add(offset)
                .ok_or(ArithmeticError::InvalidAddress(cmd.args[0]))?;
            if range_max > 0 && decode_string_address(raw_dst, ctx.common_event).is_ok() {
                continue;
            }
            let Some(dst) = decode_write_numeric_compat_logged(raw_dst, ctx, exec_mode, world)?
            else {
                continue;
            };
            let lhs = eval_compute_121_side(
                world,
                cmd.args[1],
                ops.literal_lhs,
                ops.indirect_lhs,
                ctx,
                exec_mode,
            )?;
            let rhs = eval_compute_121_side(
                world,
                cmd.args[2],
                ops.literal_rhs,
                ops.indirect_rhs,
                ctx,
                exec_mode,
            )?;
            let old = world.read_number(dst, ctx)?;
            let final_val = apply_compute_121_update(old, lhs, rhs, ops, &mut world.rng)?;
            write_numeric_with_scene(world, scene.as_deref_mut(), dst, final_val, ctx)?;
        }
        Ok(())
    }

    /// `210` / `300`: Synchronous common-event or map-event-page call (`イベントの挿入`).
    pub(super) fn exec_call_210_300(
        &mut self,
        frame: &StepFrame<'_>,
        library: &ProgramLibrary,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        match self.exec_common_call(frame, library, step.world, step.subs.scene.as_deref()) {
            Ok(()) => Ok(()),
            Err(VmError::MissingCommonEvent(target)) => self.handle_fault(
                frame.fiber_idx,
                "MISSING_COMMON_EVENT",
                format!(
                    "{} target common event {target:?} not found",
                    frame.cmd.opcode
                ),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            ),
            Err(VmError::MissingProgram(ProgramId::Common(id))) => self.handle_fault(
                frame.fiber_idx,
                "MISSING_COMMON_EVENT",
                format!(
                    "{} target common event {id} program not loaded",
                    frame.cmd.opcode
                ),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            ),
            Err(VmError::MissingProgram(ProgramId::MapPage {
                map_id,
                event_id,
                page_index,
            })) => self.handle_fault(
                frame.fiber_idx,
                "MISSING_MAP_EVENT_PAGE",
                format!(
                    "{} target map {map_id} event {event_id} page {page_index} not found",
                    frame.cmd.opcode
                ),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            ),
            Err(err) => Err(err),
        }
    }

    fn exec_common_call(
        &mut self,
        frame: &StepFrame<'_>,
        library: &ProgramLibrary,
        world: &mut WorldState,
        scene: Option<&MapScene>,
    ) -> Result<(), VmError> {
        if self.fibers[frame.fiber_idx].stack.len() >= self.config.max_call_depth {
            return Err(VmError::CallDepthExceeded(self.config.max_call_depth));
        }
        let [selector, flags, rest @ ..] = frame.cmd.args.as_slice() else {
            return Err(VmError::StrictFault {
                code: "INVALID_CALL".into(),
                message: format!("opcode {} requires selector and flags", frame.cmd.opcode),
                source_context: None,
            });
        };

        // WOLF `210` (`イベントの挿入`, `GamePro.exe` `0x4b6ecb..0x4b6f4a`) dispatches on resolved `selector`:
        // - `< 500_000`: Map Event Page call (`args[0]` = event ID or `-1` ThisEvent,
        //   `args[1]` = 0-based page index or `< 0` for active page on the active map).
        // - `>= 500_000`: Common Event call (`500_000..510_000` absolute, `600_000+` relative).
        let call_target = if frame.cmd.opcode == 210 {
            let resolved = if *selector >= 1_000_000 {
                world.resolve_operand(*selector, frame.ctx)?
            } else {
                *selector
            };
            if resolved < 500_000 {
                return self
                    .exec_map_event_call_210(frame, resolved, *flags, library, world, scene);
            }
            CommonCallTarget::ByResolved210(resolved)
        } else {
            CommonCallTarget::ByName300
        };

        let numeric_count = (*flags & 15) as usize;
        let string_count = ((*flags >> 4) & 15) as usize;
        let literals = ((*flags >> 12) & 31) as u32;
        let has_output = (*flags & 0x100_0000) != 0;
        let var_string_count = (0..string_count)
            .filter(|&i| (literals & (1 << i)) == 0)
            .count();
        let padded_needed = numeric_count + string_count + usize::from(has_output);
        let compact_needed = numeric_count + var_string_count + usize::from(has_output);
        if numeric_count > 5 || string_count > 5 || rest.len() < compact_needed {
            return Err(VmError::StrictFault {
                code: "INVALID_CALL".into(),
                message: format!("invalid common call parameter layout (flags={flags:#x})"),
                source_context: None,
            });
        }
        let compact_layout = rest.len() < padded_needed;

        let common_id = resolve_common_call_id(call_target, frame.cmd, frame.ctx, library, world)?;
        let target_prog = ProgramId::Common(common_id);
        if library.get(&target_prog).is_none() {
            return Err(VmError::MissingProgram(target_prog));
        }
        let return_var = library.common_meta(common_id).and_then(|m| m.return_var);

        bind_common_call_args(
            common_id,
            frame.cmd,
            rest,
            CommonCallArgLayout {
                numeric_count,
                string_count,
                literals,
                compact_layout,
            },
            world,
            frame.ctx,
        )?;

        let output_dst = has_output.then(|| {
            if compact_layout {
                rest[numeric_count + var_string_count]
            } else {
                rest[numeric_count + string_count]
            }
        });
        // Advance caller PC past the call before pushing callee frame.
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        self.fibers[frame.fiber_idx].stack.push(CallFrame {
            program: target_prog,
            pc: 0,
            loops: Vec::new(),
            ctx: VarContext {
                map_id: frame.ctx.map_id,
                event_id: frame.ctx.event_id,
                common_event: Some(common_id),
            },
            output_dst,
            return_var,
        });
        Ok(())
    }

    fn exec_map_event_call_210(
        &mut self,
        frame: &StepFrame<'_>,
        resolved: i32,
        page_arg: i32,
        library: &ProgramLibrary,
        world: &WorldState,
        scene: Option<&MapScene>,
    ) -> Result<(), VmError> {
        let target_event = if resolved == -1 {
            frame.ctx.event_id
        } else if resolved >= 0 {
            Some(resolved as u32)
        } else {
            None
        };
        let map_id = scene
            .map(|s| s.map_id)
            .or(world.active_map_id)
            .or(frame.ctx.map_id);
        let (Some(map_id), Some(event_id)) = (map_id, target_event) else {
            return Err(VmError::MissingCommonEvent(format!("map event {resolved}")));
        };
        let page_val = world.resolve_operand(page_arg, frame.ctx)?;
        let page_index = if page_val < 0 {
            let Some(idx) = scene.and_then(|s| s.active_page(event_id)).map(|(i, _)| i) else {
                return Err(VmError::MissingProgram(ProgramId::MapPage {
                    map_id,
                    event_id,
                    page_index: 0,
                }));
            };
            idx
        } else {
            page_val as usize
        };
        let prog_event_id = scene.map_or(event_id, |s| s.program_event_id_for(event_id));
        let target_prog = ProgramId::MapPage {
            map_id,
            event_id: prog_event_id,
            page_index,
        };
        if library.get(&target_prog).is_none() {
            return Err(VmError::MissingProgram(target_prog));
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        self.fibers[frame.fiber_idx].stack.push(CallFrame {
            program: target_prog,
            pc: 0,
            loops: Vec::new(),
            ctx: VarContext {
                map_id: Some(map_id),
                event_id: Some(event_id),
                common_event: None,
            },
            output_dst: None,
            return_var: None,
        });
        Ok(())
    }
}

fn decode_compute_121_ops(flags: i32, arg_len: usize) -> Result<Compute121Ops, VmError> {
    let update_code = (flags >> 8) & 15;
    let binary_code = (flags >> 12) & 15;
    let binary_op = match (update_code, binary_code) {
        (9, 15) => BinaryOp::Angle,
        (_, 0) => BinaryOp::Add,
        (_, 1) => BinaryOp::Sub,
        (_, 2) => BinaryOp::Mul,
        (_, 3) => BinaryOp::Div,
        (_, 4) => BinaryOp::Rem,
        (_, 5) => BinaryOp::BitAnd,
        (_, 6) => BinaryOp::RandomInclusive,
        (_, 7) => BinaryOp::BitOr,
        (_, 8) => BinaryOp::BitXor,
        (_, 9) => BinaryOp::SignedShift,
        _ => {
            return Err(VmError::StrictFault {
                code: "INVALID_121".into(),
                message: format!("unsupported 121 binary/update ({binary_code}/{update_code})"),
                source_context: None,
            });
        }
    };
    let update_op = match update_code {
        0 | 9 => UpdateOp::Set,
        1 => UpdateOp::Add,
        2 => UpdateOp::Sub,
        3 => UpdateOp::Mul,
        4 => UpdateOp::Div,
        5 => UpdateOp::Rem,
        6 => UpdateOp::Max,
        7 => UpdateOp::Min,
        8 => UpdateOp::Abs,
        10 => UpdateOp::Sine,
        11 => UpdateOp::Cosine,
        12 => UpdateOp::Sqrt,
        _ => {
            return Err(VmError::StrictFault {
                code: "INVALID_121".into(),
                message: format!("unsupported 121 update operator {update_code}"),
                source_context: None,
            });
        }
    };
    Ok(Compute121Ops {
        binary_op,
        update_op,
        clamp_999999: (flags & 0x01) != 0,
        real_mode: (flags & 0x02) != 0,
        literal_lhs: (flags & 0x04) != 0,
        literal_rhs: (flags & 0x08) != 0,
        indirect_dst: (flags & 0x10) != 0,
        indirect_lhs: (flags & 0x20) != 0,
        indirect_rhs: (flags & 0x40) != 0,
        ranged: (flags & 0x10000) != 0 && arg_len <= 5,
    })
}

fn eval_compute_121_side(
    world: &mut WorldState,
    raw: i32,
    is_lit: bool,
    is_ind: bool,
    ctx: VarContext,
    exec_mode: ExecutionMode,
) -> Result<i32, VmError> {
    let first = if is_lit {
        raw
    } else {
        world.resolve_operand_mut(raw, ctx)?
    };
    if is_ind {
        match decode_address(first, ctx.common_event) {
            Ok(addr) => Ok(world.read_number(addr, ctx)?),
            Err(ArithmeticError::InvalidAddress(a))
                if exec_mode == ExecutionMode::Compat && is_unmapped_numeric_address(a) =>
            {
                world.record_unmapped_numeric_diag(a, "read");
                Ok(0)
            }
            Err(ArithmeticError::MissingCommonContext(_) | ArithmeticError::InvalidAddress(_))
                if exec_mode == ExecutionMode::Compat =>
            {
                Ok(0)
            }
            Err(err) => Err(err.into()),
        }
    } else {
        Ok(first)
    }
}

fn apply_compute_121_update(
    old: i32,
    lhs: i32,
    rhs: i32,
    ops: Compute121Ops,
    rng: &mut WolfRng,
) -> Result<i32, VmError> {
    if ops.real_mode {
        let computed = WolfInteger::compute_binary_real(lhs, rhs, ops.binary_op, rng)?;
        Ok(WolfInteger::apply_update_real(
            old,
            computed,
            ops.update_op,
            ops.clamp_999999,
        )?)
    } else {
        let computed = WolfInteger::compute_binary(lhs, rhs, ops.binary_op, rng)?;
        Ok(WolfInteger::apply_update(
            old,
            computed,
            ops.update_op,
            ops.clamp_999999,
        )?)
    }
}

fn resolve_common_call_id(
    target: CommonCallTarget,
    cmd: &RawCommand,
    ctx: VarContext,
    library: &ProgramLibrary,
    world: &WorldState,
) -> Result<u32, VmError> {
    match target {
        CommonCallTarget::ByResolved210(resolved) => {
            if resolved >= 600_000 {
                let cur_common = ctx
                    .common_event
                    .ok_or_else(|| VmError::MissingCommonEvent(format!("rel {resolved}")))?;
                let target_id = i64::from(cur_common) + i64::from(resolved) - 600_100;
                if target_id < 0 {
                    return Err(VmError::MissingCommonEvent(format!("rel {target_id}")));
                }
                Ok(target_id as u32)
            } else if (500_000..510_000).contains(&resolved) {
                Ok((resolved - 500_000) as u32)
            } else {
                Err(VmError::MissingCommonEvent(format!("id {resolved}")))
            }
        }
        CommonCallTarget::ByName300 => {
            let raw_name = cmd.strings.first().map_or("", WolfString::as_str);
            let name = world.expand_text(raw_name, ctx)?;
            library
                .common_id_by_name(&name)
                .ok_or(VmError::MissingCommonEvent(name))
        }
    }
}

struct CommonCallArgLayout {
    numeric_count: usize,
    string_count: usize,
    literals: u32,
    compact_layout: bool,
}

fn bind_common_call_args(
    common_id: u32,
    cmd: &RawCommand,
    rest: &[i32],
    layout: CommonCallArgLayout,
    world: &mut WorldState,
    ctx: VarContext,
) -> Result<(), VmError> {
    // Bind numeric arguments one at a time in caller context (preserving self-call aliasing).
    for (i, &arg_raw) in rest[..layout.numeric_count].iter().enumerate() {
        let val = world.resolve_operand(arg_raw, ctx)?;
        world.write_number(
            VarAddress::Common {
                common_id,
                slot: i as u8,
            },
            val,
            ctx,
        )?;
    }

    // Bind string arguments one at a time into callee cself[5..5+string_count], preserving
    // pre-slice `translated_string_vars` provenance across CE calls.
    let mut var_str_idx = 0usize;
    for i in 0..layout.string_count {
        let (text, src_translated) = if (layout.literals & (1 << i)) != 0 {
            let raw = cmd.strings.get(1 + i).map_or("", WolfString::as_str);
            let translated = world.literal_expands_only_translated_vars(raw, ctx);
            (world.expand_text(raw, ctx)?, translated)
        } else {
            // Native GamePro `0xa0759d -> 0x9d0870` & `Drago Noka/Game.exe 0x468eb2`:
            // non-literal string arguments read `S[n]` / `cself[5..=9]` / `SysS[n]` /
            // `DatabaseAddress` (`1_0xx` / `1_1xx` / `1_3xx`) RAW without re-expanding.
            let arg_offset = if layout.compact_layout {
                var_str_idx
            } else {
                i
            };
            var_str_idx += 1;
            let str_raw = rest[layout.numeric_count + arg_offset];
            let translated = decode_string_address(str_raw, ctx.common_event)
                .ok()
                .is_some_and(|addr| world.is_string_var_translated(addr));
            (world.read_encoded_as_text(str_raw, ctx)?, translated)
        };
        let dst_addr = StringVarAddress::Common {
            common_id,
            slot: (5 + i) as u8,
        };
        world.write_string(dst_addr, text)?;
        if src_translated {
            world.mark_string_var_translated(dst_addr);
        }
    }
    Ok(())
}
