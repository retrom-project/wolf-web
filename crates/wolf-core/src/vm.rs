//! Direct-AST WOLF Virtual Machine executing `&[wolf_data::RawCommand]` with zero intermediate IR.
//!
//! Features:
//! - One-pass [`ProgramIndex`] pre-indexing control blocks (`102`/`111`/`112`/`170`/`179` with
//!   `401`/`402`/`420`/`421`/`498`/`499`), loop breaks/continues (`171`/`176`), and static +
//!   runtime variable-expanded dynamic labels (`212`/`213`, GamePro `A1E230`).
//! - Multi-fiber scheduler (`Main`, `ParallelMapEvent`, `ParallelCommon`) sharing a global
//!   per-tick instruction budget.
//! - Call stack with `210`/`211`/`300` common-event argument binding + `CommonTail.return_var`
//!   writeback, `121` numeric compute (direct, indirect, ranged), `111`/`112` branches,
//!   `180` tick wait, `123`/`125`/`126` input queries/waits, built-in `101` Message and `102`
//!   Choice state machines, `124` query multiplexer, and [`ExecutionMode::Strict`] vs `Compat`.

mod compat_degrade;
mod control;
mod input;
mod library;
mod opcodes_pro;
mod opcodes_ui;
mod opcodes_world;
pub(crate) mod picture_cmd;
mod query_124;
mod schedule;
mod step;
mod ui_state;
mod waits;

pub use compat_degrade::{CompatDegradeCounts, CompatDegradeRisk, classify_diagnostic_risk};
pub(crate) use input::apply_system_button_bindings;
pub use library::{CommonProgramMeta, Program, ProgramId, ProgramIndex, ProgramLibrary};
pub(crate) use picture_cmd::AssetBackedTextMetrics;
pub use ui_state::{ChoiceCancelMode, ChoiceResolution, ChoiceState, ConfirmWait, MessageState};

use crate::arithmetic::{
    ArithmeticError, VarAddress, decode_numeric_address, is_unmapped_numeric_address,
};
use crate::audio::{AudioController, AudioError};
use crate::host::{
    AssetHost, Diagnostic, ExecutionMode, InputPolicy, InputState, SaveStore, TextMetricsProvider,
};
use crate::picture::{PictureError, PictureManager};
use crate::rich_text::RichTextError;
use crate::save::{SaveError, SaveReadCache, SaveRequest};
use crate::scene::{MapScene, SceneError};
use crate::world::{VarContext, WorldError, WorldState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use thiserror::Error;

/// Default per-tick global instruction budget across all fibers.
///
/// Native WOLF executes zero-Wait initialization/precomputation common events (e.g., item/drop
/// table builders running millions of instructions between title and gameplay) without artificial
/// 50k-instruction frame slicing; a 1,000,000-instruction hard cap completes legitimate compute
/// bursts rapidly while still preempting genuine infinite loops on every tick so `StuckDetector`
/// and UI responsiveness stay intact.
pub const DEFAULT_INSTRUCTION_BUDGET: usize = 1_000_000;
/// Default maximum call stack depth per fiber.
pub const DEFAULT_MAX_CALL_DEPTH: usize = 128;
/// Default maximum nested loop depth per call frame.
pub const DEFAULT_MAX_LOOP_DEPTH: usize = 64;
/// Default maximum concurrent fibers.
pub const DEFAULT_MAX_FIBERS: usize = 256;

/// Errors returned by [`Vm`] execution.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VmError {
    #[error("strict execution fault ({code}): {message}")]
    StrictFault {
        code: String,
        message: String,
        source_context: Option<String>,
    },
    #[error("program not found: {0:?}")]
    MissingProgram(ProgramId),
    #[error("common event not found: {0}")]
    MissingCommonEvent(String),
    #[error("call stack depth limit exceeded ({0})")]
    CallDepthExceeded(usize),
    #[error("loop nesting depth limit exceeded ({0})")]
    LoopDepthExceeded(usize),
    #[error("fiber limit exceeded ({0})")]
    FiberLimitExceeded(usize),
    #[error("world error: {0}")]
    World(#[from] WorldError),
    #[error("arithmetic error: {0}")]
    Arithmetic(#[from] ArithmeticError),
    #[error("rich text error: {0}")]
    RichText(#[from] RichTextError),
    #[error("scene error: {0}")]
    Scene(#[from] SceneError),
    #[error("picture error: {0}")]
    Picture(#[from] PictureError),
    #[error("audio error: {0}")]
    Audio(#[from] AudioError),
    #[error("save error: {0}")]
    Save(#[from] SaveError),
}

/// Active loop bookkeeping inside a call frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopFrame {
    pub start_pc: usize,
    pub remaining: i64,
    pub entered_by_label: bool,
}

/// Single call-stack frame executing a [`Program`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallFrame {
    pub program: ProgramId,
    pub pc: usize,
    pub loops: Vec<LoopFrame>,
    pub ctx: VarContext,
    /// Caller variable address receiving callee return value (`210`/`300` `0x1000000` flag).
    pub output_dst: Option<i32>,
    /// Callee return variable from `CommonTail.return_var`.
    pub return_var: Option<i32>,
}

/// Fiber role in the multi-fiber scheduler.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FiberKind {
    Main,
    ParallelMapEvent {
        map_id: u32,
        event_id: u32,
        page_index: usize,
    },
    ParallelCommon {
        common_id: u32,
    },
}

/// Suspension state of an active VM fiber.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FiberWait {
    Ready,
    Ticks(i32),
    Input {
        dst_raw: i32,
        flags: i32,
        key_filter: i32,
    },
    Message(Box<MessageState>),
    Choice(ChoiceState),
    /// Interactive `op=122 source_mode == 3` keyboard/IME text input (`Sys[39] == 1` while active, #37).
    TextInput {
        dst_raw: i32,
        original_text: String,
        buffer: String,
        max_chars: usize,
        can_cancel: bool,
    },
    MoveRoute,
    /// Per-fiber `op=201` (`flags & 4`) wait for one specific actor's forced route (`Game.exe` `sub_461180`).
    MoveRouteActor(i32),
    CameraScroll,
    Retry,
    Done,
    Fault(String),
}

/// One concurrent execution fiber in [`Vm`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fiber {
    pub id: u64,
    pub kind: FiberKind,
    pub stack: Vec<CallFrame>,
    pub wait: FiberWait,
    /// Transient handoff slot for a completed `101` message immediately followed by `102` Choice.
    #[serde(default)]
    attached_message: Option<Box<MessageState>>,
}

/// VM configuration parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmConfig {
    pub execution_mode: ExecutionMode,
    pub instruction_budget_per_tick: usize,
    pub max_call_depth: usize,
    pub max_loop_depth: usize,
    pub max_fibers: usize,
    /// Whether WOLF Editor TestPlay/debug mode is active (`false` in shipped `Game.exe`).
    /// When `false`, `op=106` Debug Message is a no-op and does not overwrite `SysS[54]`.
    #[serde(default)]
    pub test_play: bool,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            execution_mode: ExecutionMode::Strict,
            instruction_budget_per_tick: DEFAULT_INSTRUCTION_BUDGET,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            max_loop_depth: DEFAULT_MAX_LOOP_DEPTH,
            max_fibers: DEFAULT_MAX_FIBERS,
            test_play: false,
        }
    }
}

