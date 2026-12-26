//! Generic soft-lock / stuck wait-condition diagnostics (`#56`).
//!
//! Tracks consecutive ticks without meaningful VM/scene progress and emits a structured,
//! deduplicated [`StuckReport`] diagnostic (never a fatal error, in both `Compat` and `Strict`
//! modes) containing fiber stacks, decoded wait parameters, input policy masks, current vs
//! previous input snapshots, capped non-zero variables, recent `op=126`/`op=174`/`op=123`-edge
//! events, and render-scene summary.

mod classify;
mod snapshot;

use crate::host::{InputPolicy, InputState};
use crate::render_scene::RenderScene;
use crate::vm::{Fiber, FiberKind, FiberWait, ProgramId, ProgramLibrary};
use crate::world::WorldState;
use classify::{SeverityContext, classify_stuck_severity, has_relevant_player_input};
use serde::{Deserialize, Serialize};
use snapshot::{
    ReportMetadata, build_stuck_report, compute_fiber_pc_signature,
    compute_fiber_progress_signature, compute_scene_signature, format_program_id, summarize_render,
};
use std::collections::{BTreeMap, BTreeSet};

/// Default consecutive stuck ticks before emitting a [`StuckReport`] (`600` ticks = 10s @ 60 Hz).
pub const DEFAULT_STUCK_DETECT_TICKS: u64 = 600;
/// Maximum number of recent `126`/`174`/`123`-edge entries retained in the VM ring buffer.
pub const MAX_STUCK_RECENT_EVENTS: usize = 32;
/// Maximum unique stuck state signatures deduplicated per engine session.
const MAX_REPORTED_SIGNATURES: usize = 64;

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

/// Privacy-safe summary of one active VM fiber's numeric location and wait tag (zero user text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StuckWaitStackEntry {
    pub fiber_id: u64,
    pub kind: String,
    pub wait_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc: Option<usize>,
    pub stack_depth: usize,
}

/// Privacy-safe live status of [`StuckDetector`] for telemetry HUD and sanitized diagnostic reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StuckDetectorSummary {
    pub threshold_ticks: u64,
    pub consecutive_stuck_ticks: u64,
    pub unanswered_input_ticks: u64,
    pub reported_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_severity: Option<StuckSeverity>,
    pub active_fiber_count: usize,
    pub wait_stack: Vec<StuckWaitStackEntry>,
}

/// Severity distinguishing genuine non-progressing soft-locks from benign player-input waits (`#61`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StuckSeverity {
    /// Genuine soft-lock or unresponsive condition that cannot progress (black screen, blocked
    /// input policy, hung non-input wait, dead auto-event respawn loop, or unanswered player input).
    #[default]
    Stuck,
    /// Benign waiting state (visible idle map with player control or enabled parallel input
    /// polling/waits, or visible unblocked player-input prompt / `op=123` poll loop with no
    /// unanswered player input).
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
        4 => "AnalogStick",
        5 => "GamepadPov",
        6 => "Touch",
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

/// Per-tick runtime snapshot passed to [`StuckDetector::observe_tick`].
#[derive(Debug, Clone, Copy)]
pub struct StuckTickObservation<'a> {
    pub tick: u64,
    pub map_id: Option<u32>,
    pub fibers: &'a [Fiber],
    pub library: &'a ProgramLibrary,
    pub world: &'a WorldState,
    pub policy: InputPolicy,
    pub current_input: &'a InputState,
    pub prev_input: &'a InputState,
    pub main_spawned_this_tick: Option<&'a ProgramId>,
    pub polled_123_edge_this_tick: bool,
    pub polled_input_device_mask_this_tick: u8,
    pub input_wait_resumed_this_tick: bool,
    pub recent_events: &'a [StuckRecentEvent],
    pub picture_count: usize,
    pub render_scene: &'a RenderScene,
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
    /// When a blocking input wait resumes while a button/key is still held down (e.g. a 6-tick tap
    /// consumed on tick 1), ignore the remaining continuous held ticks of that same press until
    /// either all input is released or a fresh rising edge arrives (#74, #77).
    suppress_consumed_hold: bool,
    last_main_explicit_wait_sig: Option<String>,
    last_fiber_pc_sig: Option<String>,
    last_scene_sig: Option<u64>,
    last_main_program: Option<String>,
    last_reported_severity: Option<StuckSeverity>,
    reported_count: u32,
    reported_signatures: BTreeSet<String>,
}

impl Default for StuckDetector {
    fn default() -> Self {
        Self::new(DEFAULT_STUCK_DETECT_TICKS)
    }
}

fn main_explicit_wait_sig(main_fiber: Option<&Fiber>) -> Option<String> {
    let f = main_fiber?;
    let kind = match &f.wait {
        FiberWait::Input { .. } => "Input",
        FiberWait::Choice(_) => "Choice",
        FiberWait::Message(_) => "Message",
        FiberWait::TextInput { .. } => "TextInput",
        _ => return None,
    };
    let top = f
        .stack
        .last()
        .map(|fr| format!("{}@{}", format_program_id(&fr.program), fr.pc))
        .unwrap_or_default();
    Some(format!("{kind}:{top}"))
}

