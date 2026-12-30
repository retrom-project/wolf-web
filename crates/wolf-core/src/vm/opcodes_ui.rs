//! UI, string, debug, and input opcodes (`101`, `102`, `104..=106`, `122`, `123`, `125`, `126`).

use super::input::{
    InputHoldCounts, InputSampleContext, apply_system_button_bindings, extract_ui_inputs,
    extract_ui_inputs_6, mask_cancel_input, sample_input_123_ctx,
};
use super::step::{StepContext, StepFrame};
use super::ui_state::parse_message_face_prefix;
use super::{
    ChoiceCancelMode, ChoiceState, FiberWait, MessageState, Vm, VmError,
    decode_write_numeric_compat_logged, write_numeric_with_scene,
};
use crate::host::{Diagnostic, DiagnosticSeverity, ExecutionMode, push_diagnostic_dedup};
use crate::world::{SpecialQueryContext, VarContext, WorldError, WorldState};
use wolf_data::WolfString;

struct ChoiceOptionsAndCancel {
    options: Vec<String>,
    targets: Vec<usize>,
    cancel_mode: ChoiceCancelMode,
    all_empty: bool,
}

fn resolve_message_101_body(
    raw: &str,
    ctx: VarContext,
    world: &WorldState,
) -> Result<(Option<i32>, String), WorldError> {
    if world.text_hook().is_none_or(|h| !h.is_active()) {
        let expanded = world.expand_text(raw, ctx)?;
        let (face_id, body) = parse_message_face_prefix(&expanded);
        return Ok((face_id, body.to_owned()));
    }
    let cleaned = world.prepare_expand_source(raw)?;
    let (raw_face_id, raw_body) = parse_message_face_prefix(&cleaned);
    let mut template_mapped = world.resolve_display_template(raw_body, None);
    if template_mapped.is_none()
        && raw_face_id.is_some()
        && let Some(full_mapped) = world.text_hook().and_then(|h| h.resolve_text(&cleaned))
    {
        let (_, stripped) = parse_message_face_prefix(&full_mapped);
        template_mapped = Some(stripped.to_owned());
    } else if raw_face_id.is_some()
        && let Some(ref mapped) = template_mapped
    {
        let (mapped_face, stripped) = parse_message_face_prefix(mapped);
        if mapped_face.is_some() {
            template_mapped = Some(stripped.to_owned());
        }
    }
    let template = template_mapped.as_deref().unwrap_or(raw_body);
    let (expanded, used_translated_var) = world.expand_text_for_display_tracked(template, ctx)?;
    let (face_id, body_slice) = if raw_face_id.is_some() {
        (raw_face_id, expanded.as_str())
    } else {
        parse_message_face_prefix(&expanded)
    };
    let body_text = if template_mapped.is_none()
        && !used_translated_var
        && let Some(post) = world.text_hook().and_then(|h| h.resolve_text(body_slice))
    {
        post
    } else {
        body_slice.to_owned()
    };
    Ok((face_id, body_text))
}

