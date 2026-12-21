//! Keyboard, pointer, gamepad input latching, DirectInput logical mapping, and repeat cadence.

use wolf_core::host::{LogicalInput, PointerState, TouchPoint};

use super::WebHostBridge;

/// Initial hold delay (in 60 Hz ticks, ~400 ms) before wait-mode logical inputs start repeating.
const REPEAT_INITIAL_DELAY_TICKS: u32 = 24;
/// Repeat cadence (in 60 Hz ticks, ~100 ms / 10 Hz) while a directional or button input stays held.
const REPEAT_INTERVAL_TICKS: u32 = 6;

impl WebHostBridge {
    /// Update a single WOLF/DirectInput keyboard scancode (`0..=255`) and recompute logical input.
    ///
    /// Newly pressed keys are latched until consumed by [`Self::end_input_tick`] so sub-frame
    /// key taps (`keydown` + `keyup` within `< 16ms`) are never dropped between 60 Hz ticks.
    pub fn set_key(&mut self, key_index: u8, down: bool) {
        let word = usize::from(key_index / 64);
        let bit = 1u64 << (key_index % 64);
        if down {
            self.save_store.note_user_interaction();
            if (self.live_keys_down[word] & bit) == 0 {
                self.latched_keys_down[word] |= bit;
            }
            self.live_keys_down[word] |= bit;
        } else {
            self.live_keys_down[word] &= !bit;
        }
        self.sync_effective_input();
    }

    /// Update mouse/pointer state in logical viewport coordinates.
    ///
    /// Newly pressed buttons (and their press coordinates) are latched until consumed by
    /// [`Self::end_input_tick`] so fast trackpad taps and quick clicks (`pointerdown` +
    /// `pointerup` within `< 16ms`) are never lost between 60 Hz ticks; wheel deltas accumulate
    /// across sub-frame events until consumed.
    pub fn set_pointer(&mut self, x: f32, y: f32, buttons: u8, wheel_delta: i16, inside: bool) {
        if buttons != 0 {
            self.save_store.note_user_interaction();
        }
        let newly_pressed = buttons & !self.live_pointer.buttons;
        if newly_pressed != 0 {
            self.latched_pointer_buttons |= newly_pressed;
            self.latched_pointer_press = Some(([x, y], inside));
        }
        self.live_pointer = PointerState {
            position: [x, y],
            buttons,
            wheel_delta: self.live_pointer.wheel_delta.saturating_add(wheel_delta),
            inside_viewport: inside,
        };
        self.sync_effective_input();
    }

    /// Update standard-gamepad state (`dpad_mask`: bit0=up, bit1=down, bit2=left, bit3=right;
    /// `pad_buttons`: WOLF gamepad bitmask where `301..=315` occupy bits `4..=18`).
    ///
    /// Keeps keyboard and pointer coordinates completely independent of gamepad polling.
    pub fn set_gamepad(&mut self, connected: bool, dpad_mask: u8, pad_buttons: u32) {
        if connected && ((dpad_mask & 0x0F) != 0 || pad_buttons != 0) {
            self.save_store.note_user_interaction();
        }
        self.input.pad_connected = connected;
        if connected {
            let masked_dpad = dpad_mask & 0x0F;
            self.latched_gamepad_dpad_mask |= masked_dpad & !self.live_gamepad_dpad_mask;
            self.latched_pad_buttons |= pad_buttons & !self.live_pad_buttons;
            self.live_gamepad_dpad_mask = masked_dpad;
            self.live_pad_buttons = pad_buttons;
        } else {
            self.live_gamepad_dpad_mask = 0;
            self.latched_gamepad_dpad_mask = 0;
            self.live_pad_buttons = 0;
            self.latched_pad_buttons = 0;
            self.input.set_pad_sticks(0, 0, 0, 0);
        }
        self.sync_effective_input();
    }

    /// Update analog stick axes (`lx`, `ly`, `rx`, `ry` in WOLF `-1000..=1000` units) for `op=123` `0x401..=0x408`.
    pub fn set_gamepad_sticks(&mut self, lx: i16, ly: i16, rx: i16, ry: i16) {
        if self.input.pad_connected {
            if lx.abs() >= 100 || ly.abs() >= 100 || rx.abs() >= 100 || ry.abs() >= 100 {
                self.save_store.note_user_interaction();
            }
            self.input.set_pad_sticks(lx, ly, rx, ry);
        } else {
            self.input.set_pad_sticks(0, 0, 0, 0);
        }
    }

    /// Update active touch contacts in logical viewport coordinates for `op=123` `device=6` (`0x600`).
    pub fn set_touches(&mut self, points: &[TouchPoint]) {
        if !points.is_empty() {
            self.save_store.note_user_interaction();
        }
        self.input.set_touches(points);
    }

