//! WOLF input binding remapping, UI direction extraction, and `123` device sampling.

use crate::host::{InputPolicy, InputState};
use crate::world::WorldState;
use std::collections::BTreeMap;

/// Applies native WOLF `Sys[52..=54]` (keyboard Confirm/Cancel/Sub) and `Sys[55..=57]`
/// (gamepad Confirm/Cancel/Sub, codes `301..=315`, default `301/302/303`) remappings onto
/// `InputState::logical.buttons` (IDA `9BC848..9BC925`).
///
/// Leaves purely synthetic `logical.buttons` (when neither `keys_down` nor `pad_buttons` is
/// active) completely intact so headless logical-input tests remain unaffected.
pub(crate) fn apply_system_button_bindings(
    input: &InputState,
    world: &WorldState,
    policy: InputPolicy,
) -> InputState {
    let mut out = *input;
    if out.blocked {
        return out;
    }
    apply_button_remappings(input, world, policy, &mut out);
    apply_directional_bindings(world, policy, &mut out);
    out
}

fn perm_kb_down(input: &InputState, bit: usize) -> bool {
    match bit {
        0 => input.is_key_down(28) || input.is_key_down(57) || input.is_key_down(156), // Enter/Space/NumEnter
        1 => {
            input.is_key_down(1)
                || input.is_key_down(14)
                || input.is_key_down(82)
                || input.is_key_down(210)
        } // Esc/BS/Num0/Ins
        2 => input.is_key_down(42) || input.is_key_down(54), // LShift/RShift
        _ => false,
    }
}

fn apply_button_remappings(
    input: &InputState,
    world: &WorldState,
    policy: InputPolicy,
    out: &mut InputState,
) {
    let sys_keys = [
        world.systems.number(52),
        world.systems.number(53),
        world.systems.number(54),
    ];
    let sys_pads = [
        world.systems.number(55),
        world.systems.number(56),
        world.systems.number(57),
    ];
    let default_diks: [u8; 3] = [44, 45, 46]; // DIK_Z, DIK_X, DIK_C
    let default_pads: [i32; 3] = [301, 302, 303];

    let effective_kb_dik = |bit: usize| -> u8 {
        let code = sys_keys[bit];
        if (100..=355).contains(&code) {
            (code - 100) as u8
        } else {
            default_diks[bit]
        }
    };
    let effective_pad_code = |bit: usize| -> i32 {
        let code = sys_pads[bit];
        if (301..=320).contains(&code) {
            code
        } else {
            default_pads[bit]
        }
    };

    let kb_remapped = (0..3).any(|b| effective_kb_dik(b) != default_diks[b]);
    let pad_remapped = (0..3).any(|b| effective_pad_code(b) != default_pads[b]);

    if out.pad_buttons != 0 {
        let mut pad_logical = 0u8;
        if policy.pad_enabled {
            for bit in 0..3 {
                if out.is_pad_button_down(effective_pad_code(bit)) {
                    pad_logical |= 1u8 << bit;
                }
            }
        }
        if pad_remapped || !policy.pad_enabled {
            // Strip any host-injected default `301/302/303` pad-only bits so remapped presets
            // (e.g. PlayStation Confirm=`302`/Cancel=`301`) or disabled gamepads never leak.
            for (bit, &default_pad) in default_pads.iter().enumerate() {
                let mask = 1u8 << bit;
                let default_pad_down = out.is_pad_button_down(default_pad);
                let kb_holds = perm_kb_down(input, bit) || out.is_key_down(effective_kb_dik(bit));
                if default_pad_down && !kb_holds {
                    out.logical.buttons &= !mask;
                }
            }
        }
        out.logical.buttons |= pad_logical;
    }

    if kb_remapped && out.keys_down != [0; 4] {
        for (bit, &default_dik) in default_diks.iter().enumerate() {
            let mask = 1u8 << bit;
            let eff_dik = effective_kb_dik(bit);
            if eff_dik != default_dik && out.is_key_down(default_dik) {
                let pad_holds =
                    policy.pad_enabled && out.is_pad_button_down(effective_pad_code(bit));
                if !perm_kb_down(input, bit) && !pad_holds {
                    out.logical.buttons &= !mask;
                }
            }
            if out.is_key_down(eff_dik) {
                out.logical.buttons |= mask;
            }
        }
    }

    out.logical.button_repeat &= out.logical.buttons;
}