impl Vm {
    /// `101`: Built-in Message window state machine.
    pub(super) fn exec_message_101(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let cmd = frame.cmd;
        let raw = cmd.strings.first().map_or("", WolfString::as_str);
        // Display-boundary translation order:
        // 1. Strip leading `@<N>\n` face prefix if present ->
        // 2. Look up template (`by_id` scoped to event/map/common context, else `by_text`) ->
        // 3. Run read-only `expand_text_for_display` ->
        // 4. Run post-expansion `by_text` fallback on `body_text` ->
        // 5. LAST prepend `SysS[26]` and append `SysS[27]` and store to `SysS[25]`.
        let (face_id, body_text) = resolve_message_101_body(raw, frame.ctx, step.world)?;
        if let Some(id) = face_id {
            step.world.systems.set_number(0, id);
        }
        // Official WOLF `SysS[26]` (auto-prepend) & `SysS[27]` (auto-append) wrappers for `101`.
        let prepend_raw = step.world.systems.string(26).to_owned();
        let append_raw = step.world.systems.string(27).to_owned();
        let display_text = if prepend_raw.is_empty() && append_raw.is_empty() {
            body_text
        } else {
            let prefix = if prepend_raw.is_empty() {
                String::new()
            } else {
                step.world
                    .expand_text_for_display(&prepend_raw, frame.ctx)?
            };
            let suffix = if append_raw.is_empty() {
                String::new()
            } else {
                step.world.expand_text_for_display(&append_raw, frame.ctx)?
            };
            let mut combined = String::with_capacity(prefix.len() + body_text.len() + suffix.len());
            combined.push_str(&prefix);
            combined.push_str(&body_text);
            combined.push_str(&suffix);
            combined
        };
        let _ = step.world.systems.set_string(25, display_text.clone());
        // GamePro.exe `0x959f14` / `0x9f64e7` / `0x97578d`:
        // - Sys[9] is built-in `101` message reveal speed (Sys[11] is `150` text pictures only).
        // - Sys[10] is opening/leading wait frames before reveal/confirm; GamePro's end-of-frame
        //   message updater consumes 1 tick on the opening frame itself (`saturating_sub(1)`).
        let rate = step.world.systems.number(9);
        let opening_wait = (step.world.systems.number(10).max(0) as u32).saturating_sub(1);
        let eff_input = apply_system_button_bindings(step.input, step.world, frame.tick_policy);
        let (_, _, confirm, cancel) = extract_ui_inputs(&eff_input, frame.tick_policy);
        let mouse_left_down = step.world.systems.number(73) == 1
            && !step.input.blocked
            && (frame.tick_policy.mouse_enabled || frame.tick_policy.simulated_mouse_buttons != 0)
            && (step.input.pointer.buttons & 0x01) != 0;
        let followed_by_choice = frame
            .program
            .commands
            .get(frame.pc + 1)
            .is_some_and(|next| next.opcode == 102 && next.indent == cmd.indent);
        let mut msg = MessageState::new_with_wait(
            raw.to_owned(),
            display_text,
            rate,
            opening_wait,
            confirm || cancel || mouse_left_down,
        )?;
        msg.followed_by_choice = followed_by_choice;
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if followed_by_choice && msg.is_fully_revealed() {
            self.fibers[frame.fiber_idx].attached_message = Some(Box::new(msg));
            self.fibers[frame.fiber_idx].wait = FiberWait::Ready;
        } else {
            self.fibers[frame.fiber_idx].attached_message = None;
            self.fibers[frame.fiber_idx].wait = FiberWait::Message(Box::new(msg));
        }
        Ok(())
    }

