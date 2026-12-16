//! Soft-lock severity classification (`StuckSeverity::Stuck` vs `StuckSeverity::IdleWait`).

use super::{StuckRenderSummary, StuckSeverity};
use crate::host::{InputPolicy, InputState};
use crate::vm::{Fiber, FiberWait};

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
            FiberWait::Ticks(rem) => {
                if *rem > 1 {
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
