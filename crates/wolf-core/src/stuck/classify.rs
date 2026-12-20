//! Soft-lock severity classification (`StuckSeverity::Stuck` vs `StuckSeverity::IdleWait`).

use super::{StuckRenderSummary, StuckSeverity};
use crate::host::{InputPolicy, InputState};
use crate::vm::{ChoiceCancelMode, ChoiceState, Fiber, FiberWait, ProgramLibrary};

/// Grace window (ticks) after player input before classifying a still-stagnant wait as unresponsive,
/// preventing false positives on 1-2 tick cross-fiber input handoffs after a long idle period.
const UNANSWERED_INPUT_GRACE_TICKS: u64 = 30;
/// Minimum active input ticks required to treat a visible idle map (`Main` absent, movement allowed)
/// as unresponsive (avoids single-tap wall bumps during idle exploration).
const IDLE_MAP_UNANSWERED_INPUT_MIN_TICKS: u64 = 30;

pub(super) struct SeverityContext<'a> {
    pub render: &'a StuckRenderSummary,
    pub main_fiber: Option<&'a Fiber>,
    pub fibers: &'a [Fiber],
    pub library: &'a ProgramLibrary,
    pub main_absent: bool,
    pub main_respawning_same: bool,
    pub policy: InputPolicy,
    pub current_input: &'a InputState,
    pub polled_device_mask_in_streak: u8,
    pub unanswered_input_ticks: u64,
    pub ticks_since_first_unanswered_input: u64,
}

pub(super) fn has_active_player_input(input: &InputState) -> bool {
    if input.logical.buttons != 0
        || input.logical.directions.iter().any(|&d| d != 0)
        || input.pointer.buttons != 0
        || input.pointer.wheel_delta != 0
        || input.pad_buttons != 0
    {
        return true;
    }
    (0u8..=255).any(|code| input.is_key_down(code))
}

/// Returns `true` if `current` asserts any newly pressed button, direction, pointer button/wheel,
/// gamepad button, or keyboard key that was not already asserted in `prev` (#74, #77).
pub(super) fn has_fresh_input_edge(current: &InputState, prev: &InputState) -> bool {
    if (current.logical.buttons & !prev.logical.buttons) != 0
        || (current.pointer.buttons & !prev.pointer.buttons) != 0
        || (current.pad_buttons & !prev.pad_buttons) != 0
        || current.pointer.wheel_delta != 0
    {
        return true;
    }
    if current
        .logical
        .directions
        .iter()
        .zip(prev.logical.directions.iter())
        .any(|(&cur, &old)| cur != 0 && cur != old)
    {
        return true;
    }
    (0u8..=255).any(|code| current.is_key_down(code) && !prev.is_key_down(code))
}

fn input_matches_op123_wait(input: &InputState, flags: i32, key_filter: i32) -> bool {
    match (flags >> 8) & 0x0F {
        0 => input_matches_logical_123(input, flags, key_filter),
        1 => input_matches_keyboard_123(input, key_filter),
        2 => input.pad_buttons != 0,
        3 => input.pointer.buttons != 0 || input.pointer.wheel_delta != 0,
        _ => has_active_player_input(input),
    }
}

fn input_matches_logical_123(input: &InputState, flags: i32, key_filter: i32) -> bool {
    if key_filter > 0 {
        return match key_filter {
            1..=8 => input.logical.directions[(key_filter - 1) as usize] != 0,
            10..=12 => (input.logical.buttons & (1u8 << (key_filter - 10))) != 0,
            _ => false,
        };
    }
    let explicit_mask = flags & 0x7F;
    if explicit_mask == 0 {
        return input.logical.buttons != 0 || input.logical.directions[0] != 0;
    }
    let btn_match = ((flags & 0x10) != 0 && (input.logical.buttons & 0x01) != 0)
        || ((flags & 0x20) != 0 && (input.logical.buttons & 0x02) != 0)
        || ((flags & 0x40) != 0 && (input.logical.buttons & 0x04) != 0);
    let selector = flags & 0x0F;
    let dir_match =
        (1..=8).contains(&selector) && input.logical.directions[(selector - 1) as usize] != 0;
    btn_match || dir_match
}

fn input_matches_keyboard_123(input: &InputState, key_filter: i32) -> bool {
    if (100..=355).contains(&key_filter) {
        return input.is_key_down((key_filter - 100) as u8);
    }
    if (1..=255).contains(&key_filter) {
        return input.is_key_down(key_filter as u8);
    }
    (0u8..=255).any(|code| input.is_key_down(code))
}