    /// `102`: Built-in Choice state machine.
    pub(super) fn exec_choice_102(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let cmd = frame.cmd;
        let program = frame.program;
        let exit_pc = program
            .index
            .block_end
            .get(&frame.pc)
            .map_or(frame.pc + 1, |&end| end + 1);
        let markers = program
            .index
            .block_markers
            .get(&frame.pc)
            .map_or(&[][..], Vec::as_slice);
        let flags = cmd.args.first().copied().unwrap_or(0);
        let hi_nibble = (flags >> 8) & 0x0F;
        let find_special_402 = |code: i32| -> Option<usize> {
            markers
                .iter()
                .copied()
                .find(|&m| {
                    program.commands[m].opcode == 402
                        && program.commands[m].args.first() == Some(&code)
                })
                .map(|m| m + 1)
        };
        let left_target = ((hi_nibble & 0x1) != 0)
            .then(|| find_special_402(100))
            .flatten();
        let right_target = ((hi_nibble & 0x2) != 0)
            .then(|| find_special_402(101))
            .flatten();
        let force_exit_target = ((hi_nibble & 0x4) != 0)
            .then(|| find_special_402(102))
            .flatten();

        let resolved = resolve_choice_options_and_cancel(frame, step, markers, exit_pc, flags)?;
        if resolved.all_empty {
            // Native WOLF (`kalwud372` `sub_9EE9B0` `0x9eecd2` & `sub_9F0C70` `0x9f0fc2`,
            // `makai2x` `sub_427B50` `0x427d27`): if an attached `101` precedes an all-empty `102`,
            // wait for the message confirm first; otherwise immediately resolve via `cancel_nibble`
            // without opening the choice window or consuming `Sys[7]`.
            if let Some(mut msg) = self.fibers[frame.fiber_idx].attached_message.take() {
                msg.followed_by_choice = false;
                self.fibers[frame.fiber_idx].wait = FiberWait::Message(msg);
                return Ok(());
            }
            let (target_pc, resolved_cursor) = match resolved.cancel_mode {
                ChoiceCancelMode::Disallow => (exit_pc, -1),
                ChoiceCancelMode::SelectOption(idx) => (
                    resolved.targets.get(idx).copied().unwrap_or(exit_pc),
                    idx as i32,
                ),
                ChoiceCancelMode::SelectTarget { index, target_pc } => (target_pc, index as i32),
                ChoiceCancelMode::CancelBranch(pc) => (pc, -2),
            };
            self.set_frame_pc(frame.fiber_idx, target_pc);
            self.tick_resolved_choice_cursor = Some(resolved_cursor);
            return Ok(());
        }

        let eff_input = apply_system_button_bindings(step.input, step.world, frame.tick_policy);
        let (up, down, left, right, confirm, cancel) =
            extract_ui_inputs_6(&eff_input, frame.tick_policy);
        let sys73_mouse = step.world.systems.number(73) == 1
            && !step.input.blocked
            && (frame.tick_policy.mouse_enabled || frame.tick_policy.simulated_mouse_buttons != 0);
        let mouse_left_down = sys73_mouse && (step.input.pointer.buttons & 0x01) != 0;
        let mouse_right_down = sys73_mouse && (step.input.pointer.buttons & 0x02) != 0;
        // Official WOLF `Sys[7]` (`初期カーソル位置`): clamped to valid option range,
        // consumed one-shot and reset to `0`.
        let initial_cursor = if resolved.options.is_empty() {
            0
        } else {
            step.world
                .systems
                .number(7)
                .clamp(0, (resolved.options.len() - 1) as i32) as usize
        };
        step.world.systems.set_number(7, 0);
        let latched_sys_pos = Some([step.world.systems.number(3), step.world.systems.number(4)]);
        let attached_message = self.fibers[frame.fiber_idx].attached_message.take();
        self.tick_resolved_choice_cursor = None;
        self.fibers[frame.fiber_idx].wait = FiberWait::Choice(ChoiceState {
            options: resolved.options,
            targets: resolved.targets,
            cancel_mode: resolved.cancel_mode,
            exit_pc,
            cursor: initial_cursor,
            prev_up: up,
            prev_down: down,
            prev_confirm: confirm || mouse_left_down,
            prev_cancel: cancel || mouse_right_down,
            left_target,
            right_target,
            force_exit_target,
            prev_left: left,
            prev_right: right,
            attached_message,
            latched_sys_pos,
        });
        Ok(())
    }