    /// Clear all held keys, pointer buttons, wheel delta, touch contacts, and gamepad buttons (on pause/blur/dialog/exit).
    pub fn release_all_input(&mut self) {
        self.live_keys_down = [0; 4];
        self.latched_keys_down = [0; 4];
        self.live_pointer.buttons = 0;
        self.live_pointer.wheel_delta = 0;
        self.latched_pointer_buttons = 0;
        self.latched_pointer_press = None;
        self.live_gamepad_dpad_mask = 0;
        self.latched_gamepad_dpad_mask = 0;
        self.live_pad_buttons = 0;
        self.latched_pad_buttons = 0;
        self.input.keys_down = [0; 4];
        self.input.pad_buttons = 0;
        self.input.set_pad_sticks(0, 0, 0, 0);
        self.gamepad_dpad_mask = 0;
        self.button_hold_ticks = [0; 3];
        self.dir_hold_ticks = 0;
        self.last_held_dir = 0;
        self.input.logical = LogicalInput::default();
        self.input.pointer.buttons = 0;
        self.input.pointer.wheel_delta = 0;
        self.input.set_touches(&[]);
    }

    /// Clear one-shot per-tick input deltas and consumed sub-frame latches after stepping a tick.
    pub fn end_input_tick(&mut self) {
        self.latched_keys_down = [0; 4];
        self.latched_pointer_buttons = 0;
        self.latched_pointer_press = None;
        self.live_pointer.wheel_delta = 0;
        self.latched_gamepad_dpad_mask = 0;
        self.latched_pad_buttons = 0;
        self.sync_effective_input();
        self.input.pointer.wheel_delta = 0;
        self.input.logical.waiting_directions = [0; 8];
        self.input.logical.button_repeat = 0;
    }

    fn sync_effective_input(&mut self) {
        for i in 0..4 {
            self.input.keys_down[i] = self.live_keys_down[i] | self.latched_keys_down[i];
        }
        let effective_buttons = self.live_pointer.buttons | self.latched_pointer_buttons;
        let (position, inside_viewport) = if self.latched_pointer_buttons != 0
            && let Some((click_pos, click_inside)) = self.latched_pointer_press
        {
            (click_pos, click_inside)
        } else {
            (
                self.live_pointer.position,
                self.live_pointer.inside_viewport,
            )
        };
        self.input.pointer = PointerState {
            position,
            buttons: effective_buttons,
            wheel_delta: self.live_pointer.wheel_delta,
            inside_viewport,
        };
        if self.input.pad_connected {
            self.gamepad_dpad_mask = self.live_gamepad_dpad_mask | self.latched_gamepad_dpad_mask;
            self.input.pad_buttons = self.live_pad_buttons | self.latched_pad_buttons;
        } else {
            self.gamepad_dpad_mask = 0;
            self.input.pad_buttons = 0;
        }
        self.recompute_logical_input();
    }