fn apply_directional_bindings(world: &WorldState, policy: InputPolicy, out: &mut InputState) {
    // Gate separated gamepad POV (`Sys[134]`) & L-stick (`Sys[135]`) directional masks, and
    // map `Game.dat cfg[40]` numpad diagonal keys (`Num1=0x4F, Num3=0x51, Num7=0x47, Num9=0x49`)
    // to 2-axis composite logical directions.
    let pov = out.pad_pov_dpad();
    let lstick = out.pad_lstick_dpad();
    let sys134 = world.systems.number(134) != 0;
    let sys135 = world.systems.number(135) != 0;
    let allowed_pad = if policy.pad_enabled {
        (if sys134 { pov } else { 0 }) | (if sys135 { lstick } else { 0 })
    } else {
        0
    };
    let pad_gated = (pov | lstick) != 0
        && (((pov | lstick) & !allowed_pad) != 0 || out.logical.directions == [0; 8]);

    let key_eff = |code: u8| policy.effective_key_down(out.is_key_down(code), code);
    let (diag_up, diag_down, diag_left, diag_right) = if world.numpad_diagonal_enabled {
        let num7 = key_eff(0x47); // Up + Left
        let num9 = key_eff(0x49); // Up + Right
        let num1 = key_eff(0x4F); // Down + Left
        let num3 = key_eff(0x51); // Down + Right
        (num7 || num9, num1 || num3, num7 || num1, num9 || num3)
    } else {
        (false, false, false, false)
    };
    let has_numpad_diag = diag_up || diag_down || diag_left || diag_right;

    if !pad_gated && !has_numpad_diag {
        return;
    }

    let (up, down, left, right) = if pad_gated {
        let kb_up = key_eff(0xC8) || key_eff(0x48) || diag_up;
        let kb_down = key_eff(0xD0) || key_eff(0x50) || diag_down;
        let kb_left = key_eff(0xCB) || key_eff(0x4B) || diag_left;
        let kb_right = key_eff(0xCD) || key_eff(0x4D) || diag_right;
        (
            kb_up || (allowed_pad & 0x01) != 0,
            kb_down || (allowed_pad & 0x02) != 0,
            kb_left || (allowed_pad & 0x04) != 0,
            kb_right || (allowed_pad & 0x08) != 0,
        )
    } else {
        // Merge numpad diagonal axes onto any existing directional input.
        let prev = out.logical.directions;
        let cur_up = prev[2] != 0 || prev[0] == 8 || matches!(prev[1], 7..=9);
        let cur_down = prev[3] != 0 || prev[0] == 2 || matches!(prev[1], 1..=3);
        let cur_left = prev[4] != 0 || prev[0] == 4 || matches!(prev[1], 1 | 4 | 7);
        let cur_right = prev[5] != 0 || prev[0] == 6 || matches!(prev[1], 3 | 6 | 9);
        (
            cur_up || diag_up,
            cur_down || diag_down,
            cur_left || diag_left,
            cur_right || diag_right,
        )
    };
    let (vert, horiz, dir4, dir8) = pack_directions(up, down, left, right);
    out.logical.directions = [
        dir4,
        dir8,
        if up { 8 } else { 0 },
        if down { 2 } else { 0 },
        if left { 4 } else { 0 },
        if right { 6 } else { 0 },
        vert,
        horiz,
    ];
    if pad_gated {
        for idx in 0..8 {
            if out.logical.directions[idx] == 0 {
                out.logical.waiting_directions[idx] = 0;
            }
        }
    }
}

fn pack_directions(up: bool, down: bool, left: bool, right: bool) -> (i32, i32, i32, i32) {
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
    (vert, horiz, dir4, dir8)
}