    /// `104`: ForceStopChoice (`kalwud_372` `sub_9F10F0` / `0x962deb`, #32) — immediately
    /// dismisses any active `102` choice window, taking its force-exit branch if configured.
    /// Per `Game.exe` `0x6accff..0x6acd2a`, `ForceStopChoice` closes the window without
    /// overwriting `Sys[20]` until end-of-tick resets it to `-1`.
    pub(super) fn exec_force_stop_choice_104(&mut self, frame: &StepFrame<'_>) {
        for fiber in &mut self.fibers {
            if let FiberWait::Choice(choice) = &fiber.wait {
                let preserved_cursor = choice.cursor as i32;
                let target_pc = choice.force_exit_target.unwrap_or(choice.exit_pc);
                if let Some(call_frame) = fiber.stack.last_mut() {
                    call_frame.pc = target_pc;
                }
                fiber.attached_message = None;
                fiber.wait = FiberWait::Ready;
                self.tick_resolved_choice_cursor = Some(preserved_cursor);
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
    }

    /// `105`: ForceStopMessage (`文章強制終了`) — immediately dismisses any active `101`
    /// message window (and any message attached to an active choice) without closing `102`
    /// choice windows (native WOLF uses `104` `ForceStopChoice` to force-exit choices, #76).
    pub(super) fn exec_force_stop_message_105(&mut self, frame: &StepFrame<'_>) {
        for fiber in &mut self.fibers {
            fiber.attached_message = None;
            if let FiberWait::Choice(choice) = &mut fiber.wait {
                choice.attached_message = None;
            } else if matches!(&fiber.wait, FiberWait::Message(_)) {
                fiber.wait = FiberWait::Ready;
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
    }

    /// `106`: Debug message (`A0B3E0`: in TestPlay mode, expands text and updates `SysS[54]`
    /// `[読]最終緑帯メッセージ文`; in shipped non-TestPlay `Game.exe`, acts as a no-op so
    /// developer debug banners never pollute `SysS[54]`; special `<<...>>` commands degrade
    /// safely in Compat).
    pub(super) fn exec_debug_message_106(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let text = frame.cmd.strings.first().map_or("", WolfString::as_str);
        if text.starts_with("<<") {
            self.handle_fault(
                frame.fiber_idx,
                "DEBUG_SPECIAL_COMMAND",
                format!("special 106 debug directive {text:?} ignored"),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            )?;
        } else {
            if self.config.test_play {
                let expanded = step.world.expand_text(text, frame.ctx)?;
                let _ = step.world.systems.set_string(54, expanded);
            }
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        }
        Ok(())
    }

    /// `122`: String operations, interactive keyboard/IME input (`source_mode == 3`),
    /// virtual SaveStore/VFS file I/O & WOLF 3.5+ `0x40200` / `0x500` special queries.
    pub(super) fn exec_string_122(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let cmd = frame.cmd;
        // Interactive keyboard/IME text input (`source_mode == 3`, WOLF 3.72 `sub_9EC500`, #37):
        // suspends the fiber with `Sys[39] = 1` until confirmed (`Sys[39] = 0`) or cancelled (`-1`).
        if cmd.args.len() >= 2 && ((cmd.args[1] as u32) & 0x0F) == 3 {
            let flags = cmd.args[1] as u32;
            let dst_raw = if (flags & 0x10) != 0 {
                step.world.resolve_operand(cmd.args[0], frame.ctx)?
            } else {
                cmd.args[0]
            };
            let max_chars = cmd
                .args
                .get(2)
                .map(|&a| step.world.resolve_operand(a, frame.ctx))
                .transpose()?
                .unwrap_or(16)
                .clamp(4, 5000) as usize;
            let prefill = (flags & 0x2000) != 0;
            let can_cancel = (flags & 0x1000) != 0;
            let original_text = step
                .world
                .read_122_destination_text_public(dst_raw, frame.ctx)
                .unwrap_or_default();
            let buffer: String = if prefill {
                original_text.chars().take(max_chars).collect()
            } else {
                String::new()
            };
            let _ = step
                .world
                .write_122_destination_compat(dst_raw, buffer.clone(), frame.ctx);
            step.world.systems.set_number(39, 1);
            self.pending_text_input_submission = None;
            self.pending_typed_text.clear();
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            self.fibers[frame.fiber_idx].wait = FiberWait::TextInput {
                dst_raw,
                original_text,
                buffer,
                max_chars,
                can_cancel,
            };
            return Ok(());
        }
        let query_ctx = SpecialQueryContext {
            pictures: step.subs.pictures.as_deref(),
            scene: step.subs.scene.as_deref_mut(),
            save_read_cache: step.subs.save_read_cache.as_deref_mut(),
        };
        if let Err(err) = step.world.execute_string_command_with_context(
            cmd,
            frame.ctx,
            step.subs.save_store.as_deref_mut(),
            step.subs.assets.as_deref_mut(),
            query_ctx,
        ) {
            if self.config.execution_mode == ExecutionMode::Compat {
                if matches!(&err, WorldError::InvalidCommand { opcode: 122, .. }) {
                    let msg = err.to_string();
                    if let Some(&dst_raw) = cmd.args.first() {
                        let fallback = if msg.contains("<<FIND_PATH_DIR") {
                            "<<NoPath>>".to_owned()
                        } else {
                            // Native WOLF 3.72 (`sub_A14BB0` `LABEL_1417`): unknown `<<...>>`
                            // queries echo the resolved input query unchanged instead of clearing.
                            step.world
                                .resolve_122_source_preview(cmd, frame.ctx)
                                .unwrap_or_default()
                        };
                        let _ = step
                            .world
                            .write_122_destination_compat(dst_raw, fallback, frame.ctx);
                    }
                    return self.handle_fault(
                        frame.fiber_idx,
                        "UNSUPPORTED_122_QUERY",
                        msg,
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
                if let WorldError::ProtectedPath(path) = &err {
                    let subop = cmd.args.get(1).copied().unwrap_or(0) & 0x0F00;
                    if let Some(&dst_raw) = cmd.args.first() {
                        if subop == 0x0500 {
                            let _ = step.world.write_122_destination_compat(
                                dst_raw,
                                "<NoFile>".to_owned(),
                                frame.ctx,
                            );
                        } else if subop == 0x0700 {
                            let _ = step.world.write_122_destination_compat(
                                dst_raw,
                                String::new(),
                                frame.ctx,
                            );
                        }
                    }
                    return self.handle_fault(
                        frame.fiber_idx,
                        "ILLEGAL_122_PATH",
                        format!(
                            "op=122 rejected illegal or protected path {path:?} in compat mode"
                        ),
                        format!("{:?}@{}", frame.prog_id, frame.pc),
                        step.report,
                    );
                }
            }
            return Err(err.into());
        }
        // File-write string ops (e.g. `0x600` SaveData write) may mutate SaveStore blobs.
        if cmd.args.get(1).is_some_and(|&f| (f & 0x0F00) == 0x0600)
            && let Some(cache) = step.subs.save_read_cache.as_deref_mut()
        {
            cache.clear();
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `123`: Input query / wait.
    pub(super) fn exec_input_123(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let cmd = frame.cmd;
        if cmd.args.len() < 2 {
            return self.handle_fault(
                frame.fiber_idx,
                "INVALID_123",
                "opcode 123 requires at least 2 args".into(),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            );
        }
        let dst_raw = cmd.args[0];
        let flags = cmd.args[1];
        let device = (flags >> 8) & 0x0F;
        let key_filter = if ((flags & 0x1000) != 0 || device == 6) && cmd.args.len() >= 3 {
            step.world.resolve_operand(cmd.args[2], frame.ctx)?
        } else {
            0
        };
        if !matches!(device, 0..=6) {
            let msg = format!(
                "unsupported 123 input device {device} (flags=0x{:x})",
                flags as u32
            );
            if self.config.execution_mode == ExecutionMode::Strict {
                return Err(VmError::StrictFault {
                    code: "UNSUPPORTED_123_DEVICE".into(),
                    message: msg,
                    source_context: Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                });
            }
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "UNSUPPORTED_123_DEVICE",
                    msg,
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
        }
        let wait_mode = (flags & 0x80) != 0;
        self.polled_input_device_mask_this_tick |= match (flags >> 8) & 0x0F {
            0 => {
                let mut mask = 0x01u8;
                if key_filter > 0 {
                    mask |= match key_filter {
                        1..=8 => 0x80,
                        10 => 0x10,
                        11 => 0x20,
                        12 => 0x40,
                        _ => 0,
                    };
                } else {
                    let explicit = flags & 0x7F;
                    if explicit == 0 {
                        mask |= 0xF0;
                    } else {
                        if (flags & 0x10) != 0 {
                            mask |= 0x10;
                        }
                        if (flags & 0x20) != 0 {
                            mask |= 0x20;
                        }
                        if (flags & 0x40) != 0 {
                            mask |= 0x40;
                        }
                        if (flags & 0x0F) != 0 {
                            mask |= 0x80;
                        }
                    }
                }
                mask
            }
            1 => 0x02,         // Keyboard
            2 | 4 | 5 => 0x04, // Gamepad / Analog stick / POV D-Pad
            3 => 0x08,         // Mouse
            _ => 0,
        };
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        if wait_mode {
            // IDA runtime.rs:1572-1604: `123` wait-mode (`0x80`) always yields on the
            // entering tick and polls on subsequent ticks with edge/repeat gating so
            // `Loop { 123(wait); ... }` never spins within a single frame.
            self.fibers[frame.fiber_idx].wait = FiberWait::Input {
                dst_raw,
                flags,
                key_filter,
            };
            return Ok(());
        }
        let eff_input = apply_system_button_bindings(step.input, step.world, frame.tick_policy);
        let eff_prev =
            apply_system_button_bindings(&self.prev_input, step.world, frame.tick_policy);
        let (poll_input, poll_policy) = if step.latch.suppress_cancel_poll {
            let mut p = frame.tick_policy;
            p.simulated_buttons &= !0x02;
            (mask_cancel_input(&eff_input, step.world), p)
        } else {
            (eff_input, frame.tick_policy)
        };
        let sample_ctx = InputSampleContext {
            input: &poll_input,
            prev: &eff_prev,
            policy: poll_policy,
            waiting: false,
            sys38: step.world.systems.number(38),
            viewport: step
                .subs
                .pictures
                .as_deref()
                .map(crate::picture::PictureManager::viewport),
            holds: InputHoldCounts {
                mouse: &self.mouse_hold_ticks,
                keys: &self.key_hold_ticks,
                pad: &self.pad_hold_ticks,
                logical_btn: &self.logical_btn_hold_ticks,
                logical_dir: &self.logical_dir_hold_ticks,
                pov_dir: &self.pov_dir_hold_ticks,
            },
        };
        let value = sample_input_123_ctx(flags, key_filter, sample_ctx);
        let poll_mode = (flags >> 16) & 0x0F;
        if matches!(poll_mode, 2 | 3) {
            self.polled_123_edge_this_tick = true;
            let (dev, mode_lbl) = crate::stuck::decode_op123_flags(flags);
            self.record_stuck_event(
                "op123_edge",
                frame.prog_id,
                frame.pc,
                format!(
                    "flags=0x{flags:x}({dev}/{mode_lbl}) val={value} ptr_btn_now=0x{:02x} ptr_btn_prev=0x{:02x} log_btn_now=0x{:02x} log_btn_prev=0x{:02x}",
                    poll_input.pointer.buttons,
                    eff_prev.pointer.buttons,
                    poll_input.logical.buttons,
                    eff_prev.logical.buttons,
                ),
            );
        }
        if let Some(addr) = decode_write_numeric_compat_logged(
            dst_raw,
            frame.ctx,
            self.config.execution_mode,
            step.world,
        )? {
            write_numeric_with_scene(
                step.world,
                step.subs.scene.as_deref_mut(),
                addr,
                value,
                frame.ctx,
            )?;
        }
        Ok(())
    }

    /// `125`: Simulate input (basic logical bits, `0x1000_0000` raw keyboard keycode,
    /// `0x2000_0000` mouse buttons/position/wheel).
    pub(super) fn exec_simulate_input_125(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if let Some(&flags) = frame.cmd.args.first() {
            let dev_nibble = (flags as u32) >> 28;
            if dev_nibble >= 3 {
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "UNSUPPORTED_125_DEVICE",
                        format!(
                            "unsupported 125 simulated input device nibble {dev_nibble} (flags=0x{:x}); no-op",
                            flags as u32
                        ),
                        Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                    ),
                );
                self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
                return Ok(());
            }
            let arg1 = frame
                .cmd
                .args
                .get(1)
                .map(|&a| step.world.resolve_operand(a, frame.ctx))
                .transpose()?;
            let arg2 = frame
                .cmd
                .args
                .get(2)
                .map(|&a| step.world.resolve_operand(a, frame.ctx))
                .transpose()?;
            self.input_policy.simulate_with_args(flags, arg1, arg2);
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    /// `126`: Input control policy (basic logical/player mask + `0x1000_0xxx` raw device/key enable/disable).
    pub(super) fn exec_input_policy_126(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if let Some(&flags) = frame.cmd.args.first() {
            let arg1 = frame
                .cmd
                .args
                .get(1)
                .map(|&a| step.world.resolve_operand(a, frame.ctx))
                .transpose()?;
            self.input_policy.update_with_arg(flags, arg1);
            self.record_stuck_event(
                "op126_policy",
                frame.prog_id,
                frame.pc,
                format!(
                    "flags=0x{:x} arg1={arg1:?} -> log=0x{:02x} plr=0x{:02x} mouse={} pad={}",
                    flags as u32,
                    self.input_policy.logical_mask,
                    self.input_policy.player_mask,
                    u8::from(self.input_policy.mouse_enabled),
                    u8::from(self.input_policy.pad_enabled),
                ),
            );
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }
}

fn resolve_choice_options_and_cancel(
    frame: &StepFrame<'_>,
    step: &mut StepContext<'_, '_>,
    markers: &[usize],
    exit_pc: usize,
    flags: i32,
) -> Result<ChoiceOptionsAndCancel, VmError> {
    let cmd = frame.cmd;
    let program = frame.program;
    let count_nibble = (flags & 0x0F) as usize;
    let count = if count_nibble > 0 && count_nibble <= cmd.strings.len() {
        count_nibble
    } else {
        cmd.strings.len()
    };
    let case_markers: Vec<usize> = markers
        .iter()
        .copied()
        .filter(|&m| program.commands[m].opcode == 401)
        .collect();
    // Native WOLF 2.x/3.x `Game.exe` (`kalwud372` `sub_962780`/`sub_A144C0`, `makai2x`
    // `sub_468150`/`sub_43ABF0`) stores `branch_result = cursor + 2`, so authentic `102` `401`
    // markers are numbered `2..=count+1`. Support authentic `2`-based matching first, then
    // `1`-based (`1..=count`, used by legacy synthetic fixtures), then positional fallback.
    let exact_two_based = !case_markers.is_empty()
        && case_markers
            .iter()
            .all(|&m| program.commands[m].args.first().is_some_and(|&v| v >= 2));
    let exact_one_based = !exact_two_based
        && count > 0
        && (0..count).all(|i| {
            case_markers
                .iter()
                .any(|&m| program.commands[m].args.first() == Some(&(i as i32 + 1)))
        });
    let mut raw_options = Vec::with_capacity(count);
    let mut raw_targets = Vec::with_capacity(count);
    for i in 0..count {
        let raw_opt = cmd.strings.get(i).map_or("", WolfString::as_str);
        raw_options.push(
            step.world
                .translate_display_text(raw_opt, frame.ctx, Some(i))?,
        );
        let target = if exact_two_based {
            case_markers
                .iter()
                .copied()
                .find(|&m| program.commands[m].args.first() == Some(&(i as i32 + 2)))
                .map_or(exit_pc, |m| m + 1)
        } else if exact_one_based {
            case_markers
                .iter()
                .copied()
                .find(|&m| program.commands[m].args.first() == Some(&(i as i32 + 1)))
                .map_or(exit_pc, |m| m + 1)
        } else {
            case_markers.get(i).copied().map_or(exit_pc, |m| m + 1)
        };
        raw_targets.push(target);
    }
    // IDA `A_Long_Stroll.exe` `0x44fc8c..0x44fd83`: clear all 10 `SysS[40..=49]`
    // choice-string slots and populate `SysS[40 + i]` with each expanded choice option
    // so custom parallel choice renderers (e.g. `Circle` `CE#4`) read active options.
    for slot in 0..10usize {
        let text = raw_options.get(slot).cloned().unwrap_or_default();
        step.world.systems.set_string(40 + slot as i32, text)?;
    }
    let cancel_nibble = ((flags >> 4) & 0x0F) as usize;
    let cancel_marker = markers
        .iter()
        .copied()
        .find(|&m| program.commands[m].opcode == 421)
        .map(|m| m + 1);
    let any_non_empty = raw_options.iter().any(|opt| !opt.is_empty());
    let all_empty = !any_non_empty;
    let (options, targets, filtered) = if any_non_empty && raw_options.iter().any(String::is_empty)
    {
        // Native WOLF hides empty expanded choice options (e.g. absent Continue/DLC slots).
        let mut opts = Vec::with_capacity(count);
        let mut tgts = Vec::with_capacity(count);
        for (opt, tgt) in raw_options.into_iter().zip(raw_targets.iter().copied()) {
            if !opt.is_empty() {
                opts.push(opt);
                tgts.push(tgt);
            }
        }
        (opts, tgts, true)
    } else if all_empty {
        (Vec::new(), Vec::new(), false)
    } else {
        (raw_options, raw_targets.clone(), false)
    };
    // Native WOLF 2.x/3.x (`kalwud372` `sub_9EE9B0` `0x9eecbb`, `makai2x` `sub_427B50` `0x427cfa`,
    // `gravity2x` `sub_4264A0` `0x42664a`):
    //   `cancel_cursor = ((flags >> 4) & 0x0F) - 2`
    //   - `0` -> `-2`: CancelBranch (`421 [0]`, or `exit_pc` if no `421`), `Sys[20] = -2`
    //   - `1` -> `-1`: Disallow (`キャンセル不能`)
    //   - `2..=15` -> `0..=13`: SelectOption(`cancel_nibble - 2`) (`401 [cancel_nibble]`, or `exit_pc`)
    let cancel_mode = match cancel_nibble {
        0 => ChoiceCancelMode::CancelBranch(cancel_marker.unwrap_or(exit_pc)),
        1 => ChoiceCancelMode::Disallow,
        n => {
            let raw_idx = n - 2;
            let target_pc = raw_targets.get(raw_idx).copied().unwrap_or_else(|| {
                if exact_two_based {
                    case_markers
                        .iter()
                        .copied()
                        .find(|&m| program.commands[m].args.first() == Some(&(n as i32)))
                        .map_or(exit_pc, |m| m + 1)
                } else {
                    exit_pc
                }
            });
            if !filtered && !all_empty && raw_idx < targets.len() {
                ChoiceCancelMode::SelectOption(raw_idx)
            } else {
                ChoiceCancelMode::SelectTarget {
                    index: raw_idx,
                    target_pc,
                }
            }
        }
    };
    Ok(ChoiceOptionsAndCancel {
        options,
        targets,
        cancel_mode,
        all_empty,
    })
}