    pub(super) fn recompute_logical_input(&mut self) {
        // DirectInput / DxLib standard WOLF RPG Editor key codes.
        const DIK_ESCAPE: u8 = 0x01;
        const DIK_BACKSPACE: u8 = 0x0E;
        const DIK_RETURN: u8 = 0x1C;
        const DIK_LSHIFT: u8 = 0x2A;
        const DIK_Z: u8 = 0x2C;
        const DIK_X: u8 = 0x2D;
        const DIK_C: u8 = 0x2E;
        const DIK_RSHIFT: u8 = 0x36;
        const DIK_SPACE: u8 = 0x39;
        const DIK_NUMPAD8: u8 = 0x48;
        const DIK_NUMPAD4: u8 = 0x4B;
        const DIK_NUMPAD6: u8 = 0x4D;
        const DIK_NUMPAD2: u8 = 0x50;
        const DIK_NUMPAD0: u8 = 0x52;
        const DIK_NUMPADENTER: u8 = 0x9C;
        const DIK_UP: u8 = 0xC8;
        const DIK_LEFT: u8 = 0xCB;
        const DIK_RIGHT: u8 = 0xCD;
        const DIK_DOWN: u8 = 0xD0;
        const DIK_INSERT: u8 = 0xD2;

        let pov_mask = self.input.pad_pov_dpad();
        let lstick_mask = self.input.pad_lstick_dpad();
        let (pov_enabled, lstick_enabled) = self.engine.as_ref().map_or((true, true), |engine| {
            (
                engine.world.systems.number(134) != 0,
                engine.world.systems.number(135) != 0,
            )
        });
        let effective_pad_dpad = if pov_mask != 0 || lstick_mask != 0 {
            (if pov_enabled { pov_mask } else { 0 })
                | (if lstick_enabled { lstick_mask } else { 0 })
        } else if !pov_enabled && !lstick_enabled {
            0
        } else {
            self.gamepad_dpad_mask
        };

        let k = |code: u8| self.input.is_key_down(code);
        let up = k(DIK_UP) || k(DIK_NUMPAD8) || (effective_pad_dpad & 0x01) != 0;
        let down = k(DIK_DOWN) || k(DIK_NUMPAD2) || (effective_pad_dpad & 0x02) != 0;
        let left = k(DIK_LEFT) || k(DIK_NUMPAD4) || (effective_pad_dpad & 0x04) != 0;
        let right = k(DIK_RIGHT) || k(DIK_NUMPAD6) || (effective_pad_dpad & 0x08) != 0;

        let vert = match (up, down) {
            (true, false) => 8,
            (false, true) => 2,
            _ => 0,
        };
        let horiz = match (left, right) {
            (true, false) => 4,
            (false, true) => 6,
            _ => 0,
        };
        let dir8 = match (vert, horiz) {
            (2, 4) => 1,
            (2, 0) => 2,
            (2, 6) => 3,
            (0, 4) => 4,
            (0, 6) => 6,
            (8, 4) => 7,
            (8, 0) => 8,
            (8, 6) => 9,
            _ => 0,
        };
        let dir4 = if vert != 0 { vert } else { horiz };

        let confirm = k(DIK_Z)
            || k(DIK_RETURN)
            || k(DIK_NUMPADENTER)
            || k(DIK_SPACE)
            || self.input.is_pad_button_down(301);
        let cancel = k(DIK_X)
            || k(DIK_ESCAPE)
            || k(DIK_BACKSPACE)
            || k(DIK_NUMPAD0)
            || k(DIK_INSERT)
            || self.input.is_pad_button_down(302);
        let sub = k(DIK_C) || k(DIK_LSHIFT) || k(DIK_RSHIFT) || self.input.is_pad_button_down(303);

        let mut buttons = 0u8;
        if confirm {
            buttons |= 0x01;
        }
        if cancel {
            buttons |= 0x02;
        }
        if sub {
            buttons |= 0x04;
        }

        let directions = [
            dir4,
            dir8,
            if up { 8 } else { 0 },
            if down { 2 } else { 0 },
            if left { 4 } else { 0 },
            if right { 6 } else { 0 },
            vert,
            horiz,
        ];
        for (b, hold_ticks) in self.button_hold_ticks.iter_mut().enumerate() {
            if (buttons & (1 << b)) == 0 {
                *hold_ticks = 0;
            }
        }
        let active_dir = if dir8 != 0 { dir8 } else { dir4 };
        if active_dir == 0 {
            self.dir_hold_ticks = 0;
            self.last_held_dir = 0;
        }
        // Keep one-shot wait-mode repeat pulses cleared until `prepare_input_repeat_for_tick`
        // evaluates the hold-repeat cadence on each 60 Hz tick.
        self.input.logical = LogicalInput {
            directions,
            waiting_directions: [0; 8],
            buttons,
            button_repeat: 0,
            repeat_enabled: 0x03,
        };
    }

    /// Advance 60 Hz hold timers and emit one-shot `waiting_directions` / `button_repeat`
    /// pulses only on the configured hold-repeat cadence (not on every held frame).
    pub(super) fn prepare_input_repeat_for_tick(&mut self) {
        let buttons = self.input.logical.buttons;
        let mut button_repeat = 0u8;
        for (bit, counter) in self.button_hold_ticks.iter_mut().enumerate() {
            let mask = 1u8 << bit;
            if (buttons & mask) != 0 {
                *counter = counter.saturating_add(1);
                if *counter >= REPEAT_INITIAL_DELAY_TICKS
                    && (*counter - REPEAT_INITIAL_DELAY_TICKS).is_multiple_of(REPEAT_INTERVAL_TICKS)
                {
                    button_repeat |= mask;
                }
            } else {
                *counter = 0;
            }
        }

        let directions = self.input.logical.directions;
        let active_dir = if directions[1] != 0 {
            directions[1]
        } else {
            directions[0]
        };
        let waiting_directions = if active_dir != 0 {
            if active_dir != self.last_held_dir {
                self.last_held_dir = active_dir;
                self.dir_hold_ticks = 1;
            } else {
                self.dir_hold_ticks = self.dir_hold_ticks.saturating_add(1);
            }
            if self.dir_hold_ticks >= REPEAT_INITIAL_DELAY_TICKS
                && (self.dir_hold_ticks - REPEAT_INITIAL_DELAY_TICKS)
                    .is_multiple_of(REPEAT_INTERVAL_TICKS)
            {
                directions
            } else {
                [0; 8]
            }
        } else {
            self.last_held_dir = 0;
            self.dir_hold_ticks = 0;
            [0; 8]
        };

        self.input.logical.button_repeat = button_repeat;
        self.input.logical.waiting_directions = waiting_directions;
    }
}