pub(super) fn mask_cancel_input(input: &InputState, world: &WorldState) -> InputState {
    let mut masked = *input;
    masked.logical.buttons &= !0x02;
    masked.logical.button_repeat &= !0x02;
    masked.pointer.buttons &= !0x02;
    // Clear standard WOLF cancel scan codes (Escape=1, Backspace=14, X=45, Numpad0=82, Insert=210)
    // plus any custom Sys[53] cancel key binding and Sys[56]/302 cancel gamepad button.
    for dik in [1u8, 14, 45, 82, 210] {
        masked.set_key(dik, false);
    }
    let sys_cancel_key = world.systems.number(53);
    if (100..=355).contains(&sys_cancel_key) {
        masked.set_key((sys_cancel_key - 100) as u8, false);
    }
    masked.set_pad_button(302, false);
    let sys_cancel_pad = world.systems.number(56);
    if (301..=320).contains(&sys_cancel_pad) {
        masked.set_pad_button(sys_cancel_pad, false);
    }
    masked
}

pub(super) fn extract_ui_inputs_6(
    input: &InputState,
    policy: InputPolicy,
) -> (bool, bool, bool, bool, bool, bool) {
    if input.blocked {
        return (false, false, false, false, false, false);
    }
    let dir = input.logical.directions[0];
    // Native WOLF selector layout (`host.rs:152` / `wolf-rs` `keyboard.rs:129-132`):
    // `directions[2]` = sel 3 (Up=8), `[3]` = sel 4 (Down=2), `[4]` = sel 5 (Left=4), `[5]` = sel 6 (Right=6).
    let up = ((dir == 8 || input.logical.directions[2] != 0) && (policy.logical_mask & 0x80) != 0)
        || (policy.simulated_buttons & 0x80) != 0;
    let down = ((dir == 2 || input.logical.directions[3] != 0)
        && (policy.logical_mask & 0x10) != 0)
        || (policy.simulated_buttons & 0x10) != 0;
    let left = ((dir == 4 || input.logical.directions[4] != 0)
        && (policy.logical_mask & 0x20) != 0)
        || (policy.simulated_buttons & 0x20) != 0;
    let right = ((dir == 6 || input.logical.directions[5] != 0)
        && (policy.logical_mask & 0x40) != 0)
        || (policy.simulated_buttons & 0x40) != 0;
    let buttons = policy.effective_logical_buttons(input.logical.buttons);
    let confirm = (buttons & 0x01) != 0;
    let cancel = (buttons & 0x02) != 0;
    (up, down, left, right, confirm, cancel)
}

pub(super) fn extract_ui_inputs(
    input: &InputState,
    policy: InputPolicy,
) -> (bool, bool, bool, bool) {
    let (up, down, _, _, confirm, cancel) = extract_ui_inputs_6(input, policy);
    (up, down, confirm, cancel)
}

pub(super) fn simulated_direction_for_selector(simulated: u8, selector: i32) -> i32 {
    let down = (simulated & 0x10) != 0;
    let left = (simulated & 0x20) != 0;
    let right = (simulated & 0x40) != 0;
    let up = (simulated & 0x80) != 0;
    let (vert, horiz, dir4, dir8) = pack_directions(up, down, left, right);
    match selector {
        1 => dir4,
        2 => dir8,
        3 => {
            if up {
                8
            } else {
                0
            }
        }
        4 => {
            if down {
                2
            } else {
                0
            }
        }
        5 => {
            if left {
                4
            } else {
                0
            }
        }
        6 => {
            if right {
                6
            } else {
                0
            }
        }
        7 => vert,
        8 => horiz,
        _ => 0,
    }
}

#[derive(Clone, Copy)]
pub(super) struct InputHoldCounts<'a> {
    pub(super) mouse: &'a [u32; 3],
    pub(super) keys: &'a BTreeMap<u8, u32>,
    pub(super) pad: &'a [u32; 20],
    pub(super) logical_btn: &'a [u32; 3],
    pub(super) logical_dir: &'a [u32; 8],
    pub(super) pov_dir: &'a [u32; 8],
}

