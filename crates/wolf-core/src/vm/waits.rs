//! Suspended fiber wait advancement: timers, messages, choices, input, move/scroll, and text input.

use super::input::{
    InputHoldCounts, InputSampleContext, apply_system_button_bindings, extract_ui_inputs_6,
    mask_cancel_input, pov_direction_value, sample_input_123_ctx, simulated_direction_for_selector,
};
use super::{
    CallFrame, ChoiceCancelMode, ChoiceResolution, ChoiceState, FiberWait, Vm, VmError,
    VmSubsystems, decode_write_numeric_compat_logged, write_numeric_with_scene,
};
use crate::audio::AudioController;
use crate::host::{ExecutionMode, InputPolicy, InputState};
use crate::scene::MapScene;
use crate::world::{VarContext, WorldState};

struct ChoiceUiInputs {
    up: bool,
    down: bool,
    left: bool,
    right: bool,
    confirm: bool,
    cancel: bool,
    sys73_mouse: bool,
    mouse_left_advance: bool,
    mouse_right_cancel: bool,
    mouse_pos_px: [f32; 2],
}

fn is_scene_wait_done(wait: &FiberWait, scene: Option<&mut MapScene>) -> bool {
    match wait {
        FiberWait::MoveRoute => scene.is_none_or(MapScene::wait_for_move_complete),
        FiberWait::MoveRouteActor(id) => scene.is_none_or(|s| !s.is_actor_forced_route_busy(*id)),
        FiberWait::CameraScroll => scene.is_none_or(|s| !s.is_camera_scrolling()),
        _ => false,
    }
}

struct TextInputWaitFields<'a> {
    dst_raw: i32,
    original_text: &'a str,
    buffer: &'a mut String,
    max_chars: usize,
    can_cancel: bool,
}

