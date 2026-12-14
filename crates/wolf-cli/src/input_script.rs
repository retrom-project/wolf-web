use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use wolf_core::host::{InputState, LogicalInput};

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
const DIK_NUMPADENTER: u8 = 0x9C;
const DIK_UP: u8 = 0xC8;
const DIK_LEFT: u8 = 0xCB;
const DIK_RIGHT: u8 = 0xCD;
const DIK_DOWN: u8 = 0xD0;

/// Mouse button action in an offline CLI [`InputScript`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Move,
}

/// Logical or pointer action scheduled in an offline CLI [`InputScript`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputAction {
    Confirm,
    Cancel,
    Sub,
    Up,
    Down,
    Left,
    Right,
    Enter,
    Space,
    Escape,
    Key(u8),
    Mouse { x: f32, y: f32, button: MouseButton },
}

/// Single timed input event active for `[start_tick, start_tick + hold_ticks)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InputEvent {
    pub start_tick: u64,
    pub hold_ticks: u64,
    pub action: InputAction,
}

/// Deterministic input script driving `WolfEngine::step_tick` in headless CLI runs.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputScript {
    pub events: Vec<InputEvent>,
    /// Scheduled text-input character payloads `(tick, text)` (`<tick:text:payload>`), #37.
    #[serde(default)]
    pub text_events: Vec<(u64, String)>,
}

const REPEAT_DELAY_TICKS: u32 = 20;
const REPEAT_INTERVAL_TICKS: u32 = 6;

/// Stateful tick-by-tick sampler for [`InputScript`] implementing realistic WOLF key-repeat
/// cadence so holding a button/direction for 2..19 ticks triggers once on the rising edge
/// instead of repeating at 60 Hz under `123` wait-mode.
#[derive(Debug, Clone)]
pub struct InputScriptSampler<'a> {
    script: &'a InputScript,
    last_pointer: Option<[f32; 2]>,
    prev_dirs: [i32; 8],
    dir_hold: [u32; 8],
    btn_hold: [u32; 3],
}

impl<'a> InputScriptSampler<'a> {
    pub fn new(script: &'a InputScript) -> Self {
        Self {
            script,
            last_pointer: None,
            prev_dirs: [0; 8],
            dir_hold: [0; 8],
            btn_hold: [0; 3],
        }
    }