#[derive(Clone, Copy)]
pub(super) struct InputSampleContext<'a> {
    pub(super) input: &'a InputState,
    pub(super) prev: &'a InputState,
    pub(super) policy: InputPolicy,
    pub(super) waiting: bool,
    pub(super) sys38: i32,
    pub(super) viewport: Option<[u32; 2]>,
    pub(super) holds: InputHoldCounts<'a>,
}

fn matches_input_mode(mode: u8, waiting: bool, now: bool, old: bool) -> bool {
    match mode {
        0 | 1 if waiting => now && !old,
        0 | 1 => now,
        2 => now && !old,
        3 => !now && old,
        _ => false,
    }
}

pub(super) fn sample_input_123_ctx(
    flags: i32,
    key_filter: i32,
    ctx: InputSampleContext<'_>,
) -> i32 {
    let device = flags & 0x0F00;
    if ctx.input.blocked {
        return if device == 0x600 && (flags & 0x0F) != 0 {
            -1
        } else {
            0
        };
    }
    let mode = ((flags >> 16) & 15) as u8;
    match device {
        0x000 => sample_logical_input(flags, key_filter, mode, ctx),
        0x100 => sample_keyboard_input(key_filter, mode, ctx),
        0x200 => sample_gamepad_input(key_filter, mode, ctx),
        0x300 => sample_mouse_input(flags, mode, ctx),
        0x400 => sample_analog_stick_input(flags, ctx.input),
        0x500 => sample_pov_dpad_input(flags, mode, ctx),
        0x600 => sample_touch_input(flags, key_filter, ctx),
        _ => 0,
    }
}

pub(super) fn pov_direction_value(pov_mask: u8, selector: i32) -> i32 {
    if pov_mask == 0 {
        return 0;
    }
    let up = (pov_mask & 0x01) != 0;
    let down = (pov_mask & 0x02) != 0;
    let left = (pov_mask & 0x04) != 0;
    let right = (pov_mask & 0x08) != 0;
    let (vert, horiz, dir4, dir8) = pack_directions(up, down, left, right);
    match selector {
        1 => dir4,
        2 => dir8,
        3 => {
            if up {
                8
            } else {
                0
            }
        }
        4 => {
            if down {
                2
            } else {
                0
            }
        }
        5 => {
            if left {
                4
            } else {
                0
            }
        }
        6 => {
            if right {
                6
            } else {
                0
            }
        }
        7 => vert,
        8 => horiz,
        _ => 0,
    }
}

/// DirectInput POV / D-Pad (`0x500`, selectors `0x501..=0x508`, IDA `Game.exe` `0x714925..0x714af8`):
/// `0x501` = 4-dir (`2/4/6/8`), `0x502` = 8-dir (`1..=9`), `0x503` = Up (`8`), `0x504` = Down (`2`),
/// `0x505` = Left (`4`), `0x506` = Right (`6`), `0x507` = Vertical (`8/2`), `0x508` = Horizontal (`4/6`).
fn sample_pov_dpad_input(flags: i32, mode: u8, ctx: InputSampleContext<'_>) -> i32 {
    if !ctx.policy.pad_enabled {
        return 0;
    }
    let selector = flags & 0x0F;
    if !(1..=8).contains(&selector) {
        return 0;
    }
    if mode == 4 {
        return ctx.holds.pov_dir[(selector - 1) as usize].min(i32::MAX as u32) as i32;
    }
    let cur = pov_direction_value(ctx.input.pad_pov_dpad(), selector);
    let old = pov_direction_value(ctx.prev.pad_pov_dpad(), selector);
    match mode {
        0 | 1 if ctx.waiting => {
            if cur != 0 && old == 0 {
                cur
            } else {
                0
            }
        }
        0 | 1 => cur,
        2 if cur != 0 && old == 0 => cur,
        3 if cur == 0 && old != 0 => old,
        _ => 0,
    }
}