fn input_matches_choice_wait(input: &InputState, choice: &ChoiceState, sys73_mouse: bool) -> bool {
    if (input.logical.buttons & 0x01) != 0 || (sys73_mouse && (input.pointer.buttons & 0x01) != 0) {
        return true;
    }
    if choice.cancel_mode != ChoiceCancelMode::Disallow
        && ((input.logical.buttons & 0x02) != 0
            || (sys73_mouse && (input.pointer.buttons & 0x02) != 0))
    {
        return true;
    }
    let dir0 = input.logical.directions[0];
    let up_down = input.logical.directions[2] != 0
        || input.logical.directions[3] != 0
        || matches!(dir0, 2 | 8);
    if choice.options.len() > 1 && up_down {
        return true;
    }
    if choice.left_target.is_some() && (input.logical.directions[4] != 0 || dir0 == 4) {
        return true;
    }
    if choice.right_target.is_some() && (input.logical.directions[5] != 0 || dir0 == 6) {
        return true;
    }
    false
}

fn input_matches_message_wait(input: &InputState, sys73_mouse: bool) -> bool {
    (input.logical.buttons & 0x03) != 0 || (sys73_mouse && (input.pointer.buttons & 0x01) != 0)
}

fn input_matches_polled_devices(input: &InputState, polled_device_mask: u8) -> bool {
    if (polled_device_mask & 0x01) != 0 {
        let logical_sub = polled_device_mask & 0xF0;
        let matched = if logical_sub == 0 {
            input.logical.buttons != 0 || input.logical.directions.iter().any(|&d| d != 0)
        } else {
            ((logical_sub & 0x10) != 0 && (input.logical.buttons & 0x01) != 0)
                || ((logical_sub & 0x20) != 0 && (input.logical.buttons & 0x02) != 0)
                || ((logical_sub & 0x40) != 0 && (input.logical.buttons & 0x04) != 0)
                || ((logical_sub & 0x80) != 0 && input.logical.directions.iter().any(|&d| d != 0))
        };
        if matched {
            return true;
        }
    }
    if (polled_device_mask & 0x02) != 0 && (0u8..=255).any(|c| input.is_key_down(c)) {
        return true;
    }
    if (polled_device_mask & 0x04) != 0 && input.pad_buttons != 0 {
        return true;
    }
    if (polled_device_mask & 0x08) != 0
        && (input.pointer.buttons != 0 || input.pointer.wheel_delta != 0)
    {
        return true;
    }
    false
}

fn fiber_explicit_wait_match(fiber: &Fiber, input: &InputState, sys73_mouse: bool) -> Option<bool> {
    match &fiber.wait {
        FiberWait::Input {
            flags, key_filter, ..
        } => Some(input_matches_op123_wait(input, *flags, *key_filter)),
        FiberWait::Choice(choice) => Some(input_matches_choice_wait(input, choice, sys73_mouse)),
        FiberWait::Message(_) => Some(input_matches_message_wait(input, sys73_mouse)),
        FiberWait::TextInput { .. } => {
            Some(input.logical.buttons != 0 || (0u8..=255).any(|c| input.is_key_down(c)))
        }
        _ => None,
    }
}