    pub fn sample_tick(&mut self, tick: u64) -> InputState {
        let mut state = self.script.sample(tick, &mut self.last_pointer);
        let dirs = state.logical.directions;
        let mut waiting_directions = [0i32; 8];
        for i in 0..8 {
            if dirs[i] != 0 {
                if dirs[i] == self.prev_dirs[i] {
                    self.dir_hold[i] = self.dir_hold[i].saturating_add(1);
                } else {
                    self.dir_hold[i] = 1;
                }
                if self.dir_hold[i] >= REPEAT_DELAY_TICKS
                    && (self.dir_hold[i] - REPEAT_DELAY_TICKS).is_multiple_of(REPEAT_INTERVAL_TICKS)
                {
                    waiting_directions[i] = dirs[i];
                }
            } else {
                self.dir_hold[i] = 0;
            }
        }
        self.prev_dirs = dirs;

        let buttons = state.logical.buttons;
        let mut button_repeat = 0u8;
        for (b, hold) in self.btn_hold.iter_mut().enumerate() {
            let mask = 1u8 << b;
            if (buttons & mask) != 0 {
                *hold = hold.saturating_add(1);
                if *hold >= REPEAT_DELAY_TICKS
                    && (*hold - REPEAT_DELAY_TICKS).is_multiple_of(REPEAT_INTERVAL_TICKS)
                {
                    button_repeat |= mask;
                }
            } else {
                *hold = 0;
            }
        }

        state.logical.waiting_directions = waiting_directions;
        state.logical.button_repeat = button_repeat;
        state
    }
    pub fn sample_typed_text(&self, tick: u64) -> Option<String> {
        let mut out = String::new();
        for (t, text) in &self.script.text_events {
            if *t == tick {
                out.push_str(text);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub fn is_empty(&self) -> bool {
        self.script.events.is_empty() && self.script.text_events.is_empty()
    }
}

impl InputScript {
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Creates a stateful sampler with realistic hold-repeat cadence for multi-tick runs.
    pub fn sampler(&self) -> InputScriptSampler<'_> {
        InputScriptSampler::new(self)
    }

    /// Samples the combined [`InputState`] for zero-based `tick`, retaining the last known
    /// pointer coordinates across ticks after mouse events so pointer hover stays realistic.
    pub fn sample(&self, tick: u64, last_pointer: &mut Option<[f32; 2]>) -> InputState {
        let mut state = InputState::default();
        if let Some(pos) = *last_pointer {
            state.pointer.position = pos;
            state.pointer.inside_viewport = true;
        }

        for ev in &self.events {
            let end = ev.start_tick.saturating_add(ev.hold_ticks);
            if tick < ev.start_tick || tick >= end {
                continue;
            }
            match ev.action {
                InputAction::Confirm => state.set_key(DIK_Z, true),
                InputAction::Cancel => state.set_key(DIK_X, true),
                InputAction::Sub => state.set_key(DIK_C, true),
                InputAction::Up => state.set_key(DIK_UP, true),
                InputAction::Down => state.set_key(DIK_DOWN, true),
                InputAction::Left => state.set_key(DIK_LEFT, true),
                InputAction::Right => state.set_key(DIK_RIGHT, true),
                InputAction::Enter => state.set_key(DIK_RETURN, true),
                InputAction::Space => state.set_key(DIK_SPACE, true),
                InputAction::Escape => state.set_key(DIK_ESCAPE, true),
                InputAction::Key(code) => state.set_key(code, true),
                InputAction::Mouse { x, y, button } => {
                    state.pointer.position = [x, y];
                    state.pointer.inside_viewport = true;
                    *last_pointer = Some([x, y]);
                    match button {
                        MouseButton::Left => state.pointer.buttons |= 0x01,
                        MouseButton::Right => state.pointer.buttons |= 0x02,
                        MouseButton::Middle => state.pointer.buttons |= 0x04,
                        MouseButton::Move => {}
                    }
                }
            }
        }

        state.logical = derive_logical_input(&state);
        state
    }
}

fn derive_logical_input(state: &InputState) -> LogicalInput {
    let k = |code: u8| state.is_key_down(code);
    let up = k(DIK_UP) || k(DIK_NUMPAD8);
    let down = k(DIK_DOWN) || k(DIK_NUMPAD2);
    let left = k(DIK_LEFT) || k(DIK_NUMPAD4);
    let right = k(DIK_RIGHT) || k(DIK_NUMPAD6);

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

    let confirm = k(DIK_Z) || k(DIK_RETURN) || k(DIK_NUMPADENTER) || k(DIK_SPACE);
    let cancel = k(DIK_X) || k(DIK_ESCAPE) || k(DIK_BACKSPACE);
    let sub = k(DIK_C) || k(DIK_LSHIFT) || k(DIK_RSHIFT);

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

    // WOLF RPG Editor logical direction selectors 1..=8 (`host.rs`):
    // [0]=dir4, [1]=dir8, [2]=up(8), [3]=down(2), [4]=left(4), [5]=right(6), [6]=vert, [7]=horiz.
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
    LogicalInput {
        directions,
        waiting_directions: [0; 8],
        buttons,
        button_repeat: 0,
        repeat_enabled: 0x03,
    }
}

/// Parses `--input-script "<tick:action:hold_ticks,...>"`.
///
/// Supported actions:
/// - `confirm`, `cancel`, `sub`, `up`, `down`, `left`, `right`
/// - `enter`, `space`, `escape`
/// - `key:<scancode>` (decimal or `0x`-prefixed DirectInput code)
/// - `mouse:<x>:<y>:<left|right|middle|move>` (with `:hold_ticks` or default 1 tick)
pub fn parse_input_script(spec: &str) -> Result<InputScript, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(InputScript::default());
    }