/// Touch (`0x600`, WOLF 3.x Pro/Browser touch queries):
/// Low nibble `3` (`0x603`) queries active touch ID and returns `-1` when no touch is active
/// (returning `0` falsely indicates finger #0 is held down). `1`/`2` query touch X/Y.
fn sample_analog_stick_input(flags: i32, input: &InputState) -> i32 {
    if !input.pad_connected {
        return 0;
    }
    let selector = flags & 0xFF;
    let stick = match selector {
        0x01..=0x04 => input.pad_left_stick,
        0x05..=0x08 => input.pad_right_stick,
        _ => return 0,
    };
    let x = i32::from(stick[0].clamp(-1000, 1000));
    let y = i32::from(stick[1].clamp(-1000, 1000));
    // WOLF 3.72 (`sub_9ED7E0` + `sub_9A3040`):
    // `0x401` / `0x405` return Y (`dword_14AC238` / `dword_14AC248`),
    // `0x402` / `0x406` return X (`dword_14AC234` / `dword_14AC244`).
    match selector {
        0x01 | 0x05 => y,
        0x02 | 0x06 => x,
        // WOLF 2.29+ / 3.x manual: angle `0..3600` (0.1 deg, 0 = right, clockwise: 900=down,
        // 1800=left, 2700=up; neutral `(0, 0)` returns `0`).
        0x03 | 0x07 => {
            if x == 0 && y == 0 {
                0
            } else {
                let deg = f64::from(y).atan2(f64::from(x)).to_degrees();
                ((deg.rem_euclid(360.0) * 10.0).round() as i32) % 3600
            }
        }
        // Tilt / magnitude `0..=1000`.
        0x04 | 0x08 => (f64::from(x * x + y * y).sqrt().round() as i32).clamp(0, 1000),
        _ => 0,
    }
}

/// Touch (`0x600`, WOLF 3.x `sub_9ED7E0` / `sub_768670` / `sub_768680`, `#109`):
/// `key_filter` selects 0-based touch index (`0..MAX_TOUCH_POINTS`); gated by `mouse_enabled`.
/// Low nibble: `0` = active touch count (`0` when disabled/idle), `1` = logical X clamped to
/// viewport, `2` = logical Y clamped to viewport, `3` = non-negative touch ID; `1..=3` return
/// `-1` when inactive or disabled.
fn sample_touch_input(flags: i32, key_filter: i32, ctx: InputSampleContext<'_>) -> i32 {
    let selector = flags & 0x0F;
    if selector == 0 {
        return if ctx.policy.mouse_enabled {
            i32::from(ctx.input.touch_count).min(crate::host::MAX_TOUCH_POINTS as i32)
        } else {
            0
        };
    }
    if !ctx.policy.mouse_enabled {
        return -1;
    }
    let Ok(index) = usize::try_from(key_filter) else {
        return -1;
    };
    let Some(point) = ctx.input.touch_at(index) else {
        return -1;
    };
    if point.id < 0 {
        return -1;
    }
    match selector {
        1 => {
            let x = point.x.round() as i32;
            ctx.viewport.map_or(x, |[vw, _]| x.clamp(0, vw as i32))
        }
        2 => {
            let y = point.y.round() as i32;
            ctx.viewport.map_or(y, |[_, vh]| y.clamp(0, vh as i32))
        }
        3 => point.id,
        _ => -1,
    }
}

fn sample_logical_filtered(
    key_filter: i32,
    mode: u8,
    ctx: InputSampleContext<'_>,
    now_buttons: u8,
    old_buttons: u8,
) -> i32 {
    match key_filter {
        1..=8 => {
            let idx = (key_filter - 1) as usize;
            if mode == 4 {
                return ctx.holds.logical_dir[idx].min(i32::MAX as u32) as i32;
            }
            let phys = ctx.input.logical.directions[idx];
            let cur = if phys != 0 && ctx.policy.logical_allows_direction(phys) {
                phys
            } else {
                simulated_direction_for_selector(ctx.policy.simulated_buttons, key_filter)
            };
            let old_phys = ctx.prev.logical.directions[idx];
            let old = if old_phys != 0 && ctx.policy.logical_allows_direction(old_phys) {
                old_phys
            } else {
                0
            };
            i32::from(matches_input_mode(mode, ctx.waiting, cur != 0, old != 0))
        }
        10..=12 => {
            let idx = (key_filter - 10) as usize;
            if mode == 4 {
                return ctx.holds.logical_btn[idx].min(i32::MAX as u32) as i32;
            }
            let bit = 1u8 << idx;
            i32::from(matches_input_mode(
                mode,
                ctx.waiting,
                (now_buttons & bit) != 0,
                (old_buttons & bit) != 0,
            ))
        }
        _ => 0,
    }
}

