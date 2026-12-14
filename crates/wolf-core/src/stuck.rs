//! Generic soft-lock / stuck wait-condition diagnostics (`#56`).
//!
//! Tracks consecutive ticks without meaningful VM/scene progress and emits a structured,
//! deduplicated [`StuckReport`] diagnostic (never a fatal error, in both `Compat` and `Strict`
//! modes) containing fiber stacks, decoded wait parameters, input policy masks, current vs
//! previous input snapshots, capped non-zero variables, recent `op=126`/`op=174`/`op=123`-edge
//! events, and render-scene summary.

use crate::host::{InputPolicy, InputState};
use crate::render_scene::{DrawQuad, RenderScene};
use crate::vm::{ChoiceCancelMode, Fiber, FiberKind, FiberWait, ProgramId, ProgramLibrary};
use crate::world::WorldState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default consecutive stuck ticks before emitting a [`StuckReport`] (`600` ticks = 10s @ 60 Hz).
pub const DEFAULT_STUCK_DETECT_TICKS: u64 = 600;
/// Grace window (ticks) after player input before classifying a still-stagnant wait as unresponsive,
/// preventing false positives on 1-2 tick cross-fiber input handoffs after a long idle period.
const UNANSWERED_INPUT_GRACE_TICKS: u64 = 30;
/// Minimum active input ticks required to treat a visible idle map (`Main` absent, movement allowed)
/// as unresponsive (avoids single-tap wall bumps during idle exploration).
const IDLE_MAP_UNANSWERED_INPUT_MIN_TICKS: u64 = 30;
/// Maximum number of recent `126`/`174`/`123`-edge entries retained in the VM ring buffer.
pub const MAX_STUCK_RECENT_EVENTS: usize = 32;
/// Maximum unique stuck state signatures deduplicated per engine session.
const MAX_REPORTED_SIGNATURES: usize = 64;
const MAX_ARGS_PREVIEW: usize = 8;
const MAX_STRINGS_PREVIEW: usize = 4;
const MAX_STRING_CHARS: usize = 80;
const MAX_VARS_PER_BANK: usize = 64;
const MAX_STR_VARS_PER_BANK: usize = 32;

/// Ring-buffer entry capturing recent control/input events relevant to soft-lock diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckRecentEvent {
    pub tick: u64,
    pub kind: String,
    pub program: String,
    pub pc: usize,
    pub detail: String,
    #[serde(default = "default_one_u32")]
    pub repeat_count: u32,
}

const fn default_one_u32() -> u32 {
    1
}

/// Decoded suspension parameters for one VM fiber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckWaitDetail {
    pub wait_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticks_remaining: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_flags: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_dst_raw: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_key_filter: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice_options: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice_cursor: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice_cancel_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_revealed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_waiting_confirm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_input_max_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_input_can_cancel: Option<bool>,
}

/// One call-stack frame inside a [`StuckFiberSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckStackFrame {
    pub program_id: String,
    pub program_name: String,
    pub pc: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opcode: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strings: Vec<String>,
}

/// Diagnostic snapshot of one active VM fiber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckFiberSnapshot {
    pub fiber_id: u64,
    pub kind: String,
    pub wait: StuckWaitDetail,
    pub stack: Vec<StuckStackFrame>,
}

/// Snapshot of active `op=126` / `op=125` input policy masks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckInputPolicy {
    pub logical_mask: u8,
    pub player_mask: u8,
    pub simulated_buttons: u8,
    pub mouse_enabled: bool,
    pub pad_enabled: bool,
    pub sys73_mouse_advance: i32,
}

/// Compact snapshot of current or previous tick input state (exposes lost-edge `now == prev` bugs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StuckInputSnapshot {
    pub pointer_x: f32,
    pub pointer_y: f32,
    pub pointer_buttons: u8,
    pub pointer_wheel: i16,
    pub logical_buttons: u8,
    pub logical_directions: [i32; 8],
    pub pad_buttons: u32,
    pub keys_down: Vec<u8>,
    pub blocked: bool,
}

/// Capped non-zero numeric and non-empty string variable snapshot.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckVarSnapshot {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub v: BTreeMap<i32, i32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sys: BTreeMap<i32, i32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cmn: BTreeMap<i32, i32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub s: BTreeMap<i32, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sys_s: BTreeMap<i32, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cmn_s: BTreeMap<i32, String>,
    #[serde(default)]
    pub truncated: bool,
}

/// Render-scene summary at the moment the stuck diagnostic triggered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckRenderSummary {
    pub picture_count: usize,
    pub text_overlay_count: usize,
    pub quad_count: usize,
    pub black_screen: bool,
}

/// Severity distinguishing genuine non-progressing soft-locks from benign player-input waits (`#61`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StuckSeverity {
    /// Genuine soft-lock or unresponsive condition that cannot progress (black screen, blocked
    /// input policy, hung non-input wait, dead auto-event respawn loop, or unanswered player input).
    #[default]
    Stuck,
    /// Benign waiting state (visible idle map with player control enabled, or visible unblocked
    /// player-input prompt / `op=123` poll loop with no unanswered player input).
    IdleWait,
}

impl StuckSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stuck => "stuck",
            Self::IdleWait => "idle_wait",
        }
    }
}

/// Complete self-describing stuck/soft-lock diagnostic report (`#56`, `#61`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StuckReport {
    pub tick: u64,
    pub stuck_ticks: u64,
    #[serde(default)]
    pub severity: StuckSeverity,
    #[serde(default)]
    pub unanswered_input_ticks: u64,
    pub trigger_reason: String,
    pub signature: String,
    pub summary: String,
    pub map_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_main_program: Option<String>,
    pub fibers: Vec<StuckFiberSnapshot>,
    pub input_policy: StuckInputPolicy,
    pub input_current: StuckInputSnapshot,
    pub input_previous: StuckInputSnapshot,
    pub non_zero_vars: StuckVarSnapshot,
    pub recent_events: Vec<StuckRecentEvent>,
    pub render: StuckRenderSummary,
}

impl StuckReport {
    /// Returns the concise one-line `[STUCK] ...` summary string.
    pub fn summary_line(&self) -> &str {
        &self.summary
    }
}