/// Optional mutable references to pure runtime subsystems bridged into [`Vm::tick`].
#[derive(Default)]
pub struct VmSubsystems<'a> {
    pub scene: Option<&'a mut MapScene>,
    pub pictures: Option<&'a mut PictureManager>,
    pub audio: Option<&'a mut AudioController>,
    pub save_store: Option<&'a mut dyn SaveStore>,
    pub save_read_cache: Option<&'a mut SaveReadCache>,
    pub assets: Option<&'a mut dyn AssetHost>,
    pub text_metrics: Option<&'a mut dyn TextMetricsProvider>,
    /// Game identity used by `221`/`222` to isolate saves per game title.
    pub game_identity: &'a str,
    /// Optional full-import context so `op=222` COW upgrades of playable PC native `.sav` slots
    /// preserve complete map/hero/picture/audio snapshots for subsequent `op=220` loads.
    pub(crate) native_sav_import_ctx: Option<crate::native_sav::NativeSavImportCtx<'a>>,
}

/// Summary returned after one [`Vm::tick`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickReport {
    pub tick: u64,
    pub instructions_executed: usize,
    pub budget_exhausted: bool,
    pub diagnostics: Vec<Diagnostic>,
}

/// Multi-fiber direct-AST WOLF Virtual Machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vm {
    pub config: VmConfig,
    pub tick_count: u64,
    pub input_policy: InputPolicy,
    next_fiber_id: u64,
    fibers: Vec<Fiber>,
    /// Reserved common event IDs enqueued by `211` (`>= 500_000`).
    reserved_commons: VecDeque<u32>,
    /// Reserved map event IDs enqueued by `211` (`< 500_000`).
    reserved_map_events: VecDeque<u32>,
    /// Pending `220` save/load request awaiting atomic commit by [`crate::engine::WolfEngine`].
    #[serde(default)]
    pub pending_save_request: Option<SaveRequest>,
    /// Set by opcode `175` (Exit Game).
    #[serde(default)]
    pub exit_requested: bool,
    /// Set by opcode `174` (Return to Title).
    #[serde(default)]
    pub return_to_title_requested: bool,
    /// Set by opcodes `177` (`StopNonPic`) / `178` (`ResumeNonPic`).
    #[serde(default)]
    pub non_pic_paused: bool,
    /// Set by opcodes `230` (`MoveDuringEventOn`, `0x4b8a60`) / `231` (`MoveDuringEventOff`,
    /// `0x4b8a70`): permits autonomous NPC routes (`move_type = 1/2/3`, `0x4a3da8`) to keep
    /// ticking during `Main` events (never unlocks player keyboard movement).
    #[serde(default)]
    pub allow_move_during_event: bool,
    /// Previous tick's [`InputState`] snapshot used for IDA-exact `123` rising/falling edge
    /// and wait-mode gating (`wolf-vm/src/input.rs`).
    #[serde(default)]
    prev_input: InputState,
    /// Consecutive held tick counts for logical Confirm (`[0]`) and Cancel (`[1]`), driving
    /// `Sys[59..=60]` repeat gating with `Sys[15]` delay & `Sys[16]` interval in `123` wait mode.
    #[serde(default)]
    button_hold_ticks: [u32; 2],
    /// Consecutive held tick counts for Mouse Left (`[0]`), Right (`[1]`), Middle (`[2]`) for
    /// `op=123` `0x403xx` (`mode == 4`, IDA `sub_9ED7E0` `dword_14AC6A4/A8/AC`, #47).
    #[serde(default)]
    mouse_hold_ticks: [u32; 3],
    /// Consecutive held tick counts per DirectInput key index for `op=123` `0x401xx` (`mode == 4`).
    #[serde(default)]
    key_hold_ticks: BTreeMap<u8, u32>,
    /// Consecutive held tick counts per gamepad button (`301..=320`) for `op=123` `0x402xx` (`mode == 4`).
    #[serde(default)]
    pad_hold_ticks: [u32; 20],
    /// Consecutive held tick counts for logical Confirm/Cancel/Sub (`10..=12`) for `op=123` `0x400xx`.
    #[serde(default)]
    logical_btn_hold_ticks: [u32; 3],
    /// Consecutive held tick counts for logical direction selectors `1..=8` for `op=123` `0x400xx`.
    #[serde(default)]
    logical_dir_hold_ticks: [u32; 8],
    /// Consecutive held tick counts for DirectInput POV D-Pad selectors `1..=8` for `op=123` `0x405xx`.
    #[serde(default)]
    pov_dir_hold_ticks: [u32; 8],
    /// Most recently triggered map event ID on the current frame (`op=124 0x3000 sel 28`,
    /// reset to `-1` at frame start; set on trigger `0` Decision / `3` PlayerTouch / `4` EventTouch).
    #[serde(default = "default_neg_one")]
    pub last_triggered_event_id: i32,
    /// Native `Game.dat cfg[4]` frame-step multiplier (`1` at 60 FPS, `2` at 30 FPS, clamped `1..=4`).
    #[serde(default = "default_frame_step")]
    pub frame_step: i32,
    /// Previous frame logic execution duration in microseconds (`124 0x3000 sel 34` = `/ 100`).
    #[serde(skip)]
    prev_logic_us: i32,
    /// Previous frame render/draw duration in microseconds (`124 0x3000 sel 35` = `/ 100`).
    #[serde(skip)]
    prev_draw_us: i32,
    /// Completed host text-input dialog response (`Some(Some(text))` = confirm, `Some(None)` = cancel).
    #[serde(skip)]
    pending_text_input_submission: Option<Option<String>>,
    /// Character stream pushed by host/CLI into an active `FiberWait::TextInput` (`\x08` backspace, `\n` confirm).
    #[serde(skip)]
    pending_typed_text: String,
    /// Last rendered screen-space row hitboxes for an active built-in `102` Choice prompt,
    /// used by `Sys[73] == 1` mouse hover selection (IDA `sub_962C50` -> `sub_963BA0`, #48).
    #[serde(skip)]
    choice_row_rects: Vec<[f32; 4]>,
    /// Bounded ring buffer of recent `126`/`174`/`123`-edge events for `#56` stuck diagnostics.
    #[serde(skip)]
    recent_stuck_events: VecDeque<crate::stuck::StuckRecentEvent>,
    /// Most recent `Main` program spawned during the current tick (`#56`).
    #[serde(skip)]
    main_spawned_this_tick: Option<ProgramId>,
    /// Whether an `op=123` edge-mode poll (`mode == 2 || mode == 3`) ran during the current tick (`#56`).
    #[serde(skip)]
    polled_123_edge_this_tick: bool,
    /// Bitmask of input devices polled by `op=123` (any mode) during the current tick (`#61`):
    /// bit 0 = Logical, bit 1 = Keyboard, bit 2 = Gamepad, bit 3 = Mouse.
    #[serde(skip)]
    polled_input_device_mask_this_tick: u8,
    /// Whether any blocking player-input wait (`Choice`, `Input`, `Message`, `TextInput`)
    /// actually consumed input and resumed execution during the current tick (`#69`).
    #[serde(skip)]
    input_wait_resumed_this_tick: bool,
    /// Resolved `Sys[20]` (`[読]選択中の選択肢番号`) cursor value latched when a `102` choice
    /// closes (`advance_waits`, `op=104`, or programmatic `select_choice`/`cancel_choice`),
    /// preserved across the resolving tick's fiber execution and cleared to `-1` at end-of-tick
    /// (matching native `Game.exe` `0x6ac8c0..0x6ad108`, #124).
    #[serde(skip)]
    pub(super) tick_resolved_choice_cursor: Option<i32>,
    /// Snapshot of `prev_input` as it existed entering the most recent `tick()` (`#56`).
    #[serde(skip)]
    prev_input_before_tick: InputState,
    /// Accumulated WOLF Pro `op=1000` `case 5` (`処理停止ウェイト`) freeze duration in ms.
    #[serde(skip)]
    pub(super) pending_pro_freeze_ms: i64,
    /// Virtual `SaveStore` screenshot requests queued by WOLF Pro `op=1000` `sub=0` / `sub=4`.
    #[serde(skip)]
    pub(super) pending_pro_screenshots: Vec<crate::host::ProScreenshotRequest>,
    /// Gamepad haptic vibration commands queued by WOLF Pro `op=1000` `sub=9`.
    #[serde(skip)]
    pub(super) pending_haptic_commands: Vec<crate::host::HapticCommand>,
    /// Cumulative Compat-mode degradation counts partitioned by risk tier.
    #[serde(skip)]
    pub(super) compat_counts: CompatDegradeCounts,
}