fn sample_logical_hold_mode4(
    flags: i32,
    explicit_mask: i32,
    eff_selector: i32,
    ctx: InputSampleContext<'_>,
) -> i32 {
    let mut best = 0u32;
    for bit in 0..3u8 {
        let btn_flag = 0x10 << bit;
        if explicit_mask != 0 && (flags & btn_flag) == 0 {
            continue;
        }
        let mask = 1u8 << bit;
        let simulated = (ctx.policy.simulated_buttons & mask) != 0;
        if !simulated && (ctx.policy.logical_mask & mask) == 0 {
            continue;
        }
        best = best.max(ctx.holds.logical_btn[usize::from(bit)]);
    }
    if (1..=8).contains(&eff_selector)
        && ((ctx.policy.logical_mask | ctx.policy.simulated_buttons) & 0xF0) != 0
    {
        best = best.max(ctx.holds.logical_dir[(eff_selector - 1) as usize]);
    }
    best.min(i32::MAX as u32) as i32
}

fn sample_logical_direction(
    eff_selector: i32,
    mode: u8,
    direction_allowed: bool,
    ctx: InputSampleContext<'_>,
) -> i32 {
    if !(1..=8).contains(&eff_selector)
        || ((ctx.policy.logical_mask | ctx.policy.simulated_buttons) & 0xF0) == 0
    {
        return 0;
    }
    let idx = (eff_selector - 1) as usize;
    let phys = ctx.input.logical.directions[idx];
    let cur = if phys != 0 && ctx.policy.logical_allows_direction(phys) {
        phys
    } else {
        simulated_direction_for_selector(ctx.policy.simulated_buttons, eff_selector)
    };
    let old_phys = ctx.prev.logical.directions[idx];
    let old = if old_phys != 0 && ctx.policy.logical_allows_direction(old_phys) {
        old_phys
    } else {
        0
    };
    match mode {
        0 | 1 if ctx.waiting => {
            let repeat = ctx.input.logical.waiting_directions[idx] != 0
                || ctx.input.logical.waiting_directions[0] != 0;
            if cur != 0 && direction_allowed && (old == 0 || repeat) {
                cur
            } else {
                0
            }
        }
        0 | 1 => cur,
        2 if cur != 0 && old == 0 => cur,
        3 if cur == 0 && old != 0 => old,
        _ => 0,
    }
}

