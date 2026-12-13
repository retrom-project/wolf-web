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

/// Complete self-describing stuck/soft-lock diagnostic report (`#56`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StuckReport {
    pub tick: u64,
    pub stuck_ticks: u64,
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

/// Stateful per-engine stuck/soft-lock detector (`#56`).
#[derive(Debug, Clone)]
pub struct StuckDetector {
    threshold_ticks: u64,
    consecutive_stuck_ticks: u64,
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
            consecutive_stuck_ticks: 0,
            last_fiber_pc_sig: None,
            last_scene_sig: None,
            last_main_program: None,
            reported_signatures: BTreeSet::new(),
        }
    }

    pub const fn threshold_ticks(&self) -> u64 {
        self.threshold_ticks
    }

    pub fn set_threshold_ticks(&mut self, threshold_ticks: u64) {
        self.threshold_ticks = threshold_ticks;
        if threshold_ticks == 0 {
            self.consecutive_stuck_ticks = 0;
        }
    }

    /// Resets transient counters (e.g. on reboot-to-title or save load).
    pub fn reset(&mut self) {
        self.consecutive_stuck_ticks = 0;
        self.last_fiber_pc_sig = None;
        self.last_scene_sig = None;
        self.last_main_program = None;
        self.reported_signatures.clear();
    }

    /// Evaluates one completed tick and returns `Some(StuckReport)` at most once per unique
    /// stuck state signature once `threshold_ticks` consecutive stagnant ticks elapse.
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
                    FiberWait::Input { .. }
                        | FiberWait::Choice(_)
                        | FiberWait::TextInput { .. }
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

        // Evaluate the three `#56` trigger conditions:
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
            self.consecutive_stuck_ticks = 0;
            return None;
        };

        self.consecutive_stuck_ticks = self.consecutive_stuck_ticks.saturating_add(1);
        if self.consecutive_stuck_ticks < self.threshold_ticks {
            return None;
        }

        let signature = format!(
            "{reason}|map={map_id:?}|main={}|fibers={fiber_pc_sig}|pol={:02x}:{:02x}:{}:{}",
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
        let render = summarize_render(render_scene, picture_count);
        let summary = build_summary_line(
            tick,
            self.consecutive_stuck_ticks,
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

fn compute_scene_signature(
    map_id: Option<u32>,
    scene: &RenderScene,
    picture_count: usize,
) -> u64 {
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
    let black_screen =
        visible_quads == 0 || (tone_blackout && !has_visible_ui_over_tone && scene.text_overlays.is_empty());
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
        .unwrap_or_else(|| {
            format!(
                "none(last={})",
                last_main_program.unwrap_or("none")
            )
        });
    format!(
        "[STUCK] tick={tick} (+{stuck_ticks}) map={} reason={reason} main=[{main_desc}] fibers={} policy(log=0x{:02x},plr=0x{:02x},mouse={},pad={},sys73={}) pics={} texts={} quads={} black={}",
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
        WolfString::from_raw(s.as_bytes().to_vec(), Span::new(0, 0), TextEncoding::Utf8, true)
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
                    &vm.recent_stuck_events(),
                    0,
                    &scene,
                ) {
                    reports.push(rep);
                }
            }
            assert_eq!(reports.len(), 1, "must report at most once per signature");
            let r = &reports[0];
            assert!(r.tick <= 601, "must report within ~600 ticks (got {})", r.tick);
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
                r.recent_events.iter().any(|e| e.kind == "op123_edge" && e.detail.contains("ptr_btn_now=0x01")),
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
            lib.register_program(prog.clone(), "BGirlTitleLoop", vec![cmd(174, vec![], 0, vec![])]);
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
                r.recent_events.iter().any(|e| e.kind == "op174_return_to_title"),
                "expected op174_return_to_title in recent_events: {:?}",
                r.recent_events
            );
        }
    }
}