fn all_fibers_waiting(fibers: &[Fiber]) -> bool {
    !fibers.is_empty()
        && fibers.iter().all(|f| {
            matches!(
                f.wait,
                FiberWait::Ticks(_)
                    | FiberWait::Input { .. }
                    | FiberWait::Choice(_)
                    | FiberWait::Message(_)
                    | FiberWait::TextInput { .. }
                    | FiberWait::MoveRoute
                    | FiberWait::MoveRouteActor(_)
                    | FiberWait::CameraScroll
            )
        })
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
            suppress_consumed_hold: false,
            last_main_explicit_wait_sig: None,
            last_fiber_pc_sig: None,
            last_scene_sig: None,
            last_main_program: None,
            last_reported_severity: None,
            reported_count: 0,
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
        self.suppress_consumed_hold = false;
        self.last_main_explicit_wait_sig = None;
        self.last_fiber_pc_sig = None;
        self.last_scene_sig = None;
        self.last_main_program = None;
        self.last_reported_severity = None;
        self.reported_count = 0;
        self.reported_signatures.clear();
    }

    /// Returns a privacy-safe numeric/enum summary of the detector state and active wait stack.
    pub fn summary(&self, fibers: &[Fiber]) -> StuckDetectorSummary {
        let wait_stack = fibers
            .iter()
            .take(16)
            .map(|f| {
                let kind = match f.kind {
                    FiberKind::Main => "Main".to_owned(),
                    FiberKind::ParallelCommon { common_id } => {
                        format!("ParallelCommon:{common_id}")
                    }
                    FiberKind::ParallelMapEvent {
                        map_id,
                        event_id,
                        page_index,
                    } => format!("ParallelMap:{map_id}:{event_id}:{page_index}"),
                };
                let wait_type = match &f.wait {
                    FiberWait::Ready => "Ready",
                    FiberWait::Ticks(_) => "Ticks",
                    FiberWait::Input { .. } => "Input",
                    FiberWait::Message(_) => "Message",
                    FiberWait::Choice(_) => "Choice",
                    FiberWait::TextInput { .. } => "TextInput",
                    FiberWait::MoveRoute | FiberWait::MoveRouteActor(_) => "MoveRoute",
                    FiberWait::CameraScroll => "CameraScroll",
                    FiberWait::Retry => "Retry",
                    FiberWait::Done => "Done",
                    FiberWait::Fault(_) => "Fault",
                }
                .to_owned();
                let top = f.stack.last();
                let program_id = top.map(|fr| match fr.program {
                    ProgramId::Common(cid) => format!("CE:{cid}"),
                    ProgramId::MapPage {
                        map_id,
                        event_id,
                        page_index,
                    } => format!("Map:{map_id}:Ev{event_id}:P{page_index}"),
                    ProgramId::Named(_) => "Named".to_owned(),
                });
                StuckWaitStackEntry {
                    fiber_id: f.id,
                    kind,
                    wait_type,
                    program_id,
                    pc: top.map(|fr| fr.pc),
                    stack_depth: f.stack.len(),
                }
            })
            .collect();
        StuckDetectorSummary {
            threshold_ticks: self.threshold_ticks,
            consecutive_stuck_ticks: self.consecutive_stuck_ticks,
            unanswered_input_ticks: self.unanswered_input_ticks,
            reported_count: self.reported_count,
            last_severity: self.last_reported_severity,
            active_fiber_count: fibers.len(),
            wait_stack,
        }
    }

    /// Evaluates one completed tick and returns `Some(StuckReport)` at most once per unique
    /// stuck state signature once `threshold_ticks` consecutive stagnant ticks elapse.
    ///
    /// Benign idle waits (`StuckSeverity::IdleWait` — e.g. visible idle maps with player movement
    /// or enabled parallel input polling/waits, or visible unblocked player-input prompts /
    /// `op=123` loops with no unanswered input) are suppressed by default unless
    /// [`Self::with_report_idle_waits(true)`] is enabled (`#61`, `#64`).
    pub fn observe_tick(&mut self, obs: &StuckTickObservation<'_>) -> Option<StuckReport> {
        if self.threshold_ticks == 0 {
            return None;
        }

        let scene_sig = compute_scene_signature(obs.map_id, obs.render_scene, obs.picture_count);
        let fiber_progress_sig = compute_fiber_progress_signature(obs.fibers);
        let scene_unchanged = self.last_scene_sig == Some(scene_sig);
        let fiber_pc_unchanged =
            self.last_fiber_pc_sig.as_deref() == Some(fiber_progress_sig.as_str());

        let all_waiting = all_fibers_waiting(obs.fibers);

        let has_input_or_choice_wait = obs.polled_123_edge_this_tick
            || obs.fibers.iter().any(|f| {
                matches!(
                    f.wait,
                    FiberWait::Input { .. } | FiberWait::Choice(_) | FiberWait::TextInput { .. }
                )
            });

        let main_fiber = obs.fibers.iter().find(|f| f.kind == FiberKind::Main);
        let current_main_explicit_wait_sig = main_explicit_wait_sig(main_fiber);
        let entered_new_main_explicit_wait = current_main_explicit_wait_sig.is_some()
            && current_main_explicit_wait_sig != self.last_main_explicit_wait_sig;
        self.last_main_explicit_wait_sig = current_main_explicit_wait_sig;
        let current_main_program = main_fiber
            .and_then(|f| f.stack.first().map(|fr| format_program_id(&fr.program)))
            .or_else(|| obs.main_spawned_this_tick.map(format_program_id));
        let main_absent = main_fiber.is_none() && obs.main_spawned_this_tick.is_none();
        let main_respawning_same = obs.main_spawned_this_tick.is_some()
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
        self.last_fiber_pc_sig = Some(fiber_progress_sig);
        if current_main_program.is_some() || main_absent {
            self.last_main_program.clone_from(&current_main_program);
        }

        // If a blocking player-input wait (`op=123` wait-mode, `Choice`, `Message`, `TextInput`)
        // actively consumed input and resumed execution during this tick (`#69`), reset the
        // stagnation streak even if the script looped back to the same wait PC within the tick.
        // Also suppress the remaining continuous held frames of that already-consumed press so
        // holding a button for 2..N ticks after consumption is never miscounted as unanswered (#74, #77).
        if obs.input_wait_resumed_this_tick {
            self.reset_streak();
            self.suppress_consumed_hold = classify::has_active_player_input(obs.current_input);
            return None;
        }

        if entered_new_main_explicit_wait {
            // Input pressed before a new explicit prompt opened (e.g. during a preceding
            // `Wait(Ticks)` typewriter/cutscene) cannot be unanswered input for this prompt (#74).
            self.unanswered_input_ticks = 0;
            self.ticks_since_first_unanswered_input = 0;
            if classify::has_active_player_input(obs.current_input) {
                self.suppress_consumed_hold = true;
            }
        }

        if self.suppress_consumed_hold
            && (!classify::has_active_player_input(obs.current_input)
                || classify::has_fresh_input_edge(obs.current_input, obs.prev_input))
        {
            self.suppress_consumed_hold = false;
        }

        let Some(reason) = trigger_reason else {
            self.reset_streak();
            return None;
        };

        self.consecutive_stuck_ticks = self.consecutive_stuck_ticks.saturating_add(1);
        self.polled_device_mask_in_streak |= obs.polled_input_device_mask_this_tick;
        if obs.polled_123_edge_this_tick && self.polled_device_mask_in_streak == 0 {
            self.polled_device_mask_in_streak |= 0x0F;
        }
        if !self.suppress_consumed_hold
            && has_relevant_player_input(
                obs.current_input,
                main_fiber,
                obs.fibers,
                obs.policy,
                self.polled_device_mask_in_streak,
                obs.world.systems.number(73) == 1,
            )
        {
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

        let render = summarize_render(obs.render_scene, obs.picture_count);
        let severity = classify_stuck_severity(&SeverityContext {
            render: &render,
            main_fiber,
            fibers: obs.fibers,
            library: obs.library,
            main_absent,
            main_respawning_same,
            policy: obs.policy,
            current_input: obs.current_input,
            polled_device_mask_in_streak: self.polled_device_mask_in_streak,
            unanswered_input_ticks: self.unanswered_input_ticks,
            ticks_since_first_unanswered_input: self.ticks_since_first_unanswered_input,
        });
        if severity == StuckSeverity::IdleWait && !self.report_idle_waits {
            return None;
        }

        let fiber_pc_sig = compute_fiber_pc_signature(obs.fibers);

        let signature = format!(
            "{}|{}|map={:?}|main={}|fibers={fiber_pc_sig}|pol={:02x}:{:02x}:{}:{}",
            severity.as_str(),
            reason,
            obs.map_id,
            current_main_program.as_deref().unwrap_or("none"),
            obs.policy.logical_mask,
            obs.policy.player_mask,
            u8::from(obs.policy.mouse_enabled),
            u8::from(obs.policy.pad_enabled),
        );
        if self.reported_signatures.contains(&signature) {
            return None;
        }
        if self.reported_signatures.len() < MAX_REPORTED_SIGNATURES {
            self.reported_signatures.insert(signature.clone());
        }
        self.last_reported_severity = Some(severity);
        self.reported_count = self.reported_count.saturating_add(1);

        Some(build_stuck_report(
            obs,
            ReportMetadata {
                stuck_ticks: self.consecutive_stuck_ticks,
                severity,
                unanswered_input_ticks: self.unanswered_input_ticks,
                reason,
                signature,
                last_main_program: current_main_program,
            },
            render,
        ))
    }
}

#[cfg(test)]
mod tests;