/// Snapshot of a live VM fiber's execution location and wait condition for diagnostics (`--trace-waits`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiberWaitTrace {
    pub fiber_id: u64,
    pub kind: String,
    pub program: String,
    pub pc: usize,
    pub wait_reason: String,
}

const fn default_neg_one() -> i32 {
    -1
}

const fn default_frame_step() -> i32 {
    1
}

impl Default for Vm {
    fn default() -> Self {
        Self::new(VmConfig::default())
    }
}

impl Vm {
    pub fn new(config: VmConfig) -> Self {
        Self {
            config,
            tick_count: 0,
            input_policy: InputPolicy::default(),
            next_fiber_id: 1,
            fibers: Vec::new(),
            reserved_commons: VecDeque::new(),
            reserved_map_events: VecDeque::new(),
            pending_save_request: None,
            exit_requested: false,
            return_to_title_requested: false,
            non_pic_paused: false,
            allow_move_during_event: false,
            prev_input: InputState::default(),
            button_hold_ticks: [0; 2],
            mouse_hold_ticks: [0; 3],
            key_hold_ticks: BTreeMap::new(),
            pad_hold_ticks: [0; 20],
            logical_btn_hold_ticks: [0; 3],
            logical_dir_hold_ticks: [0; 8],
            pov_dir_hold_ticks: [0; 8],
            last_triggered_event_id: -1,
            frame_step: 1,
            prev_logic_us: 0,
            prev_draw_us: 0,
            pending_text_input_submission: None,
            pending_typed_text: String::new(),
            choice_row_rects: Vec::new(),
            recent_stuck_events: VecDeque::new(),
            main_spawned_this_tick: None,
            polled_123_edge_this_tick: false,
            polled_input_device_mask_this_tick: 0,
            input_wait_resumed_this_tick: false,
            tick_resolved_choice_cursor: None,
            prev_input_before_tick: InputState::default(),
            pending_pro_freeze_ms: 0,
            pending_pro_screenshots: Vec::new(),
            pending_haptic_commands: Vec::new(),
            compat_counts: CompatDegradeCounts::default(),
        }
    }