impl Vm {
    pub(super) fn advance_waits(
        &mut self,
        world: &mut WorldState,
        input: &InputState,
        subs: &mut VmSubsystems<'_>,
    ) -> Result<(bool, bool), VmError> {
        let eff_input = apply_system_button_bindings(input, world, self.input_policy);
        let eff_prev = apply_system_button_bindings(&self.prev_input, world, self.input_policy);
        let (up, down, left, right, confirm, cancel) =
            extract_ui_inputs_6(&eff_input, self.input_policy);

        let mouse_buttons_now = self.update_input_hold_ticks(input, &eff_input);

        // `Sys[73]` (`マウスで文章送り`, IDA `sub_961CE0` `0x961DF5` & `sub_962C50` `0x963192..0x9632A6`):
        // when `Sys[73] == 1`, mouse hover selects `op=102` choice rows, left mouse click advances
        // `op=101` messages / confirms `op=102` choices, and right mouse click cancels `op=102` choices.
        let sys73_enabled = world.systems.number(73) == 1 && !input.blocked;
        let sys73_mouse = sys73_enabled
            && (self.input_policy.mouse_enabled || self.input_policy.simulated_mouse_pos.is_some());
        let mouse_left_advance = sys73_enabled && (mouse_buttons_now & 0x01) != 0;
        let mouse_right_cancel = sys73_enabled && (mouse_buttons_now & 0x02) != 0;
        let choice_ui = ChoiceUiInputs {
            up,
            down,
            left,
            right,
            confirm,
            cancel,
            sys73_mouse,
            mouse_left_advance,
            mouse_right_cancel,
            mouse_pos_px: [
                world.systems.number(71) as f32,
                world.systems.number(72) as f32,
            ],
        };

        // Pass 1: advance built-in `101` message waits first so confirm/cancel dismissal
        // prevents parallel `123` wait-mode fibers from stealing the same `KeyX` press.
        let (message_dismissed, cancel_consumed_by_message) =
            self.advance_message_waits(confirm, cancel, mouse_left_advance);

        let mut masked_wait_input = if cancel_consumed_by_message {
            mask_cancel_input(&eff_input, world)
        } else {
            eff_input
        };
        let mut wait_policy = self.input_policy;
        if cancel_consumed_by_message {
            wait_policy.simulated_buttons &= !0x02;
        }
        self.apply_button_repeat_policy(world, &mut masked_wait_input, wait_policy);

        let exec_mode = self.config.execution_mode;
        let frame_step = self.frame_step.max(1);
        let sys38 = world.systems.number(38);

        // Pass 2: advance all remaining suspended fibers.
        let mut input_wait_resumed = false;
        for fiber in &mut self.fibers {
            match &mut fiber.wait {
                FiberWait::Ticks(rem) => {
                    if *rem <= frame_step {
                        fiber.wait = FiberWait::Ready;
                    } else {
                        *rem -= frame_step;
                    }
                }
                FiberWait::Retry => {
                    fiber.wait = FiberWait::Ready;
                }
                FiberWait::MoveRoute | FiberWait::MoveRouteActor(_) | FiberWait::CameraScroll => {
                    if is_scene_wait_done(&fiber.wait, subs.scene.as_deref_mut()) {
                        fiber.wait = FiberWait::Ready;
                    }
                }
                FiberWait::Choice(choice) => {
                    let prev_cursor = choice.cursor;
                    if let Some(resolved_cursor) = advance_choice_wait(
                        choice,
                        &mut fiber.stack,
                        &self.choice_row_rects,
                        &choice_ui,
                        world,
                        subs.audio.as_deref_mut(),
                    ) {
                        fiber.wait = FiberWait::Ready;
                        input_wait_resumed = true;
                        self.tick_resolved_choice_cursor = Some(resolved_cursor);
                    } else if choice.cursor != prev_cursor {
                        input_wait_resumed = true;
                    }
                }
                FiberWait::Input {
                    dst_raw,
                    flags,
                    key_filter,
                } => {
                    let sample_ctx = InputSampleContext {
                        input: &masked_wait_input,
                        prev: &eff_prev,
                        policy: wait_policy,
                        waiting: true,
                        sys38,
                        viewport: subs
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
                    if advance_input_wait(
                        *dst_raw,
                        *flags,
                        *key_filter,
                        &fiber.stack,
                        sample_ctx,
                        exec_mode,
                        world,
                        subs.scene.as_deref_mut(),
                    )? {
                        fiber.wait = FiberWait::Ready;
                        input_wait_resumed = true;
                    }
                }
                FiberWait::TextInput {
                    dst_raw,
                    original_text,
                    buffer,
                    max_chars,
                    can_cancel,
                } => {
                    let fields = TextInputWaitFields {
                        dst_raw: *dst_raw,
                        original_text,
                        buffer,
                        max_chars: *max_chars,
                        can_cancel: *can_cancel,
                    };
                    if advance_text_input_wait(
                        fields,
                        &fiber.stack,
                        &mut self.pending_text_input_submission,
                        &mut self.pending_typed_text,
                        input,
                        &self.prev_input,
                        world,
                    ) {
                        fiber.wait = FiberWait::Ready;
                        input_wait_resumed = true;
                    }
                }
                FiberWait::Message(_)
                | FiberWait::Ready
                | FiberWait::Done
                | FiberWait::Fault(_) => {}
            }
        }
        if input_wait_resumed || message_dismissed {
            self.input_wait_resumed_this_tick = true;
        }
        Ok((message_dismissed, cancel_consumed_by_message))
    }

    /// Updates per-button Mouse, Keyboard, Gamepad, and Logical hold counters (`op=123` `mode == 4`)
    /// and returns the effective current mouse button bitmask.
    fn update_input_hold_ticks(&mut self, input: &InputState, eff_input: &InputState) -> u8 {
        let mouse_buttons_now = if input.blocked {
            0
        } else if self.input_policy.mouse_enabled {
            input.pointer.buttons | self.input_policy.simulated_mouse_buttons
        } else {
            self.input_policy.simulated_mouse_buttons
        };
        for (bit, hold_ticks) in self.mouse_hold_ticks.iter_mut().enumerate() {
            if (mouse_buttons_now & (1u8 << bit)) != 0 {
                *hold_ticks = hold_ticks.saturating_add(1);
            } else {
                *hold_ticks = 0;
            }
        }
        if input.blocked {
            self.key_hold_ticks.clear();
            self.pad_hold_ticks = [0; 20];
            self.logical_btn_hold_ticks = [0; 3];
            self.logical_dir_hold_ticks = [0; 8];
            self.pov_dir_hold_ticks = [0; 8];
            return mouse_buttons_now;
        }
        let has_keys_or_holds = eff_input.keys_down != [0; 4] || !self.key_hold_ticks.is_empty();
        if has_keys_or_holds {
            for code in 0u8..=255 {
                if self
                    .input_policy
                    .effective_key_down(eff_input.is_key_down(code), code)
                {
                    let entry = self.key_hold_ticks.entry(code).or_insert(0);
                    *entry = entry.saturating_add(1);
                } else if !self.key_hold_ticks.is_empty() {
                    self.key_hold_ticks.remove(&code);
                }
            }
        }
        for (idx, hold_ticks) in self.pad_hold_ticks.iter_mut().enumerate() {
            let code = 301 + idx as i32;
            if self.input_policy.pad_enabled && eff_input.is_pad_button_down(code) {
                *hold_ticks = hold_ticks.saturating_add(1);
            } else {
                *hold_ticks = 0;
            }
        }
        let now_logical_btns = self
            .input_policy
            .effective_logical_buttons(eff_input.logical.buttons);
        for (bit, hold_ticks) in self.logical_btn_hold_ticks.iter_mut().enumerate() {
            if (now_logical_btns & (1u8 << bit)) != 0 {
                *hold_ticks = hold_ticks.saturating_add(1);
            } else {
                *hold_ticks = 0;
            }
        }
        for (idx, hold_ticks) in self.logical_dir_hold_ticks.iter_mut().enumerate() {
            let phys = eff_input.logical.directions[idx];
            let cur = if phys != 0 && self.input_policy.logical_allows_direction(phys) {
                phys
            } else {
                simulated_direction_for_selector(
                    self.input_policy.simulated_buttons,
                    (idx + 1) as i32,
                )
            };
            if cur != 0 {
                *hold_ticks = hold_ticks.saturating_add(1);
            } else {
                *hold_ticks = 0;
            }
        }
        let pov_mask = if self.input_policy.pad_enabled {
            eff_input.pad_pov_dpad()
        } else {
            0
        };
        for (idx, hold_ticks) in self.pov_dir_hold_ticks.iter_mut().enumerate() {
            if pov_direction_value(pov_mask, (idx + 1) as i32) != 0 {
                *hold_ticks = hold_ticks.saturating_add(1);
            } else {
                *hold_ticks = 0;
            }
        }
        mouse_buttons_now
    }

    fn advance_message_waits(
        &mut self,
        confirm: bool,
        cancel: bool,
        mouse_left_advance: bool,
    ) -> (bool, bool) {
        let mut message_dismissed = false;
        let mut cancel_consumed_by_message = false;
        for fiber in &mut self.fibers {
            if let FiberWait::Message(msg) = &mut fiber.wait {
                let was_down = msg.confirm_was_down;
                let advance_down = confirm || cancel || mouse_left_advance;
                let cancel_edge = cancel && !was_down;
                let dismissed = msg.tick(advance_down);
                let attach_to_choice = msg.followed_by_choice && msg.is_fully_revealed();
                if attach_to_choice {
                    if let FiberWait::Message(completed_msg) =
                        std::mem::replace(&mut fiber.wait, FiberWait::Ready)
                    {
                        fiber.attached_message = Some(completed_msg);
                    }
                    if cancel_edge {
                        cancel_consumed_by_message = true;
                    }
                } else if dismissed {
                    fiber.wait = FiberWait::Ready;
                    message_dismissed = true;
                    if cancel_edge {
                        cancel_consumed_by_message = true;
                    }
                } else if cancel_edge {
                    cancel_consumed_by_message = true;
                }
            }
        }
        (message_dismissed, cancel_consumed_by_message)
    }

    /// Updates Confirm/Cancel hold counters and drives `123` wait-mode repeat strictly from
    /// `Sys[59]` (Confirm repeat == 1), `Sys[60]` (Cancel repeat == 1), `Sys[15]` initial
    /// delay (default 25 ticks), and `Sys[16]` repeat interval (default 15 ticks).
    fn apply_button_repeat_policy(
        &mut self,
        world: &WorldState,
        masked_wait_input: &mut InputState,
        wait_policy: InputPolicy,
    ) {
        let eff_now_buttons = if masked_wait_input.blocked {
            0
        } else {
            wait_policy.effective_logical_buttons(masked_wait_input.logical.buttons)
        };
        let mut sys_repeat_enabled = 0u8;
        if world.systems.number(59) == 1 {
            sys_repeat_enabled |= 0x01;
        }
        if world.systems.number(60) == 1 {
            sys_repeat_enabled |= 0x02;
        }
        let repeat_delay = {
            let v = world.systems.number(15);
            if v > 0 { v as u32 } else { 25 }
        };
        let repeat_interval = {
            let v = world.systems.number(16);
            if v > 0 { v as u32 } else { 15 }
        };
        let mut vm_button_repeat = 0u8;
        for (bit, hold_ticks) in self.button_hold_ticks.iter_mut().enumerate() {
            let mask = 1u8 << bit;
            if (eff_now_buttons & mask) != 0 {
                let held = hold_ticks.saturating_add(1);
                *hold_ticks = held;
                if held > repeat_delay && (held - repeat_delay - 1).is_multiple_of(repeat_interval)
                {
                    vm_button_repeat |= mask;
                }
            } else {
                *hold_ticks = 0;
            }
        }
        masked_wait_input.logical.repeat_enabled = sys_repeat_enabled;
        masked_wait_input.logical.button_repeat =
            (vm_button_repeat & sys_repeat_enabled) & eff_now_buttons;
    }
}

fn advance_choice_wait(
    choice: &mut ChoiceState,
    stack: &mut [CallFrame],
    choice_row_rects: &[[f32; 4]],
    ui: &ChoiceUiInputs,
    world: &WorldState,
    audio: Option<&mut AudioController>,
) -> Option<i32> {
    let prev_cursor = choice.cursor;
    if ui.sys73_mouse {
        let [px, py] = ui.mouse_pos_px;
        for (idx, rect) in choice_row_rects
            .iter()
            .enumerate()
            .take(choice.options.len())
        {
            if rect[2] > 0.0
                && rect[3] > 0.0
                && px >= rect[0]
                && px < rect[0] + rect[2]
                && py >= rect[1]
                && py < rect[1] + rect[3]
            {
                choice.cursor = idx;
                break;
            }
        }
    }
    let eff_confirm = ui.confirm || ui.mouse_left_advance;
    let eff_cancel = ui.cancel || ui.mouse_right_cancel;
    let confirm_edge = eff_confirm && !choice.prev_confirm;
    let cancel_edge = eff_cancel && !choice.prev_cancel;
    if let Some(res) =
        choice.tick_with_lr(ui.up, ui.down, ui.left, ui.right, eff_confirm, eff_cancel)
    {
        // Built-in `102` Choice SEs: Sys[17] Confirm, Sys[18] Move/LR, Sys[19] Cancel
        // (including `ChoiceCancelMode::SelectOption` triggered via the Cancel key).
        let se_sys_slot = match res {
            ChoiceResolution::Cancelled { .. } => 19,
            ChoiceResolution::Selected { .. } if !confirm_edge && cancel_edge => 19,
            ChoiceResolution::Selected { .. } => 17,
            ChoiceResolution::Left { .. } | ChoiceResolution::Right { .. } => 18,
        };
        if let Some(audio) = audio
            && let Some(se_row) = world.systems.numbers.get(&se_sys_slot).copied()
            && se_row >= 0
        {
            let _ = audio.play_system_se(world, se_row);
        }
        // Native `Game.exe` (`0x6acba0..0x6acf75`): after `ChoiceWindow::Close` unblocks
        // the fiber, `Sys[20]` (`0x107aaac`) holds the resolved cursor value (`0..N-1` on
        // confirm or SelectOption cancel, `-2` on CancelBranch, `-1` on empty-Disallow,
        // `98` on Left, `99` on Right) throughout the resumed branch tick until end-of-tick
        // resets it to `-1` (`0x6ad0f6`, #124).
        let (target_pc, resolved_sys20) = match res {
            ChoiceResolution::Selected { index, target_pc } => (target_pc, index as i32),
            ChoiceResolution::Cancelled { target_pc } => {
                let cancel_val = match choice.cancel_mode {
                    ChoiceCancelMode::Disallow => -1,
                    ChoiceCancelMode::SelectOption(idx)
                    | ChoiceCancelMode::SelectTarget { index: idx, .. } => idx as i32,
                    ChoiceCancelMode::CancelBranch(_) => -2,
                };
                (target_pc, cancel_val)
            }
            ChoiceResolution::Left { target_pc } => (target_pc, 98),
            ChoiceResolution::Right { target_pc } => (target_pc, 99),
        };
        if let Some(frame) = stack.last_mut() {
            frame.pc = target_pc;
        }
        return Some(resolved_sys20);
    }
    if choice.cursor != prev_cursor
        && let Some(audio) = audio
        && let Some(se_row) = world.systems.numbers.get(&18).copied()
        && se_row >= 0
    {
        let _ = audio.play_system_se(world, se_row);
    }
    None
}

fn advance_input_wait(
    dst_raw: i32,
    flags: i32,
    key_filter: i32,
    stack: &[CallFrame],
    sample_ctx: InputSampleContext<'_>,
    exec_mode: ExecutionMode,
    world: &mut WorldState,
    scene: Option<&mut MapScene>,
) -> Result<bool, VmError> {
    let val = sample_input_123_ctx(flags, key_filter, sample_ctx);
    let no_input = if (flags & 0x0F00) == 0x600 && (flags & 0x0F) != 0 {
        val < 0
    } else {
        val == 0
    };
    if no_input {
        return Ok(false);
    }
    let ctx = stack.last().map_or(VarContext::default(), |f| f.ctx);
    if let Some(addr) = decode_write_numeric_compat_logged(dst_raw, ctx, exec_mode, world)? {
        write_numeric_with_scene(world, scene, addr, val, ctx)?;
    }
    Ok(true)
}

fn advance_text_input_wait(
    fields: TextInputWaitFields<'_>,
    stack: &[CallFrame],
    pending_submission: &mut Option<Option<String>>,
    pending_typed: &mut String,
    input: &InputState,
    prev_input: &InputState,
    world: &mut WorldState,
) -> bool {
    let ctx = stack.last().map_or(VarContext::default(), |f| f.ctx);
    let dst = fields.dst_raw;
    let limit = fields.max_chars;
    let allow_cancel = fields.can_cancel;
    if let Some(submission) = pending_submission.take() {
        match submission {
            Some(text) => {
                let clean: String = text
                    .chars()
                    .filter(|&c| c != '\r' && c != '\n')
                    .take(limit)
                    .collect();
                let _ = world.write_122_destination_compat(dst, clean, ctx);
                world.systems.set_number(39, 0);
            }
            None => {
                if allow_cancel {
                    let _ = world.write_122_destination_compat(
                        dst,
                        fields.original_text.to_owned(),
                        ctx,
                    );
                    world.systems.set_number(39, -1);
                } else {
                    let _ = world.write_122_destination_compat(dst, fields.buffer.clone(), ctx);
                    world.systems.set_number(39, 0);
                }
            }
        }
        pending_typed.clear();
        return true;
    }

    let mut changed = false;
    let mut confirm_now = false;
    let mut cancel_now = false;
    if !pending_typed.is_empty() {
        let stream = std::mem::take(pending_typed);
        for ch in stream.chars() {
            match ch {
                '\n' | '\r' => {
                    confirm_now = true;
                    break;
                }
                '\x08' | '\x7f' => {
                    if fields.buffer.pop().is_some() {
                        changed = true;
                    }
                }
                '\x1b' => {
                    if allow_cancel {
                        cancel_now = true;
                        break;
                    }
                }
                c if !c.is_control() && fields.buffer.chars().count() < limit => {
                    fields.buffer.push(c);
                    changed = true;
                }
                _ => {}
            }
        }
    }
    // Also translate rising-edge raw DIK_* scancodes for CLI/canvas typing (#37).
    if !confirm_now && !cancel_now {
        let shift = input.is_key_down(42) || input.is_key_down(54);
        for code in 1u8..=220 {
            if input.is_key_down(code) && !prev_input.is_key_down(code) {
                match code {
                    1 if allow_cancel => {
                        cancel_now = true;
                        break;
                    }
                    28 | 156 => {
                        confirm_now = true;
                        break;
                    }
                    14 => {
                        if fields.buffer.pop().is_some() {
                            changed = true;
                        }
                    }
                    _ => {
                        if let Some(ch) = dik_to_ascii(code, shift)
                            && fields.buffer.chars().count() < limit
                        {
                            fields.buffer.push(ch);
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    if cancel_now {
        let _ = world.write_122_destination_compat(dst, fields.original_text.to_owned(), ctx);
        world.systems.set_number(39, -1);
        true
    } else if confirm_now {
        let _ = world.write_122_destination_compat(dst, fields.buffer.clone(), ctx);
        world.systems.set_number(39, 0);
        true
    } else {
        if changed {
            let _ = world.write_122_destination_compat(dst, fields.buffer.clone(), ctx);
        }
        false
    }
}

/// Translates DirectInput (`DIK_*`) scancodes into printable ASCII characters for interactive
/// `op=122 source_mode == 3` text input (`#37`, CLI scancodes & raw keyboard fallback).
fn dik_to_ascii(code: u8, shift: bool) -> Option<char> {
    const NUMPAD: &[(u8, char)] = &[
        (71, '7'),
        (72, '8'),
        (73, '9'),
        (74, '-'),
        (75, '4'),
        (76, '5'),
        (77, '6'),
        (78, '+'),
        (79, '1'),
        (80, '2'),
        (81, '3'),
        (82, '0'),
        (83, '.'),
    ];
    const PAIRS: &[(u8, char, char)] = &[
        (2, '1', '!'),
        (3, '2', '@'),
        (4, '3', '#'),
        (5, '4', '$'),
        (6, '5', '%'),
        (7, '6', '^'),
        (8, '7', '&'),
        (9, '8', '*'),
        (10, '9', '('),
        (11, '0', ')'),
        (12, '-', '_'),
        (13, '=', '+'),
        (16, 'q', 'Q'),
        (17, 'w', 'W'),
        (18, 'e', 'E'),
        (19, 'r', 'R'),
        (20, 't', 'T'),
        (21, 'y', 'Y'),
        (22, 'u', 'U'),
        (23, 'i', 'I'),
        (24, 'o', 'O'),
        (25, 'p', 'P'),
        (26, '[', '{'),
        (27, ']', '}'),
        (30, 'a', 'A'),
        (31, 's', 'S'),
        (32, 'd', 'D'),
        (33, 'f', 'F'),
        (34, 'g', 'G'),
        (35, 'h', 'H'),
        (36, 'j', 'J'),
        (37, 'k', 'K'),
        (38, 'l', 'L'),
        (39, ';', ':'),
        (40, '\'', '"'),
        (41, '`', '~'),
        (43, '\\', '|'),
        (44, 'z', 'Z'),
        (45, 'x', 'X'),
        (46, 'c', 'C'),
        (47, 'v', 'V'),
        (48, 'b', 'B'),
        (49, 'n', 'N'),
        (50, 'm', 'M'),
        (51, ',', '<'),
        (52, '.', '>'),
        (53, '/', '?'),
    ];
    if code == 57 {
        return Some(' ');
    }
    if let Some(&(_, ch)) = NUMPAD.iter().find(|&&(k, _)| k == code) {
        return Some(ch);
    }
    PAIRS
        .iter()
        .find(|&&(k, _, _)| k == code)
        .map(|&(_, unshifted, shifted)| if shift { shifted } else { unshifted })
}