/// Decodes an `op=123` `flags` word into human-readable `(device, mode)` labels.
pub fn decode_op123_flags(flags: i32) -> (&'static str, &'static str) {
    let device = match (flags >> 8) & 0x0F {
        0 => "Logical",
        1 => "Keyboard",
        2 => "Gamepad",
        3 => "Mouse",
        _ => "Unknown",
    };
    let mode = match (flags >> 16) & 0x0F {
        0 => "Level",
        1 => "Press/Repeat",
        2 => "RisingEdge",
        3 => "FallingEdge",
        4 => "HoldFrames",
        _ => "Other",
    };
    (device, mode)
}

/// Stateful per-engine stuck/soft-lock detector (`#56`, `#61`).
#[derive(Debug, Clone)]
pub struct StuckDetector {
    threshold_ticks: u64,
    report_idle_waits: bool,
    consecutive_stuck_ticks: u64,
    polled_device_mask_in_streak: u8,
    unanswered_input_ticks: u64,
    ticks_since_first_unanswered_input: u64,
    last_fiber_pc_sig: Option<String>,
    last_scene_sig: Option<u64>,
    last_main_program: Option<String>,
    reported_signatures: BTreeSet<String>,
}

impl Default for StuckDetector {
    fn default() -> Self {
        Self::new(DEFAULT_STUCK_DETECT_TICKS)
    }
}

impl StuckDetector {
    pub fn new(threshold_ticks: u64) -> Self {
        Self {
            threshold_ticks,
            report_idle_waits: false,
            consecutive_stuck_ticks: 0,
            polled_device_mask_in_streak: 0,
            unanswered_input_ticks: 0,
            ticks_since_first_unanswered_input: 0,
            last_fiber_pc_sig: None,
            last_scene_sig: None,
            last_main_program: None,
            reported_signatures: BTreeSet::new(),
        }
    }

    /// Configures whether benign [`StuckSeverity::IdleWait`] reports are also returned
    /// (default `false`: only genuine [`StuckSeverity::Stuck`] soft-locks are emitted).
    pub const fn with_report_idle_waits(mut self, enabled: bool) -> Self {
        self.report_idle_waits = enabled;
        self
    }

    pub const fn threshold_ticks(&self) -> u64 {
        self.threshold_ticks
    }

    pub fn set_threshold_ticks(&mut self, threshold_ticks: u64) {
        self.threshold_ticks = threshold_ticks;
        if threshold_ticks == 0 {
            self.reset_streak();
        }
    }

    fn reset_streak(&mut self) {
        self.consecutive_stuck_ticks = 0;
        self.polled_device_mask_in_streak = 0;
        self.unanswered_input_ticks = 0;
        self.ticks_since_first_unanswered_input = 0;
    }

    /// Resets transient counters (e.g. on reboot-to-title or save load).
    pub fn reset(&mut self) {
        self.reset_streak();
        self.last_fiber_pc_sig = None;
        self.last_scene_sig = None;
        self.last_main_program = None;
        self.reported_signatures.clear();
    }