    /// Returns cumulative Compat-mode degradation counts grouped by risk tier.
    #[inline]
    pub const fn compat_degrade_counts(&self) -> CompatDegradeCounts {
        self.compat_counts
    }

    /// Returns the previous tick's input snapshot as seen by the most recently completed tick (`#56`).
    pub fn prev_input_before_tick(&self) -> &InputState {
        &self.prev_input_before_tick
    }

    /// Returns the `Main` program spawned on the most recent tick, if any (`#56`).
    pub fn main_spawned_this_tick(&self) -> Option<&ProgramId> {
        self.main_spawned_this_tick.as_ref()
    }

    /// Returns `true` if any `op=123` edge-mode poll ran on the most recent tick (`#56`).
    pub const fn polled_123_edge_this_tick(&self) -> bool {
        self.polled_123_edge_this_tick
    }

    /// Returns the bitmask of input devices polled via `op=123` during the most recent tick (`#61`):
    /// bit 0 = Logical, bit 1 = Keyboard, bit 2 = Gamepad, bit 3 = Mouse.
    pub const fn polled_input_device_mask_this_tick(&self) -> u8 {
        self.polled_input_device_mask_this_tick
    }

    /// Returns `true` if any blocking player-input wait resumed on the most recent tick (`#69`).
    pub const fn input_wait_resumed_this_tick(&self) -> bool {
        self.input_wait_resumed_this_tick
    }

    /// Returns the bounded ring buffer of recent `126`/`174`/`123`-edge events (`#56`).
    pub fn recent_stuck_events(&self) -> Vec<crate::stuck::StuckRecentEvent> {
        self.recent_stuck_events.iter().cloned().collect()
    }

