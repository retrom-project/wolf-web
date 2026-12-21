//! Input state, touch points, and `op=125`/`op=126` input policy contracts for `wolf-core`.

use serde::{Deserialize, Serialize};

/// Maximum simultaneous active touch points tracked for WOLF 3.x `op=123` `device=6` (`0x600`).
pub const MAX_TOUCH_POINTS: usize = 10;

/// Active touch contact in logical viewport coordinates for `op=123` `device=6` (`0x601..=0x603`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TouchPoint {
    /// Non-negative pointer/touch identifier (`0x603`), or `-1` when inactive.
    pub id: i32,
    /// Logical viewport X coordinate (`0x601`).
    pub x: f32,
    /// Logical viewport Y coordinate (`0x602`).
    pub y: f32,
}

/// Logical input sample matching WOLF engine logical selectors (`1..=8` directions, actions `10..=12`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalInput {
    /// Selectors 1..8: 4-way/8-way directions, up/down/left/right, vertical/horizontal.
    pub directions: [i32; 8],
    /// Directional repeat/trigger values for waiting input modes `0`/`1`.
    pub waiting_directions: [i32; 8],
    /// Bitmask of logical actions: bit 0 = confirm (10), bit 1 = cancel (11), bit 2 = sub (12).
    pub buttons: u8,
    /// Repeat pulses for confirm/cancel actions.
    pub button_repeat: u8,
    /// Enabled repeat flags for confirm/cancel actions.
    pub repeat_enabled: u8,
}

/// Pointer / mouse snapshot in logical viewport coordinates.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PointerState {
    pub position: [f32; 2],
    /// Bit 0 = left, bit 1 = right, bit 2 = middle.
    pub buttons: u8,
    pub wheel_delta: i16,
    pub inside_viewport: bool,
}

const fn default_keys_enabled() -> [u64; 4] {
    [u64::MAX; 4]
}

const fn default_true() -> bool {
    true
}

/// Input gating policy modified by WOLF opcode `126` (`InputControl`) and `125` (`SimulateInput`).
///
/// Basic mode (`(flags as u32) >> 28 == 0`, IDA `A18380` / `A18190`, `0xF7` bit layout):
/// - Low nibble: `0x01` = Confirm, `0x02` = Cancel, `0x04` = Sub (`0x08` unused)
/// - High nibble: `0x10` = Down, `0x20` = Left, `0x40` = Right, `0x80` = Up
///
/// Raw keyboard mode (`(flags as u32) >> 28 == 1`, `GamePro.exe` `0x4b3ee0..0x4b4118`):
/// - `126` enables (`flags & 0x100 == 0`) or disables (`flags & 0x100 != 0`) individual/all
///   keyboard keys (`sub = 0`), mouse (`sub = 1`), gamepad (`sub = 2`), or all 3 (`sub = 3`).
/// - `125` simulates a single raw keyboard keycode (`args[1]`, `100..=355` or `0..=255`) for 1 tick.
///
/// Mouse simulation mode (`(flags as u32) >> 28 == 2`, `kalwud_372` `sub_9FE750`):
/// - `0x01` = Left button, `0x02` = Right button, `0x04` = Middle button
/// - `0x08` = Cursor position `(args[1], args[2])`
/// - `0x10` = Mouse wheel delta `args[1]`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPolicy {
    pub logical_mask: u8,
    pub player_mask: u8,
    pub simulated_buttons: u8,
    /// 256-bit keyboard key-enable mask (`126` raw mode, all enabled by default).
    #[serde(default = "default_keys_enabled")]
    pub keys_enabled: [u64; 4],
    /// Mouse enable flag (`126` raw mode `sub=1`/`3`, enabled by default).
    #[serde(default = "default_true")]
    pub mouse_enabled: bool,
    /// Gamepad enable flag (`126` raw mode `sub=2`/`3`, enabled by default).
    #[serde(default = "default_true")]
    pub pad_enabled: bool,
    /// 256-bit raw keyboard keys simulated for one tick (`125` raw mode `0x1000_0000`).
    #[serde(default)]
    pub simulated_keys: [u64; 4],
    /// Simulated mouse button bitmask for one tick (`125` mode `0x2000_0000`: bit 0=L, 1=R, 2=M).
    #[serde(default)]
    pub simulated_mouse_buttons: u8,
    /// Simulated mouse position `[x, y]` for one tick (`125` mode `0x2000_0008`).
    #[serde(default)]
    pub simulated_mouse_pos: Option<[i32; 2]>,
    /// Simulated mouse wheel delta for one tick (`125` mode `0x2000_0010`).
    #[serde(default)]
    pub simulated_mouse_wheel: Option<i16>,
}