/// Checks whether `input` is actually relevant to the currently active waiting fibers (`#69`, `#74`, `#77`).
///
/// 1. When the `Main` fiber is explicitly blocked in a player-input wait (`Input` / `Choice` /
///    `Message` / `TextInput`), relevance is governed by `Main`'s wait filter even if background
///    parallel events also execute `op=123` polling.
/// 2. When `Main` is absent (`main_absent`) on a free map with movement enabled, only directional
///    movement (or devices actually polled by parallel events) counts as relevant input.
/// 3. Otherwise, relevance checks explicit waits on parallel fibers or the specific polled devices.
pub(super) fn has_relevant_player_input(
    input: &InputState,
    main_fiber: Option<&Fiber>,
    fibers: &[Fiber],
    policy: InputPolicy,
    polled_device_mask: u8,
    sys73_mouse: bool,
) -> bool {
    if !has_active_player_input(input) {
        return false;
    }
    if let Some(main) = main_fiber
        && let Some(matched) = fiber_explicit_wait_match(main, input, sys73_mouse)
    {
        return matched;
    }
    if main_fiber.is_none() {
        let mut saw_explicit = false;
        for fiber in fibers {
            if let Some(matched) = fiber_explicit_wait_match(fiber, input, sys73_mouse) {
                saw_explicit = true;
                if matched {
                    return true;
                }
            }
        }
        if polled_device_mask != 0 && input_matches_polled_devices(input, polled_device_mask) {
            return true;
        }
        if saw_explicit {
            return false;
        }
        // Free-map idle (`Main` absent, no parallel input poller/wait): only enabled directional
        // movement counts as unanswered player input (tapping confirm/cancel/sub on empty tiles
        // is benign).
        return (policy.player_mask & 0xF0) != 0
            && input.logical.directions.iter().any(|&d| d != 0);
    }
    if polled_device_mask != 0 {
        return input_matches_polled_devices(input, polled_device_mask);
    }
    let mut saw_explicit_input_wait = false;
    for fiber in fibers {
        if let Some(matched) = fiber_explicit_wait_match(fiber, input, sys73_mouse) {
            saw_explicit_input_wait = true;
            if matched {
                return true;
            }
        }
    }
    // Timed cutscene/typewriter `Wait(Ticks)` without any active input polling or parallel input
    // wait does not consume player input, so stray taps during `Wait(N)` are never unanswered (#74).
    if main_fiber.is_some_and(|m| matches!(m.wait, FiberWait::Ticks(_))) {
        return false;
    }
    !saw_explicit_input_wait
}

/// Returns `true` when `fiber` is executing a multi-tick `op=180` (`Wait(N > 1)`) countdown
/// rather than a 1-tick `Wait(1)` poll/spin loop (`#69`).
fn is_multi_tick_wait_fiber(fiber: &Fiber, library: &ProgramLibrary) -> bool {
    let FiberWait::Ticks(rem) = fiber.wait else {
        return false;
    };
    if rem > 1 {
        return true;
    }
    fiber.stack.last().is_some_and(|fr| {
        library.get(&fr.program).is_some_and(|prog| {
            let target_pc = fr.pc.saturating_sub(1);
            prog.commands
                .get(target_pc)
                .is_some_and(|cmd| cmd.opcode == 180 && cmd.args.first().copied().unwrap_or(0) > 1)
        })
    })
}

fn is_op123_device_disabled(flags: i32, key_filter: i32, policy: InputPolicy) -> bool {
    match (flags >> 8) & 0x0F {
        0 => policy.logical_mask == 0,
        1 => {
            if (flags & 0x1000) != 0 && (0..=255).contains(&key_filter) {
                !policy.is_key_enabled(key_filter as u8)
            } else {
                policy.keys_enabled == [0; 4]
            }
        }
        2 => !policy.pad_enabled,
        3 => !policy.mouse_enabled,
        _ => false,
    }
}

fn are_all_polled_devices_disabled(polled_mask: u8, policy: InputPolicy) -> bool {
    if polled_mask == 0 {
        return false;
    }
    let logical_ok = (polled_mask & 0x01) != 0 && policy.logical_mask != 0;
    let key_ok = (polled_mask & 0x02) != 0 && policy.keys_enabled != [0; 4];
    let pad_ok = (polled_mask & 0x04) != 0 && policy.pad_enabled;
    let mouse_ok = (polled_mask & 0x08) != 0 && policy.mouse_enabled;
    !(logical_ok || key_ok || pad_ok || mouse_ok)
}

fn has_enabled_polled_device(polled_mask: u8, policy: InputPolicy) -> bool {
    polled_mask != 0 && !are_all_polled_devices_disabled(polled_mask, policy)
}

fn has_enabled_parallel_input_wait(fibers: &[Fiber], policy: InputPolicy) -> bool {
    fibers.iter().any(|f| match &f.wait {
        FiberWait::Input {
            flags, key_filter, ..
        } => !is_op123_device_disabled(*flags, *key_filter, policy),
        FiberWait::Choice(_) | FiberWait::Message(_) => {
            policy.logical_mask != 0 || policy.mouse_enabled
        }
        FiberWait::TextInput { .. } => policy.keys_enabled != [0; 4],
        _ => false,
    })
}