    fn record_stuck_event(&mut self, kind: &str, program: &ProgramId, pc: usize, detail: String) {
        let prog_str = format!("{program:?}");
        if matches!(kind, "op123_edge" | "compat_logic_hazard")
            && let Some(last) = self.recent_stuck_events.back_mut()
            && last.kind == kind
            && last.program == prog_str
            && last.pc == pc
            && last.detail == detail
        {
            last.tick = self.tick_count;
            last.repeat_count = last.repeat_count.saturating_add(1);
            return;
        }
        if self.recent_stuck_events.len() >= crate::stuck::MAX_STUCK_RECENT_EVENTS {
            self.recent_stuck_events.pop_front();
        }
        self.recent_stuck_events
            .push_back(crate::stuck::StuckRecentEvent {
                tick: self.tick_count,
                kind: kind.to_owned(),
                program: prog_str,
                pc,
                detail,
                repeat_count: 1,
            });
    }

    /// Stores the screen-space option row rectangles computed for the active `102` choice overlay,
    /// enabling `Sys[73] == 1` mouse hover cursor selection (IDA `sub_962C50` -> `sub_963BA0`).
    pub fn set_choice_row_rects(&mut self, rects: Vec<[f32; 4]>) {
        self.choice_row_rects = rects;
    }

    /// Returns a diagnostic snapshot of every active fiber's current frame and wait condition.
    pub fn wait_trace_snapshot(&self) -> Vec<FiberWaitTrace> {
        self.fibers
            .iter()
            .map(|f| {
                let (program, pc) = f.stack.last().map_or_else(
                    || ("<empty>".to_owned(), 0),
                    |frame| (format!("{:?}", frame.program), frame.pc),
                );
                let kind = match f.kind {
                    FiberKind::Main => "Main",
                    FiberKind::ParallelCommon { .. } => "ParallelCommon",
                    FiberKind::ParallelMapEvent { .. } => "ParallelMapEvent",
                }
                .to_owned();
                let wait_reason = match &f.wait {
                    FiberWait::Ready => "Ready".to_owned(),
                    FiberWait::Ticks(_) => "Ticks".to_owned(),
                    FiberWait::Retry => "Retry".to_owned(),
                    FiberWait::MoveRoute => "MoveRoute".to_owned(),
                    FiberWait::CameraScroll => "CameraScroll".to_owned(),
                    FiberWait::Message(msg) => format!(
                        "Message(revealed={}, wait_confirm={})",
                        msg.is_fully_revealed(),
                        msg.waiting_for_confirm
                    ),
                    FiberWait::Choice(choice) => format!(
                        "Choice(cursor={}/{}, cancel={:?})",
                        choice.cursor,
                        choice.options.len(),
                        choice.cancel_mode
                    ),
                    FiberWait::Input {
                        dst_raw,
                        flags,
                        key_filter,
                    } => format!(
                        "Input(dst={dst_raw}, flags=0x{flags:x}, key_filter={key_filter:?})"
                    ),
                    FiberWait::TextInput {
                        dst_raw,
                        max_chars,
                        can_cancel,
                        ..
                    } => format!(
                        "TextInput(dst={dst_raw}, max_chars={max_chars}, can_cancel={can_cancel})"
                    ),
                    FiberWait::MoveRouteActor(actor_id) => format!("MoveRouteActor({actor_id})"),
                    FiberWait::Done => "Done".to_owned(),
                    FiberWait::Fault(msg) => format!("Fault({msg})"),
                };
                FiberWaitTrace {
                    fiber_id: f.id,
                    kind,
                    program,
                    pc,
                    wait_reason,
                }
            })
            .collect()
    }

    /// Updates `124 0x3000 sel 28` (most recently player/touch-triggered map event ID, or `-1`).
    pub fn set_last_triggered_event_id(&mut self, event_id: i32) {
        self.last_triggered_event_id = event_id;
    }

    /// Sets the `Game.dat cfg[4]` frame-step multiplier (`1` = 60 FPS, `2` = 30 FPS, clamped `1..=4`).
    pub fn set_frame_step(&mut self, step: i32) {
        self.frame_step = step.clamp(1, 4);
    }

    /// Records the previous frame's logic and draw durations in microseconds for `124 0x3000 sel 34/35`.
    pub fn set_prev_frame_timings_us(&mut self, logic_us: i32, draw_us: i32) {
        self.prev_logic_us = logic_us.max(0);
        self.prev_draw_us = draw_us.max(0);
    }

    /// Returns the currently active `op=122 source_mode == 3` text-input session, if any.
    pub fn active_text_input(&self) -> Option<crate::host::ActiveTextInput> {
        self.fibers.iter().find_map(|f| match &f.wait {
            FiberWait::TextInput {
                original_text,
                buffer,
                max_chars,
                can_cancel,
                ..
            } => Some(crate::host::ActiveTextInput {
                initial: original_text.clone(),
                current: buffer.clone(),
                max_chars: *max_chars,
                can_cancel: *can_cancel,
            }),
            _ => None,
        })
    }

    /// Delivers a completed host text-input dialog answer (`Some(text)` = OK, `None` = Cancel).
    pub fn submit_text_input(&mut self, text: Option<String>) {
        self.pending_text_input_submission = Some(text);
    }

    /// Appends UTF-8 typed characters (`\x08` = Backspace, `\n`/`\r` = Enter) to an active
    /// `FiberWait::TextInput` session.
    pub fn push_typed_text(&mut self, text: &str) {
        self.pending_typed_text.push_str(text);
    }