/// Logical input (`0x000`): directions (`flags & 0x0F`) + confirm (10) / cancel (11) / sub (12).
fn sample_logical_input(flags: i32, key_filter: i32, mode: u8, ctx: InputSampleContext<'_>) -> i32 {
    let now_buttons = ctx
        .policy
        .effective_logical_buttons(ctx.input.logical.buttons);
    let old_buttons = ctx.prev.logical.buttons & (ctx.policy.logical_mask & 0x07);
    if key_filter > 0 {
        return sample_logical_filtered(key_filter, mode, ctx, now_buttons, old_buttons);
    }

    let explicit_mask = flags & 0x7F;
    let selector = flags & 0x0F;
    let eff_selector = if selector != 0 {
        selector
    } else if explicit_mask == 0 {
        1
    } else {
        0
    };
    if mode == 4 {
        return sample_logical_hold_mode4(flags, explicit_mask, eff_selector, ctx);
    }

    let mut direction_allowed = true;
    for bit in 0..3u8 {
        let btn_flag = 0x10 << bit;
        if explicit_mask != 0 && (flags & btn_flag) == 0 {
            continue;
        }
        let mask = 1u8 << bit;
        let simulated = (ctx.policy.simulated_buttons & mask) != 0;
        if !simulated && (ctx.policy.logical_mask & mask) == 0 {
            continue;
        }
        let down = (now_buttons & mask) != 0;
        let old = (old_buttons & mask) != 0;
        let pressed = down && !old;
        let accepted = match mode {
            0 | 1 if ctx.waiting => {
                pressed
                    || (bit < 2
                        && (ctx.input.logical.repeat_enabled & mask) != 0
                        && (ctx.input.logical.button_repeat & mask) != 0
                        && direction_allowed)
            }
            0 | 1 => down,
            2 => pressed,
            3 => !down && old,
            _ => false,
        };
        if mode <= 1 && bit < 2 {
            direction_allowed &= !(down && (ctx.input.logical.repeat_enabled & mask) != 0);
        }
        if accepted {
            return 10 + i32::from(bit);
        }
    }

    sample_logical_direction(eff_selector, mode, direction_allowed, ctx)
}

/// Keyboard (`0x100`): DirectInput/WOLF key codes (`0..=255` or `100..=355` shifted by +100).
fn sample_keyboard_input(key_filter: i32, mode: u8, ctx: InputSampleContext<'_>) -> i32 {
    let key_now = |code: u8| {
        ctx.policy
            .effective_key_down(ctx.input.is_key_down(code), code)
    };
    let key_old = |code: u8| ctx.prev.is_key_down(code) && ctx.policy.is_key_enabled(code);
    if (100..=355).contains(&key_filter) {
        let code = (key_filter - 100) as u8;
        if mode == 4 {
            return ctx
                .holds
                .keys
                .get(&code)
                .copied()
                .unwrap_or(0)
                .min(i32::MAX as u32) as i32;
        }
        return if matches_input_mode(mode, ctx.waiting, key_now(code), key_old(code)) {
            key_filter
        } else {
            0
        };
    }
    if (1..=255).contains(&key_filter) {
        let code = key_filter as u8;
        if mode == 4 {
            return ctx
                .holds
                .keys
                .get(&code)
                .copied()
                .unwrap_or(0)
                .min(i32::MAX as u32) as i32;
        }
        return i32::from(matches_input_mode(
            mode,
            ctx.waiting,
            key_now(code),
            key_old(code),
        ));
    }

    // IDA `sub_93F550` (`0x93F550..0x93F73F`): unrestricted keyboard scan iterates
    // `DIK = 2..=146` and skips `[14, 28, 42, 54, 57, 58, 112]` (BS, Return, LShift,
    // RShift, Space, Caps, Kana; ESC=1 & Arrows=200/203/205/208 are outside `2..=146`),
    // preventing Arrow keys (`300/303/305/308`) from colliding with pad codes `301..=320`.
    let mut best_hold = 0u32;
    for code in 2u8..=146 {
        if matches!(code, 14 | 28 | 42 | 54 | 57 | 58 | 112) {
            continue;
        }
        if mode == 4 {
            best_hold = best_hold.max(ctx.holds.keys.get(&code).copied().unwrap_or(0));
        } else if matches_input_mode(mode, ctx.waiting, key_now(code), key_old(code)) {
            return 100 + i32::from(code);
        }
    }
    if mode == 4 {
        return best_hold.min(i32::MAX as u32) as i32;
    }
    if ctx.waiting {
        return sample_keyboard_wait_sys38_fallback(mode, ctx);
    }
    0
}