pub(super) fn classify_stuck_severity(ctx: &SeverityContext<'_>) -> StuckSeverity {
    let input_ignored = ctx.unanswered_input_ticks > 0
        && ctx.ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS;

    // (S1) Dead/invisible black screen for the full threshold window is always a real soft-lock.
    if ctx.render.black_screen {
        return StuckSeverity::Stuck;
    }

    // (S3a) Global input blocked while stagnant.
    if ctx.current_input.blocked {
        return StuckSeverity::Stuck;
    }

    // (S3b) Idle map with no Main fiber running: normal map exploration or parallel-event input
    // listening (e.g. mouse-interaction rooms under `op=126` movement lock, `#64`) unless all
    // player control is unavailable (`player_mask == 0` with no enabled parallel input poller or
    // input wait) or sustained player input produced zero progress.
    if ctx.main_absent {
        let parallel_listening_enabled =
            has_enabled_polled_device(ctx.polled_device_mask_in_streak, ctx.policy)
                || has_enabled_parallel_input_wait(ctx.fibers, ctx.policy);
        if ctx.policy.player_mask == 0 && !parallel_listening_enabled {
            return StuckSeverity::Stuck;
        }
        // Visible non-black timed wait / ending loop (`Loop { Wait(N > 1); }`) driven by a
        // parallel common event with no input polling (`#69`): consistent with Main `Wait(N > 1)`.
        if ctx.policy.player_mask != 0
            && ctx.polled_device_mask_in_streak == 0
            && !ctx.fibers.is_empty()
            && ctx
                .fibers
                .iter()
                .all(|f| is_multi_tick_wait_fiber(f, ctx.library))
        {
            return StuckSeverity::IdleWait;
        }
        if ctx.unanswered_input_ticks >= IDLE_MAP_UNANSWERED_INPUT_MIN_TICKS
            && ctx.ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS
        {
            return StuckSeverity::Stuck;
        }
        return StuckSeverity::IdleWait;
    }

    // (S5) Auto-run Main event respawning on the same ProgramId: genuine dead loop unless it is
    // actively polling an enabled input device with no unanswered player input.
    if ctx.main_respawning_same {
        if ctx.polled_device_mask_in_streak == 0
            || are_all_polled_devices_disabled(ctx.polled_device_mask_in_streak, ctx.policy)
            || input_ignored
        {
            return StuckSeverity::Stuck;
        }
        return StuckSeverity::IdleWait;
    }

    // (S2/S3c/S4) Active Main fiber present: inspect its wait condition.
    if let Some(main) = ctx.main_fiber {
        match &main.wait {
            // Non-player-input engine waits that cannot be resolved by player interaction.
            FiberWait::MoveRoute
            | FiberWait::MoveRouteActor(_)
            | FiberWait::CameraScroll
            | FiberWait::Retry
            | FiberWait::Fault(_) => return StuckSeverity::Stuck,

            // Multi-tick `Wait(N > 1)` countdown on a visible screen is making finite progress;
            // a 1-tick `Loop { Wait(1); }` is benign only when polling an enabled input device
            // without unanswered player input.
            FiberWait::Ticks(_) => {
                if is_multi_tick_wait_fiber(main, ctx.library) {
                    return StuckSeverity::IdleWait;
                }
                if ctx.polled_device_mask_in_streak == 0
                    || are_all_polled_devices_disabled(ctx.polled_device_mask_in_streak, ctx.policy)
                    || input_ignored
                {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }

            // Explicit `op=123` wait-mode: stuck if target device is disabled or input unanswered.
            FiberWait::Input {
                flags, key_filter, ..
            } => {
                if is_op123_device_disabled(*flags, *key_filter, ctx.policy) || input_ignored {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }

            // Built-in player-interactive UI waits (`Choice` / `Message` / `TextInput`): benign
            // while waiting on a visible prompt with no unanswered input; stuck if input is
            // ignored or both keyboard/logical and mouse paths are disabled.
            FiberWait::Choice(_) | FiberWait::Message(_) => {
                if (ctx.policy.logical_mask == 0 && !ctx.policy.mouse_enabled) || input_ignored {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }
            FiberWait::TextInput { .. } => {
                if ctx.policy.keys_enabled == [0; 4] || input_ignored {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }
            FiberWait::Ready | FiberWait::Done => {}
        }
    }

    // Fallback when a non-Main fiber is explicitly waiting on a blocked `Input` or non-input hang.
    let has_hung_non_input_fiber = ctx.fibers.iter().any(|f| {
        matches!(
            f.wait,
            FiberWait::MoveRoute
                | FiberWait::MoveRouteActor(_)
                | FiberWait::CameraScroll
                | FiberWait::Retry
                | FiberWait::Fault(_)
        )
    });
    if has_hung_non_input_fiber {
        return StuckSeverity::Stuck;
    }
    StuckSeverity::IdleWait
}