    /// Clears map-scoped `op=211` event reservations on map transfer (`Game.exe` `sub_4804D0` /
    /// `GamePro.exe` `sub_6D6FA0` store map reservation flags on each `MapEvent` instance, so
    /// loading a new map discards all previous map event reservations while retaining the global
    /// single-slot reserved common event).
    pub fn clear_reserved_map_events(&mut self) {
        self.reserved_map_events.clear();
    }

    /// Clears live event/common fibers, queued reservations, and transient UI/flow flags on
    /// in-game `220` Load per official WOLF RPG Editor semantics so Save-Menu call stacks
    /// never resume on top of the loaded map.
    pub fn clear_for_game_load(&mut self) {
        self.fibers.clear();
        self.reserved_commons.clear();
        self.pending_text_input_submission = None;
        self.pending_typed_text.clear();
        self.reserved_map_events.clear();
        self.pending_save_request = None;
        self.input_policy.clear_simulated();
        self.non_pic_paused = false;
        self.allow_move_during_event = false;
        self.exit_requested = false;
        self.return_to_title_requested = false;
        self.button_hold_ticks = [0; 2];
        self.mouse_hold_ticks = [0; 3];
        self.key_hold_ticks.clear();
        self.pad_hold_ticks = [0; 20];
        self.logical_btn_hold_ticks = [0; 3];
        self.logical_dir_hold_ticks = [0; 8];
        self.pov_dir_hold_ticks = [0; 8];
        self.last_triggered_event_id = -1;
        self.choice_row_rects.clear();
        self.recent_stuck_events.clear();
        self.main_spawned_this_tick = None;
        self.polled_123_edge_this_tick = false;
        self.polled_input_device_mask_this_tick = 0;
        self.input_wait_resumed_this_tick = false;
        self.tick_resolved_choice_cursor = None;
        self.pending_pro_freeze_ms = 0;
        self.pending_pro_screenshots.clear();
        self.pending_haptic_commands.clear();
    }

    /// Takes any accumulated WOLF Pro `op=1000` `case 5` freeze wait (milliseconds) queued this tick.
    pub fn take_pro_freeze_ms(&mut self) -> i64 {
        std::mem::take(&mut self.pending_pro_freeze_ms)
    }

    /// Takes any virtual `SaveStore` screenshot requests queued by WOLF Pro `op=1000` `sub=0` / `sub=4`.
    pub fn take_pro_screenshots(&mut self) -> Vec<crate::host::ProScreenshotRequest> {
        std::mem::take(&mut self.pending_pro_screenshots)
    }

    /// Takes any gamepad haptic vibration commands queued by WOLF Pro `op=1000` `sub=9`.
    pub fn take_haptic_commands(&mut self) -> Vec<crate::host::HapticCommand> {
        std::mem::take(&mut self.pending_haptic_commands)
    }

    /// Takes any pending `220` save/load request queued during the tick.
    pub fn take_save_request(&mut self) -> Option<SaveRequest> {
        self.pending_save_request.take()
    }

    /// Returns `true` if script execution requested engine shutdown (`175`).
    pub const fn is_exit_requested(&self) -> bool {
        self.exit_requested
    }

    /// Returns `true` if script execution requested returning to title (`174`).
    pub const fn is_return_to_title_requested(&self) -> bool {
        self.return_to_title_requested
    }

    /// Returns `true` if non-picture scene/parallel activity is paused (`177`/`178`).
    pub const fn is_non_pic_paused(&self) -> bool {
        self.non_pic_paused
    }

    /// Returns `true` if autonomous NPC movement (`move_type = 1/2/3`) is permitted during
    /// foreground `Main` events (`230`/`231`, `GamePro.exe` `0x4b8a60`/`0x4a3da8`).
    pub const fn allows_move_during_event(&self) -> bool {
        self.allow_move_during_event
    }

    /// Returns `true` if a `Main` foreground fiber is currently active (not done/faulted).
    pub fn is_main_active(&self) -> bool {
        self.fibers.iter().any(|f| {
            f.kind == FiberKind::Main && !matches!(f.wait, FiberWait::Done | FiberWait::Fault(_))
        })
    }

    /// Returns a slice of all currently tracked fibers.
    pub fn fibers(&self) -> &[Fiber] {
        &self.fibers
    }

    /// Returns the currently active `101` [`MessageState`], if any fiber is waiting on a message
    /// or displaying an attached `101` message alongside a `102` choice prompt.
    pub fn active_message(&self) -> Option<&MessageState> {
        self.fibers.iter().find_map(|f| match &f.wait {
            FiberWait::Message(m) => Some(m.as_ref()),
            FiberWait::Choice(c) => c.attached_message.as_deref(),
            _ => f.attached_message.as_deref(),
        })
    }

    /// Returns the currently active `102` [`ChoiceState`], if any fiber is waiting on choices.
    pub fn active_choice(&self) -> Option<&ChoiceState> {
        self.fibers.iter().find_map(|f| match &f.wait {
            FiberWait::Choice(c) => Some(c),
            _ => None,
        })
    }