    let mut events = Vec::new();
    let mut text_events = Vec::new();
    for raw_entry in trimmed.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            return Err(format!("empty entry in --input-script '{spec}'"));
        }
        let parts: Vec<&str> = entry.split(':').collect();
        if parts.len() < 3 {
            return Err(format!(
                "invalid --input-script entry '{entry}' (expected <tick:action:hold_ticks>)"
            ));
        }

        let start_tick = parts[0].trim().parse::<u64>().map_err(|_| {
            format!(
                "invalid tick '{}' in --input-script entry '{entry}'",
                parts[0]
            )
        })?;

        let kind = parts[1].trim().to_ascii_lowercase();
        if kind == "text" {
            let payload = parts[2..].join(":");
            let unescaped = payload
                .replace("\\n", "\n")
                .replace("\\r", "\r")
                .replace("\\b", "\x08");
            text_events.push((start_tick, unescaped));
            continue;
        }
        let (action, hold_ticks) = match kind.as_str() {
            "mouse" => {
                if parts.len() != 5 && parts.len() != 6 {
                    return Err(format!(
                        "invalid mouse entry '{entry}' (expected <tick:mouse:x:y:left:hold_ticks>)"
                    ));
                }
                let x = parse_finite_f32(parts[2], "mouse x", entry)?;
                let y = parse_finite_f32(parts[3], "mouse y", entry)?;
                let button = match parts[4].trim().to_ascii_lowercase().as_str() {
                    "left" => MouseButton::Left,
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    "move" => MouseButton::Move,
                    other => {
                        return Err(format!(
                            "unsupported mouse button '{other}' in '{entry}' (expected left|right|middle|move)"
                        ));
                    }
                };
                let hold = if parts.len() == 6 {
                    parse_positive_u64(parts[5], "hold_ticks", entry)?
                } else {
                    1
                };
                (InputAction::Mouse { x, y, button }, hold)
            }
            "key" => {
                if parts.len() != 4 {
                    return Err(format!(
                        "invalid key entry '{entry}' (expected <tick:key:scancode:hold_ticks>)"
                    ));
                }
                let code = parse_u8_code(parts[2], entry)?;
                let hold = parse_positive_u64(parts[3], "hold_ticks", entry)?;
                (InputAction::Key(code), hold)
            }
            _ => {
                if parts.len() != 3 {
                    return Err(format!(
                        "invalid --input-script entry '{entry}' (expected <tick:action:hold_ticks>)"
                    ));
                }
                let action = match kind.as_str() {
                    "confirm" => InputAction::Confirm,
                    "cancel" => InputAction::Cancel,
                    "sub" => InputAction::Sub,
                    "up" => InputAction::Up,
                    "down" => InputAction::Down,
                    "left" => InputAction::Left,
                    "right" => InputAction::Right,
                    "enter" => InputAction::Enter,
                    "space" => InputAction::Space,
                    "escape" | "esc" => InputAction::Escape,
                    other => {
                        return Err(format!(
                            "unknown action '{other}' in '{entry}' (expected confirm|cancel|sub|up|down|left|right|mouse:x:y:left)"
                        ));
                    }
                };
                let hold = parse_positive_u64(parts[2], "hold_ticks", entry)?;
                (action, hold)
            }
        };

        events.push(InputEvent {
            start_tick,
            hold_ticks,
            action,
        });
    }

    Ok(InputScript {
        events,
        text_events,
    })
}

/// Parses `--dump-ticks "<t1,t2,...>"` into a sorted set of 1-based tick counts (`>= 1`).
pub fn parse_dump_ticks(spec: &str) -> Result<BTreeSet<u64>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut ticks = BTreeSet::new();
    for raw in trimmed.split(',') {
        let tok = raw.trim();
        let tick = tok
            .parse::<u64>()
            .map_err(|_| format!("invalid tick '{tok}' in --dump-ticks '{spec}'"))?;
        if tick == 0 {
            return Err(format!(
                "invalid tick 0 in --dump-ticks '{spec}' (tick indices are 1-based)"
            ));
        }
        ticks.insert(tick);
    }
    Ok(ticks)
}

fn parse_positive_u64(raw: &str, label: &str, entry: &str) -> Result<u64, String> {
    let v = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid {label} '{raw}' in '{entry}'"))?;
    if v == 0 {
        return Err(format!("{label} must be >= 1 in '{entry}'"));
    }
    Ok(v)
}

fn parse_finite_f32(raw: &str, label: &str, entry: &str) -> Result<f32, String> {
    let v = raw
        .trim()
        .parse::<f32>()
        .map_err(|_| format!("invalid {label} '{raw}' in '{entry}'"))?;
    if !v.is_finite() {
        return Err(format!("{label} must be finite in '{entry}'"));
    }
    Ok(v)
}