impl Default for InputPolicy {
    fn default() -> Self {
        Self {
            logical_mask: 0xf7,
            player_mask: 0xf7,
            simulated_buttons: 0,
            keys_enabled: [u64::MAX; 4],
            mouse_enabled: true,
            pad_enabled: true,
            simulated_keys: [0; 4],
            simulated_mouse_buttons: 0,
            simulated_mouse_pos: None,
            simulated_mouse_wheel: None,
        }
    }
}

impl InputPolicy {
    /// Applies WOLF `126` input control flags (`A18380`) without an optional raw keycode argument.
    pub fn update(&mut self, flags: i32) {
        self.update_with_arg(flags, None);
    }

    /// Applies WOLF `126` input control flags (`A18380` basic mode + `GamePro.exe` `0x4b3ee0..0x4b4118`
    /// raw device/key mode when `(flags as u32) >> 28 == 1`).
    pub fn update_with_arg(&mut self, flags: i32, raw_key_arg: Option<i32>) {
        let uflags = flags as u32;
        if (uflags >> 28) == 1 {
            let enable = ((uflags >> 8) & 1) == 0;
            let sub = uflags & 0x0F;
            if matches!(sub, 0 | 3) {
                if sub == 0
                    && let Some(key_val) = raw_key_arg
                    && key_val >= 0
                {
                    let code = Self::normalize_raw_key_code(key_val);
                    self.set_key_enabled(code, enable);
                } else {
                    self.keys_enabled = if enable { [u64::MAX; 4] } else { [0; 4] };
                }
            }
            if matches!(sub, 1 | 3) {
                self.mouse_enabled = enable;
            }
            if matches!(sub, 2 | 3) {
                self.pad_enabled = enable;
            }
            return;
        }
        let selected = flags as u8 & 0xf7;
        self.logical_mask =
            (self.logical_mask & !selected) | if flags & 0x200 == 0 { selected } else { 0 };
        self.player_mask =
            (self.player_mask & !selected) | if flags & 0x300 == 0 { selected } else { 0 };
    }

    /// Applies WOLF `125` input simulation with a single optional operand.
    pub fn simulate_with_arg(&mut self, flags: i32, raw_key_arg: Option<i32>) {
        self.simulate_with_args(flags, raw_key_arg, None);
    }

    /// Applies WOLF `125` input simulation (`sub_9FE750`):
    /// - High nibble `0`: basic logical buttons/directions (`0xF7`)
    /// - High nibble `1`: raw keyboard keycode (`arg1`)
    /// - High nibble `2`: mouse simulation (`0x01` L, `0x02` R, `0x04` M, `0x08` pos `(arg1, arg2)`,
    ///   `0x10` wheel `arg1`)
    pub fn simulate_with_args(&mut self, flags: i32, arg1: Option<i32>, arg2: Option<i32>) {
        let uflags = flags as u32;
        match uflags >> 28 {
            0 => {
                self.simulated_buttons |= (flags as u8) & 0xf7;
            }
            1 => {
                if let Some(key_val) = arg1
                    && key_val >= 0
                {
                    let code = Self::normalize_raw_key_code(key_val);
                    self.set_key_simulated(code, true);
                }
            }
            2 => {
                if (uflags & 0x01) != 0 {
                    self.simulated_mouse_buttons |= 0x01;
                }
                if (uflags & 0x02) != 0 {
                    self.simulated_mouse_buttons |= 0x02;
                }
                if (uflags & 0x04) != 0 {
                    self.simulated_mouse_buttons |= 0x04;
                }
                if (uflags & 0x08) != 0 {
                    let x = arg1.unwrap_or(0);
                    let y = arg2.unwrap_or(0);
                    self.simulated_mouse_pos = Some([x, y]);
                }
                if (uflags & 0x10) != 0 {
                    let wheel = arg1
                        .unwrap_or(0)
                        .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                        as i16;
                    self.simulated_mouse_wheel = Some(wheel);
                }
            }
            _ => {}
        }
    }

    /// Clears all one-tick `125` simulated inputs.
    pub fn clear_simulated(&mut self) {
        self.simulated_buttons = 0;
        self.simulated_keys = [0; 4];
        self.simulated_mouse_buttons = 0;
        self.simulated_mouse_pos = None;
        self.simulated_mouse_wheel = None;
    }

    const fn normalize_raw_key_code(key_val: i32) -> u8 {
        let shifted = if key_val >= 100 {
            key_val - 100
        } else {
            key_val
        };
        if shifted < 0 {
            0
        } else if shifted > 255 {
            255
        } else {
            shifted as u8
        }
    }