    /// Returns deduplicated map IDs referenced by suspended `ProgramId::MapPage` call-stack
    /// frames across all active fibers whose programs are not currently registered in `library`.
    pub fn missing_fiber_map_ids(&self, library: &ProgramLibrary) -> Vec<u32> {
        let mut missing = Vec::new();
        for fiber in &self.fibers {
            for frame in &fiber.stack {
                if let ProgramId::MapPage { map_id, .. } = frame.program
                    && library.get(&frame.program).is_none()
                    && !missing.contains(&map_id)
                {
                    missing.push(map_id);
                }
            }
        }
        missing
    }

    /// Programmatically acknowledges (fast-forwards, resumes `\!`, or dismisses) an active `101` message.
    pub fn acknowledge_message(&mut self) -> bool {
        for fiber in &mut self.fibers {
            if let FiberWait::Message(msg) = &mut fiber.wait {
                if msg.waiting_for_confirm {
                    msg.waiting_for_confirm = false;
                } else if !msg.is_fully_revealed() {
                    if let Some(cw) = msg.confirm_waits.get(msg.next_confirm_wait_index).copied() {
                        msg.reveal.reveal_up_to(cw.at_unit, cw.after_wait_index);
                        msg.next_confirm_wait_index += 1;
                        msg.waiting_for_confirm = true;
                    } else {
                        msg.reveal.reveal_all();
                    }
                    if msg.followed_by_choice
                        && msg.is_fully_revealed()
                        && let FiberWait::Message(completed_msg) =
                            std::mem::replace(&mut fiber.wait, FiberWait::Ready)
                    {
                        fiber.attached_message = Some(completed_msg);
                    }
                } else if msg.followed_by_choice {
                    if let FiberWait::Message(completed_msg) =
                        std::mem::replace(&mut fiber.wait, FiberWait::Ready)
                    {
                        fiber.attached_message = Some(completed_msg);
                    }
                } else {
                    fiber.wait = FiberWait::Ready;
                }
                return true;
            }
        }
        false
    }

    /// Programmatically selects choice `index` on an active `102` prompt.
    pub fn select_choice(&mut self, index: usize) -> bool {
        for fiber in &mut self.fibers {
            if let FiberWait::Choice(choice) = &fiber.wait
                && index < choice.options.len()
            {
                let target_pc = choice.targets.get(index).copied().unwrap_or(choice.exit_pc);
                if let Some(frame) = fiber.stack.last_mut() {
                    frame.pc = target_pc;
                }
                fiber.wait = FiberWait::Ready;
                self.tick_resolved_choice_cursor = Some(index as i32);
                return true;
            }
        }
        false
    }

    /// Programmatically cancels an active `102` prompt if cancellation is permitted.
    pub fn cancel_choice(&mut self) -> bool {
        for fiber in &mut self.fibers {
            if let FiberWait::Choice(choice) = &fiber.wait {
                let (target_pc, resolved_cursor) = match choice.cancel_mode {
                    ChoiceCancelMode::Disallow => return false,
                    ChoiceCancelMode::SelectOption(idx) => (
                        choice.targets.get(idx).copied().unwrap_or(choice.exit_pc),
                        idx as i32,
                    ),
                    ChoiceCancelMode::SelectTarget { index, target_pc } => {
                        (target_pc, index as i32)
                    }
                    ChoiceCancelMode::CancelBranch(pc) => (pc, -2),
                };
                if let Some(frame) = fiber.stack.last_mut() {
                    frame.pc = target_pc;
                }
                fiber.wait = FiberWait::Ready;
                self.tick_resolved_choice_cursor = Some(resolved_cursor);
                return true;
            }
        }
        false
    }

    /// Cancels any active `ParallelMapEvent` fiber belonging to `(map_id, event_id)`
    /// (called on immediate or delayed `173` `EraseEvent`).
    pub fn cancel_parallel_map_event(&mut self, map_id: u32, event_id: u32) {
        self.cancel_parallel_map_event_except(map_id, event_id, None);
    }

    fn cancel_parallel_map_event_except(
        &mut self,
        map_id: u32,
        event_id: u32,
        except_fiber: Option<usize>,
    ) {
        for (idx, fiber) in self.fibers.iter_mut().enumerate() {
            if Some(idx) != except_fiber
                && matches!(
                    fiber.kind,
                    FiberKind::ParallelMapEvent {
                        map_id: fm,
                        event_id: fe,
                        ..
                    } if fm == map_id && fe == event_id
                )
            {
                fiber.wait = FiberWait::Done;
            }
        }
    }