fn parse_u8_code(raw: &str, entry: &str) -> Result<u8, String> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u8::from_str_radix(hex, 16)
            .map_err(|_| format!("invalid hex key code '{raw}' in '{entry}'"))
    } else {
        s.parse::<u8>()
            .map_err(|_| format!("invalid key code '{raw}' in '{entry}'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_actions_mouse_and_samples_ticks() {
        let script = parse_input_script(
            "10:confirm:2,10:down:3,20:mouse:320:240:left:2,25:cancel:1,30:sub:2,35:key:0x1C:1",
        )
        .expect("parse script");
        assert_eq!(script.events.len(), 6);

        let mut last_ptr = None;
        let s9 = script.sample(9, &mut last_ptr);
        assert_eq!(s9.logical.buttons, 0);
        assert_eq!(s9.logical.directions[0], 0);

        let s10 = script.sample(10, &mut last_ptr);
        assert_eq!(s10.logical.buttons & 1, 1);
        assert!(s10.is_key_down(DIK_Z));
        assert_eq!(s10.logical.directions[0], 2);
        assert!(s10.is_key_down(DIK_DOWN));

        let s12 = script.sample(12, &mut last_ptr);
        assert_eq!(s12.logical.buttons, 0);
        assert_eq!(s12.logical.directions[0], 2);

        let s20 = script.sample(20, &mut last_ptr);
        assert_eq!(s20.pointer.position, [320.0, 240.0]);
        assert_eq!(s20.pointer.buttons, 1);
        assert!(s20.pointer.inside_viewport);

        let s22 = script.sample(22, &mut last_ptr);
        assert_eq!(s22.pointer.position, [320.0, 240.0]);
        assert_eq!(s22.pointer.buttons, 0);
        assert!(s22.pointer.inside_viewport);

        let s25 = script.sample(25, &mut last_ptr);
        assert_eq!(s25.logical.buttons & 2, 2);

        let s30 = script.sample(30, &mut last_ptr);
        assert_eq!(s30.logical.buttons & 4, 4);

        let s35 = script.sample(35, &mut last_ptr);
        assert!(s35.is_key_down(DIK_RETURN));
        assert_eq!(s35.logical.buttons & 1, 1);

        // Stateful sampler must not fire hold-repeat on tick 2, and should pulse at tick 20.
        let hold_script = parse_input_script("0:down:25,0:confirm:25").unwrap();
        let mut sampler = hold_script.sampler();
        for t in 0..25u64 {
            let s = sampler.sample_tick(t);
            let expected_repeat = t == 19; // 20th consecutive held tick (1-based)
            assert_eq!(
                s.logical.waiting_directions[0] != 0,
                expected_repeat,
                "tick {t}"
            );
            assert_eq!(
                (s.logical.button_repeat & 1) != 0,
                expected_repeat,
                "tick {t}"
            );
        }
    }

    #[test]
    fn logical_directions_match_wolf_up_down_left_right_slots() {
        let script = parse_input_script("0:up:1,1:down:1,2:left:1,3:right:1,4:up:1,4:right:1")
            .expect("parse direction script");
        let mut sampler = script.sampler();

        // Tick 0: UP -> slot 2 (selector 3) = 8
        let s_up = sampler.sample_tick(0);
        assert_eq!(s_up.logical.directions, [8, 8, 8, 0, 0, 0, 8, 0]);

        // Tick 1: DOWN -> slot 3 (selector 4) = 2
        let s_down = sampler.sample_tick(1);
        assert_eq!(s_down.logical.directions, [2, 2, 0, 2, 0, 0, 2, 0]);

        // Tick 2: LEFT -> slot 4 (selector 5) = 4
        let s_left = sampler.sample_tick(2);
        assert_eq!(s_left.logical.directions, [4, 4, 0, 0, 4, 0, 0, 4]);

        // Tick 3: RIGHT -> slot 5 (selector 6) = 6
        let s_right = sampler.sample_tick(3);
        assert_eq!(s_right.logical.directions, [6, 6, 0, 0, 0, 6, 0, 6]);

        // Tick 4: UP + RIGHT -> dir4=8, dir8=9, up=8, right=6, vert=8, horiz=6
        let s_diag = sampler.sample_tick(4);
        assert_eq!(s_diag.logical.directions, [8, 9, 8, 0, 0, 6, 8, 6]);
    }

    #[test]
    fn parses_dump_ticks_and_rejects_invalid() {
        let ticks = parse_dump_ticks("300, 60, 180, 60").expect("parse dump ticks");
        assert_eq!(ticks.into_iter().collect::<Vec<_>>(), vec![60, 180, 300]);
        assert!(parse_dump_ticks("0").is_err());
        assert!(parse_input_script("10:confirm:0").is_err());
        assert!(parse_input_script("10:bogus:2").is_err());
    }
}