    /// Sets or clears the `126` enable bit for raw keyboard keycode `code` (`0..=255`).
    pub fn set_key_enabled(&mut self, code: u8, enabled: bool) {
        let word = &mut self.keys_enabled[usize::from(code) / 64];
        let mask = 1u64 << (code % 64);
        if enabled {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Returns `true` if raw keyboard keycode `code` (`0..=255`) is permitted by `126`.
    pub const fn is_key_enabled(self, code: u8) -> bool {
        (self.keys_enabled[(code as usize) / 64] & (1u64 << (code % 64))) != 0
    }

    /// Sets or clears the `125` one-tick simulated key bit for raw keyboard keycode `code` (`0..=255`).
    pub fn set_key_simulated(&mut self, code: u8, down: bool) {
        let word = &mut self.simulated_keys[usize::from(code) / 64];
        let mask = 1u64 << (code % 64);
        if down {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Returns `true` if raw keyboard keycode `code` (`0..=255`) is simulated on this tick.
    pub const fn is_key_simulated(self, code: u8) -> bool {
        (self.simulated_keys[(code as usize) / 64] & (1u64 << (code % 64))) != 0
    }

    /// Computes effective raw key state after applying `126` key disables and `125` simulated keys.
    pub const fn effective_key_down(self, physical_down: bool, code: u8) -> bool {
        (physical_down && self.is_key_enabled(code)) || self.is_key_simulated(code)
    }

    /// Maps a WOLF numpad direction (`1..=9 != 5`) to its `InputPolicy` high-nibble bitmask
    /// (`0x10` = Down, `0x20` = Left, `0x40` = Right, `0x80` = Up).
    pub const fn direction_mask(dir: i32) -> u8 {
        match dir {
            1 => 0x20 | 0x10,
            2 => 0x10,
            3 => 0x40 | 0x10,
            4 => 0x20,
            6 => 0x40,
            7 => 0x20 | 0x80,
            8 => 0x80,
            9 => 0x40 | 0x80,
            _ => 0,
        }
    }

    /// Computes effective logical buttons (`0x01`=Confirm, `0x02`=Cancel, `0x04`=Sub) after
    /// applying `logical_mask & 0x07` and bypassing gates for `simulated_buttons & 0x07`
    /// (IDA `keyboard.rs:149-150`).
    pub const fn effective_logical_buttons(self, physical_buttons: u8) -> u8 {
        (physical_buttons & (self.logical_mask & 0x07)) | (self.simulated_buttons & 0x07)
    }

    /// Returns `true` if `logical_mask` (or simulated input) permits numpad direction `dir`.
    pub const fn logical_allows_direction(self, dir: i32) -> bool {
        let mask = Self::direction_mask(dir);
        mask != 0 && ((self.logical_mask | self.simulated_buttons) & mask) == mask
    }

    /// Returns `true` if `player_mask` permits direct player movement in numpad direction `dir`
    /// (IDA `game.rs:671-682`).
    pub const fn player_allows_direction(self, dir: i32) -> bool {
        let mask = Self::direction_mask(dir);
        mask != 0 && (self.player_mask & mask) == mask
    }

    /// Returns `true` if `player_mask` permits map decide-key interaction (`0x01`, IDA `game.rs:669`).
    pub const fn player_allows_confirm(self) -> bool {
        (self.player_mask & 0x01) != 0
    }
}

/// Tick-boundary platform-agnostic input snapshot passed from host/DOM/gamepad into `wolf-core`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InputState {
    /// 256-bit keyboard state indexed by WOLF/DirectInput key indices (`0..=255`).
    pub keys_down: [u64; 4],
    /// Host-level input inhibition (e.g., unfocused window / modal pause).
    pub blocked: bool,
    /// Gamepad button mask (`301..=316` occupy bits `4..=19`; `317..=320` occupy bits `28..=31`;
    /// bits `20..=23` carry POV D-pad and `24..=27` carry left-stick D-pad).
    pub pad_buttons: u32,
    pub pad_connected: bool,
    /// Left analog stick `[x, y]` in WOLF `-1000..=1000` units (`+X` right, `+Y` down) for `op=123` `0x401..=0x404`.
    #[serde(default)]
    pub pad_left_stick: [i16; 2],
    /// Right analog stick `[x, y]` in WOLF `-1000..=1000` units (`+X` right, `+Y` down) for `op=123` `0x405..=0x408`.
    #[serde(default)]
    pub pad_right_stick: [i16; 2],
    /// Pre-mapped engine logical directions and action buttons.
    pub logical: LogicalInput,
    /// Logical-coordinate mouse/pointer state.
    pub pointer: PointerState,
    /// Active multi-touch contacts in logical viewport coordinates for `op=123` `device=6` (`0x600`).
    #[serde(default)]
    pub touches: [TouchPoint; MAX_TOUCH_POINTS],
    /// Number of active entries in `touches` (`0..=MAX_TOUCH_POINTS`).
    #[serde(default)]
    pub touch_count: u8,
}

impl InputState {
    const fn pad_button_bit(button_code: i32) -> Option<u32> {
        if button_code >= 301 && button_code <= 316 {
            Some(1u32 << (button_code - 297))
        } else if button_code >= 317 && button_code <= 320 {
            Some(1u32 << (28 + (button_code - 317)))
        } else {
            None
        }
    }

    /// Sets or clears a WOLF/DirectInput key index (`0..=255`).
    pub fn set_key(&mut self, key_index: u8, down: bool) {
        let word = &mut self.keys_down[usize::from(key_index) / 64];
        let mask = 1u64 << (key_index % 64);
        if down {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Queries whether a WOLF/DirectInput key index (`0..=255`) is pressed.
    pub const fn is_key_down(&self, key_index: u8) -> bool {
        (self.keys_down[(key_index as usize) / 64] & (1u64 << (key_index % 64))) != 0
    }

    /// Sets or clears a WOLF gamepad button (`301..=320`, IDA `sub_93F740` / `sub_9A5120`).
    pub fn set_pad_button(&mut self, button_code: i32, down: bool) {
        if let Some(mask) = Self::pad_button_bit(button_code) {
            if down {
                self.pad_buttons |= mask;
            } else {
                self.pad_buttons &= !mask;
            }
        }
    }

    /// Queries whether a WOLF gamepad button (`301..=320`) is pressed.
    pub const fn is_pad_button_down(&self, button_code: i32) -> bool {
        match Self::pad_button_bit(button_code) {
            Some(mask) => (self.pad_buttons & mask) != 0,
            None => false,
        }
    }

    /// Stores optional separate gamepad POV/D-pad directional bits (`0x1=Up, 0x2=Down, 0x4=Left,
    /// 0x8=Right`) in unused upper bits `20..=23` of `pad_buttons` (for `Sys[134]` gating).
    pub fn set_pad_pov_dpad(&mut self, mask: u8) {
        self.pad_buttons = (self.pad_buttons & !(0x0F << 20)) | (u32::from(mask & 0x0F) << 20);
    }

    /// Stores optional separate gamepad left-stick directional bits (`0x1=Up, 0x2=Down, 0x4=Left,
    /// 0x8=Right`) in unused upper bits `24..=27` of `pad_buttons` (for `Sys[135]` gating).
    pub fn set_pad_lstick_dpad(&mut self, mask: u8) {
        self.pad_buttons = (self.pad_buttons & !(0x0F << 24)) | (u32::from(mask & 0x0F) << 24);
    }

    /// Returns the separated gamepad POV/D-pad directional mask (`0x1=Up, 0x2=Down, 0x4=Left, 0x8=Right`).
    pub const fn pad_pov_dpad(&self) -> u8 {
        ((self.pad_buttons >> 20) & 0x0F) as u8
    }

    /// Returns the separated gamepad left-stick directional mask (`0x1=Up, 0x2=Down, 0x4=Left, 0x8=Right`).
    pub const fn pad_lstick_dpad(&self) -> u8 {
        ((self.pad_buttons >> 24) & 0x0F) as u8
    }

    /// Sets analog left/right stick coordinates clamped to WOLF `-1000..=1000` units.
    pub fn set_pad_sticks(&mut self, lx: i16, ly: i16, rx: i16, ry: i16) {
        self.pad_left_stick = [lx.clamp(-1000, 1000), ly.clamp(-1000, 1000)];
        self.pad_right_stick = [rx.clamp(-1000, 1000), ry.clamp(-1000, 1000)];
    }

    /// Replaces the active touch contact list (clamped to [`MAX_TOUCH_POINTS`]).
    pub fn set_touches(&mut self, points: &[TouchPoint]) {
        let count = points.len().min(MAX_TOUCH_POINTS);
        self.touches = [TouchPoint::default(); MAX_TOUCH_POINTS];
        self.touches[..count].copy_from_slice(&points[..count]);
        self.touch_count = count as u8;
    }

    /// Returns the active touch contact at 0-based `index`, if present.
    pub fn touch_at(&self, index: usize) -> Option<TouchPoint> {
        let count = usize::from(self.touch_count).min(MAX_TOUCH_POINTS);
        (index < count).then(|| self.touches[index])
    }
}