    /// Spawns a new fiber executing `program` with initial `ctx`.
    pub fn spawn(
        &mut self,
        kind: FiberKind,
        program: ProgramId,
        ctx: VarContext,
        library: &ProgramLibrary,
    ) -> Result<u64, VmError> {
        if library.get(&program).is_none() {
            return Err(VmError::MissingProgram(program));
        }
        if self.fibers.len() >= self.config.max_fibers {
            return Err(VmError::FiberLimitExceeded(self.config.max_fibers));
        }
        let id = self.next_fiber_id;
        self.next_fiber_id = self.next_fiber_id.saturating_add(1);
        let return_var = match program {
            ProgramId::Common(cid) => library.common_meta(cid).and_then(|m| m.return_var),
            _ => None,
        };
        if kind == FiberKind::Main {
            self.main_spawned_this_tick = Some(program.clone());
        }
        let frame = CallFrame {
            program,
            pc: 0,
            loops: Vec::new(),
            ctx,
            output_dst: None,
            return_var,
        };
        self.fibers.push(Fiber {
            id,
            kind,
            stack: vec![frame],
            wait: FiberWait::Ready,
            attached_message: None,
        });
        Ok(id)
    }

    /// Spawns a `Main` fiber if none is active, returning `Ok(Some(fiber_id))` when started.
    pub fn spawn_main_if_idle(
        &mut self,
        program: ProgramId,
        ctx: VarContext,
        library: &ProgramLibrary,
    ) -> Result<Option<u64>, VmError> {
        if self.is_main_active() {
            return Ok(None);
        }
        self.spawn(FiberKind::Main, program, ctx, library).map(Some)
    }

    pub(crate) fn sync_ui_and_event_status(
        &self,
        world: &mut WorldState,
        allow_clear_event_flag: bool,
        allow_clear_message_flag: bool,
    ) {
        let msg_active = self.active_message().is_some();
        let active_choice_cursor = self.active_choice().map(|c| c.cursor as i32);
        let choice_cursor = active_choice_cursor
            .or(self.tick_resolved_choice_cursor)
            .unwrap_or(-1);
        let event_active = self.is_main_active() || msg_active || active_choice_cursor.is_some();
        if msg_active || allow_clear_message_flag {
            world.systems.set_number(12, i32::from(msg_active));
        }
        world.systems.set_number(20, choice_cursor);
        if event_active || allow_clear_event_flag {
            world.systems.set_number(13, i32::from(event_active));
        }
    }

    fn set_frame_pc(&mut self, fiber_idx: usize, pc: usize) {
        if let Some(frame) = self.fibers[fiber_idx].stack.last_mut() {
            frame.pc = pc;
        }
    }
}

/// Resolves the default pixel font size for `101` messages, `102` choices, and `150` text pictures:
/// uses WOLF `Sys[8]` (`9_000_008`) when positive, falling back to a viewport-scaled default.
pub(crate) fn resolve_default_text_font_size(sys8: i32, viewport_h: u32) -> u32 {
    if sys8 > 0 {
        (sys8 as u32).clamp(6, 96)
    } else if viewport_h <= 240 {
        12
    } else if viewport_h <= 360 {
        15
    } else if viewport_h >= 720 {
        22
    } else {
        18
    }
}

/// Decodes a numeric write destination, degrading relative common-self (`1_600_000..=1_699_999`)
/// writes outside a common event (`ctx.common_event == None`) and unmapped numeric address ranges
/// (`[4_000_000..8_000_000)`, `[9_200_000..1_000_000_000)` excluding `9.9M`/`15M`) to `Ok(None)`
/// no-op in [`ExecutionMode::Compat`] (recording an aggregated compat diagnostic for unmapped banks)
/// while preserving strict errors in [`ExecutionMode::Strict`].
fn decode_write_numeric_compat_logged(
    raw: i32,
    ctx: VarContext,
    mode: ExecutionMode,
    world: &mut WorldState,
) -> Result<Option<VarAddress>, VmError> {
    match decode_numeric_address(raw, ctx.common_event) {
        Ok(addr) => Ok(Some(addr)),
        Err(ArithmeticError::InvalidAddress(a))
            if mode == ExecutionMode::Compat && is_unmapped_numeric_address(a) =>
        {
            world.record_unmapped_numeric_diag(a, "write");
            Ok(None)
        }
        Err(ArithmeticError::MissingCommonContext(_) | ArithmeticError::InvalidAddress(_))
            if mode == ExecutionMode::Compat =>
        {
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

fn flush_pending_world_scene_writes(world: &mut WorldState, subs: &mut VmSubsystems<'_>) {
    if let Some(scene) = subs.scene.as_deref_mut() {
        scene.apply_pending_world_writes(world);
        if let Some(pics) = subs.pictures.as_deref_mut() {
            pics.set_camera_offset(scene.camera.position);
        }
    }
}

fn write_numeric_with_scene(
    world: &mut WorldState,
    scene: Option<&mut MapScene>,
    dst: VarAddress,
    value: i32,
    ctx: VarContext,
) -> Result<(), VmError> {
    if let VarAddress::ActorProp { actor_slot, field } = dst {
        if let Some(map_scene) = scene
            && let Some(actor_id) = crate::world::resolve_actor_slot(actor_slot, ctx)
        {
            map_scene.write_actor_prop(actor_id, field, value, world);
        }
        return Ok(());
    }
    world.write_number(dst, value, ctx)?;
    if let Some(map_scene) = scene {
        if dst == VarAddress::System(34) {
            map_scene.set_char_y_offset(world.systems.number(34));
        }
        map_scene.apply_pending_world_writes(world);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