/// `Sys[38]` (`キー入力待ち時にマウス/パッド反応`): when waiting on unrestricted
/// keyboard input (`device == 0x100`, `key_filter == 0`), bit 0 allows mouse clicks
/// (`20..=22`) and bit 1 allows gamepad buttons (`301..=320`).
fn sample_keyboard_wait_sys38_fallback(mode: u8, ctx: InputSampleContext<'_>) -> i32 {
    if (ctx.sys38 & 1) != 0 && (ctx.policy.mouse_enabled || ctx.policy.simulated_mouse_buttons != 0)
    {
        for bit in 0..3u8 {
            let mask = 1u8 << bit;
            if matches_input_mode(
                mode,
                ctx.waiting,
                (ctx.input.pointer.buttons & mask) != 0,
                (ctx.prev.pointer.buttons & mask) != 0,
            ) {
                return 20 + i32::from(bit);
            }
        }
    }
    if (ctx.sys38 & 2) != 0 && ctx.policy.pad_enabled {
        for code in 301..=320 {
            if matches_input_mode(
                mode,
                ctx.waiting,
                ctx.input.is_pad_button_down(code),
                ctx.prev.is_pad_button_down(code),
            ) {
                return code;
            }
        }
    }
    0
}

/// Gamepad (`0x200`): WOLF pad button codes `301..=320` (IDA `sub_93F740`).
fn sample_gamepad_input(key_filter: i32, mode: u8, ctx: InputSampleContext<'_>) -> i32 {
    if !ctx.policy.pad_enabled {
        return 0;
    }
    if (301..=320).contains(&key_filter) {
        if mode == 4 {
            return ctx.holds.pad[(key_filter - 301) as usize].min(i32::MAX as u32) as i32;
        }
        return if matches_input_mode(
            mode,
            ctx.waiting,
            ctx.input.is_pad_button_down(key_filter),
            ctx.prev.is_pad_button_down(key_filter),
        ) {
            key_filter
        } else {
            0
        };
    }
    if mode == 4 {
        return ctx
            .holds
            .pad
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .min(i32::MAX as u32) as i32;
    }
    for code in 301..=320 {
        if matches_input_mode(
            mode,
            ctx.waiting,
            ctx.input.is_pad_button_down(code),
            ctx.prev.is_pad_button_down(code),
        ) {
            return code;
        }
    }
    0
}

/// Mouse / Pointer (`0x300`, IDA `sub_9ED7E0` `0x9EDA33..0x9EDC31`):
/// Low nibble 1=X, 2=Y, 3=Wheel; bits 4..=6 (`0x10` Left / `0x20` Right / `0x40` Middle)
/// gate which mouse buttons are sampled; `mode == 4` returns held-frame count.
fn sample_mouse_input(flags: i32, mode: u8, ctx: InputSampleContext<'_>) -> i32 {
    if (flags & 0x0F) == 1 {
        return ctx.input.pointer.position[0].round() as i32;
    }
    if (flags & 0x0F) == 2 {
        return ctx.input.pointer.position[1].round() as i32;
    }
    if (flags & 0x0F) == 3 {
        if let Some(sw) = ctx.policy.simulated_mouse_wheel {
            return i32::from(sw);
        }
        if !ctx.policy.mouse_enabled {
            return 0;
        }
        return i32::from(ctx.input.pointer.wheel_delta);
    }
    if !ctx.policy.mouse_enabled
        && ctx.policy.simulated_mouse_buttons == 0
        && !(mode == 3 && ctx.prev.pointer.buttons != 0)
    {
        return 0;
    }
    let btn_mask = flags & 0x70;
    if mode == 4 {
        let mut best = 0u32;
        for (bit, &held) in ctx.holds.mouse.iter().enumerate() {
            if btn_mask != 0 && (btn_mask & (0x10 << bit)) == 0 {
                continue;
            }
            best = best.max(held);
        }
        return best.min(i32::MAX as u32) as i32;
    }
    let now = if ctx.policy.mouse_enabled {
        ctx.input.pointer.buttons
    } else {
        ctx.policy.simulated_mouse_buttons
    };
    let old = ctx.prev.pointer.buttons;
    for bit in 0..3u8 {
        if btn_mask != 0 && (btn_mask & (0x10 << bit)) == 0 {
            continue;
        }
        let mask = 1u8 << bit;
        if matches_input_mode(mode, ctx.waiting, (now & mask) != 0, (old & mask) != 0) {
            return 20 + i32::from(bit);
        }
    }
    0
}