    /// Evaluates one completed tick and returns `Some(StuckReport)` at most once per unique
    /// stuck state signature once `threshold_ticks` consecutive stagnant ticks elapse.
    ///
    /// Benign idle waits (`StuckSeverity::IdleWait` — e.g. visible idle maps with player movement
    /// enabled or visible unblocked player-input prompts / `op=123` loops with no unanswered input)
    /// are suppressed by default unless [`Self::with_report_idle_waits(true)`] is enabled (`#61`).
    #[allow(clippy::too_many_arguments)]
    pub fn observe_tick(
        &mut self,
        tick: u64,
        map_id: Option<u32>,
        fibers: &[Fiber],
        library: &ProgramLibrary,
        world: &WorldState,
        policy: InputPolicy,
        current_input: &InputState,
        prev_input: &InputState,
        main_spawned_this_tick: Option<&ProgramId>,
        polled_123_edge_this_tick: bool,
        polled_input_device_mask_this_tick: u8,
        recent_events: &[StuckRecentEvent],
        picture_count: usize,
        render_scene: &RenderScene,
    ) -> Option<StuckReport> {
        if self.threshold_ticks == 0 {
            return None;
        }

        let scene_sig = compute_scene_signature(map_id, render_scene, picture_count);
        let fiber_pc_sig = compute_fiber_pc_signature(fibers);
        let scene_unchanged = self.last_scene_sig == Some(scene_sig);
        let fiber_pc_unchanged = self.last_fiber_pc_sig.as_deref() == Some(fiber_pc_sig.as_str());

        let all_waiting = !fibers.is_empty()
            && fibers.iter().all(|f| {
                matches!(
                    f.wait,
                    FiberWait::Ticks(_)
                        | FiberWait::Input { .. }
                        | FiberWait::Choice(_)
                        | FiberWait::Message(_)
                        | FiberWait::TextInput { .. }
                        | FiberWait::MoveRoute
                        | FiberWait::CameraScroll
                )
            });

        let has_input_or_choice_wait = polled_123_edge_this_tick
            || fibers.iter().any(|f| {
                matches!(
                    f.wait,
                    FiberWait::Input { .. } | FiberWait::Choice(_) | FiberWait::TextInput { .. }
                )
            });

        let main_fiber = fibers.iter().find(|f| f.kind == FiberKind::Main);
        let current_main_program = main_fiber
            .and_then(|f| f.stack.first().map(|fr| format_program_id(&fr.program)))
            .or_else(|| main_spawned_this_tick.map(format_program_id));
        let main_absent = main_fiber.is_none() && main_spawned_this_tick.is_none();
        let main_respawning_same = main_spawned_this_tick.is_some()
            && current_main_program.is_some()
            && current_main_program == self.last_main_program;

        // Evaluate the `#56` stagnation triggers:
        // (a) every fiber is waiting with no PC change,
        // (b) Main is absent or respawning the same program while scene is unchanged,
        // (c) rendered picture/text set is unchanged while an Input/Choice wait is active.
        let trigger_reason = if all_waiting && fiber_pc_unchanged {
            Some("all_fibers_waiting_no_pc_change")
        } else if scene_unchanged && has_input_or_choice_wait {
            Some("input_or_choice_wait_scene_unchanged")
        } else if scene_unchanged && main_respawning_same {
            Some("main_respawning_same_program")
        } else if scene_unchanged && main_absent {
            Some("main_absent_scene_unchanged")
        } else {
            None
        };

        self.last_scene_sig = Some(scene_sig);
        self.last_fiber_pc_sig = Some(fiber_pc_sig.clone());
        if current_main_program.is_some() || main_absent {
            self.last_main_program = current_main_program.clone();
        }

        let Some(reason) = trigger_reason else {
            self.reset_streak();
            return None;
        };

        self.consecutive_stuck_ticks = self.consecutive_stuck_ticks.saturating_add(1);
        self.polled_device_mask_in_streak |= polled_input_device_mask_this_tick;
        if polled_123_edge_this_tick && self.polled_device_mask_in_streak == 0 {
            self.polled_device_mask_in_streak |= 0x0F;
        }
        if has_active_player_input(current_input) {
            self.unanswered_input_ticks = self.unanswered_input_ticks.saturating_add(1);
            self.ticks_since_first_unanswered_input =
                self.ticks_since_first_unanswered_input.saturating_add(1);
        } else if self.unanswered_input_ticks > 0 {
            self.ticks_since_first_unanswered_input =
                self.ticks_since_first_unanswered_input.saturating_add(1);
        }

        if self.consecutive_stuck_ticks < self.threshold_ticks {
            return None;
        }

        let render = summarize_render(render_scene, picture_count);
        let severity = classify_stuck_severity(
            &render,
            main_fiber,
            fibers,
            main_absent,
            main_respawning_same,
            policy,
            current_input,
            self.polled_device_mask_in_streak,
            self.unanswered_input_ticks,
            self.ticks_since_first_unanswered_input,
        );
        if severity == StuckSeverity::IdleWait && !self.report_idle_waits {
            return None;
        }

        let signature = format!(
            "{}|{}|map={map_id:?}|main={}|fibers={fiber_pc_sig}|pol={:02x}:{:02x}:{}:{}",
            severity.as_str(),
            reason,
            current_main_program.as_deref().unwrap_or("none"),
            policy.logical_mask,
            policy.player_mask,
            u8::from(policy.mouse_enabled),
            u8::from(policy.pad_enabled),
        );
        if self.reported_signatures.contains(&signature) {
            return None;
        }
        if self.reported_signatures.len() < MAX_REPORTED_SIGNATURES {
            self.reported_signatures.insert(signature.clone());
        }

        let fiber_snaps: Vec<StuckFiberSnapshot> = fibers
            .iter()
            .map(|f| build_fiber_snapshot(f, library))
            .collect();
        let input_policy = StuckInputPolicy {
            logical_mask: policy.logical_mask,
            player_mask: policy.player_mask,
            simulated_buttons: policy.simulated_buttons,
            mouse_enabled: policy.mouse_enabled,
            pad_enabled: policy.pad_enabled,
            sys73_mouse_advance: world.systems.number(73),
        };
        let input_current = snapshot_input(current_input);
        let input_previous = snapshot_input(prev_input);
        let non_zero_vars = snapshot_vars(world);
        let summary = build_summary_line(
            tick,
            self.consecutive_stuck_ticks,
            severity,
            self.unanswered_input_ticks,
            map_id,
            reason,
            current_main_program.as_deref(),
            &fiber_snaps,
            &input_policy,
            &render,
        );

        Some(StuckReport {
            tick,
            stuck_ticks: self.consecutive_stuck_ticks,
            severity,
            unanswered_input_ticks: self.unanswered_input_ticks,
            trigger_reason: reason.to_owned(),
            signature,
            summary,
            map_id,
            last_main_program: current_main_program,
            fibers: fiber_snaps,
            input_policy,
            input_current,
            input_previous,
            non_zero_vars,
            recent_events: recent_events.to_vec(),
            render,
        })
    }
}

fn has_active_player_input(input: &InputState) -> bool {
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

#[allow(clippy::too_many_arguments)]
fn classify_stuck_severity(
    render: &StuckRenderSummary,
    main_fiber: Option<&Fiber>,
    fibers: &[Fiber],
    main_absent: bool,
    main_respawning_same: bool,
    policy: InputPolicy,
    current_input: &InputState,
    polled_device_mask_in_streak: u8,
    unanswered_input_ticks: u64,
    ticks_since_first_unanswered_input: u64,
) -> StuckSeverity {
    // (S1) Dead/invisible black screen for the full threshold window is always a real soft-lock.
    if render.black_screen {
        return StuckSeverity::Stuck;
    }

    // (S3a) Global input blocked while stagnant.
    if current_input.blocked {
        return StuckSeverity::Stuck;
    }

    // (S3b) Idle map with no Main fiber running: normal map exploration unless player movement is
    // locked out by `op=126` (`player_mask == 0`) or sustained player input produced zero progress.
    if main_absent {
        if policy.player_mask == 0 {
            return StuckSeverity::Stuck;
        }
        if unanswered_input_ticks >= IDLE_MAP_UNANSWERED_INPUT_MIN_TICKS
            && ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS
        {
            return StuckSeverity::Stuck;
        }
        return StuckSeverity::IdleWait;
    }

    // (S5) Auto-run Main event respawning on the same ProgramId: genuine dead loop unless it is
    // actively polling an enabled input device with no unanswered player input.
    if main_respawning_same {
        if polled_device_mask_in_streak == 0
            || are_all_polled_devices_disabled(polled_device_mask_in_streak, policy)
            || (unanswered_input_ticks > 0
                && ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS)
        {
            return StuckSeverity::Stuck;
        }
        return StuckSeverity::IdleWait;
    }

    // (S2/S3c/S4) Active Main fiber present: inspect its wait condition.
    if let Some(main) = main_fiber {
        match &main.wait {
            // Non-player-input engine waits that cannot be resolved by player interaction.
            FiberWait::MoveRoute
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
                if polled_device_mask_in_streak == 0
                    || are_all_polled_devices_disabled(polled_device_mask_in_streak, policy)
                    || (unanswered_input_ticks > 0
                        && ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS)
                {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }

            // Explicit `op=123` wait-mode: stuck if target device is disabled or input unanswered.
            FiberWait::Input {
                flags, key_filter, ..
            } => {
                if is_op123_device_disabled(*flags, *key_filter, policy)
                    || (unanswered_input_ticks > 0
                        && ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS)
                {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }

            // Built-in player-interactive UI waits (`Choice` / `Message` / `TextInput`): benign
            // while waiting on a visible prompt with no unanswered input; stuck if input is
            // ignored or both keyboard/logical and mouse paths are disabled.
            FiberWait::Choice(_) | FiberWait::Message(_) => {
                if (policy.logical_mask == 0 && !policy.mouse_enabled)
                    || (unanswered_input_ticks > 0
                        && ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS)
                {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }
            FiberWait::TextInput { .. } => {
                if policy.keys_enabled == [0; 4]
                    || (unanswered_input_ticks > 0
                        && ticks_since_first_unanswered_input >= UNANSWERED_INPUT_GRACE_TICKS)
                {
                    return StuckSeverity::Stuck;
                }
                return StuckSeverity::IdleWait;
            }
            FiberWait::Ready | FiberWait::Done => {}
        }
    }

    // Fallback when a non-Main fiber is explicitly waiting on a blocked `Input` or non-input hang.
    let has_hung_non_input_fiber = fibers.iter().any(|f| {
        matches!(
            f.wait,
            FiberWait::MoveRoute | FiberWait::CameraScroll | FiberWait::Retry | FiberWait::Fault(_)
        )
    });
    if has_hung_non_input_fiber {
        return StuckSeverity::Stuck;
    }
    StuckSeverity::IdleWait
}

fn format_program_id(id: &ProgramId) -> String {
    match id {
        ProgramId::Common(cid) => format!("Common({cid})"),
        ProgramId::MapPage {
            map_id,
            event_id,
            page_index,
        } => format!("Map({map_id})/Ev({event_id})/P({page_index})"),
        ProgramId::Named(name) => format!("Named({name})"),
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn compute_fiber_pc_signature(fibers: &[Fiber]) -> String {
    let mut parts = Vec::with_capacity(fibers.len());
    for f in fibers {
        let kind = match f.kind {
            FiberKind::Main => "M",
            FiberKind::ParallelCommon { common_id } => {
                // Keep signature concise and deterministic
                parts.push(format_fiber_sig_entry(f, &format!("PC{common_id}")));
                continue;
            }
            FiberKind::ParallelMapEvent {
                map_id,
                event_id,
                page_index,
            } => {
                parts.push(format_fiber_sig_entry(
                    f,
                    &format!("PM{map_id}:{event_id}:{page_index}"),
                ));
                continue;
            }
        };
        parts.push(format_fiber_sig_entry(f, kind));
    }
    parts.join(";")
}

fn format_fiber_sig_entry(f: &Fiber, kind: &str) -> String {
    let wait_tag = match &f.wait {
        FiberWait::Ready => "Ready",
        FiberWait::Ticks(_) => "Ticks",
        FiberWait::Input { .. } => "Input",
        FiberWait::Message(_) => "Message",
        FiberWait::Choice(_) => "Choice",
        FiberWait::TextInput { .. } => "TextInput",
        FiberWait::MoveRoute => "MoveRoute",
        FiberWait::CameraScroll => "CameraScroll",
        FiberWait::Retry => "Retry",
        FiberWait::Done => "Done",
        FiberWait::Fault(_) => "Fault",
    };
    let top = f.stack.last().map_or_else(
        || "empty".to_owned(),
        |fr| format!("{}@{}", format_program_id(&fr.program), fr.pc),
    );
    format!("{kind}:{wait_tag}:{top}")
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

fn compute_scene_signature(map_id: Option<u32>, scene: &RenderScene, picture_count: usize) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    fnv1a_update(&mut h, &map_id.unwrap_or(u32::MAX).to_le_bytes());
    fnv1a_update(&mut h, &(picture_count as u64).to_le_bytes());
    fnv1a_update(&mut h, &(scene.text_overlays.len() as u64).to_le_bytes());
    for ov in &scene.text_overlays {
        fnv1a_update(&mut h, &ov.picture_id.to_le_bytes());
        fnv1a_update(&mut h, &ov.revision.to_le_bytes());
        fnv1a_update(&mut h, ov.text.as_bytes());
    }
    for quad in &scene.quads {
        if matches!(
            quad.layer,
            crate::render_scene::RenderLayer::BackgroundPicture(_)
                | crate::render_scene::RenderLayer::MapFloorPicture(_)
                | crate::render_scene::RenderLayer::MapAttachedPicture(_)
                | crate::render_scene::RenderLayer::MapPicture(_)
                | crate::render_scene::RenderLayer::UiPicture(_)
        ) {
            fnv1a_update(&mut h, &[quad.opacity]);
            match &quad.texture {
                crate::render_scene::TextureRef::ImagePath(p) => {
                    fnv1a_update(&mut h, b"img:");
                    fnv1a_update(&mut h, p.as_bytes());
                }
                crate::render_scene::TextureRef::DynamicText {
                    picture_id,
                    revision,
                } => {
                    fnv1a_update(&mut h, b"txt:");
                    fnv1a_update(&mut h, &picture_id.to_le_bytes());
                    fnv1a_update(&mut h, &revision.to_le_bytes());
                }
                crate::render_scene::TextureRef::Video {
                    picture_id,
                    frame_index,
                } => {
                    fnv1a_update(&mut h, b"vid:");
                    fnv1a_update(&mut h, &picture_id.to_le_bytes());
                    fnv1a_update(&mut h, &frame_index.to_le_bytes());
                }
                _ => {}
            }
        }
    }
    h
}

fn build_fiber_snapshot(fiber: &Fiber, library: &ProgramLibrary) -> StuckFiberSnapshot {
    let kind = match fiber.kind {
        FiberKind::Main => "Main".to_owned(),
        FiberKind::ParallelCommon { common_id } => format!("ParallelCommon({common_id})"),
        FiberKind::ParallelMapEvent {
            map_id,
            event_id,
            page_index,
        } => format!("ParallelMapEvent({map_id}:{event_id}:{page_index})"),
    };
    let wait = decode_wait_detail(&fiber.wait);
    let stack = fiber
        .stack
        .iter()
        .map(|fr| {
            let prog = library.get(&fr.program);
            let program_name = prog.map_or_else(String::new, |p| p.name.clone());
            // When waiting after stepping past an opcode (e.g. `102`/`123`/`180`), inspect the
            // current instruction if in bounds, or `pc - 1` when `pc` points right past the waiter.
            let cmd = prog.and_then(|p| {
                let target_pc = if !matches!(fiber.wait, FiberWait::Ready) && fr.pc > 0 {
                    fr.pc - 1
                } else {
                    fr.pc
                };
                p.commands.get(target_pc).or_else(|| p.commands.get(fr.pc))
            });
            StuckStackFrame {
                program_id: format_program_id(&fr.program),
                program_name,
                pc: fr.pc,
                opcode: cmd.map(|c| c.opcode),
                args: cmd
                    .map(|c| c.args.iter().take(MAX_ARGS_PREVIEW).copied().collect())
                    .unwrap_or_default(),
                strings: cmd
                    .map(|c| {
                        c.strings
                            .iter()
                            .take(MAX_STRINGS_PREVIEW)
                            .map(|s| truncate_str(s.as_str(), MAX_STRING_CHARS))
                            .collect()
                    })
                    .unwrap_or_default(),
            }
        })
        .collect();
    StuckFiberSnapshot {
        fiber_id: fiber.id,
        kind,
        wait,
        stack,
    }
}

fn decode_wait_detail(wait: &FiberWait) -> StuckWaitDetail {
    let mut detail = StuckWaitDetail {
        wait_type: String::new(),
        ticks_remaining: None,
        input_device: None,
        input_mode: None,
        input_flags: None,
        input_dst_raw: None,
        input_key_filter: None,
        choice_options: None,
        choice_cursor: None,
        choice_cancel_mode: None,
        message_revealed: None,
        message_waiting_confirm: None,
        text_input_max_chars: None,
        text_input_can_cancel: None,
    };
    match wait {
        FiberWait::Ready => detail.wait_type = "Ready".into(),
        FiberWait::Ticks(rem) => {
            detail.wait_type = "Ticks".into();
            detail.ticks_remaining = Some(*rem);
        }
        FiberWait::Input {
            dst_raw,
            flags,
            key_filter,
        } => {
            let (dev, mode) = decode_op123_flags(*flags);
            detail.wait_type = "Input".into();
            detail.input_device = Some(dev.into());
            detail.input_mode = Some(mode.into());
            detail.input_flags = Some(format!("0x{flags:x}"));
            detail.input_dst_raw = Some(*dst_raw);
            detail.input_key_filter = Some(*key_filter);
        }
        FiberWait::Choice(choice) => {
            detail.wait_type = "Choice".into();
            detail.choice_options = Some(
                choice
                    .options
                    .iter()
                    .take(12)
                    .map(|s| truncate_str(s, MAX_STRING_CHARS))
                    .collect(),
            );
            detail.choice_cursor = Some(choice.cursor);
            detail.choice_cancel_mode = Some(match choice.cancel_mode {
                ChoiceCancelMode::Disallow => "Disallow".into(),
                ChoiceCancelMode::SelectOption(i) => format!("SelectOption({i})"),
                ChoiceCancelMode::CancelBranch(pc) => format!("CancelBranch(pc={pc})"),
            });
        }
        FiberWait::Message(msg) => {
            detail.wait_type = "Message".into();
            detail.message_revealed = Some(msg.is_fully_revealed());
            detail.message_waiting_confirm = Some(msg.waiting_for_confirm);
        }
        FiberWait::TextInput {
            max_chars,
            can_cancel,
            ..
        } => {
            detail.wait_type = "TextInput".into();
            detail.text_input_max_chars = Some(*max_chars);
            detail.text_input_can_cancel = Some(*can_cancel);
        }
        FiberWait::MoveRoute => detail.wait_type = "MoveRoute".into(),
        FiberWait::CameraScroll => detail.wait_type = "CameraScroll".into(),
        FiberWait::Retry => detail.wait_type = "Retry".into(),
        FiberWait::Done => detail.wait_type = "Done".into(),
        FiberWait::Fault(msg) => detail.wait_type = format!("Fault({})", truncate_str(msg, 64)),
    }
    detail
}

fn snapshot_input(input: &InputState) -> StuckInputSnapshot {
    let mut keys_down = Vec::new();
    for code in 0u8..=255 {
        if input.is_key_down(code) {
            keys_down.push(code);
            if keys_down.len() >= 16 {
                break;
            }
        }
    }
    StuckInputSnapshot {
        pointer_x: input.pointer.position[0],
        pointer_y: input.pointer.position[1],
        pointer_buttons: input.pointer.buttons,
        pointer_wheel: input.pointer.wheel_delta,
        logical_buttons: input.logical.buttons,
        logical_directions: input.logical.directions,
        pad_buttons: input.pad_buttons,
        keys_down,
        blocked: input.blocked,
    }
}

fn snapshot_vars(world: &WorldState) -> StuckVarSnapshot {
    let mut out = StuckVarSnapshot::default();
    for (&k, &v) in &world.globals.numbers {
        if v == 0 {
            continue;
        }
        if out.v.len() >= MAX_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.v.insert(k, v);
    }
    for (&k, &v) in &world.systems.numbers {
        if v == 0 {
            continue;
        }
        if out.sys.len() >= MAX_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.sys.insert(k, v);
    }
    for (&k, &v) in &world.commons.numbers {
        if v == 0 {
            continue;
        }
        if out.cmn.len() >= MAX_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.cmn.insert(k, v);
    }
    for (&k, s) in &world.globals.strings {
        if s.is_empty() {
            continue;
        }
        if out.s.len() >= MAX_STR_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.s.insert(k, truncate_str(s, MAX_STRING_CHARS));
    }
    for (&k, s) in &world.systems.strings {
        if s.is_empty() {
            continue;
        }
        if out.sys_s.len() >= MAX_STR_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.sys_s.insert(k, truncate_str(s, MAX_STRING_CHARS));
    }
    for (&k, s) in &world.commons.strings {
        if s.is_empty() {
            continue;
        }
        if out.cmn_s.len() >= MAX_STR_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.cmn_s.insert(k, truncate_str(s, MAX_STRING_CHARS));
    }
    out
}

fn summarize_render(scene: &RenderScene, picture_count: usize) -> StuckRenderSummary {
    let tone = scene.screen_tone;
    let tone_blackout = tone[0] <= -255 && tone[1] <= -255 && tone[2] <= -255;
    let visible_quads = scene
        .quads
        .iter()
        .filter(|q: &&DrawQuad| q.opacity > 0)
        .count();
    let has_visible_ui_over_tone = scene.quads.iter().any(|q| {
        q.opacity > 0 && matches!(q.layer, crate::render_scene::RenderLayer::UiPicture(_))
    });
    let black_screen = visible_quads == 0
        || (tone_blackout && !has_visible_ui_over_tone && scene.text_overlays.is_empty());
    StuckRenderSummary {
        picture_count,
        text_overlay_count: scene.text_overlays.len(),
        quad_count: scene.quads.len(),
        black_screen,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_summary_line(
    tick: u64,
    stuck_ticks: u64,
    severity: StuckSeverity,
    unanswered_input_ticks: u64,
    map_id: Option<u32>,
    reason: &str,
    last_main_program: Option<&str>,
    fibers: &[StuckFiberSnapshot],
    policy: &StuckInputPolicy,
    render: &StuckRenderSummary,
) -> String {
    let main_desc = fibers
        .iter()
        .find(|f| f.kind == "Main")
        .map(|f| {
            let loc = f.stack.last().map_or_else(
                || "<empty>".to_owned(),
                |fr| format!("{}@{}", fr.program_id, fr.pc),
            );
            format!("{loc} wait={}", f.wait.wait_type)
        })
        .unwrap_or_else(|| format!("none(last={})", last_main_program.unwrap_or("none")));
    format!(
        "[STUCK] severity={} tick={tick} (+{stuck_ticks}) map={} reason={reason} main=[{main_desc}] fibers={} in_ticks={unanswered_input_ticks} policy(log=0x{:02x},plr=0x{:02x},mouse={},pad={},sys73={}) pics={} texts={} quads={} black={}",
        severity.as_str(),
        map_id.map_or_else(|| "none".into(), |m| m.to_string()),
        fibers.len(),
        policy.logical_mask,
        policy.player_mask,
        u8::from(policy.mouse_enabled),
        u8::from(policy.pad_enabled),
        policy.sys73_mouse_advance,
        render.picture_count,
        render.text_overlay_count,
        render.quad_count,
        render.black_screen,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{ExecutionMode, InputState};
    use crate::vm::{ProgramId, ProgramLibrary, Vm, VmConfig, VmSubsystems};
    use crate::world::{VarContext, WorldState};
    use wolf_data::{RawCommand, Span, TextEncoding, WolfString};

    fn ws(s: &str) -> WolfString {
        WolfString::from_raw(
            s.as_bytes().to_vec(),
            Span::new(0, 0),
            TextEncoding::Utf8,
            true,
        )
    }

    fn cmd(opcode: u32, args: Vec<i32>, indent: u8, strings: Vec<&str>) -> RawCommand {
        RawCommand {
            span: Span::new(0, 0),
            opcode,
            args,
            indent,
            strings: strings.into_iter().map(ws).collect(),
            terminator: 0,
            movement: None,
            extension: None,
        }
    }

    #[test]
    fn issue56_detects_hexahedron_choice_rimwing_edge_poll_and_bgirl_op174_loop_within_600_ticks() {
        // Scenario 1 (Hexahedron): op=126 disables logical mask (logical_mask=0), then op=102 Choice waits.
        // Verify works in Strict mode as diagnostic (not error), reports once per signature, and
        // captures Choice wait params + logical_mask=0 + op=126 recent event.
        {
            let mut lib = ProgramLibrary::new();
            let prog = ProgramId::MapPage {
                map_id: 0,
                event_id: 0,
                page_index: 0,
            };
            lib.register_program(
                prog.clone(),
                "HexahedronTitle",
                vec![
                    cmd(126, vec![0x2F7], 0, vec![]), // disable all logical buttons
                    cmd(102, vec![0x02], 0, vec!["NEW GAME", "CONTINUE"]),
                    cmd(401, vec![1], 0, vec![]),
                    cmd(401, vec![2], 0, vec![]),
                    cmd(499, vec![], 0, vec![]),
                ],
            );
            let mut world = WorldState::new();
            world.globals.set_number(1, 42);
            let mut vm = Vm::new(VmConfig {
                execution_mode: ExecutionMode::Strict,
                ..VmConfig::default()
            });
            vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
                .unwrap();
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let scene = RenderScene::new(640, 480);
            let inp = InputState::default();
            let mut reports = Vec::new();
            for tick in 1..=650u64 {
                vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                    .unwrap();
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(0),
                    vm.fibers(),
                    &lib,
                    &world,
                    vm.input_policy,
                    &inp,
                    vm.prev_input_before_tick(),
                    vm.main_spawned_this_tick(),
                    vm.polled_123_edge_this_tick(),
                    vm.polled_input_device_mask_this_tick(),
                    &vm.recent_stuck_events(),
                    0,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1, "must report at most once per signature");
            let r = &reports[0];
            assert!(
                r.tick <= 601,
                "must report within ~600 ticks (got {})",
                r.tick
            );
            assert_eq!(r.input_policy.logical_mask, 0);
            assert_eq!(r.fibers.len(), 1);
            assert_eq!(r.fibers[0].wait.wait_type, "Choice");
            assert_eq!(
                r.fibers[0].wait.choice_options.as_deref(),
                Some(&["NEW GAME".to_owned(), "CONTINUE".to_owned()][..])
            );
            assert_eq!(r.non_zero_vars.v.get(&1), Some(&42));
            assert!(
                r.recent_events.iter().any(|e| e.kind == "op126_policy"),
                "recent events must include op126_policy"
            );
            assert!(r.summary_line().starts_with("[STUCK] "));
        }

        // Scenario 2 (RIMWING): Auto-run CE polls op=123 rising edge (0x20310) + Wait(1) + Exit
        // while pointer button stays stuck held (`now == prev == 0x01`), making lost-edge visible.
        {
            let mut lib = ProgramLibrary::new();
            let ce = wolf_data::CommonEvent {
                span: Span::new(0, 0),
                id: 3,
                condition: wolf_data::CommonCondition {
                    flags: (2 << 4) | 1, // Auto-run when V[0] == 0
                    encoded_lhs: 2_000_000,
                    raw_rhs: 0,
                    remaining: [0; 2],
                },
                unknown1: 0,
                name: ws("RIMWING_TitlePoll"),
                commands: vec![
                    cmd(123, vec![2_000_001, 0x20310], 0, vec![]),
                    cmd(180, vec![1], 0, vec![]),
                    cmd(172, vec![], 0, vec![]),
                ],
                unknown2: [0; 7],
                metadata: wolf_data::CommonMetadata {
                    unknown11: ws(""),
                    description: ws(""),
                    arg_names: Vec::new(),
                    arg_special_types: Vec::new(),
                    arg_choice_strings: Vec::new(),
                    arg_choice_values: Vec::new(),
                    unknown7: Vec::new(),
                    local_names: Vec::new(),
                    section_tail_marker: 0x91,
                    unknown9: None,
                    tail_marker: 0x92,
                    tail: None,
                },
            };
            lib.register_common_event(&ce);
            let mut world = WorldState::new();
            let mut vm = Vm::new(VmConfig::default());
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let scene = RenderScene::new(800, 600);
            let mut held_left = InputState::default();
            held_left.pointer.position = [400.0, 300.0];
            held_left.pointer.buttons = 0x01;
            let mut reports = Vec::new();
            for tick in 1..=650u64 {
                vm.tick(&lib, &mut world, &held_left, &mut VmSubsystems::default())
                    .unwrap();
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(0),
                    vm.fibers(),
                    &lib,
                    &world,
                    vm.input_policy,
                    &held_left,
                    vm.prev_input_before_tick(),
                    vm.main_spawned_this_tick(),
                    vm.polled_123_edge_this_tick(),
                    vm.polled_input_device_mask_this_tick(),
                    &vm.recent_stuck_events(),
                    0,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1);
            let r = &reports[0];
            assert!(r.tick <= 605);
            assert_eq!(r.input_current.pointer_buttons, 0x01);
            assert_eq!(r.input_previous.pointer_buttons, 0x01);
            assert!(
                r.recent_events
                    .iter()
                    .any(|e| e.kind == "op123_edge" && e.detail.contains("ptr_btn_now=0x01")),
                "expected op123_edge with now==prev pointer state: {:?}",
                r.recent_events
            );
        }

        // Scenario 3 (B-Girl post-op174 loop when host doesn't handle op=174): auto-run map event
        // respawns the same program every tick after op=174 on a black screen.
        {
            let mut lib = ProgramLibrary::new();
            let prog = ProgramId::MapPage {
                map_id: 2,
                event_id: 1,
                page_index: 0,
            };
            lib.register_program(
                prog.clone(),
                "BGirlTitleLoop",
                vec![cmd(174, vec![], 0, vec![])],
            );
            let mut world = WorldState::new();
            let mut vm = Vm::new(VmConfig::default());
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let scene = RenderScene::new(640, 480);
            let inp = InputState::default();
            let mut reports = Vec::new();
            for tick in 1..=650u64 {
                vm.return_to_title_requested = false;
                vm.spawn_main_if_idle(prog.clone(), VarContext::default(), &lib)
                    .unwrap();
                vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                    .unwrap();
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(2),
                    vm.fibers(),
                    &lib,
                    &world,
                    vm.input_policy,
                    &inp,
                    vm.prev_input_before_tick(),
                    vm.main_spawned_this_tick(),
                    vm.polled_123_edge_this_tick(),
                    vm.polled_input_device_mask_this_tick(),
                    &vm.recent_stuck_events(),
                    0,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1);
            let r = &reports[0];
            assert!(r.tick <= 605);
            assert_eq!(r.trigger_reason, "main_respawning_same_program");
            assert!(r.render.black_screen);
            assert!(
                r.recent_events
                    .iter()
                    .any(|e| e.kind == "op174_return_to_title"),
                "expected op174_return_to_title in recent_events: {:?}",
                r.recent_events
            );
            assert_eq!(r.severity, StuckSeverity::Stuck);
        }
    }

    fn visible_scene(width: u32, height: u32) -> RenderScene {
        let mut scene = RenderScene::new(width, height);
        scene.quads.push(DrawQuad {
            layer: crate::render_scene::RenderLayer::MapTilePriority0,
            texture: crate::render_scene::TextureRef::ImagePath("MapChip/grass.png".into()),
            geometry: crate::render_scene::QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
            },
            uv: crate::render_scene::UvRect::FULL,
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: crate::render_scene::BlendMode::Normal,
            masked: false,
        });
        scene
    }

    #[test]
    fn issue61_suppresses_normal_idle_maps_and_unblocked_player_waits_while_catching_true_softlocks()
     {
        let scene = visible_scene(640, 480);

        // 1. Visible idle map with fibers=0 (even when parallel 123 edge poll runs) -> NO false positive.
        {
            let lib = ProgramLibrary::new();
            let world = WorldState::new();
            let inp = InputState::default();
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let mut det_verbose =
                StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS).with_report_idle_waits(true);
            let mut suppressed_hits = Vec::new();
            let mut idle_hits = Vec::new();
            for tick in 1..=700u64 {
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(1),
                    &[],
                    &lib,
                    &world,
                    InputPolicy::default(),
                    &inp,
                    &inp,
                    None,
                    true,
                    0x01,
                    &[],
                    0,
                    &scene,
                ) {
                    suppressed_hits.push(rep);
                }
                if let Some(rep) = det_verbose.observe_tick(
                    tick,
                    Some(1),
                    &[],
                    &lib,
                    &world,
                    InputPolicy::default(),
                    &inp,
                    &inp,
                    None,
                    true,
                    0x01,
                    &[],
                    0,
                    &scene,
                ) {
                    idle_hits.push(rep);
                }
            }
            assert!(
                suppressed_hits.is_empty(),
                "visible idle map must not emit [STUCK]: {suppressed_hits:?}"
            );
            assert_eq!(idle_hits.len(), 1);
            assert_eq!(idle_hits[0].severity, StuckSeverity::IdleWait);
        }

        // 2. Visible Choice / TextInput / op=123+Wait(1) input-poll loop with NO input -> NO false positive.
        for (name, cmds) in [
            (
                "visible_choice",
                vec![
                    cmd(102, vec![0x02], 0, vec!["START", "LOAD"]),
                    cmd(401, vec![1], 0, vec![]),
                    cmd(401, vec![2], 0, vec![]),
                    cmd(499, vec![], 0, vec![]),
                ],
            ),
            (
                "visible_op123_poll_loop",
                vec![
                    cmd(170, vec![], 0, vec![]),
                    cmd(123, vec![2_000_001, 0x00310], 0, vec![]), // Mouse level poll
                    cmd(180, vec![1], 0, vec![]),
                    cmd(498, vec![], 0, vec![]),
                ],
            ),
            (
                "visible_op124_mouse_poll_loop",
                vec![
                    cmd(170, vec![], 0, vec![]),
                    cmd(124, vec![2_000_001, 0x3000, 7], 0, vec![]), // op=124 0x3000 sel=7 mouse click poll
                    cmd(180, vec![1], 0, vec![]),
                    cmd(498, vec![], 0, vec![]),
                ],
            ),
            (
                "visible_long_countdown_wait",
                vec![cmd(180, vec![900], 0, vec![])],
            ),
        ] {
            let mut lib = ProgramLibrary::new();
            let prog = ProgramId::Common(10);
            lib.register_program(prog.clone(), name, cmds);
            let mut world = WorldState::new();
            let mut vm = Vm::new(VmConfig::default());
            vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
                .unwrap();
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let inp = InputState::default();
            for tick in 1..=700u64 {
                vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                    .unwrap();
                let rep = det.observe_tick(
                    tick,
                    Some(0),
                    vm.fibers(),
                    &lib,
                    &world,
                    vm.input_policy,
                    &inp,
                    vm.prev_input_before_tick(),
                    vm.main_spawned_this_tick(),
                    vm.polled_123_edge_this_tick(),
                    vm.polled_input_device_mask_this_tick(),
                    &vm.recent_stuck_events(),
                    1,
                    &scene,
                );
                assert!(
                    rep.is_none(),
                    "{name}: normal unblocked player wait must not fire [STUCK], got {rep:?}"
                );
            }
        }

        // 3. Visible op=123+Wait(1) loop WITH ignored player click -> MUST fire StuckSeverity::Stuck.
        {
            let mut lib = ProgramLibrary::new();
            let prog = ProgramId::Common(11);
            lib.register_program(
                prog.clone(),
                "unresponsive_click_loop",
                vec![
                    cmd(170, vec![], 0, vec![]),
                    cmd(123, vec![2_000_001, 0x20310], 0, vec![]),
                    cmd(180, vec![1], 0, vec![]),
                    cmd(498, vec![], 0, vec![]),
                ],
            );
            let mut world = WorldState::new();
            let mut vm = Vm::new(VmConfig::default());
            vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
                .unwrap();
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let mut reports = Vec::new();
            for tick in 1..=700u64 {
                let mut inp = InputState::default();
                if (100..=104).contains(&tick) {
                    inp.pointer.buttons = 0x01;
                }
                vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                    .unwrap();
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(0),
                    vm.fibers(),
                    &lib,
                    &world,
                    vm.input_policy,
                    &inp,
                    vm.prev_input_before_tick(),
                    vm.main_spawned_this_tick(),
                    vm.polled_123_edge_this_tick(),
                    vm.polled_input_device_mask_this_tick(),
                    &vm.recent_stuck_events(),
                    1,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].severity, StuckSeverity::Stuck);
            assert_eq!(reports[0].unanswered_input_ticks, 5);
        }

        // 4. Visible dead condition loop `Loop { Wait(1); }` with ZERO input polling -> MUST fire Stuck.
        {
            let mut lib = ProgramLibrary::new();
            let prog = ProgramId::Common(12);
            lib.register_program(
                prog.clone(),
                "dead_condition_loop",
                vec![
                    cmd(170, vec![], 0, vec![]),
                    cmd(180, vec![1], 0, vec![]),
                    cmd(498, vec![], 0, vec![]),
                ],
            );
            let mut world = WorldState::new();
            let mut vm = Vm::new(VmConfig::default());
            vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
                .unwrap();
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let inp = InputState::default();
            let mut reports = Vec::new();
            for tick in 1..=650u64 {
                vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                    .unwrap();
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(0),
                    vm.fibers(),
                    &lib,
                    &world,
                    vm.input_policy,
                    &inp,
                    vm.prev_input_before_tick(),
                    vm.main_spawned_this_tick(),
                    vm.polled_123_edge_this_tick(),
                    vm.polled_input_device_mask_this_tick(),
                    &vm.recent_stuck_events(),
                    1,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].severity, StuckSeverity::Stuck);
        }

        // 5. Visible idle map where op=126 disabled player movement (`player_mask == 0`) -> MUST fire Stuck.
        {
            let lib = ProgramLibrary::new();
            let world = WorldState::new();
            let inp = InputState::default();
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let blocked_policy = InputPolicy {
                player_mask: 0,
                ..InputPolicy::default()
            };
            let mut reports = Vec::new();
            for tick in 1..=650u64 {
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(2),
                    &[],
                    &lib,
                    &world,
                    blocked_policy,
                    &inp,
                    &inp,
                    None,
                    false,
                    0,
                    &[],
                    0,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].severity, StuckSeverity::Stuck);
        }

        // 6. Visible op=123 wait-mode whose device (Mouse) is disabled by op=126 -> MUST fire Stuck.
        {
            let mut lib = ProgramLibrary::new();
            let prog = ProgramId::Common(13);
            lib.register_program(
                prog.clone(),
                "mouse_wait_disabled",
                vec![cmd(123, vec![2_000_001, 0x00380], 0, vec![])], // Mouse + Wait(0x80)
            );
            let mut world = WorldState::new();
            let mut vm = Vm::new(VmConfig::default());
            vm.input_policy.mouse_enabled = false;
            vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
                .unwrap();
            let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
            let inp = InputState::default();
            let mut reports = Vec::new();
            for tick in 1..=650u64 {
                vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                    .unwrap();
                if let Some(rep) = det.observe_tick(
                    tick,
                    Some(0),
                    vm.fibers(),
                    &lib,
                    &world,
                    vm.input_policy,
                    &inp,
                    vm.prev_input_before_tick(),
                    vm.main_spawned_this_tick(),
                    vm.polled_123_edge_this_tick(),
                    vm.polled_input_device_mask_this_tick(),
                    &vm.recent_stuck_events(),
                    1,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].severity, StuckSeverity::Stuck);
        }
    }
}
