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

use crate::arithmetic::{
    ArithmeticError, BinaryOp, DatabaseAddress, UpdateOp, VarAddress, WolfInteger, decode_address,
    decode_numeric_address, decode_string_address, is_unmapped_numeric_address,
};
use crate::audio::{AudioController, AudioError};
use crate::host::{
    AssetHost, Diagnostic, DiagnosticSeverity, ExecutionMode, GlyphMetrics, HostError, InputPolicy,
    InputState, ProportionalTextMetrics, SaveStore, TextMeasureStyle, TextMetricsProvider,
    push_diagnostic_dedup,
};
use crate::picture::{MediaOutcome, PictureError, PictureManager};
use crate::rich_text::{
    LayoutOptions, RichTextError, RichTextToken, TextReveal, layout_rich_text_lenient,
    parse_rich_text_lenient, resolve_rich_text_cursor_scale,
};
use crate::save::{
    SaveError, SaveReadCache, SaveRequest, execute_read_save_var_221_with_assets,
    execute_write_save_var_222_with_assets, parse_save_command_220,
};
use crate::scene::{MapScene, SceneError, THIS_EVENT_ACTOR_ID};
use crate::world::{DatabaseValue, VarContext, WorldError, WorldState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use thiserror::Error;
use wolf_data::{CommonCondition, CommonEvent, CommonEvents, Map, RawCommand};

/// Default per-tick global instruction budget across all fibers.
pub const DEFAULT_INSTRUCTION_BUDGET: usize = 50_000;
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

/// Unique identifier for an indexed WOLF command program.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ProgramId {
    Common(u32),
    MapPage {
        map_id: u32,
        event_id: u32,
        page_index: usize,
    },
    Named(String),
}

/// Pre-indexed control-flow metadata built once per `&[RawCommand]` (zero IR duplication).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramIndex {
    /// Block opener PC (`102`/`111`/`112`/`170`/`179`) -> matching closer PC (`498`/`499`).
    pub block_end: BTreeMap<usize, usize>,
    /// Loop closer `498` PC -> matching opener `170`/`179` PC.
    pub loop_start: BTreeMap<usize, usize>,
    /// Branch opener (`102`/`111`/`112`) -> ordered marker PCs (`401`/`402`/`420`/`421`).
    pub block_markers: BTreeMap<usize, Vec<usize>>,
    /// Branch marker PC (`401`/`402`/`420`/`421`) -> exit PC (`block_end + 1`).
    pub marker_exit: BTreeMap<usize, usize>,
    /// Break (`171`) or continue (`176`) PC -> enclosing loop opener (`170`/`179`) PC.
    pub enclosing_loop: BTreeMap<usize, usize>,
    /// Static `212` labels (no `\`) -> first PC in ascending order (`A1E230`).
    pub static_labels: BTreeMap<String, usize>,
    /// Every `212` command PC in ascending order (for dynamic variable-expanded label lookup).
    pub all_labels: Vec<usize>,
    /// `true` if any `212` label contains `\` requiring runtime expansion scan.
    pub has_dynamic_labels: bool,
    /// Ordered list of `(loop_start_pc, loop_end_pc, opcode)` for cross-loop `213` ancestry rebuild.
    pub loop_spans: Vec<(usize, usize, u32)>,
    /// Per-PC structural validation errors surfaced cleanly during execution.
    pub structural_errors: BTreeMap<usize, String>,
}

impl ProgramIndex {
    /// Builds a control-flow and label index directly from a `wolf_data::RawCommand` slice.
    pub fn build(commands: &[RawCommand]) -> Self {
        struct OpenBlock {
            start: usize,
            indent: u8,
            markers: Vec<usize>,
            is_loop: bool,
            opcode: u32,
        }

        let mut index = Self::default();
        let mut stack: Vec<OpenBlock> = Vec::new();

        for (pc, cmd) in commands.iter().enumerate() {
            match cmd.opcode {
                102 | 111 | 112 | 170 | 179 => {
                    stack.push(OpenBlock {
                        start: pc,
                        indent: cmd.indent,
                        markers: Vec::new(),
                        is_loop: matches!(cmd.opcode, 170 | 179),
                        opcode: cmd.opcode,
                    });
                }
                401 | 402 | 420 | 421 => {
                    if let Some(top) = stack
                        .last_mut()
                        .filter(|b| !b.is_loop && b.indent == cmd.indent)
                    {
                        top.markers.push(pc);
                    } else {
                        index
                            .structural_errors
                            .insert(pc, "orphan or mismatched branch marker".to_owned());
                    }
                }
                498 | 499 => {
                    let expect_loop = cmd.opcode == 498;
                    let Some(pos) = stack
                        .iter()
                        .rposition(|b| b.indent == cmd.indent && b.is_loop == expect_loop)
                    else {
                        if expect_loop {
                            index
                                .structural_errors
                                .insert(pc, "orphan or mismatched loop end (498)".to_owned());
                        }
                        continue;
                    };
                    for unclosed in stack.drain(pos + 1..) {
                        index
                            .structural_errors
                            .insert(unclosed.start, "unclosed nested control block".to_owned());
                        for m in unclosed.markers {
                            index
                                .structural_errors
                                .insert(m, "unclosed nested control block".to_owned());
                        }
                    }
                    let block = stack.pop().unwrap();
                    index.block_end.insert(block.start, pc);
                    if block.is_loop {
                        index.loop_start.insert(pc, block.start);
                        index.loop_spans.push((block.start, pc, block.opcode));
                    } else {
                        for &m in &block.markers {
                            index.marker_exit.insert(m, pc + 1);
                        }
                        index.block_markers.insert(block.start, block.markers);
                    }
                }
                171 | 176 => {
                    if let Some(enclosing) = stack.iter().rev().find(|b| b.is_loop) {
                        index.enclosing_loop.insert(pc, enclosing.start);
                    } else {
                        index.structural_errors.insert(
                            pc,
                            if cmd.opcode == 171 {
                                "break (171) outside loop".to_owned()
                            } else {
                                "continue (176) outside loop".to_owned()
                            },
                        );
                    }
                }
                212 => {
                    index.all_labels.push(pc);
                    if let Some(first) = cmd.strings.first() {
                        let text = first.as_str();
                        if text.contains('\\') {
                            index.has_dynamic_labels = true;
                        } else {
                            index.static_labels.entry(text.to_owned()).or_insert(pc);
                        }
                    } else {
                        index.has_dynamic_labels = true;
                    }
                }
                _ => {}
            }
        }

        for unclosed in stack {
            index
                .structural_errors
                .insert(unclosed.start, "unclosed control block".to_owned());
            for m in unclosed.markers {
                index
                    .structural_errors
                    .insert(m, "unclosed control block".to_owned());
            }
        }

        index.loop_spans.sort_by_key(|&(start, _, _)| start);
        index
    }

    /// Returns all enclosing `(loop_start_pc, opener_opcode)` pairs covering `pc` in outer-to-inner order.
    pub fn enclosing_loops(&self, pc: usize) -> Vec<(usize, u32)> {
        self.loop_spans
            .iter()
            .filter(|&&(start, end, _)| start < pc && pc <= end)
            .map(|&(start, _, op)| (start, op))
            .collect()
    }
}

/// An indexed WOLF command program stored in [`ProgramLibrary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    pub id: ProgramId,
    pub name: String,
    pub commands: Vec<RawCommand>,
    pub index: ProgramIndex,
}

impl Program {
    pub fn new(id: ProgramId, name: impl Into<String>, commands: Vec<RawCommand>) -> Self {
        let index = ProgramIndex::build(&commands);
        Self {
            id,
            name: name.into(),
            commands,
            index,
        }
    }
}

/// Scheduling and return-value metadata for a registered common event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonProgramMeta {
    pub id: u32,
    pub name: String,
    pub condition: CommonCondition,
    pub return_var: Option<i32>,
}

/// Repository of indexed WOLF common-event and map-page programs.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramLibrary {
    programs: BTreeMap<ProgramId, Program>,
    commons: BTreeMap<u32, CommonProgramMeta>,
    commons_by_name: BTreeMap<String, u32>,
}

impl ProgramLibrary {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a single custom or named program.
    pub fn register_program(
        &mut self,
        id: ProgramId,
        name: impl Into<String>,
        commands: Vec<RawCommand>,
    ) {
        let prog = Program::new(id.clone(), name, commands);
        self.programs.insert(id, prog);
    }

    /// Registers one parsed `wolf_data::CommonEvent` with its condition & return-value tail.
    pub fn register_common_event(&mut self, event: &CommonEvent) {
        let id = ProgramId::Common(event.id);
        let name = event.name.as_str().to_owned();
        let return_var = event.metadata.tail.as_ref().map(|t| t.return_var);
        if !name.is_empty() {
            // Native `Game.exe` (`sub_44E5F0` `0x44e6aa..0x44e710` & `sub_4B2220` `0x4b250c..0x4b2572`):
            // builds `common_name_map` in ascending ID order via `operator[]`, so duplicate common
            // event names resolve to the LAST (highest-ID) event rather than the first.
            self.commons_by_name.insert(name.clone(), event.id);
        }
        self.commons.insert(
            event.id,
            CommonProgramMeta {
                id: event.id,
                name: name.clone(),
                condition: event.condition,
                return_var,
            },
        );
        self.programs
            .insert(id.clone(), Program::new(id, name, event.commands.clone()));
    }

    /// Registers every common event from `BasicData/CommonEvent.dat`.
    pub fn register_common_events(&mut self, common_events: &CommonEvents) {
        for ev in &common_events.events {
            self.register_common_event(ev);
        }
    }

    /// Registers every page of every map event from a loaded `wolf_data::Map`.
    pub fn register_map_events(&mut self, map_id: u32, map: &Map) {
        for ev in &map.events {
            for (page_index, page) in ev.pages.iter().enumerate() {
                let id = ProgramId::MapPage {
                    map_id,
                    event_id: ev.id,
                    page_index,
                };
                let label = format!("map/{map_id}/event/{}/page/{page_index}", ev.id);
                self.programs
                    .insert(id.clone(), Program::new(id, label, page.commands.clone()));
            }
        }
    }

    pub fn get(&self, id: &ProgramId) -> Option<&Program> {
        self.programs.get(id)
    }

    pub fn common_meta(&self, id: u32) -> Option<&CommonProgramMeta> {
        self.commons.get(&id)
    }

    pub fn common_id_by_name(&self, name: &str) -> Option<u32> {
        self.commons_by_name.get(name).copied()
    }

    pub fn commons(&self) -> impl Iterator<Item = &CommonProgramMeta> {
        self.commons.values()
    }
}

/// Inline `\!` confirm-pause barrier inside a `101` message (`GamePro.exe` `0x45dbf1` / `0x460ec0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmWait {
    /// Reveal unit offset where `\!` pauses progressive display.
    pub at_unit: u32,
    /// Number of timed waits (`\.`, `\|`, `\w[]`) preceding this `\!` in token order so
    /// same-unit `\.` + `\!` vs `\!` + `\.` preserve exact script order.
    pub after_wait_index: usize,
}

/// Built-in `101` Message window progressive reveal & confirm state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageState {
    pub raw_text: String,
    pub expanded_text: String,
    pub tokens: Vec<RichTextToken>,
    pub reveal: TextReveal,
    /// Visible characters/graphemes mapped to reveal units.
    pub unit_texts: Vec<String>,
    pub confirm_was_down: bool,
    /// Remaining opening/leading wait frames from `Sys[10]` (`GamePro.exe` `0x97578d..0x9757af`,
    /// `[msg+0x310]`): while `> 0`, 0 chars reveal and Confirm/Cancel fast-forward/dismiss is ignored.
    #[serde(default)]
    pub opening_wait_ticks: u32,
    /// Native WOLF `101` -> `102` attachment flag (`fe2.exe` `0x452c56..0x452ce9`): when the
    /// immediately following command at the same indent is `102` Choice, completing reveal
    /// opens `102` immediately without an extra confirm press and keeps this message visible
    /// attached to the choice window until the choice resolves.
    #[serde(default)]
    pub followed_by_choice: bool,
    /// Ordered inline `\!` confirm pauses (`GamePro.exe` `0x45dbf1`, `[msg+0xC2]`).
    #[serde(default)]
    pub confirm_waits: Vec<ConfirmWait>,
    /// Index of the next unconsumed entry in [`Self::confirm_waits`].
    #[serde(default)]
    pub next_confirm_wait_index: usize,
    /// `true` while paused on an inline `\!` awaiting a Confirm/Cancel edge (`GamePro.exe` `[msg+0xC2]`).
    #[serde(default)]
    pub waiting_for_confirm: bool,
    /// `true` when `\^` is present so the message auto-closes once reveal and all timed/confirm
    /// waits complete without requiring Confirm input (`GamePro.exe` `0x45dc58` / `0x460f52`, `[msg+0xC3]`).
    #[serde(default)]
    pub auto_close: bool,
}

impl MessageState {
    /// Parses expanded rich text and initializes progressive [`TextReveal`] state using
    /// `TextReveal`'s 1-based threshold convention (`1..=units`, matching `layout_rich_text`),
    /// with zero opening wait ticks.
    pub fn new(
        raw_text: String,
        expanded_text: String,
        rate: i32,
        confirm_initially_down: bool,
    ) -> Result<Self, VmError> {
        Self::new_with_wait(raw_text, expanded_text, rate, 0, confirm_initially_down)
    }

    /// Parses expanded rich text and initializes progressive [`TextReveal`] state with explicit
    /// `opening_wait_ticks` from `Sys[10]` (`GamePro.exe` `0x9f64e7` / `0x97578d`).
    ///
    /// When `rate <= 0 || rate >= 1_000_000` with no opening wait and no inline wait points,
    /// all units are revealed immediately; when inline waits (`\w[]`/`\|`/`\.`) or opening waits
    /// are present, progressive stepping still honors every wait frame cleanly.
    pub fn new_with_wait(
        raw_text: String,
        expanded_text: String,
        rate: i32,
        opening_wait_ticks: u32,
        confirm_initially_down: bool,
    ) -> Result<Self, VmError> {
        let tokens = parse_rich_text_lenient(&expanded_text)?;
        let mut unit_texts = Vec::new();
        let mut run_thresholds = Vec::new();
        let mut reveal_units = 0u32;
        let mut instant_ranges = Vec::new();
        let mut waits = Vec::new();
        let mut speed_changes = Vec::new();
        let mut confirm_waits = Vec::new();
        let mut auto_close = false;
        let mut instant_start: Option<u32> = None;

        for tok in &tokens {
            match tok {
                RichTextToken::Text(s) => {
                    for ch in s.chars() {
                        reveal_units += ch.len_utf8().min(2) as u32;
                        unit_texts.push(ch.to_string());
                        run_thresholds.push(reveal_units);
                    }
                }
                RichTextToken::Ruby { base, .. } => {
                    reveal_units += base
                        .chars()
                        .map(|c| c.len_utf8().min(2) as u32)
                        .sum::<u32>();
                    // Matches the two layout runs emitted for `RichTextToken::Ruby` (base + ruby)
                    // so `msg.visible_run_count()` stays 1-to-1 aligned with `layout.runs`.
                    unit_texts.push(base.clone());
                    run_thresholds.push(reveal_units);
                    unit_texts.push(String::new());
                    run_thresholds.push(reveal_units);
                }
                RichTextToken::NewLine => {
                    reveal_units += 1;
                    unit_texts.push("\n".to_owned());
                    run_thresholds.push(reveal_units);
                }
                RichTextToken::InstantStart => {
                    instant_start.get_or_insert(reveal_units + 1);
                }
                RichTextToken::InstantEnd => {
                    if let Some(start) = instant_start.take()
                        && start <= reveal_units
                    {
                        instant_ranges.push([start, reveal_units]);
                    }
                }
                RichTextToken::WaitFrames(frames) => {
                    if *frames > 0 {
                        waits.push(crate::rich_text::RevealWait {
                            at_unit: reveal_units,
                            frames: *frames,
                        });
                    }
                }
                RichTextToken::WaitShort => {
                    waits.push(crate::rich_text::RevealWait {
                        at_unit: reveal_units,
                        frames: crate::rich_text::SHORT_WAIT_FRAMES,
                    });
                }
                RichTextToken::WaitLong => {
                    waits.push(crate::rich_text::RevealWait {
                        at_unit: reveal_units,
                        frames: crate::rich_text::LONG_WAIT_FRAMES,
                    });
                }
                RichTextToken::WaitConfirm => {
                    confirm_waits.push(ConfirmWait {
                        at_unit: reveal_units,
                        after_wait_index: waits.len(),
                    });
                }
                RichTextToken::AutoClose => {
                    auto_close = true;
                }
                RichTextToken::TextSpeed(speed) => {
                    speed_changes.push(crate::rich_text::RevealSpeedChange {
                        at_unit: reveal_units,
                        rate: *speed,
                    });
                }
                // Pure visual/layout tokens handled during rich-text layout (`rich_text.rs`).
                // Keep this match exhaustive so any future flow-control token fails to compile
                // unless explicitly wired into `MessageState`.
                RichTextToken::FontSize(_)
                | RichTextToken::FontFace(_)
                | RichTextToken::Color(_)
                | RichTextToken::OutlineColor(_)
                | RichTextToken::OutlineWidth(_)
                | RichTextToken::CharacterCompression(_)
                | RichTextToken::LineSpacing(_)
                | RichTextToken::Align(_)
                | RichTextToken::AbsoluteX(_)
                | RichTextToken::AbsoluteY(_)
                | RichTextToken::OffsetX(_)
                | RichTextToken::OffsetY(_)
                | RichTextToken::Image(_)
                | RichTextToken::ImageScaled(_)
                | RichTextToken::Icon(_)
                | RichTextToken::IconScaled(_)
                | RichTextToken::ImageScalePercent(_)
                | RichTextToken::Edge(_)
                | RichTextToken::ShadowColor(_)
                | RichTextToken::RubyColor(_)
                | RichTextToken::Shadow(_)
                | RichTextToken::LineHeight(_)
                | RichTextToken::FontSizeDelta(_)
                | RichTextToken::Antialias(_) => {}
            }
        }
        if let Some(start) = instant_start
            && start <= reveal_units
        {
            instant_ranges.push([start, reveal_units]);
        }

        let effective_rate = if rate <= 0 { 1_000_000 } else { rate };
        let instant_no_waits = (rate <= 0 || rate >= 1_000_000)
            && opening_wait_ticks == 0
            && waits.is_empty()
            && speed_changes.is_empty()
            && confirm_waits.is_empty();
        let mut reveal = TextReveal {
            width: 1,
            height: 1,
            run_thresholds,
            units: reveal_units,
            instant_ranges,
            wait_points: waits,
            speed_changes,
            rate: effective_rate,
            accumulator: 0.0,
            last_step: 0,
            visible: 0,
            next_wait_index: 0,
            next_speed_index: 0,
            wait_remaining: 0,
            runs: Vec::new(),
            canvas_size: [0, 0],
            pad: [0, 0],
            shadow_offset: 0,
            run_shadows: Vec::new(),
        };
        if instant_no_waits {
            reveal.reveal_all();
        }
        Ok(Self {
            raw_text,
            expanded_text,
            tokens,
            reveal,
            unit_texts,
            confirm_was_down: confirm_initially_down,
            opening_wait_ticks,
            followed_by_choice: false,
            confirm_waits,
            next_confirm_wait_index: 0,
            waiting_for_confirm: false,
            auto_close,
        })
    }

    /// Returns the currently revealed text string for rendering.
    pub fn visible_text(&self) -> String {
        if self.opening_wait_ticks > 0 {
            return String::new();
        }
        let count = self.reveal.visible.min(self.unit_texts.len());
        self.unit_texts[..count].concat()
    }

    /// Returns the number of currently revealed non-newline layout runs (aligned 1-to-1 with
    /// `layout_rich_text_lenient(..., progressive: true)` runs).
    pub fn visible_run_count(&self) -> usize {
        if self.opening_wait_ticks > 0 {
            return 0;
        }
        let count = self.reveal.visible.min(self.unit_texts.len());
        self.unit_texts[..count]
            .iter()
            .filter(|s| s.as_str() != "\n")
            .count()
    }

    /// Returns `true` when opening wait, all timed waits (`\w[]`/`\|`/`\.`), all inline `\!`
    /// confirm pauses, and all message units have completed.
    pub fn is_fully_revealed(&self) -> bool {
        self.opening_wait_ticks == 0
            && !self.waiting_for_confirm
            && self.next_confirm_wait_index >= self.confirm_waits.len()
            && self.reveal.finished()
    }

    /// Advances one 60Hz tick (`GamePro.exe` `0x460e40..0x460fc7`); returns `true` when dismissed
    /// via Confirm/Cancel or `\^` auto-close.
    pub fn tick(&mut self, confirm_down: bool) -> bool {
        let confirm_edge = confirm_down && !self.confirm_was_down;
        self.confirm_was_down = confirm_down;
        // `0x460e6d..0x460e8f`: while opening wait (`Sys[10]`) > 0, decrement and return
        // immediately without advancing reveal or honoring Confirm/Cancel.
        if self.opening_wait_ticks > 0 {
            self.opening_wait_ticks -= 1;
            return false;
        }
        // `0x460ec0..0x460efc`: paused on an inline `\!` confirm wait (`[msg+0xC2]`).
        // A Confirm/Cancel edge resumes progressive reveal on the next tick without dismissing.
        if self.waiting_for_confirm {
            if confirm_edge {
                self.waiting_for_confirm = false;
            }
            return false;
        }
        // `0x460e96` (`sub_45A1D0`): advance reveal before testing Confirm/Cancel or `\^`.
        if !self.is_fully_revealed() {
            let stop = self
                .confirm_waits
                .get(self.next_confirm_wait_index)
                .map(|cw| {
                    (
                        cw.at_unit,
                        self.reveal.next_wait_index >= cw.after_wait_index,
                    )
                });
            let (_, hit_stop) = self.reveal.tick_with_stop(1, stop);
            if hit_stop {
                self.next_confirm_wait_index += 1;
                self.waiting_for_confirm = true;
                return false;
            }
        }
        if confirm_edge {
            if !self.is_fully_revealed() {
                if let Some(cw) = self
                    .confirm_waits
                    .get(self.next_confirm_wait_index)
                    .copied()
                {
                    self.reveal.reveal_up_to(cw.at_unit, cw.after_wait_index);
                    self.next_confirm_wait_index += 1;
                    self.waiting_for_confirm = true;
                    return false;
                }
                self.reveal.reveal_all();
                return false;
            }
            return true;
        }
        // `0x460f52..0x460f59`: `\^` (`[msg+0xC3]`) auto-closes immediately once reveal and all
        // inline waits finish — even when `op=126` disabled all player input.
        self.auto_close && self.is_fully_revealed() && !self.followed_by_choice
    }
}

/// Cancel behavior decoded from WOLF `102` high nibble + `421` marker presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChoiceCancelMode {
    Disallow,
    SelectOption(usize),
    CancelBranch(usize),
}

/// Built-in `102` Choice window state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoiceState {
    pub options: Vec<String>,
    pub targets: Vec<usize>,
    pub cancel_mode: ChoiceCancelMode,
    pub exit_pc: usize,
    pub cursor: usize,
    pub prev_up: bool,
    pub prev_down: bool,
    pub prev_confirm: bool,
    pub prev_cancel: bool,
    /// Optional `402 [100]` Left-key branch PC (`102` `flags & 0x100`).
    #[serde(default)]
    pub left_target: Option<usize>,
    /// Optional `402 [101]` Right-key branch PC (`102` `flags & 0x200`).
    #[serde(default)]
    pub right_target: Option<usize>,
    /// Optional `402 [102]` Forced-exit branch PC (`102` `flags & 0x400`, triggered by `105`).
    #[serde(default)]
    pub force_exit_target: Option<usize>,
    #[serde(default)]
    pub prev_left: bool,
    #[serde(default)]
    pub prev_right: bool,
    /// Attached preceding `101` message that remains displayed (`Sys[12] == 1`) alongside this
    /// choice prompt until the choice resolves (`fe2.exe` `0x452c56..0x452ce9`).
    #[serde(default)]
    pub attached_message: Option<Box<MessageState>>,
}

/// Outcome of resolving a [`ChoiceState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceResolution {
    Selected { index: usize, target_pc: usize },
    Cancelled { target_pc: usize },
    Left { target_pc: usize },
    Right { target_pc: usize },
}

impl ChoiceState {
    /// Steps cursor navigation, confirmation, and cancellation on rising input edges.
    pub fn tick(
        &mut self,
        up: bool,
        down: bool,
        confirm: bool,
        cancel: bool,
    ) -> Option<ChoiceResolution> {
        self.tick_with_lr(up, down, false, false, confirm, cancel)
    }

    /// Steps cursor navigation, Left/Right `402` special branches (`[100]`/`[101]`), confirmation,
    /// and cancellation on rising input edges.
    pub fn tick_with_lr(
        &mut self,
        up: bool,
        down: bool,
        left: bool,
        right: bool,
        confirm: bool,
        cancel: bool,
    ) -> Option<ChoiceResolution> {
        let up_edge = up && !self.prev_up;
        let down_edge = down && !self.prev_down;
        let left_edge = left && !self.prev_left;
        let right_edge = right && !self.prev_right;
        let confirm_edge = confirm && !self.prev_confirm;
        let cancel_edge = cancel && !self.prev_cancel;
        self.prev_up = up;
        self.prev_down = down;
        self.prev_left = left;
        self.prev_right = right;
        self.prev_confirm = confirm;
        self.prev_cancel = cancel;

        let count = self.options.len();
        if count == 0 {
            return Some(ChoiceResolution::Cancelled {
                target_pc: self.exit_pc,
            });
        }
        if up_edge {
            self.cursor = if self.cursor == 0 {
                count - 1
            } else {
                self.cursor - 1
            };
        } else if down_edge {
            self.cursor = (self.cursor + 1) % count;
        }
        if confirm_edge {
            let target_pc = self
                .targets
                .get(self.cursor)
                .copied()
                .unwrap_or(self.exit_pc);
            return Some(ChoiceResolution::Selected {
                index: self.cursor,
                target_pc,
            });
        }
        if left_edge && let Some(target_pc) = self.left_target {
            return Some(ChoiceResolution::Left { target_pc });
        }
        if right_edge && let Some(target_pc) = self.right_target {
            return Some(ChoiceResolution::Right { target_pc });
        }
        if cancel_edge {
            match self.cancel_mode {
                ChoiceCancelMode::Disallow => {}
                ChoiceCancelMode::SelectOption(idx) => {
                    let target_pc = self.targets.get(idx).copied().unwrap_or(self.exit_pc);
                    return Some(ChoiceResolution::Selected {
                        index: idx,
                        target_pc,
                    });
                }
                ChoiceCancelMode::CancelBranch(pc) => {
                    return Some(ChoiceResolution::Cancelled { target_pc: pc });
                }
            }
        }
        None
    }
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
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            execution_mode: ExecutionMode::Strict,
            instruction_budget_per_tick: DEFAULT_INSTRUCTION_BUDGET,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            max_loop_depth: DEFAULT_MAX_LOOP_DEPTH,
            max_fibers: DEFAULT_MAX_FIBERS,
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
    /// Snapshot of `prev_input` as it existed entering the most recent `tick()` (`#56`).
    #[serde(skip)]
    prev_input_before_tick: InputState,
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
            prev_input_before_tick: InputState::default(),
        }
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

    /// Returns the bounded ring buffer of recent `126`/`174`/`123`-edge events (`#56`).
    pub fn recent_stuck_events(&self) -> Vec<crate::stuck::StuckRecentEvent> {
        self.recent_stuck_events.iter().cloned().collect()
    }

    fn record_stuck_event(&mut self, kind: &str, program: &ProgramId, pc: usize, detail: String) {
        let prog_str = format!("{program:?}");
        if kind == "op123_edge"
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
        self.input_policy.simulated_buttons = 0;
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
        self.last_triggered_event_id = -1;
        self.choice_row_rects.clear();
        self.recent_stuck_events.clear();
        self.main_spawned_this_tick = None;
        self.polled_123_edge_this_tick = false;
        self.polled_input_device_mask_this_tick = 0;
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
                return true;
            }
        }
        false
    }

    /// Programmatically cancels an active `102` prompt if cancellation is permitted.
    pub fn cancel_choice(&mut self) -> bool {
        for fiber in &mut self.fibers {
            if let FiberWait::Choice(choice) = &fiber.wait {
                let target_pc = match choice.cancel_mode {
                    ChoiceCancelMode::Disallow => return false,
                    ChoiceCancelMode::SelectOption(idx) => {
                        choice.targets.get(idx).copied().unwrap_or(choice.exit_pc)
                    }
                    ChoiceCancelMode::CancelBranch(pc) => pc,
                };
                if let Some(frame) = fiber.stack.last_mut() {
                    frame.pc = target_pc;
                }
                fiber.wait = FiberWait::Ready;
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

    /// Advances all fibers and scheduler triggers for one 60Hz tick within the global
    /// `instruction_budget_per_tick`.
    pub fn tick(
        &mut self,
        library: &ProgramLibrary,
        world: &mut WorldState,
        input: &InputState,
        subs: &mut VmSubsystems<'_>,
    ) -> Result<TickReport, VmError> {
        self.tick_count = self.tick_count.saturating_add(1);
        self.main_spawned_this_tick = self
            .fibers
            .iter()
            .find(|f| {
                f.kind == FiberKind::Main
                    && matches!(f.wait, FiberWait::Ready)
                    && f.stack.first().is_some_and(|fr| fr.pc == 0)
            })
            .and_then(|f| f.stack.first().map(|fr| fr.program.clone()));
        self.polled_123_edge_this_tick = false;
        self.polled_input_device_mask_this_tick = 0;
        self.prev_input_before_tick = self.prev_input;
        world.systems.set_number(108, 0);
        let mut report = TickReport {
            tick: self.tick_count,
            instructions_executed: 0,
            budget_exhausted: false,
            diagnostics: Vec::new(),
        };

        // 1. Schedule reserved common/map events, auto common/map events, and parallel fibers.
        self.schedule_events(library, world, subs)?;
        // Track whether the `Main` fiber started this tick suspended in a blocking wait (`180`/`101`/
        // `102`/`123`/move/scroll/text). Only a resumed wait finishing its previous-tick tail may
        // re-schedule `Main` on the same tick (`Game.exe` `sub_9EC500` `0x9ED358` -> `sub_9EBB50`),
        // giving `Wait(1) + Exit` Auto-Run loops (e.g. RIMWING CE#3, #47) true 60 Hz execution
        // without double-running fresh 0-wait `Ready` Main events on Tick 1.
        let mut allow_same_tick_main_reschedule = self.fibers.iter().any(|f| {
            f.kind == FiberKind::Main
                && !matches!(
                    f.wait,
                    FiberWait::Ready | FiberWait::Done | FiberWait::Fault(_)
                )
        });
        let mut spawned_main_this_tick: BTreeSet<ProgramId> = BTreeSet::new();

        // Snapshot previous tick's `125` simulated inputs so Tick N+1's waits and non-waiting
        // `123` polls see them once (matching native WOLF `set_keyboard` snapshot semantics),
        // then clear `simulated_buttons`/`simulated_keys` before fibers run so new `125` commands latch for next tick.
        let latched_simulated = self.input_policy.simulated_buttons;
        let latched_simulated_keys = self.input_policy.simulated_keys;

        // 2. Advance suspended fibers (timers, message reveal, choice nav, input waits, move waits).
        let (message_dismissed, cancel_consumed_by_message) =
            self.advance_waits(world, input, subs)?;
        flush_pending_world_scene_writes(world, subs);

        // Clear consumed simulated inputs before fiber execution so any new `125` issued during
        // this tick persists into the next tick's `engine.rs`, `scene.tick()`, and `advance_waits()`.
        self.input_policy.simulated_buttons = 0;
        self.input_policy.simulated_keys = [0; 4];

        // 3. Synchronize Sys[12] (message active), Sys[13] (event/UI active), and Sys[20] (choice cursor).
        // When a `101` message was just dismissed this tick, keep Sys[12]=1 until post-parallel
        // end-of-tick so parallel `123` menu listeners (e.g. `if Sys[12]==0 && KeyX`) do not
        // falsely open the pause menu on the exact frame `KeyX` dismissed the dialogue.
        self.sync_ui_and_event_status(world, true, !message_dismissed);

        // 4. Execute runnable fibers within global instruction budget (Main before parallel
        // fibers in each pass, matching native WOLF A05DB0 ordering so foreground events can
        // toggle switches or chain consecutive `101` messages before parallel fibers run).
        let mut budget = self.config.instruction_budget_per_tick;
        let mut made_progress = true;
        while made_progress && budget > 0 {
            made_progress = false;
            let mut restarted_main = false;
            for main_pass in [true, false] {
                for idx in 0..self.fibers.len() {
                    if budget == 0 {
                        break;
                    }
                    let is_main = self.fibers[idx].kind == FiberKind::Main;
                    if is_main != main_pass {
                        continue;
                    }
                    if !matches!(self.fibers[idx].wait, FiberWait::Ready) {
                        continue;
                    }
                    // Note: native WOLF `177` (`StopNonPic` / `ピクチャ以外停止`) pauses map/character
                    // scene updates and rendering, NOT event fibers. Parallel map events (including
                    // cutscenes like `狂い月` Map 75 Ev#0 that issue `177`, wait, and later issue
                    // `178`) must keep executing while `self.non_pic_paused` is active.
                    // Native WOLF (`op=130`): once a cross-map transfer is queued, departing-map
                    // parallel events must not execute again on the same tick before
                    // `WolfEngine::commit_map_transfer` loads the destination map.
                    if let FiberKind::ParallelMapEvent { map_id, .. } = self.fibers[idx].kind
                        && subs
                            .scene
                            .as_deref()
                            .and_then(|s| s.pending_transfer.as_ref())
                            .is_some_and(|req| req.map_id != map_id)
                    {
                        self.fibers[idx].wait = FiberWait::Done;
                        continue;
                    }
                    // Official WOLF 3.50 cancels conditional ParallelCommon (`trigger_mode == 2`)
                    // immediately if an earlier fiber on the same tick invalidated its condition.
                    if let FiberKind::ParallelCommon { common_id } = self.fibers[idx].kind
                        && let Some(meta) = library.common_meta(common_id)
                        && meta.condition.trigger_mode() == 2
                        && !eval_common_condition(&meta.condition, common_id, world)?
                    {
                        self.fibers[idx].wait = FiberWait::Done;
                        continue;
                    }
                    // Native WOLF (`Game.exe` `0x437fe6`) executes each runnable fiber
                    // cooperatively until a blocking wait (`180`/`101`/`102`/`123`/`290`) or
                    // completion, without artificial mid-loop preemption that would race shared
                    // `cself[0..99]` state across fibers calling the same common event. Only the
                    // global tick `budget` caps runaway infinite loops.
                    while budget > 0
                        && matches!(self.fibers[idx].wait, FiberWait::Ready)
                        && self.pending_save_request.is_none()
                        && !self.exit_requested
                        && !self.return_to_title_requested
                    {
                        self.step_fiber(
                            idx,
                            library,
                            world,
                            input,
                            latched_simulated,
                            latched_simulated_keys,
                            cancel_consumed_by_message,
                            subs,
                            &mut report,
                        )?;
                        flush_pending_world_scene_writes(world, subs);
                        report.instructions_executed += 1;
                        world
                            .systems
                            .set_number(108, report.instructions_executed as i32);
                        budget -= 1;
                        made_progress = true;
                    }
                    // Keep Sys[12]/Sys[20] live mid-tick (and raise Sys[13] 0->1 immediately)
                    // without dropping Sys[13] (or a dismissed message's Sys[12]) 1->0 before
                    // parallel menu-key listeners finish this tick.
                    self.sync_ui_and_event_status(world, false, !message_dismissed);
                    if self.pending_save_request.is_some()
                        || self.exit_requested
                        || self.return_to_title_requested
                    {
                        break;
                    }
                    // Native WOLF 3.72 (`sub_9EC500` `0x9ED358..0x9ED373` -> `sub_9EBB50`): when
                    // a top-level Main event exits (`op=172` or EOF), immediately re-schedule
                    // Reserved -> Auto Map -> Auto Common on the SAME tick before `prev_input`
                    // latches so `op=180 [1]` + `op=172` Auto-Run loops (e.g. RIMWING CE#3, #47)
                    // run at true 60 Hz without a 1-tick dead gap that drops rising-edge clicks.
                    // `spawned_main_this_tick` prevents a 0-wait Auto-Run from looping infinitely.
                    if is_main
                        && allow_same_tick_main_reschedule
                        && matches!(self.fibers[idx].wait, FiberWait::Done)
                        && subs
                            .scene
                            .as_deref()
                            .and_then(|s| s.pending_transfer.as_ref())
                            .is_none()
                    {
                        allow_same_tick_main_reschedule = false;
                        if let Some(scene) = subs.scene.as_deref_mut() {
                            scene.reselect_all_pages(world, true)?;
                        }
                        if let Some(new_prog) = self.schedule_main_only(
                            library,
                            world,
                            subs.scene.as_deref(),
                            &spawned_main_this_tick,
                        )? {
                            spawned_main_this_tick.insert(new_prog);
                            self.fibers.remove(idx);
                            made_progress = true;
                            restarted_main = true;
                            break;
                        }
                    }
                }
                if restarted_main
                    || self.pending_save_request.is_some()
                    || self.exit_requested
                    || self.return_to_title_requested
                {
                    break;
                }
            }
            if self.pending_save_request.is_some()
                || self.exit_requested
                || self.return_to_title_requested
            {
                break;
            }
        }
        if budget == 0
            && self
                .fibers
                .iter()
                .any(|f| matches!(f.wait, FiberWait::Ready))
        {
            report.budget_exhausted = true;
        }

        // Prune finished fibers (retain faulted fibers so callers can inspect errors).
        self.fibers.retain(|f| !matches!(f.wait, FiberWait::Done));

        // Finalize Sys[12]/Sys[13]/Sys[20] after pruning finished fibers.
        self.sync_ui_and_event_status(world, true, true);

        // Latch current tick's input for next tick's rising/falling edge & `123` wait-mode gating.
        self.prev_input = *input;

        // Drain aggregated compat diagnostics produced by world reads/writes during this tick.
        for diag in world.pending_compat_diagnostics.drain(..) {
            push_diagnostic_dedup(&mut report.diagnostics, diag);
        }

        Ok(report)
    }

    pub(crate) fn sync_ui_and_event_status(
        &self,
        world: &mut WorldState,
        allow_clear_event_flag: bool,
        allow_clear_message_flag: bool,
    ) {
        let msg_active = self.active_message().is_some();
        let choice_cursor = self.active_choice().map_or(-1, |c| c.cursor as i32);
        let event_active = self.is_main_active() || msg_active || choice_cursor >= 0;
        if msg_active || allow_clear_message_flag {
            world.systems.set_number(12, i32::from(msg_active));
        }
        world.systems.set_number(20, choice_cursor);
        if event_active || allow_clear_event_flag {
            world.systems.set_number(13, i32::from(event_active));
        }
    }

    fn schedule_events(
        &mut self,
        library: &ProgramLibrary,
        world: &WorldState,
        subs: &mut VmSubsystems<'_>,
    ) -> Result<(), VmError> {
        self.schedule_events_for_scene(library, world, subs.scene.as_deref())
    }

    /// Evaluates WOLF `A05DB0` priority event scheduling (`211` reserved common/map -> Auto Map ->
    /// Auto Common, plus conditional Parallel Map & Parallel Common maintenance) for the current tick.
    ///
    /// Matches native `A05DB0` order (`wolf-rs` `game.rs:239, 325-368`): Auto Map (`trigger == 1`)
    /// claims `Main` BEFORE Auto Common (`trigger_mode == 1`) so map-entry boot scripts run before
    /// background auto-common save/init hooks.
    ///
    /// Called by [`crate::engine::WolfEngine::step_tick`] BEFORE Decide/PlayerTouch/EventTouch
    /// (`trigger == 0 | 3 | 4`) triggers so a 1-tick `Event Touch` (e.g. setting a Game Over switch)
    /// can never starve an Auto Map, Auto Common (`trigger_mode == 1`), or Reserved event from
    /// claiming `Main`.
    pub fn schedule_events_for_scene(
        &mut self,
        library: &ProgramLibrary,
        world: &WorldState,
        scene: Option<&MapScene>,
    ) -> Result<(), VmError> {
        // 1. Reserved common events (`211`) get first priority on the Main fiber (`A05DB0`).
        if !self.is_main_active()
            && let Some(common_id) = self.reserved_commons.pop_front()
        {
            let ctx = VarContext {
                map_id: world.active_map_id,
                event_id: None,
                common_event: Some(common_id),
            };
            self.spawn(FiberKind::Main, ProgramId::Common(common_id), ctx, library)?;
        }

        // 2. Reserved map events (`211` < 500_000) run on Main if idle.
        if !self.is_main_active()
            && let Some(scene) = scene
            && let Some(event_id) = self.reserved_map_events.pop_front()
            && let Some((page_index, _)) = scene.active_page(event_id)
        {
            let prog = ProgramId::MapPage {
                map_id: scene.map_id,
                event_id: scene.program_event_id_for(event_id),
                page_index,
            };
            if library.get(&prog).is_some() {
                let ctx = VarContext {
                    map_id: Some(scene.map_id),
                    event_id: Some(event_id),
                    common_event: None,
                };
                self.spawn(FiberKind::Main, prog, ctx, library)?;
            }
        }

        // 3. Evaluate active MapScene Auto (trigger=1) and Parallel (trigger=2) events BEFORE
        // Auto Common (`A05DB0` / `wolf-rs` `game.rs:239, 325-368`).
        if let Some(scene) = scene {
            let map_id = scene.map_id;
            let active_triggers = scene.active_auto_and_parallel_events();
            // Prune parallel map fibers whose page is no longer active/parallel.
            self.fibers.retain(|f| match f.kind {
                FiberKind::ParallelMapEvent {
                    map_id: fm,
                    event_id,
                    page_index,
                } => {
                    fm == map_id
                        && active_triggers.iter().any(|t| {
                            t.trigger == 2 && t.event_id == event_id && t.page_index == page_index
                        })
                }
                _ => true,
            });
            for trig in active_triggers {
                let prog = ProgramId::MapPage {
                    map_id,
                    event_id: scene.program_event_id_for(trig.event_id),
                    page_index: trig.page_index,
                };
                if library.get(&prog).is_none() {
                    continue;
                }
                let ctx = VarContext {
                    map_id: Some(map_id),
                    event_id: Some(trig.event_id),
                    common_event: None,
                };
                if trig.trigger == 1 {
                    if !self.is_main_active() {
                        self.spawn(FiberKind::Main, prog, ctx, library)?;
                    }
                } else if trig.trigger == 2 {
                    let kind = FiberKind::ParallelMapEvent {
                        map_id,
                        event_id: trig.event_id,
                        page_index: trig.page_index,
                    };
                    if !self.fibers.iter().any(|f| f.kind == kind) {
                        self.spawn(kind, prog, ctx, library)?;
                    }
                }
            }
        }

        // 4. Evaluate CommonEvent auto (trigger_mode=1) & parallel (2=if, 3=always).
        let common_list: Vec<CommonProgramMeta> = library.commons().cloned().collect();
        for meta in &common_list {
            let mode = meta.condition.trigger_mode();
            match mode {
                1 => {
                    if !self.is_main_active()
                        && eval_common_condition(&meta.condition, meta.id, world)?
                    {
                        let ctx = VarContext {
                            map_id: world.active_map_id,
                            event_id: None,
                            common_event: Some(meta.id),
                        };
                        self.spawn(FiberKind::Main, ProgramId::Common(meta.id), ctx, library)?;
                    }
                }
                2 | 3 => {
                    let eligible =
                        mode == 3 || eval_common_condition(&meta.condition, meta.id, world)?;
                    let kind = FiberKind::ParallelCommon { common_id: meta.id };
                    let exists = self.fibers.iter().any(|f| f.kind == kind);
                    if eligible && !exists {
                        let ctx = VarContext {
                            map_id: world.active_map_id,
                            event_id: None,
                            common_event: Some(meta.id),
                        };
                        self.spawn(kind, ProgramId::Common(meta.id), ctx, library)?;
                    } else if !eligible && exists {
                        // Official WOLF 3.50 (`wolf-rs` `game.rs:283-285`) cancels a running
                        // parallel common immediately when its trigger condition turns false.
                        self.fibers.retain(|f| f.kind != kind);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Same-tick `Main`-only re-scheduling (`Game.exe` `sub_9EBB50`): claims `Main` for the
    /// highest-priority Reserved Common -> Reserved Map -> Auto Map -> Auto Common, skipping Auto
    /// events already spawned earlier on the same tick so 0-wait Auto-Run events cannot starve the
    /// tick budget.
    fn schedule_main_only(
        &mut self,
        library: &ProgramLibrary,
        world: &WorldState,
        scene: Option<&MapScene>,
        skip_auto: &BTreeSet<ProgramId>,
    ) -> Result<Option<ProgramId>, VmError> {
        if self.is_main_active() {
            return Ok(None);
        }
        if let Some(common_id) = self.reserved_commons.pop_front() {
            let prog = ProgramId::Common(common_id);
            let ctx = VarContext {
                map_id: world.active_map_id,
                event_id: None,
                common_event: Some(common_id),
            };
            self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
            return Ok(Some(prog));
        }
        if let Some(scene) = scene
            && let Some(event_id) = self.reserved_map_events.pop_front()
            && let Some((page_index, _)) = scene.active_page(event_id)
        {
            let prog = ProgramId::MapPage {
                map_id: scene.map_id,
                event_id: scene.program_event_id_for(event_id),
                page_index,
            };
            if library.get(&prog).is_some() {
                let ctx = VarContext {
                    map_id: Some(scene.map_id),
                    event_id: Some(event_id),
                    common_event: None,
                };
                self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
                return Ok(Some(prog));
            }
        }
        if let Some(scene) = scene {
            let map_id = scene.map_id;
            for trig in scene.active_auto_and_parallel_events() {
                if trig.trigger != 1 {
                    continue;
                }
                let prog = ProgramId::MapPage {
                    map_id,
                    event_id: scene.program_event_id_for(trig.event_id),
                    page_index: trig.page_index,
                };
                if skip_auto.contains(&prog) || library.get(&prog).is_none() {
                    continue;
                }
                let ctx = VarContext {
                    map_id: Some(map_id),
                    event_id: Some(trig.event_id),
                    common_event: None,
                };
                self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
                return Ok(Some(prog));
            }
        }
        let common_list: Vec<CommonProgramMeta> = library.commons().cloned().collect();
        for meta in &common_list {
            if meta.condition.trigger_mode() == 1 {
                let prog = ProgramId::Common(meta.id);
                if skip_auto.contains(&prog) {
                    continue;
                }
                if eval_common_condition(&meta.condition, meta.id, world)? {
                    let ctx = VarContext {
                        map_id: world.active_map_id,
                        event_id: None,
                        common_event: Some(meta.id),
                    };
                    self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
                    return Ok(Some(prog));
                }
            }
        }
        Ok(None)
    }

    fn advance_waits(
        &mut self,
        world: &mut WorldState,
        input: &InputState,
        subs: &mut VmSubsystems<'_>,
    ) -> Result<(bool, bool), VmError> {
        let eff_input = apply_system_button_bindings(input, world, self.input_policy);
        let eff_prev = apply_system_button_bindings(&self.prev_input, world, self.input_policy);
        let (up, down, left, right, confirm, cancel) =
            extract_ui_inputs_6(&eff_input, self.input_policy);
        // Update per-button Mouse, Keyboard, Gamepad, and Logical hold counters (`op=123` `mode == 4`).
        let mouse_buttons_now = if !input.blocked && self.input_policy.mouse_enabled {
            input.pointer.buttons
        } else {
            0
        };
        for (bit, hold_ticks) in self.mouse_hold_ticks.iter_mut().enumerate() {
            if (mouse_buttons_now & (1u8 << bit)) != 0 {
                *hold_ticks = hold_ticks.saturating_add(1);
            } else {
                *hold_ticks = 0;
            }
        }
        if input.blocked {
            self.key_hold_ticks.clear();
            self.pad_hold_ticks = [0; 20];
            self.logical_btn_hold_ticks = [0; 3];
            self.logical_dir_hold_ticks = [0; 8];
        } else {
            let has_keys_or_holds =
                eff_input.keys_down != [0; 4] || !self.key_hold_ticks.is_empty();
            if has_keys_or_holds {
                for code in 0u8..=255 {
                    if self
                        .input_policy
                        .effective_key_down(eff_input.is_key_down(code), code)
                    {
                        let entry = self.key_hold_ticks.entry(code).or_insert(0);
                        *entry = entry.saturating_add(1);
                    } else if !self.key_hold_ticks.is_empty() {
                        self.key_hold_ticks.remove(&code);
                    }
                }
            }
            for (idx, hold_ticks) in self.pad_hold_ticks.iter_mut().enumerate() {
                let code = 301 + idx as i32;
                if self.input_policy.pad_enabled && eff_input.is_pad_button_down(code) {
                    *hold_ticks = hold_ticks.saturating_add(1);
                } else {
                    *hold_ticks = 0;
                }
            }
            let now_logical_btns = self
                .input_policy
                .effective_logical_buttons(eff_input.logical.buttons);
            for (bit, hold_ticks) in self.logical_btn_hold_ticks.iter_mut().enumerate() {
                if (now_logical_btns & (1u8 << bit)) != 0 {
                    *hold_ticks = hold_ticks.saturating_add(1);
                } else {
                    *hold_ticks = 0;
                }
            }
            for (idx, hold_ticks) in self.logical_dir_hold_ticks.iter_mut().enumerate() {
                let phys = eff_input.logical.directions[idx];
                let cur = if phys != 0 && self.input_policy.logical_allows_direction(phys) {
                    phys
                } else {
                    simulated_direction_for_selector(
                        self.input_policy.simulated_buttons,
                        (idx + 1) as i32,
                    )
                };
                if cur != 0 {
                    *hold_ticks = hold_ticks.saturating_add(1);
                } else {
                    *hold_ticks = 0;
                }
            }
        }
        // `Sys[73]` (`マウスで文章送り`, IDA `sub_961CE0` `0x961DF5` & `sub_962C50` `0x963192..0x9632A6`):
        // when `Sys[73] == 1`, mouse hover selects `op=102` choice rows, left mouse click advances
        // `op=101` messages / confirms `op=102` choices, and right mouse click cancels `op=102` choices.
        let sys73_mouse =
            world.systems.number(73) == 1 && !input.blocked && self.input_policy.mouse_enabled;
        let mouse_left_advance = sys73_mouse && (mouse_buttons_now & 0x01) != 0;
        let mouse_right_cancel = sys73_mouse && (mouse_buttons_now & 0x02) != 0;
        let mouse_pos_px = [
            world.systems.number(71) as f32,
            world.systems.number(72) as f32,
        ];
        let mut message_dismissed = false;
        let mut cancel_consumed_by_message = false;

        // Pass 1: advance built-in `101` message waits first so confirm/cancel dismissal
        // prevents parallel `123` wait-mode fibers from stealing the same `KeyX` press.
        for fiber in &mut self.fibers {
            if let FiberWait::Message(msg) = &mut fiber.wait {
                let was_down = msg.confirm_was_down;
                let advance_down = confirm || cancel || mouse_left_advance;
                let cancel_edge = cancel && !was_down;
                let dismissed = msg.tick(advance_down);
                let attach_to_choice = msg.followed_by_choice && msg.is_fully_revealed();
                if attach_to_choice {
                    if let FiberWait::Message(completed_msg) =
                        std::mem::replace(&mut fiber.wait, FiberWait::Ready)
                    {
                        fiber.attached_message = Some(completed_msg);
                    }
                    if cancel_edge {
                        cancel_consumed_by_message = true;
                    }
                } else if dismissed {
                    fiber.wait = FiberWait::Ready;
                    message_dismissed = true;
                    if cancel_edge {
                        cancel_consumed_by_message = true;
                    }
                } else if cancel_edge {
                    cancel_consumed_by_message = true;
                }
            }
        }

        let mut masked_wait_input = if cancel_consumed_by_message {
            mask_cancel_input(&eff_input, world)
        } else {
            eff_input
        };
        let mut wait_policy = self.input_policy;
        if cancel_consumed_by_message {
            wait_policy.simulated_buttons &= !0x02;
        }

        // Update Confirm/Cancel hold counters and drive `123` wait-mode repeat strictly from
        // `Sys[59]` (Confirm repeat == 1), `Sys[60]` (Cancel repeat == 1), `Sys[15]` initial
        // delay (default 25 ticks), and `Sys[16]` repeat interval (default 15 ticks).
        let eff_now_buttons = if masked_wait_input.blocked {
            0
        } else {
            wait_policy.effective_logical_buttons(masked_wait_input.logical.buttons)
        };
        let mut sys_repeat_enabled = 0u8;
        if world.systems.number(59) == 1 {
            sys_repeat_enabled |= 0x01;
        }
        if world.systems.number(60) == 1 {
            sys_repeat_enabled |= 0x02;
        }
        let repeat_delay = {
            let v = world.systems.number(15);
            if v > 0 { v as u32 } else { 25 }
        };
        let repeat_interval = {
            let v = world.systems.number(16);
            if v > 0 { v as u32 } else { 15 }
        };
        let mut vm_button_repeat = 0u8;
        for (bit, hold_ticks) in self.button_hold_ticks.iter_mut().enumerate() {
            let mask = 1u8 << bit;
            if (eff_now_buttons & mask) != 0 {
                let held = hold_ticks.saturating_add(1);
                *hold_ticks = held;
                if held > repeat_delay && (held - repeat_delay - 1).is_multiple_of(repeat_interval)
                {
                    vm_button_repeat |= mask;
                }
            } else {
                *hold_ticks = 0;
            }
        }
        masked_wait_input.logical.repeat_enabled = sys_repeat_enabled;
        masked_wait_input.logical.button_repeat =
            (vm_button_repeat & sys_repeat_enabled) & eff_now_buttons;

        let exec_mode = self.config.execution_mode;
        let frame_step = self.frame_step.max(1);
        let sys38 = world.systems.number(38);

        // Pass 2: advance all remaining suspended fibers.
        for fiber in &mut self.fibers {
            match &mut fiber.wait {
                FiberWait::Ticks(rem) => {
                    if *rem <= frame_step {
                        fiber.wait = FiberWait::Ready;
                    } else {
                        *rem -= frame_step;
                    }
                }
                FiberWait::Retry => {
                    fiber.wait = FiberWait::Ready;
                }
                FiberWait::MoveRoute => {
                    let done = subs
                        .scene
                        .as_deref_mut()
                        .is_none_or(MapScene::wait_for_move_complete);
                    if done {
                        fiber.wait = FiberWait::Ready;
                    }
                }
                FiberWait::CameraScroll => {
                    let done = subs
                        .scene
                        .as_deref()
                        .is_none_or(|s| !s.is_camera_scrolling());
                    if done {
                        fiber.wait = FiberWait::Ready;
                    }
                }
                FiberWait::Message(_) => {}
                FiberWait::Choice(choice) => {
                    let prev_cursor = choice.cursor;
                    if sys73_mouse {
                        let [px, py] = mouse_pos_px;
                        for (idx, rect) in self
                            .choice_row_rects
                            .iter()
                            .enumerate()
                            .take(choice.options.len())
                        {
                            if rect[2] > 0.0
                                && rect[3] > 0.0
                                && px >= rect[0]
                                && px < rect[0] + rect[2]
                                && py >= rect[1]
                                && py < rect[1] + rect[3]
                            {
                                choice.cursor = idx;
                                break;
                            }
                        }
                    }
                    let eff_confirm = confirm || mouse_left_advance;
                    let eff_cancel = cancel || mouse_right_cancel;
                    let confirm_edge = eff_confirm && !choice.prev_confirm;
                    let cancel_edge = eff_cancel && !choice.prev_cancel;
                    if let Some(res) =
                        choice.tick_with_lr(up, down, left, right, eff_confirm, eff_cancel)
                    {
                        // Built-in `102` Choice SEs: Sys[17] Confirm, Sys[18] Move/LR, Sys[19] Cancel
                        // (including `ChoiceCancelMode::SelectOption` triggered via the Cancel key).
                        let se_sys_slot = match res {
                            ChoiceResolution::Cancelled { .. } => 19,
                            ChoiceResolution::Selected { .. } if !confirm_edge && cancel_edge => 19,
                            ChoiceResolution::Selected { .. } => 17,
                            ChoiceResolution::Left { .. } | ChoiceResolution::Right { .. } => 18,
                        };
                        if let Some(audio) = subs.audio.as_deref_mut()
                            && let Some(se_row) = world.systems.numbers.get(&se_sys_slot).copied()
                            && se_row >= 0
                        {
                            let _ = audio.play_system_se(world, se_row);
                        }
                        let target_pc = match res {
                            ChoiceResolution::Selected { target_pc, .. }
                            | ChoiceResolution::Cancelled { target_pc }
                            | ChoiceResolution::Left { target_pc }
                            | ChoiceResolution::Right { target_pc } => target_pc,
                        };
                        if let Some(frame) = fiber.stack.last_mut() {
                            frame.pc = target_pc;
                        }
                        fiber.wait = FiberWait::Ready;
                    } else if choice.cursor != prev_cursor
                        && let Some(audio) = subs.audio.as_deref_mut()
                        && let Some(se_row) = world.systems.numbers.get(&18).copied()
                        && se_row >= 0
                    {
                        let _ = audio.play_system_se(world, se_row);
                    }
                }
                FiberWait::Input {
                    dst_raw,
                    flags,
                    key_filter,
                } => {
                    let holds = InputHoldCounts {
                        mouse: &self.mouse_hold_ticks,
                        keys: &self.key_hold_ticks,
                        pad: &self.pad_hold_ticks,
                        logical_btn: &self.logical_btn_hold_ticks,
                        logical_dir: &self.logical_dir_hold_ticks,
                    };
                    let val = sample_input_123_with_all_holds(
                        *flags,
                        *key_filter,
                        &masked_wait_input,
                        &eff_prev,
                        wait_policy,
                        true,
                        sys38,
                        holds,
                    );
                    if val != 0 {
                        let dst = *dst_raw;
                        let ctx = fiber.stack.last().map_or(VarContext::default(), |f| f.ctx);
                        if let Some(addr) =
                            decode_write_numeric_compat_logged(dst, ctx, exec_mode, world)?
                        {
                            write_numeric_with_scene(
                                world,
                                subs.scene.as_deref_mut(),
                                addr,
                                val,
                                ctx,
                            )?;
                        }
                        fiber.wait = FiberWait::Ready;
                    }
                }
                FiberWait::TextInput {
                    dst_raw,
                    original_text,
                    buffer,
                    max_chars,
                    can_cancel,
                } => {
                    let ctx = fiber.stack.last().map_or(VarContext::default(), |f| f.ctx);
                    let dst = *dst_raw;
                    let limit = *max_chars;
                    let allow_cancel = *can_cancel;
                    let orig = original_text.clone();
                    if let Some(submission) = self.pending_text_input_submission.take() {
                        match submission {
                            Some(text) => {
                                let clean: String = text
                                    .chars()
                                    .filter(|&c| c != '\r' && c != '\n')
                                    .take(limit)
                                    .collect();
                                let _ = world.write_122_destination_compat(dst, clean, ctx);
                                world.systems.set_number(39, 0);
                            }
                            None => {
                                if allow_cancel {
                                    let _ = world.write_122_destination_compat(dst, orig, ctx);
                                    world.systems.set_number(39, -1);
                                } else {
                                    let _ = world.write_122_destination_compat(
                                        dst,
                                        buffer.clone(),
                                        ctx,
                                    );
                                    world.systems.set_number(39, 0);
                                }
                            }
                        }
                        self.pending_typed_text.clear();
                        fiber.wait = FiberWait::Ready;
                    } else {
                        let mut changed = false;
                        let mut confirm_now = false;
                        let mut cancel_now = false;
                        if !self.pending_typed_text.is_empty() {
                            let stream = std::mem::take(&mut self.pending_typed_text);
                            for ch in stream.chars() {
                                match ch {
                                    '\n' | '\r' => {
                                        confirm_now = true;
                                        break;
                                    }
                                    '\x08' | '\x7f' => {
                                        if buffer.pop().is_some() {
                                            changed = true;
                                        }
                                    }
                                    '\x1b' => {
                                        if allow_cancel {
                                            cancel_now = true;
                                            break;
                                        }
                                    }
                                    c if !c.is_control() && buffer.chars().count() < limit => {
                                        buffer.push(c);
                                        changed = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        // Also translate rising-edge raw DIK_* scancodes for CLI/canvas typing (#37).
                        if !confirm_now && !cancel_now {
                            let shift = input.is_key_down(42) || input.is_key_down(54);
                            for code in 1u8..=220 {
                                if input.is_key_down(code) && !self.prev_input.is_key_down(code) {
                                    match code {
                                        1 if allow_cancel => {
                                            cancel_now = true;
                                            break;
                                        }
                                        28 | 156 => {
                                            confirm_now = true;
                                            break;
                                        }
                                        14 => {
                                            if buffer.pop().is_some() {
                                                changed = true;
                                            }
                                        }
                                        _ => {
                                            if let Some(ch) = dik_to_ascii(code, shift)
                                                && buffer.chars().count() < limit
                                            {
                                                buffer.push(ch);
                                                changed = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if cancel_now {
                            let _ = world.write_122_destination_compat(dst, orig, ctx);
                            world.systems.set_number(39, -1);
                            fiber.wait = FiberWait::Ready;
                        } else if confirm_now {
                            let _ = world.write_122_destination_compat(dst, buffer.clone(), ctx);
                            world.systems.set_number(39, 0);
                            fiber.wait = FiberWait::Ready;
                        } else if changed {
                            let _ = world.write_122_destination_compat(dst, buffer.clone(), ctx);
                        }
                    }
                }
                FiberWait::Ready | FiberWait::Done | FiberWait::Fault(_) => {}
            }
        }
        Ok((message_dismissed, cancel_consumed_by_message))
    }

    #[allow(clippy::too_many_arguments)]
    fn step_fiber(
        &mut self,
        fiber_idx: usize,
        library: &ProgramLibrary,
        world: &mut WorldState,
        input: &InputState,
        latched_simulated: u8,
        latched_simulated_keys: [u64; 4],
        suppress_cancel_poll: bool,
        subs: &mut VmSubsystems<'_>,
        report: &mut TickReport,
    ) -> Result<(), VmError> {
        let mut tick_policy = self.input_policy;
        tick_policy.simulated_buttons = latched_simulated;
        tick_policy.simulated_keys = latched_simulated_keys;
        let Some(frame) = self.fibers[fiber_idx].stack.last() else {
            self.fibers[fiber_idx].wait = FiberWait::Done;
            return Ok(());
        };
        let prog_id = frame.program.clone();
        let pc = frame.pc;
        let ctx = frame.ctx;

        let program = library
            .get(&prog_id)
            .ok_or_else(|| VmError::MissingProgram(prog_id.clone()))?;

        if pc >= program.commands.len() {
            return self.finish_current_frame(fiber_idx, world, subs.scene.as_deref_mut());
        }

        if let Some(err_msg) = program.index.structural_errors.get(&pc) {
            return self.handle_fault(
                fiber_idx,
                "STRUCTURAL_BLOCK_ERROR",
                err_msg.clone(),
                format!("{prog_id:?}@{pc}"),
                report,
            );
        }

        let cmd = &program.commands[pc];
        if cmd.opcode != 102 {
            self.fibers[fiber_idx].attached_message = None;
        }
        match cmd.opcode {
            // Static no-ops (0=blank, 99=checkpoint, 103=comment, 107=clear debug text,
            // 212=label, 499=branch end, 10001=editor folder comment)
            0 | 99 | 103 | 107 | 212 | 499 | 10001 => {
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 104: ForceStopChoice (`kalwud_372` `sub_9F10F0` / `0x962deb`, #32) — immediately
            // dismisses any active `102` choice window, taking its force-exit branch if configured.
            104 => {
                for fiber in &mut self.fibers {
                    if let FiberWait::Choice(choice) = &fiber.wait {
                        let target_pc = choice.force_exit_target.unwrap_or(choice.exit_pc);
                        if let Some(frame) = fiber.stack.last_mut() {
                            frame.pc = target_pc;
                        }
                        fiber.attached_message = None;
                        fiber.wait = FiberWait::Ready;
                    }
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 105: ForceStopMessage — immediately dismisses any active `101` message window
            // and force-exits any active `102` choice window (jumping to `402 [102]` when present).
            105 => {
                for fiber in &mut self.fibers {
                    fiber.attached_message = None;
                    match &fiber.wait {
                        FiberWait::Message(_) => {
                            fiber.wait = FiberWait::Ready;
                        }
                        FiberWait::Choice(choice) => {
                            let target_pc = choice.force_exit_target.unwrap_or(choice.exit_pc);
                            if let Some(frame) = fiber.stack.last_mut() {
                                frame.pc = target_pc;
                            }
                            fiber.wait = FiberWait::Ready;
                        }
                        _ => {}
                    }
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // Branch case markers: falling into a sibling marker exits the enclosing block
            401 | 402 | 420 | 421 => {
                let exit = program
                    .index
                    .marker_exit
                    .get(&pc)
                    .copied()
                    .unwrap_or(pc + 1);
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = exit;
            }
            // 101: Built-in Message window state machine
            101 => {
                let raw = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                let expanded_raw = world.expand_text(raw, ctx)?;
                // Leading `@<N>\n` sets Sys[0] (face/window ID) and strips the prefix from display.
                // Absence of `@<N>` preserves the current Sys[0] value across subsequent dialogue lines.
                let (face_id, body_text) = parse_message_face_prefix(&expanded_raw);
                if let Some(id) = face_id {
                    world.systems.set_number(0, id);
                }
                // Official WOLF `SysS[26]` (auto-prepend) & `SysS[27]` (auto-append) wrappers for `101`.
                let prepend_raw = world.systems.string(26).to_owned();
                let append_raw = world.systems.string(27).to_owned();
                let display_text = if prepend_raw.is_empty() && append_raw.is_empty() {
                    body_text.to_owned()
                } else {
                    let prefix = if prepend_raw.is_empty() {
                        String::new()
                    } else {
                        world.expand_text(&prepend_raw, ctx)?
                    };
                    let suffix = if append_raw.is_empty() {
                        String::new()
                    } else {
                        world.expand_text(&append_raw, ctx)?
                    };
                    let mut combined =
                        String::with_capacity(prefix.len() + body_text.len() + suffix.len());
                    combined.push_str(&prefix);
                    combined.push_str(body_text);
                    combined.push_str(&suffix);
                    combined
                };
                let _ = world.systems.set_string(25, display_text.clone());
                // GamePro.exe `0x959f14` / `0x9f64e7` / `0x97578d`:
                // - Sys[9] is built-in `101` message reveal speed (Sys[11] is `150` text pictures only).
                // - Sys[10] is opening/leading wait frames before reveal/confirm; GamePro's end-of-frame
                //   message updater consumes 1 tick on the opening frame itself (`saturating_sub(1)`).
                let rate = world.systems.number(9);
                let opening_wait = (world.systems.number(10).max(0) as u32).saturating_sub(1);
                let eff_input = apply_system_button_bindings(input, world, tick_policy);
                let (_, _, confirm, cancel) = extract_ui_inputs(&eff_input, tick_policy);
                let mouse_left_down = world.systems.number(73) == 1
                    && !input.blocked
                    && tick_policy.mouse_enabled
                    && (input.pointer.buttons & 0x01) != 0;
                let followed_by_choice = program
                    .commands
                    .get(pc + 1)
                    .is_some_and(|next| next.opcode == 102 && next.indent == cmd.indent);
                let mut msg = MessageState::new_with_wait(
                    raw.to_owned(),
                    display_text,
                    rate,
                    opening_wait,
                    confirm || cancel || mouse_left_down,
                )?;
                msg.followed_by_choice = followed_by_choice;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                if followed_by_choice && msg.is_fully_revealed() {
                    self.fibers[fiber_idx].attached_message = Some(Box::new(msg));
                    self.fibers[fiber_idx].wait = FiberWait::Ready;
                } else {
                    self.fibers[fiber_idx].attached_message = None;
                    self.fibers[fiber_idx].wait = FiberWait::Message(Box::new(msg));
                }
            }
            // 102: Built-in Choice state machine
            102 => {
                let exit_pc = program
                    .index
                    .block_end
                    .get(&pc)
                    .map_or(pc + 1, |&end| end + 1);
                let markers = program
                    .index
                    .block_markers
                    .get(&pc)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let flags = cmd.args.first().copied().unwrap_or(0);
                let count_nibble = (flags & 0x0F) as usize;
                let count = if count_nibble > 0 && count_nibble <= cmd.strings.len() {
                    count_nibble
                } else {
                    cmd.strings.len()
                };
                let case_markers: Vec<usize> = markers
                    .iter()
                    .copied()
                    .filter(|&m| program.commands[m].opcode == 401)
                    .collect();
                let hi_nibble = (flags >> 8) & 0x0F;
                let find_special_402 = |code: i32| -> Option<usize> {
                    markers
                        .iter()
                        .copied()
                        .find(|&m| {
                            program.commands[m].opcode == 402
                                && program.commands[m].args.first() == Some(&code)
                        })
                        .map(|m| m + 1)
                };
                let left_target = ((hi_nibble & 0x1) != 0)
                    .then(|| find_special_402(100))
                    .flatten();
                let right_target = ((hi_nibble & 0x2) != 0)
                    .then(|| find_special_402(101))
                    .flatten();
                let force_exit_target = ((hi_nibble & 0x4) != 0)
                    .then(|| find_special_402(102))
                    .flatten();
                // WOLF 2.x/3.x `102` branch markers may be numbered `1..=count` OR offset (e.g., `2..=count+1`).
                // Prefer exact `1..=count` matching when every option has a matching `args[0] == i + 1`;
                // otherwise bind `case_markers` positionally in order.
                let exact_one_based = (0..count).all(|i| {
                    case_markers
                        .iter()
                        .any(|&m| program.commands[m].args.first() == Some(&(i as i32 + 1)))
                });
                let mut raw_options = Vec::with_capacity(count);
                let mut raw_targets = Vec::with_capacity(count);
                for i in 0..count {
                    let raw_opt = cmd.strings.get(i).map(|s| s.as_str()).unwrap_or("");
                    raw_options.push(world.expand_text(raw_opt, ctx)?);
                    let target = if exact_one_based {
                        case_markers
                            .iter()
                            .copied()
                            .find(|&m| program.commands[m].args.first() == Some(&(i as i32 + 1)))
                            .map_or(exit_pc, |m| m + 1)
                    } else {
                        case_markers.get(i).copied().map_or(exit_pc, |m| m + 1)
                    };
                    raw_targets.push(target);
                }
                // IDA `A_Long_Stroll.exe` `0x44fc8c..0x44fd83`: clear all 10 `SysS[40..=49]`
                // choice-string slots and populate `SysS[40 + i]` with each expanded choice option
                // so custom parallel choice renderers (e.g. `Circle` `CE#4`) read active options.
                for slot in 0..10usize {
                    let text = raw_options.get(slot).cloned().unwrap_or_default();
                    world.systems.set_string(40 + slot as i32, text)?;
                }
                let cancel_nibble = ((flags >> 4) & 0x0F) as usize;
                let cancel_marker = markers
                    .iter()
                    .copied()
                    .find(|&m| program.commands[m].opcode == 421)
                    .map(|m| m + 1);
                let any_non_empty = raw_options.iter().any(|opt| !opt.is_empty());
                let (options, targets, filtered) =
                    if any_non_empty && raw_options.iter().any(String::is_empty) {
                        // Native WOLF hides empty expanded choice options (e.g. absent Continue/DLC slots).
                        let mut opts = Vec::with_capacity(count);
                        let mut tgts = Vec::with_capacity(count);
                        for (opt, tgt) in raw_options.into_iter().zip(raw_targets.iter().copied()) {
                            if !opt.is_empty() {
                                opts.push(opt);
                                tgts.push(tgt);
                            }
                        }
                        (opts, tgts, true)
                    } else {
                        (raw_options, raw_targets.clone(), false)
                    };
                let cancel_mode = if cancel_nibble == 0 {
                    ChoiceCancelMode::Disallow
                } else if let Some(cancel_pc) = cancel_marker
                    && (cancel_nibble == 5 || cancel_nibble > count)
                {
                    ChoiceCancelMode::CancelBranch(cancel_pc)
                } else if (1..=count).contains(&cancel_nibble) {
                    if filtered {
                        // Preserve exact unfiltered cancel branch target even if that slot was hidden.
                        let pc_target = raw_targets
                            .get(cancel_nibble - 1)
                            .copied()
                            .unwrap_or(exit_pc);
                        ChoiceCancelMode::CancelBranch(pc_target)
                    } else {
                        ChoiceCancelMode::SelectOption(cancel_nibble - 1)
                    }
                } else if let Some(cancel_pc) = cancel_marker {
                    ChoiceCancelMode::CancelBranch(cancel_pc)
                } else {
                    ChoiceCancelMode::Disallow
                };

                let eff_input = apply_system_button_bindings(input, world, tick_policy);
                let (up, down, left, right, confirm, cancel) =
                    extract_ui_inputs_6(&eff_input, tick_policy);
                let sys73_mouse =
                    world.systems.number(73) == 1 && !input.blocked && tick_policy.mouse_enabled;
                let mouse_left_down = sys73_mouse && (input.pointer.buttons & 0x01) != 0;
                let mouse_right_down = sys73_mouse && (input.pointer.buttons & 0x02) != 0;
                // Official WOLF `Sys[7]` (`初期カーソル位置`): clamped to valid option range,
                // consumed one-shot and reset to `0`.
                let initial_cursor = if options.is_empty() {
                    0
                } else {
                    world.systems.number(7).clamp(0, (options.len() - 1) as i32) as usize
                };
                world.systems.set_number(7, 0);
                let attached_message = self.fibers[fiber_idx].attached_message.take();
                self.fibers[fiber_idx].wait = FiberWait::Choice(ChoiceState {
                    options,
                    targets,
                    cancel_mode,
                    exit_pc,
                    cursor: initial_cursor,
                    prev_up: up,
                    prev_down: down,
                    prev_confirm: confirm || mouse_left_down,
                    prev_cancel: cancel || mouse_right_down,
                    left_target,
                    right_target,
                    force_exit_target,
                    prev_left: left,
                    prev_right: right,
                    attached_message,
                });
            }
            // 106: Release-mode debug message (A0B3E0: ordinary messages return immediately;
            // special `<<...>>` commands degrade safely in Compat).
            106 => {
                let text = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                if text.starts_with("<<") {
                    self.handle_fault(
                        fiber_idx,
                        "DEBUG_SPECIAL_COMMAND",
                        format!("special 106 debug directive {text:?} ignored"),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    )?;
                } else {
                    self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                }
            }
            // 111: Numeric conditional branch
            111 => {
                let next_pc = self.eval_numeric_branch_111(cmd, pc, program, world, ctx, report)?;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = next_pc;
            }
            // 112: String conditional branch
            112 => {
                let next_pc = self.eval_string_branch_112(cmd, pc, program, world, ctx)?;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = next_pc;
            }
            // 121: Numeric compute (direct, indirect, ranged, binary + update + RNG + trig)
            121 => {
                self.exec_compute_121(cmd, world, subs.scene.as_deref_mut(), ctx)?;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 122: String operations, interactive keyboard/IME input (`source_mode == 3`),
            // virtual SaveStore/VFS file I/O & WOLF 3.5+ `0x40200` / `0x500` special queries.
            122 => {
                // Interactive keyboard/IME text input (`source_mode == 3`, WOLF 3.72 `sub_9EC500`, #37):
                // suspends the fiber with `Sys[39] = 1` until confirmed (`Sys[39] = 0`) or cancelled (`-1`).
                if cmd.args.len() >= 2 && ((cmd.args[1] as u32) & 0x0F) == 3 {
                    let flags = cmd.args[1] as u32;
                    let dst_raw = if (flags & 0x10) != 0 {
                        world.resolve_operand(cmd.args[0], ctx)?
                    } else {
                        cmd.args[0]
                    };
                    let max_chars = cmd
                        .args
                        .get(2)
                        .map(|&a| world.resolve_operand(a, ctx))
                        .transpose()?
                        .unwrap_or(16)
                        .clamp(4, 5000) as usize;
                    let prefill = (flags & 0x2000) != 0;
                    let can_cancel = (flags & 0x1000) != 0;
                    let original_text = world
                        .read_122_destination_text_public(dst_raw, ctx)
                        .unwrap_or_default();
                    let buffer: String = if prefill {
                        original_text.chars().take(max_chars).collect()
                    } else {
                        String::new()
                    };
                    let _ = world.write_122_destination_compat(dst_raw, buffer.clone(), ctx);
                    world.systems.set_number(39, 1);
                    self.pending_text_input_submission = None;
                    self.pending_typed_text.clear();
                    self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                    self.fibers[fiber_idx].wait = FiberWait::TextInput {
                        dst_raw,
                        original_text,
                        buffer,
                        max_chars,
                        can_cancel,
                    };
                    return Ok(());
                }
                let query_ctx = crate::world::SpecialQueryContext {
                    pictures: subs.pictures.as_deref(),
                    scene: subs.scene.as_deref_mut(),
                    save_read_cache: subs.save_read_cache.as_deref_mut(),
                };
                if let Err(err) = world.execute_string_command_with_context(
                    cmd,
                    ctx,
                    subs.save_store.as_deref_mut(),
                    subs.assets.as_deref_mut(),
                    query_ctx,
                ) {
                    if matches!(&err, WorldError::InvalidCommand { opcode: 122, .. })
                        && self.config.execution_mode == ExecutionMode::Compat
                    {
                        let msg = err.to_string();
                        if let Some(&dst_raw) = cmd.args.first() {
                            let fallback = if msg.contains("<<FIND_PATH_DIR") {
                                "<<NoPath>>".to_owned()
                            } else {
                                String::new()
                            };
                            let _ = world.write_122_destination_compat(dst_raw, fallback, ctx);
                        }
                        return self.handle_fault(
                            fiber_idx,
                            "UNSUPPORTED_122_QUERY",
                            msg,
                            format!("{prog_id:?}@{pc}"),
                            report,
                        );
                    }
                    return Err(err.into());
                }
                // File-write string ops (e.g. `0x600` SaveData write) may mutate SaveStore blobs.
                if cmd.args.get(1).is_some_and(|&f| (f & 0x0F00) == 0x0600)
                    && let Some(cache) = subs.save_read_cache.as_deref_mut()
                {
                    cache.clear();
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 123: Input query / wait
            123 => {
                if cmd.args.len() < 2 {
                    return self.handle_fault(
                        fiber_idx,
                        "INVALID_123",
                        "opcode 123 requires at least 2 args".into(),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                }
                let dst_raw = cmd.args[0];
                let flags = cmd.args[1];
                let key_filter = if (flags & 0x1000) != 0 && cmd.args.len() >= 3 {
                    world.resolve_operand(cmd.args[2], ctx)?
                } else {
                    0
                };
                let wait_mode = (flags & 0x80) != 0;
                self.polled_input_device_mask_this_tick |= match (flags >> 8) & 0x0F {
                    0 => 0x01, // Logical
                    1 => 0x02, // Keyboard
                    2 => 0x04, // Gamepad
                    3 => 0x08, // Mouse
                    _ => 0x01,
                };
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                if wait_mode {
                    // IDA runtime.rs:1572-1604: `123` wait-mode (`0x80`) always yields on the
                    // entering tick and polls on subsequent ticks with edge/repeat gating so
                    // `Loop { 123(wait); ... }` never spins within a single frame.
                    self.fibers[fiber_idx].wait = FiberWait::Input {
                        dst_raw,
                        flags,
                        key_filter,
                    };
                } else {
                    let eff_input = apply_system_button_bindings(input, world, tick_policy);
                    let eff_prev =
                        apply_system_button_bindings(&self.prev_input, world, tick_policy);
                    let (poll_input, poll_policy) = if suppress_cancel_poll {
                        let mut p = tick_policy;
                        p.simulated_buttons &= !0x02;
                        (mask_cancel_input(&eff_input, world), p)
                    } else {
                        (eff_input, tick_policy)
                    };
                    let holds = InputHoldCounts {
                        mouse: &self.mouse_hold_ticks,
                        keys: &self.key_hold_ticks,
                        pad: &self.pad_hold_ticks,
                        logical_btn: &self.logical_btn_hold_ticks,
                        logical_dir: &self.logical_dir_hold_ticks,
                    };
                    let value = sample_input_123_with_all_holds(
                        flags,
                        key_filter,
                        &poll_input,
                        &eff_prev,
                        poll_policy,
                        false,
                        world.systems.number(38),
                        holds,
                    );
                    let poll_mode = (flags >> 16) & 0x0F;
                    if matches!(poll_mode, 2 | 3) {
                        self.polled_123_edge_this_tick = true;
                        let (dev, mode_lbl) = crate::stuck::decode_op123_flags(flags);
                        self.record_stuck_event(
                            "op123_edge",
                            &prog_id,
                            pc,
                            format!(
                                "flags=0x{flags:x}({dev}/{mode_lbl}) val={value} ptr_btn_now=0x{:02x} ptr_btn_prev=0x{:02x} log_btn_now=0x{:02x} log_btn_prev=0x{:02x}",
                                poll_input.pointer.buttons,
                                eff_prev.pointer.buttons,
                                poll_input.logical.buttons,
                                eff_prev.logical.buttons,
                            ),
                        );
                    }
                    if let Some(addr) = decode_write_numeric_compat_logged(
                        dst_raw,
                        ctx,
                        self.config.execution_mode,
                        world,
                    )? {
                        write_numeric_with_scene(
                            world,
                            subs.scene.as_deref_mut(),
                            addr,
                            value,
                            ctx,
                        )?;
                    }
                }
            }
            // 124: Query multiplexer (Picture / Actor / Tile / Map / System)
            124 => {
                self.exec_query_124(
                    cmd, world, ctx, input, subs, fiber_idx, pc, &prog_id, report,
                )?;
                if matches!(self.fibers[fiber_idx].wait, FiberWait::Ready) {
                    self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                }
            }
            // 125: Simulate input (basic logical bits + `0x1000_0000` raw keyboard keycode)
            125 => {
                if let Some(&flags) = cmd.args.first() {
                    let arg1 = cmd
                        .args
                        .get(1)
                        .map(|&a| world.resolve_operand(a, ctx))
                        .transpose()?;
                    self.input_policy.simulate_with_arg(flags, arg1);
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 126: Input control policy (basic logical/player mask + `0x1000_0xxx` raw device/key enable/disable)
            126 => {
                if let Some(&flags) = cmd.args.first() {
                    let arg1 = cmd
                        .args
                        .get(1)
                        .map(|&a| world.resolve_operand(a, ctx))
                        .transpose()?;
                    self.input_policy.update_with_arg(flags, arg1);
                    self.record_stuck_event(
                        "op126_policy",
                        &prog_id,
                        pc,
                        format!(
                            "flags=0x{:x} arg1={arg1:?} -> log=0x{:02x} plr=0x{:02x} mouse={} pad={}",
                            flags as u32,
                            self.input_policy.logical_mask,
                            self.input_policy.player_mask,
                            u8::from(self.input_policy.mouse_enabled),
                            u8::from(self.input_policy.pad_enabled),
                        ),
                    );
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 130: Map transfer
            130 => {
                // Pre-check active transition before mutating scene on player transfers with mode 1/2
                // so same-map transfers never relocate the player prematurely while retrying `130`.
                if let Some(&raw_target) = cmd.args.first() {
                    let is_player_transfer = raw_target == -10_001
                        || (if raw_target < 0 {
                            raw_target
                        } else {
                            world.resolve_operand(raw_target, ctx)?
                        } == -1);
                    let flags = cmd.args.get(4).copied().unwrap_or(0);
                    let mode = (flags >> 4) & 0x0F;
                    if is_player_transfer
                        && matches!(mode, 1 | 2)
                        && subs
                            .pictures
                            .as_deref()
                            .is_some_and(PictureManager::transition_active)
                    {
                        self.fibers[fiber_idx].wait = FiberWait::Retry;
                        return Ok(());
                    }
                }
                let (transferred, departing_map_id) = if let Some(scene) = subs.scene.as_deref_mut()
                {
                    let prev_map_id = scene.map_id;
                    let req = scene.execute_transfer_command(cmd, world, ctx)?;
                    if let Some(ref transfer_req) = req
                        && let Some(pictures) = subs.pictures.as_deref_mut()
                    {
                        pictures.map_transition(transfer_req.transition)?;
                    }
                    if req.is_none() || req.as_ref().is_some_and(|r| r.map_id == prev_map_id) {
                        scene.sync_actor_props_to_world(world);
                    }
                    let departing = req
                        .as_ref()
                        .filter(|r| r.map_id != prev_map_id)
                        .map(|_| prev_map_id);
                    (req.is_some(), departing)
                } else {
                    (false, None)
                };
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                if let Some(old_map_id) = departing_map_id {
                    // Terminate departing-map parallel fibers immediately so they cannot run a
                    // post-transfer zombie pass on the same tick (e.g. redrawing title pictures
                    // deleted just before `130` in `LiEat`).
                    for f in &mut self.fibers {
                        if matches!(f.kind, FiberKind::ParallelMapEvent { map_id, .. } if map_id == old_map_id)
                        {
                            f.wait = FiberWait::Done;
                        }
                    }
                }
                if transferred {
                    // IDA `A18560`: yield once on an accepted Player transfer so
                    // `WolfEngine::commit_map_transfer` commits the new map before tail opcodes run.
                    self.fibers[fiber_idx].wait = FiberWait::Retry;
                    return Ok(());
                }
            }
            // 140: Sound command
            140 => {
                if let Some(audio) = subs.audio.as_deref_mut() {
                    audio.execute_command(cmd, world, ctx)?;
                    audio.sync_to_world(world);
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 141: ObsoleteVoice1x — clean no-op in WOLF 3.72 (`Game.exe` deprecation no-op)
            141 => {
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 150 / 151 / 160..=162 / 290: Pictures / Screen tone / Transitions
            150 | 151 | 160..=162 | 290 => {
                let mut transition_gated = false;
                if let Some(pictures) = subs.pictures.as_deref_mut() {
                    let outcome = match exec_picture_command(
                        cmd,
                        pictures,
                        subs.scene.as_deref_mut(),
                        world,
                        ctx,
                        subs.assets.as_deref_mut(),
                        subs.text_metrics.as_deref_mut(),
                    ) {
                        Ok(outcome) => outcome,
                        Err(VmError::Picture(PictureError::AssetLookup(msg))) => {
                            return self.handle_fault(
                                fiber_idx,
                                "MISSING_PICTURE_ASSET",
                                msg,
                                format!("{prog_id:?}@{pc}"),
                                report,
                            );
                        }
                        Err(err) => return Err(err),
                    };
                    if outcome == MediaOutcome::Retry {
                        self.fibers[fiber_idx].wait = FiberWait::Retry;
                        return Ok(());
                    }
                    if cmd.opcode == 162 && pictures.vm_blocked() {
                        transition_gated = true;
                    }
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                if transition_gated {
                    self.fibers[fiber_idx].wait = FiberWait::Retry;
                }
            }
            // 170: Infinite loop
            170 => {
                let frame = self.fibers[fiber_idx].stack.last_mut().unwrap();
                if frame.loops.len() >= self.config.max_loop_depth {
                    return Err(VmError::LoopDepthExceeded(self.config.max_loop_depth));
                }
                frame.loops.push(LoopFrame {
                    start_pc: pc,
                    remaining: 2_000_000_001,
                    entered_by_label: false,
                });
                frame.pc = pc + 1;
            }
            // 179: Counted loop
            179 => {
                let raw_count = cmd.args.first().copied().unwrap_or(0);
                let count = world.resolve_operand(raw_count, ctx)?;
                let exit_pc = program
                    .index
                    .block_end
                    .get(&pc)
                    .map_or(pc + 1, |&end| end + 1);
                let frame = self.fibers[fiber_idx].stack.last_mut().unwrap();
                if count <= 0 {
                    frame.pc = exit_pc;
                } else {
                    if frame.loops.len() >= self.config.max_loop_depth {
                        return Err(VmError::LoopDepthExceeded(self.config.max_loop_depth));
                    }
                    frame.loops.push(LoopFrame {
                        start_pc: pc,
                        remaining: i64::from(count),
                        entered_by_label: false,
                    });
                    frame.pc = pc + 1;
                }
            }
            // 498: Loop end
            498 => {
                let start_pc = program.index.loop_start.get(&pc).copied().unwrap_or(0);
                let frame = self.fibers[fiber_idx].stack.last_mut().unwrap();
                if let Some(pos) = frame.loops.iter().rposition(|l| l.start_pc == start_pc) {
                    frame.loops.truncate(pos + 1);
                    let top = frame.loops.last_mut().unwrap();
                    top.remaining -= 1;
                    if top.remaining > 0 {
                        frame.pc = start_pc + 1;
                    } else {
                        frame.loops.pop();
                        frame.pc = pc + 1;
                    }
                } else {
                    frame.pc = pc + 1;
                }
            }
            // 171: Break loop
            171 => {
                let start_pc = program.index.enclosing_loop[&pc];
                let exit_pc = program.index.block_end[&start_pc] + 1;
                let frame = self.fibers[fiber_idx].stack.last_mut().unwrap();
                if let Some(pos) = frame.loops.iter().rposition(|l| l.start_pc == start_pc) {
                    frame.loops.truncate(pos);
                }
                frame.pc = exit_pc;
            }
            // 176: Continue loop (jump to matching `498` so iteration decrements properly)
            176 => {
                let start_pc = program.index.enclosing_loop[&pc];
                let end_pc = program.index.block_end[&start_pc];
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = end_pc;
            }
            // 172: Return from current event/common call
            172 => {
                self.finish_current_frame(fiber_idx, world, subs.scene.as_deref_mut())?;
            }
            // 173: Erase map event (`args = [target_ev, delay_frames]`, `-2` = ThisEvent, `>= 0` = explicit/var event ID)
            173 => {
                let raw_target = cmd.args.first().copied().unwrap_or(-2);
                let resolved_target = if raw_target < 0 {
                    raw_target
                } else {
                    world.resolve_operand(raw_target, ctx)?
                };
                let delay_frames = cmd
                    .args
                    .get(1)
                    .map(|&a| world.resolve_operand(a, ctx))
                    .transpose()?
                    .unwrap_or(0)
                    .max(0);
                let mut erased_target: Option<(u32, u32)> = None;
                if let Some(scene) = subs.scene.as_deref_mut() {
                    let target_ev = if resolved_target == -2 {
                        // Guard against trailing `173 [-2, 0]` after a `130` map transfer inside a callee:
                        // only erase `this event` if the active scene is still the event's owning map.
                        if ctx.map_id == Some(scene.map_id) {
                            ctx.event_id
                        } else {
                            None
                        }
                    } else if resolved_target >= 0 {
                        Some(resolved_target as u32)
                    } else {
                        // Skip player (`-1`) or other negative non-event sentinels.
                        None
                    };
                    if let Some(ev_id) = target_ev {
                        match scene.schedule_erase_event(ev_id, delay_frames) {
                            Ok(true) => {
                                erased_target = Some((scene.map_id, ev_id));
                            }
                            Ok(false) => {
                                // Scheduled for future tick; parallel fiber cancels when countdown expires.
                            }
                            Err(SceneError::UnknownActor(_)) => {
                                return self.handle_fault(
                                    fiber_idx,
                                    "UNKNOWN_ERASE_EVENT",
                                    format!(
                                        "173 erase target event {ev_id} does not exist on map {}",
                                        scene.map_id
                                    ),
                                    format!("{prog_id:?}@{pc}"),
                                    report,
                                );
                            }
                            Err(err) => return Err(VmError::Scene(err)),
                        }
                    }
                }
                if let Some((map_id, ev_id)) = erased_target {
                    self.cancel_parallel_map_event_except(map_id, ev_id, Some(fiber_idx));
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 174: Return to Title
            174 => {
                self.record_stuck_event(
                    "op174_return_to_title",
                    &prog_id,
                    pc,
                    "ReturnToTitle requested".into(),
                );
                self.return_to_title_requested = true;
                self.fibers[fiber_idx].wait = FiberWait::Done;
            }
            // 175: Exit game / shutdown request
            175 => {
                self.exit_requested = true;
                self.fibers[fiber_idx].wait = FiberWait::Done;
            }
            // 177: StopNonPic (pause non-picture map/character scene movement & rendering updates)
            177 => {
                self.non_pic_paused = true;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 178: ResumeNonPic
            178 => {
                self.non_pic_paused = false;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 180: Wait ticks
            180 => {
                let raw_ticks = cmd.args.first().copied().unwrap_or(0);
                let ticks = world.resolve_operand_mut(raw_ticks, ctx)?;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                if ticks > 0 {
                    self.fibers[fiber_idx].wait = FiberWait::Ticks(ticks);
                }
            }
            // 201: Set move route (IDA `native_scene.rs:554-576`: step immediately + honor wait bit `flags & 4`)
            201 => {
                let mut wait_route = false;
                if let Some(scene) = subs.scene.as_deref_mut() {
                    let (_actor_id, effects, should_wait) =
                        scene.execute_route_command(cmd, world, ctx)?;
                    for eff in effects {
                        if let crate::scene::SceneEffect::PlayRouteSe(se_row) = eff
                            && let Some(audio) = subs.audio.as_deref_mut()
                            && let Err(err) = audio.play_route_se(world, se_row)
                            && self.config.execution_mode == ExecutionMode::Strict
                        {
                            return Err(VmError::Audio(err));
                        }
                    }
                    wait_route = should_wait;
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                if wait_route {
                    self.fibers[fiber_idx].wait = FiberWait::MoveRoute;
                }
            }
            // 202: Wait for move route
            202 => {
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                let done = subs
                    .scene
                    .as_deref_mut()
                    .is_none_or(MapScene::wait_for_move_complete);
                if !done {
                    self.fibers[fiber_idx].wait = FiberWait::MoveRoute;
                }
            }
            // 210 / 300: Synchronous common-event or map-event-page call (`イベントの挿入`)
            210 | 300 => match self.exec_common_call(
                fiber_idx,
                pc,
                cmd,
                library,
                world,
                ctx,
                subs.scene.as_deref(),
            ) {
                Ok(()) => {}
                Err(VmError::MissingCommonEvent(target)) => {
                    return self.handle_fault(
                        fiber_idx,
                        "MISSING_COMMON_EVENT",
                        format!("{} target common event {target:?} not found", cmd.opcode),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                }
                Err(VmError::MissingProgram(ProgramId::Common(id))) => {
                    return self.handle_fault(
                        fiber_idx,
                        "MISSING_COMMON_EVENT",
                        format!("{} target common event {id} program not loaded", cmd.opcode),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                }
                Err(VmError::MissingProgram(ProgramId::MapPage {
                    map_id,
                    event_id,
                    page_index,
                })) => {
                    return self.handle_fault(
                        fiber_idx,
                        "MISSING_MAP_EVENT_PAGE",
                        format!(
                            "{} target map {map_id} event {event_id} page {page_index} not found",
                            cmd.opcode
                        ),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                }
                Err(err) => return Err(err),
            },
            // 211: Reserve common event or map event
            211 => {
                let raw_target = cmd.args.first().copied().unwrap_or(0);
                let target = world.resolve_operand(raw_target, ctx)?;
                if target >= 600_000 {
                    if let Some(cur_common) = ctx.common_event {
                        let rel = i64::from(cur_common) + i64::from(target) - 600_100;
                        if rel >= 0 {
                            self.reserved_commons.push_back(rel as u32);
                        }
                    }
                } else if target >= 500_000 {
                    self.reserved_commons.push_back((target - 500_000) as u32);
                } else if target >= 0 {
                    self.reserved_map_events.push_back(target as u32);
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 213: Jump to label (static O(1) or runtime variable-expanded ascending scan per A1E230)
            213 => {
                let raw_target = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                let target_name = world.expand_text(raw_target, ctx)?;
                let target_pc = if !program.index.has_dynamic_labels {
                    program.index.static_labels.get(&target_name).copied()
                } else {
                    let mut matched = None;
                    for &label_pc in &program.index.all_labels {
                        let candidate_raw = program.commands[label_pc]
                            .strings
                            .first()
                            .map(|s| s.as_str())
                            .unwrap_or("");
                        let candidate = world.expand_text(candidate_raw, ctx)?;
                        if candidate == target_name {
                            matched = Some(label_pc);
                            break;
                        }
                    }
                    matched
                };
                let Some(dest_pc) = target_pc else {
                    return self.handle_fault(
                        fiber_idx,
                        "UNRESOLVED_LABEL",
                        format!("label {target_name:?} not found in {prog_id:?}"),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                };
                // Rebuild loop stack across cross-loop label jumps
                let src_loops = program.index.enclosing_loops(pc);
                let dst_loops = program.index.enclosing_loops(dest_pc);
                let frame = self.fibers[fiber_idx].stack.last_mut().unwrap();
                if src_loops != dst_loops {
                    let existing: BTreeMap<usize, LoopFrame> =
                        frame.loops.iter().map(|l| (l.start_pc, *l)).collect();
                    let mut rebuilt = Vec::with_capacity(dst_loops.len());
                    for (start, op) in dst_loops {
                        if let Some(prev) = existing.get(&start) {
                            rebuilt.push(*prev);
                        } else {
                            rebuilt.push(LoopFrame {
                                start_pc: start,
                                remaining: if op == 170 { 2_000_000_000 } else { 0 },
                                entered_by_label: true,
                            });
                        }
                    }
                    frame.loops = rebuilt;
                }
                frame.pc = dest_pc + 1;
            }
            // 220: Save / Load engine snapshot (yields immediately for atomic engine commit)
            220 => {
                let req = parse_save_command_220(cmd, world, ctx)?;
                // Advance PC before yielding: for Save, restored snapshots resume after 220;
                // for Load, a successful restore overwrites `self` while a missing slot continues
                // cleanly past 220 instead of re-executing forever.
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                self.pending_save_request = Some(req);
                self.fibers[fiber_idx].wait = FiberWait::Retry;
            }
            // 221: Read variable/string from a saved slot
            221 => {
                if let Some(warning) = execute_read_save_var_221_with_assets(
                    cmd,
                    world,
                    ctx,
                    subs.save_store.as_deref(),
                    subs.assets.as_deref_mut(),
                    subs.game_identity,
                    subs.save_read_cache.as_deref_mut(),
                )? {
                    push_diagnostic_dedup(
                        &mut report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "SAVE_221_EMPTY_TARGET",
                            warning,
                            Some(format!("{prog_id:?}@{pc}")),
                        ),
                    );
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 222: Write variable/string directly into a saved slot (auto-creates absent slots)
            222 => {
                match execute_write_save_var_222_with_assets(
                    cmd,
                    world,
                    ctx,
                    subs.save_store.as_deref_mut(),
                    subs.assets.as_deref_mut(),
                    subs.game_identity,
                    subs.save_read_cache.as_deref_mut(),
                ) {
                    Ok(()) => {}
                    Err(SaveError::MissingOrForeignSlot(slot_path)) => {
                        // Absent slots are auto-created above; foreign-game or corrupt slots
                        // remain protected as non-fatal warnings.
                        push_diagnostic_dedup(
                            &mut report.diagnostics,
                            Diagnostic::new(
                                DiagnosticSeverity::Warning,
                                "SAVE_SLOT_MISSING",
                                format!("222 skipped foreign or corrupt save slot {slot_path}"),
                                Some(format!("{prog_id:?}@{pc}")),
                            ),
                        );
                    }
                    Err(other) => return Err(other.into()),
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 230 / 231: Allow / disallow player movement during foreground events
            230 => {
                self.allow_move_during_event = true;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            231 => {
                self.allow_move_during_event = false;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 240: Chip passability override
            240 => {
                if let Some(scene) = subs.scene.as_deref_mut() {
                    scene.execute_chip_override_command(cmd, world, ctx)?;
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 241: ChipSet tileset change
            241 => {
                if let Some(scene) = subs.scene.as_deref_mut() {
                    scene.execute_tileset_change_command(cmd, world, ctx)?;
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 242: Map tile replacement + autotile seams
            242 => {
                if let Some(scene) = subs.scene.as_deref_mut() {
                    scene.execute_tile_replace_command(cmd, world, ctx)?;
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 250: Database read / write / reset
            250 => {
                let outcome = world.execute_database_command_with_outcome(cmd, ctx)?;
                if let Some((code, warning)) = outcome.warning {
                    push_diagnostic_dedup(
                        &mut report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            code,
                            warning,
                            Some(format!("{prog_id:?}@{pc}")),
                        ),
                    );
                }
                if let Some((actor_slot, field, value)) = outcome.actor_write {
                    write_numeric_with_scene(
                        world,
                        subs.scene.as_deref_mut(),
                        VarAddress::ActorProp { actor_slot, field },
                        value,
                        ctx,
                    )?;
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 251: CSV Import (`flags & 0x1000 == 0`) / Export (`flags & 0x1000 != 0`)
            251 => {
                let ok = world.execute_database_csv_251(
                    cmd,
                    ctx,
                    subs.assets.as_deref_mut(),
                    subs.save_store.as_deref_mut(),
                )?;
                if cmd.args.first().is_some_and(|&f| (f & 0x1000) != 0)
                    && let Some(cache) = subs.save_read_cache.as_deref_mut()
                {
                    cache.clear();
                }
                if !ok {
                    push_diagnostic_dedup(
                        &mut report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "IMPORT_DATABASE_MISSING_CSV",
                            "251 CSV import target not found in VFS or SaveStore; skipped",
                            Some(format!("{prog_id:?}@{pc}")),
                        ),
                    );
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 252: Mutable DB (CDB) row operations (Insert / Delete / Copy / Sort)
            252 => {
                let outcome = world.execute_database_row_op_252(cmd, ctx)?;
                if let Some((code, warning)) = outcome.warning {
                    push_diagnostic_dedup(
                        &mut report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            code,
                            warning,
                            Some(format!("{prog_id:?}@{pc}")),
                        ),
                    );
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 255: WOLF 3.x Dynamic 2D XY Array (`XY配列`)
            255 => {
                let outcome = world.execute_xy_array_255(cmd, ctx)?;
                if let Some((actor_slot, field, value)) = outcome.actor_write {
                    write_numeric_with_scene(
                        world,
                        subs.scene.as_deref_mut(),
                        VarAddress::ActorProp { actor_slot, field },
                        value,
                        ctx,
                    )?;
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 256: WOLF 3.5+ XY Array CSV Import / Export (`kalwud_372` `sub_A0ECC0`)
            256 => {
                let _ = world.execute_xy_array_csv_256(
                    cmd,
                    ctx,
                    subs.save_store.as_deref_mut(),
                    subs.assets.as_deref_mut(),
                )?;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 257: WOLF 3.5+ XY Array Row/Column Insert / Delete / Copy / Sort (`loc_A0F5A0`, #42)
            257 => {
                let _ = world.execute_xy_array_row_op_257(cmd, ctx)?;
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 270: Party graphic slots 1..=6 (IDA A2A570)
            270 => {
                if let Some(scene) = subs.scene.as_deref_mut() {
                    let prev_graphics: [String; 6] = std::array::from_fn(|idx| {
                        let actor_id = -2 - (idx as i32);
                        scene
                            .actor(actor_id)
                            .map(|a| a.graphic.clone())
                            .unwrap_or_default()
                    });
                    let flags = cmd.args.first().copied().unwrap_or(0) as u32;
                    let mode = flags & 0x0F;
                    let target_slot = if matches!(mode, 0..=2) {
                        cmd.args
                            .get(1)
                            .and_then(|&raw| world.resolve_operand(raw, ctx).ok())
                    } else {
                        None
                    };
                    scene.execute_party_command(cmd, world, ctx)?;
                    // IDA `sub_9DB510` / §4.5.2: clear character overlay layers on mutated/shifted party slots.
                    match mode {
                        0 | 2 => {
                            if let Some(slot) = target_slot.filter(|s| (1..=6).contains(s)) {
                                scene.clear_actor_overlays(-(slot + 1));
                            }
                        }
                        1 => {
                            if let Some(slot) = target_slot.filter(|s| (1..=6).contains(s)) {
                                for s in slot..=6 {
                                    scene.clear_actor_overlays(-(s + 1));
                                }
                            }
                        }
                        3 => {
                            for s in 1..=6i32 {
                                let actor_id = -(s + 1);
                                let now_g = scene
                                    .actor(actor_id)
                                    .map(|a| a.graphic.as_str())
                                    .unwrap_or("");
                                if now_g != prev_graphics[(s - 1) as usize] {
                                    scene.clear_actor_overlays(actor_id);
                                }
                            }
                        }
                        4 => match flags & 0xF0 {
                            0x00 => {
                                for s in 1..=6i32 {
                                    let actor_id = -(s + 1);
                                    let now_g = scene
                                        .actor(actor_id)
                                        .map(|a| a.graphic.as_str())
                                        .unwrap_or("");
                                    if now_g != prev_graphics[(s - 1) as usize] {
                                        scene.clear_actor_overlays(actor_id);
                                    }
                                }
                            }
                            0x10 | 0x80 => {
                                for s in 1..=6i32 {
                                    scene.clear_actor_overlays(-(s + 1));
                                }
                            }
                            _ => {}
                        },
                        5 => {
                            for s in 1..=6i32 {
                                scene.clear_actor_overlays(-(s + 1));
                            }
                        }
                        _ => {}
                    }
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 280: MapEffect (screen shake)
            280 => {
                if let Some(scene) = subs.scene.as_deref_mut() {
                    scene.execute_map_effect_command(cmd, world, ctx)?;
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
            }
            // 281: Camera lock / scroll (flags & 0x100 waits for active scroll completion)
            281 => {
                let mut wait_scroll = false;
                if let Some(scene) = subs.scene.as_deref_mut() {
                    scene.execute_camera_command(cmd, world, ctx)?;
                    if let Some(pics) = subs.pictures.as_deref_mut() {
                        pics.set_camera_offset(scene.camera.position);
                    }
                    let flags = cmd
                        .args
                        .first()
                        .map(|&a| world.resolve_operand(a, ctx))
                        .transpose()?
                        .unwrap_or(0) as u32;
                    if (flags & 0x100) != 0 && scene.is_camera_scrolling() {
                        wait_scroll = true;
                    }
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                if wait_scroll {
                    self.fibers[fiber_idx].wait = FiberWait::CameraScroll;
                }
            }
            // 260: Download File (offline browser runtime has no raw WinINet HTTP download).
            // Native WOLF (`Game.exe` `sub_4BDDA0` / `sub_4BCFF0`): `Sys[48]` (`9_000_048`) holds
            // download status (`0` = in progress, `1` = complete, `-1` = failed), while `Sys[43]`
            // and `Sys[44]` track downloaded/total bytes. Writing `-1` / `0` / `0` immediately
            // lets offline callers exit `Sys[48] == 0` wait loops on tick 1 instead of hanging
            // until a multi-second timeout.
            260 => {
                world.systems.set_number(48, -1);
                world.systems.set_number(43, 0);
                world.systems.set_number(44, 0);
                self.handle_fault(
                    fiber_idx,
                    "OPTIONAL_EXTERNAL_OPCODE",
                    "optional external/extension opcode 260 skipped (offline fast-fail: Sys[48]=-1)"
                        .to_owned(),
                    format!("{prog_id:?}@{pc}"),
                    report,
                )?;
            }
            // Optional external / Pro / system-menu extension opcodes
            4 | 1000 | 1001 | 1002 => {
                self.handle_fault(
                    fiber_idx,
                    "OPTIONAL_EXTERNAL_OPCODE",
                    format!("optional external/extension opcode {} skipped", cmd.opcode),
                    format!("{prog_id:?}@{pc}"),
                    report,
                )?;
            }
            // Unrecognized opcode: Strict faults, Compat records warning Diagnostic and skips
            other => {
                self.handle_fault(
                    fiber_idx,
                    "UNSUPPORTED_OPCODE",
                    format!("unsupported WOLF opcode {other}"),
                    format!("{prog_id:?}@{pc}"),
                    report,
                )?;
            }
        }

        Ok(())
    }

    fn finish_current_frame(
        &mut self,
        fiber_idx: usize,
        world: &mut WorldState,
        scene: Option<&mut MapScene>,
    ) -> Result<(), VmError> {
        let Some(popped) = self.fibers[fiber_idx].stack.pop() else {
            self.fibers[fiber_idx].wait = FiberWait::Done;
            return Ok(());
        };
        if let (Some(dst_raw), Some(ret_var)) = (popped.output_dst, popped.return_var)
            && dst_raw != 0
            && ret_var >= 0
            && let Some(caller) = self.fibers[fiber_idx].stack.last()
        {
            let caller_ctx = caller.ctx;
            // Native `CommonTail.return_var` stores a `0..=99` cself slot index (`-1` = none;
            // `5..=9` = string `cself[5..=9]`, others = numeric `cself[slot]`). Also accept
            // full encoded addresses (`>= 1_000_000`) when supplied directly.
            let encoded_ret = if (0..=99).contains(&ret_var) {
                1_600_000 + ret_var
            } else {
                ret_var
            };
            if let Ok(ret_str_addr) = decode_string_address(encoded_ret, popped.ctx.common_event) {
                let text = world.read_string_with_ctx(ret_str_addr, popped.ctx)?;
                if let Some(db_dst) = DatabaseAddress::decode(dst_raw) {
                    let target = match world.databases.value_before_mutable_write(db_dst)? {
                        DatabaseValue::Text(_) => DatabaseValue::Text(text),
                        DatabaseValue::Number(_) => {
                            DatabaseValue::Number(WolfInteger::parse_native_integer(&text)?)
                        }
                    };
                    world.databases.write_mutable(db_dst, target)?;
                } else {
                    match decode_string_address(dst_raw, caller_ctx.common_event) {
                        Ok(dst_str_addr) => {
                            world.write_string_with_ctx(dst_str_addr, text, caller_ctx)?
                        }
                        Err(ArithmeticError::MissingCommonContext(_))
                            if self.config.execution_mode == ExecutionMode::Compat => {}
                        Err(_) => {
                            if let Some(dst_num) = decode_write_numeric_compat_logged(
                                dst_raw,
                                caller_ctx,
                                self.config.execution_mode,
                                world,
                            )? {
                                let parsed = WolfInteger::parse_native_integer(&text)?;
                                write_numeric_with_scene(
                                    world, scene, dst_num, parsed, caller_ctx,
                                )?;
                            }
                        }
                    }
                }
            } else {
                let val = world.resolve_operand(encoded_ret, popped.ctx)?;
                match decode_string_address(dst_raw, caller_ctx.common_event) {
                    Ok(dst_str_addr) => {
                        world.write_string_with_ctx(dst_str_addr, val.to_string(), caller_ctx)?
                    }
                    Err(ArithmeticError::MissingCommonContext(_))
                        if self.config.execution_mode == ExecutionMode::Compat => {}
                    Err(_) => {
                        if let Some(dst_num) = decode_write_numeric_compat_logged(
                            dst_raw,
                            caller_ctx,
                            self.config.execution_mode,
                            world,
                        )? {
                            write_numeric_with_scene(world, scene, dst_num, val, caller_ctx)?;
                        }
                    }
                }
            }
        }
        if self.fibers[fiber_idx].stack.is_empty() {
            self.fibers[fiber_idx].wait = FiberWait::Done;
        }
        Ok(())
    }

    fn handle_fault(
        &mut self,
        fiber_idx: usize,
        code: &str,
        message: String,
        source_context: String,
        report: &mut TickReport,
    ) -> Result<(), VmError> {
        match self.config.execution_mode {
            ExecutionMode::Strict => {
                push_diagnostic_dedup(
                    &mut report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Error,
                        code,
                        message.clone(),
                        Some(source_context.clone()),
                    ),
                );
                self.fibers[fiber_idx].wait = FiberWait::Fault(message.clone());
                Err(VmError::StrictFault {
                    code: code.to_owned(),
                    message,
                    source_context: Some(source_context),
                })
            }
            ExecutionMode::Compat => {
                push_diagnostic_dedup(
                    &mut report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        code,
                        message,
                        Some(source_context),
                    ),
                );
                if let Some(frame) = self.fibers[fiber_idx].stack.last_mut() {
                    frame.pc += 1;
                }
                Ok(())
            }
        }
    }

    fn eval_numeric_branch_111(
        &self,
        cmd: &RawCommand,
        pc: usize,
        program: &Program,
        world: &WorldState,
        ctx: VarContext,
        report: &mut TickReport,
    ) -> Result<usize, VmError> {
        let count = (cmd.args.first().copied().unwrap_or(0) & 15) as usize;
        let exit_pc = program
            .index
            .block_end
            .get(&pc)
            .map_or(pc + 1, |&end| end + 1);
        let markers = program
            .index
            .block_markers
            .get(&pc)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if !(1..=4).contains(&count) {
            return Err(VmError::StrictFault {
                code: "INVALID_111".into(),
                message: format!(
                    "invalid 111 condition count {count} / args {}",
                    cmd.args.len()
                ),
                source_context: Some(format!("{:?}@{pc}", program.id)),
            });
        }
        let effective_count = if cmd.args.len() < 1 + count * 3 {
            let available = cmd.args.len().saturating_sub(1) / 3;
            if self.config.execution_mode == ExecutionMode::Compat && available >= 1 {
                push_diagnostic_dedup(
                    &mut report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "SHORT_111_CLAUSES",
                        format!(
                            "111 declares {count} clauses but only {available} fit in {} args; evaluating available clauses",
                            cmd.args.len()
                        ),
                        Some(format!("{:?}@{pc}", program.id)),
                    ),
                );
                available
            } else {
                return Err(VmError::StrictFault {
                    code: "INVALID_111".into(),
                    message: format!(
                        "invalid 111 condition count {count} / args {}",
                        cmd.args.len()
                    ),
                    source_context: Some(format!("{:?}@{pc}", program.id)),
                });
            }
        } else {
            count
        };
        for n in 0..effective_count {
            let raw_lhs = cmd.args[1 + n * 3];
            let raw_rhs = cmd.args[2 + n * 3];
            let flags = cmd.args[3 + n * 3];
            if self.config.execution_mode == ExecutionMode::Compat
                && is_unmapped_numeric_address(raw_lhs)
            {
                let bank = raw_lhs / 1_000_000;
                push_diagnostic_dedup(
                    &mut report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "UNMAPPED_NUMERIC_ADDRESS",
                        format!(
                            "unmapped WOLF numeric address bank {bank}M (read) ignored in compat mode"
                        ),
                        None,
                    ),
                );
            }
            let lhs = world.resolve_operand(raw_lhs, ctx)?;
            let rhs = if (flags & 0x10) != 0 {
                raw_rhs
            } else {
                if self.config.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(raw_rhs)
                {
                    let bank = raw_rhs / 1_000_000;
                    push_diagnostic_dedup(
                        &mut report.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "UNMAPPED_NUMERIC_ADDRESS",
                            format!(
                                "unmapped WOLF numeric address bank {bank}M (read) ignored in compat mode"
                            ),
                            None,
                        ),
                    );
                }
                world.resolve_operand(raw_rhs, ctx)?
            };
            let matched = match flags & 15 {
                0 => lhs > rhs,
                1 => lhs >= rhs,
                2 => lhs == rhs,
                3 => lhs <= rhs,
                4 => lhs < rhs,
                5 => lhs != rhs,
                6 => (lhs & rhs) == rhs,
                _ => false,
            };
            if matched {
                let target = markers
                    .iter()
                    .copied()
                    .find(|&m| {
                        program.commands[m].opcode == 401
                            && program.commands[m].args.first() == Some(&(n as i32 + 1))
                    })
                    .map_or(exit_pc, |m| m + 1);
                return Ok(target);
            }
        }
        let default_target = markers
            .iter()
            .copied()
            .find(|&m| program.commands[m].opcode == 420)
            .map_or(exit_pc, |m| m + 1);
        Ok(default_target)
    }

    fn eval_string_branch_112(
        &self,
        cmd: &RawCommand,
        pc: usize,
        program: &Program,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<usize, VmError> {
        let count = (cmd.args.first().copied().unwrap_or(0) & 15) as usize;
        let exit_pc = program
            .index
            .block_end
            .get(&pc)
            .map_or(pc + 1, |&end| end + 1);
        let markers = program
            .index
            .block_markers
            .get(&pc)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if !(1..=4).contains(&count) || cmd.args.len() < 1 + count {
            return Err(VmError::StrictFault {
                code: "INVALID_112".into(),
                message: format!(
                    "invalid 112 condition count {count} / args {}",
                    cmd.args.len()
                ),
                source_context: Some(format!("{:?}@{pc}", program.id)),
            });
        }
        for n in 0..count {
            let packed = cmd.args[1 + n] as u32;
            let op = packed >> 28;
            let rhs_mode = (packed >> 24) & 15;
            let lhs_raw = (packed & 0x00FF_FFFF) as i32;
            // Native GamePro `0x9f8750..0x9f9637`:
            // - LHS is a 24-bit variable address read via `VarBank::GetString` (`0x9d0870`)
            //   WITHOUT re-expanding (string vars are already expanded on `122` mode 0 / `250` read).
            // - RHS (`rhs_mode == 0` literal or `rhs_mode == 1` full 32-bit address including
            //   `UserDB` `1_0xx`, `CDataBase` `1_1xx`, `SysDB` `1_3xx` via `0x9d0870`) ALWAYS
            //   passes through `expand_text` (`0x949060` at `0x9f8e00` & `0x9f8fba`, matching
            //   `wolf-rs` `native_values.rs:914` `A0D541..54D` and `A0D73D..753`).
            let lhs = world.read_encoded_as_text(lhs_raw, ctx)?;
            let rhs_raw = match rhs_mode {
                0 => cmd
                    .strings
                    .get(n)
                    .map(|s| s.as_str())
                    .unwrap_or("")
                    .to_owned(),
                1 => {
                    let addr_raw =
                        *cmd.args
                            .get(1 + count + n)
                            .ok_or_else(|| VmError::StrictFault {
                                code: "INVALID_112".into(),
                                message: "missing 112 string RHS address".into(),
                                source_context: Some(format!("{:?}@{pc}", program.id)),
                            })?;
                    world.read_encoded_as_text(addr_raw, ctx)?
                }
                _ => {
                    return Err(VmError::StrictFault {
                        code: "INVALID_112".into(),
                        message: format!("unsupported 112 string RHS mode {rhs_mode}"),
                        source_context: Some(format!("{:?}@{pc}", program.id)),
                    });
                }
            };
            let rhs = world.expand_text(&rhs_raw, ctx)?;
            let matched = match op {
                0 => lhs == rhs,
                1 => lhs != rhs,
                2 => lhs.contains(&rhs),
                3 => lhs.starts_with(&rhs),
                4 => !lhs.contains(&rhs),
                5 => lhs.ends_with(&rhs),
                6 => crate::world::wolf_regex_search(&lhs, &rhs).is_some(),
                _ => false,
            };
            if matched {
                let target = markers
                    .iter()
                    .copied()
                    .find(|&m| {
                        program.commands[m].opcode == 401
                            && program.commands[m].args.first() == Some(&(n as i32 + 1))
                    })
                    .map_or(exit_pc, |m| m + 1);
                return Ok(target);
            }
        }
        let default_target = markers
            .iter()
            .copied()
            .find(|&m| program.commands[m].opcode == 420)
            .map_or(exit_pc, |m| m + 1);
        Ok(default_target)
    }

    fn exec_compute_121(
        &self,
        cmd: &RawCommand,
        world: &mut WorldState,
        mut scene: Option<&mut MapScene>,
        ctx: VarContext,
    ) -> Result<(), VmError> {
        if !matches!(cmd.args.len(), 4 | 5 | 7) {
            return Err(VmError::StrictFault {
                code: "INVALID_121".into(),
                message: format!("121 expected 4, 5, or 7 args, got {}", cmd.args.len()),
                source_context: None,
            });
        }
        let flags = cmd.args[3];
        let clamp_999999 = (flags & 0x01) != 0;
        let real_mode = (flags & 0x02) != 0;
        let literal_lhs = (flags & 0x04) != 0;
        let literal_rhs = (flags & 0x08) != 0;
        let indirect_dst = (flags & 0x10) != 0;
        let indirect_lhs = (flags & 0x20) != 0;
        let indirect_rhs = (flags & 0x40) != 0;
        let ranged = (flags & 0x10000) != 0 && cmd.args.len() <= 5;

        let update_code = (flags >> 8) & 15;
        let binary_code = (flags >> 12) & 15;
        let binary_op = match (update_code, binary_code) {
            (9, 15) => BinaryOp::Angle,
            (_, 0) => BinaryOp::Add,
            (_, 1) => BinaryOp::Sub,
            (_, 2) => BinaryOp::Mul,
            (_, 3) => BinaryOp::Div,
            (_, 4) => BinaryOp::Rem,
            (_, 5) => BinaryOp::BitAnd,
            (_, 6) => BinaryOp::RandomInclusive,
            (_, 7) => BinaryOp::BitOr,
            (_, 8) => BinaryOp::BitXor,
            (_, 9) => BinaryOp::SignedShift,
            _ => {
                return Err(VmError::StrictFault {
                    code: "INVALID_121".into(),
                    message: format!("unsupported 121 binary/update ({binary_code}/{update_code})"),
                    source_context: None,
                });
            }
        };
        let update_op = match update_code {
            0 | 9 => UpdateOp::Set,
            1 => UpdateOp::Add,
            2 => UpdateOp::Sub,
            3 => UpdateOp::Mul,
            4 => UpdateOp::Div,
            5 => UpdateOp::Rem,
            6 => UpdateOp::Max,
            7 => UpdateOp::Min,
            8 => UpdateOp::Abs,
            10 => UpdateOp::Sine,
            11 => UpdateOp::Cosine,
            12 => UpdateOp::Sqrt,
            _ => {
                return Err(VmError::StrictFault {
                    code: "INVALID_121".into(),
                    message: format!("unsupported 121 update operator {update_code}"),
                    source_context: None,
                });
            }
        };

        let exec_mode = self.config.execution_mode;
        let eval_side = |world: &mut WorldState,
                         raw: i32,
                         is_lit: bool,
                         is_ind: bool|
         -> Result<i32, VmError> {
            let first = if is_lit {
                raw
            } else {
                world.resolve_operand_mut(raw, ctx)?
            };
            if is_ind {
                match decode_address(first, ctx.common_event) {
                    Ok(addr) => Ok(world.read_number(addr, ctx)?),
                    Err(ArithmeticError::InvalidAddress(a))
                        if exec_mode == ExecutionMode::Compat && is_unmapped_numeric_address(a) =>
                    {
                        world.record_unmapped_numeric_diag(a, "read");
                        Ok(0)
                    }
                    Err(
                        ArithmeticError::MissingCommonContext(_)
                        | ArithmeticError::InvalidAddress(_),
                    ) if exec_mode == ExecutionMode::Compat => Ok(0),
                    Err(err) => Err(err.into()),
                }
            } else {
                Ok(first)
            }
        };

        let compute_and_update = |old: i32,
                                  lhs: i32,
                                  rhs: i32,
                                  rng: &mut crate::arithmetic::WolfRng|
         -> Result<i32, VmError> {
            if real_mode {
                let computed = WolfInteger::compute_binary_real(lhs, rhs, binary_op, rng)?;
                Ok(WolfInteger::apply_update_real(
                    old,
                    computed,
                    update_op,
                    clamp_999999,
                )?)
            } else {
                let computed = WolfInteger::compute_binary(lhs, rhs, binary_op, rng)?;
                Ok(WolfInteger::apply_update(
                    old,
                    computed,
                    update_op,
                    clamp_999999,
                )?)
            }
        };

        // 7-arg dynamic database destination (`args[0]` = DB bank base, `args[4..=6]` = type/row/field).
        if cmd.args.len() == 7 {
            let db_base = DatabaseAddress::decode(cmd.args[0])
                .ok_or(ArithmeticError::InvalidAddress(cmd.args[0]))?;
            let type_id = world.resolve_operand(cmd.args[4], ctx)?;
            let row = world.resolve_operand(cmd.args[5], ctx)?;
            let field = world.resolve_operand(cmd.args[6], ctx)?;
            if type_id < 0 || row < 0 || field < 0 {
                return Ok(());
            }
            let dst = VarAddress::Database(DatabaseAddress {
                kind: db_base.kind,
                type_id: type_id as usize,
                row: row as usize,
                field: field as usize,
            });
            let lhs = eval_side(world, cmd.args[1], literal_lhs, indirect_lhs)?;
            let rhs = eval_side(world, cmd.args[2], literal_rhs, indirect_rhs)?;
            let old = world.read_number(dst, ctx).unwrap_or(0);
            let final_val = compute_and_update(old, lhs, rhs, &mut world.rng)?;
            world.write_number(dst, final_val, ctx)?;
            return Ok(());
        }

        if indirect_dst {
            let ptr = world.resolve_operand_mut(cmd.args[0], ctx)?;
            let Some(dst) = decode_write_numeric_compat_logged(ptr, ctx, exec_mode, world)? else {
                return Ok(());
            };
            let lhs = eval_side(world, cmd.args[1], literal_lhs, indirect_lhs)?;
            let rhs = eval_side(world, cmd.args[2], literal_rhs, indirect_rhs)?;
            let old = world.read_number(dst, ctx)?;
            let final_val = compute_and_update(old, lhs, rhs, &mut world.rng)?;
            write_numeric_with_scene(world, scene.as_deref_mut(), dst, final_val, ctx)?;
            return Ok(());
        }

        let range_max = if ranged {
            let m = cmd.args.get(4).copied().unwrap_or(0).max(0);
            if m >= 10_000 {
                return Err(VmError::StrictFault {
                    code: "INVALID_121".into(),
                    message: format!("121 range {m} exceeds 10_000 limit"),
                    source_context: None,
                });
            }
            m
        } else {
            0
        };

        // A101C4 re-evaluates lhs/rhs per iteration; A0EF75 skips string addresses when range > 0.
        for offset in 0..=range_max {
            let raw_dst = cmd.args[0]
                .checked_add(offset)
                .ok_or(ArithmeticError::InvalidAddress(cmd.args[0]))?;
            if range_max > 0 && decode_string_address(raw_dst, ctx.common_event).is_ok() {
                continue;
            }
            let Some(dst) = decode_write_numeric_compat_logged(raw_dst, ctx, exec_mode, world)?
            else {
                continue;
            };
            let lhs = eval_side(world, cmd.args[1], literal_lhs, indirect_lhs)?;
            let rhs = eval_side(world, cmd.args[2], literal_rhs, indirect_rhs)?;
            let old = world.read_number(dst, ctx)?;
            let final_val = compute_and_update(old, lhs, rhs, &mut world.rng)?;
            write_numeric_with_scene(world, scene.as_deref_mut(), dst, final_val, ctx)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_common_call(
        &mut self,
        fiber_idx: usize,
        pc: usize,
        cmd: &RawCommand,
        library: &ProgramLibrary,
        world: &mut WorldState,
        ctx: VarContext,
        scene: Option<&MapScene>,
    ) -> Result<(), VmError> {
        if self.fibers[fiber_idx].stack.len() >= self.config.max_call_depth {
            return Err(VmError::CallDepthExceeded(self.config.max_call_depth));
        }
        let [selector, flags, rest @ ..] = cmd.args.as_slice() else {
            return Err(VmError::StrictFault {
                code: "INVALID_CALL".into(),
                message: format!("opcode {} requires selector and flags", cmd.opcode),
                source_context: None,
            });
        };

        // WOLF `210` (`イベントの挿入`, `GamePro.exe` `0x4b6ecb..0x4b6f4a`) dispatches on resolved `selector`:
        // - `< 500_000`: Map Event Page call (`args[0]` = event ID or `-1` ThisEvent,
        //   `args[1]` = 0-based page index or `< 0` for active page on the active map).
        // - `>= 500_000`: Common Event call (`500_000..510_000` absolute, `600_000+` relative).
        let resolved_210 = if cmd.opcode == 210 {
            let resolved = if *selector >= 1_000_000 {
                world.resolve_operand(*selector, ctx)?
            } else {
                *selector
            };
            if resolved < 500_000 {
                let target_event = if resolved == -1 {
                    ctx.event_id
                } else if resolved >= 0 {
                    Some(resolved as u32)
                } else {
                    None
                };
                let map_id = scene
                    .map(|s| s.map_id)
                    .or(world.active_map_id)
                    .or(ctx.map_id);
                let (Some(map_id), Some(event_id)) = (map_id, target_event) else {
                    return Err(VmError::MissingCommonEvent(format!("map event {resolved}")));
                };
                let page_val = world.resolve_operand(*flags, ctx)?;
                let page_index = if page_val < 0 {
                    match scene.and_then(|s| s.active_page(event_id)).map(|(i, _)| i) {
                        Some(idx) => idx,
                        None => {
                            return Err(VmError::MissingProgram(ProgramId::MapPage {
                                map_id,
                                event_id,
                                page_index: 0,
                            }));
                        }
                    }
                } else {
                    page_val as usize
                };
                let prog_event_id = scene.map_or(event_id, |s| s.program_event_id_for(event_id));
                let target_prog = ProgramId::MapPage {
                    map_id,
                    event_id: prog_event_id,
                    page_index,
                };
                if library.get(&target_prog).is_none() {
                    return Err(VmError::MissingProgram(target_prog));
                }
                self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
                self.fibers[fiber_idx].stack.push(CallFrame {
                    program: target_prog,
                    pc: 0,
                    loops: Vec::new(),
                    ctx: VarContext {
                        map_id: Some(map_id),
                        event_id: Some(event_id),
                        common_event: None,
                    },
                    output_dst: None,
                    return_var: None,
                });
                return Ok(());
            }
            Some(resolved)
        } else {
            None
        };

        let numeric_count = (*flags & 15) as usize;
        let string_count = ((*flags >> 4) & 15) as usize;
        let literals = ((*flags >> 12) & 31) as u32;
        let has_output = (*flags & 0x100_0000) != 0;
        let var_string_count = (0..string_count)
            .filter(|&i| (literals & (1 << i)) == 0)
            .count();
        let padded_needed = numeric_count + string_count + usize::from(has_output);
        let compact_needed = numeric_count + var_string_count + usize::from(has_output);
        if numeric_count > 5 || string_count > 5 || rest.len() < compact_needed {
            return Err(VmError::StrictFault {
                code: "INVALID_CALL".into(),
                message: format!("invalid common call parameter layout (flags={flags:#x})"),
                source_context: None,
            });
        }
        let compact_layout = rest.len() < padded_needed;

        let common_id = match cmd.opcode {
            210 => {
                let resolved = resolved_210.expect("resolved for 210");
                if resolved >= 600_000 {
                    let cur_common = ctx
                        .common_event
                        .ok_or_else(|| VmError::MissingCommonEvent(format!("rel {resolved}")))?;
                    let target = i64::from(cur_common) + i64::from(resolved) - 600_100;
                    if target < 0 {
                        return Err(VmError::MissingCommonEvent(format!("rel {target}")));
                    }
                    target as u32
                } else if (500_000..510_000).contains(&resolved) {
                    (resolved - 500_000) as u32
                } else {
                    return Err(VmError::MissingCommonEvent(format!("id {resolved}")));
                }
            }
            300 => {
                let raw_name = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                let name = world.expand_text(raw_name, ctx)?;
                library
                    .common_id_by_name(&name)
                    .ok_or(VmError::MissingCommonEvent(name))?
            }
            _ => unreachable!(),
        };

        let target_prog = ProgramId::Common(common_id);
        if library.get(&target_prog).is_none() {
            return Err(VmError::MissingProgram(target_prog));
        }
        let return_var = library.common_meta(common_id).and_then(|m| m.return_var);

        // Bind numeric arguments one at a time in caller context (preserving self-call aliasing).
        for (i, &arg_raw) in rest[..numeric_count].iter().enumerate() {
            let val = world.resolve_operand(arg_raw, ctx)?;
            world.write_number(
                VarAddress::Common {
                    common_id,
                    slot: i as u8,
                },
                val,
                ctx,
            )?;
        }

        // Bind string arguments one at a time into callee cself[5..5+string_count].
        let mut var_str_idx = 0usize;
        for i in 0..string_count {
            let text = if (literals & (1 << i)) != 0 {
                let raw = cmd.strings.get(1 + i).map(|s| s.as_str()).unwrap_or("");
                world.expand_text(raw, ctx)?
            } else {
                // Native GamePro `0xa0759d -> 0x9d0870` & `Drago Noka/Game.exe 0x468eb2`:
                // non-literal string arguments read `S[n]` / `cself[5..=9]` / `SysS[n]` /
                // `DatabaseAddress` (`1_0xx` / `1_1xx` / `1_3xx`) RAW without re-expanding.
                let arg_offset = if compact_layout { var_str_idx } else { i };
                var_str_idx += 1;
                let str_raw = rest[numeric_count + arg_offset];
                world.read_encoded_as_text(str_raw, ctx)?
            };
            world.write_string(
                crate::arithmetic::StringVarAddress::Common {
                    common_id,
                    slot: (5 + i) as u8,
                },
                text,
            )?;
        }

        let output_dst = has_output.then(|| {
            if compact_layout {
                rest[numeric_count + var_string_count]
            } else {
                rest[numeric_count + string_count]
            }
        });
        // Advance caller PC past the call before pushing callee frame.
        self.fibers[fiber_idx].stack.last_mut().unwrap().pc = pc + 1;
        self.fibers[fiber_idx].stack.push(CallFrame {
            program: target_prog,
            pc: 0,
            loops: Vec::new(),
            ctx: VarContext {
                map_id: ctx.map_id,
                event_id: ctx.event_id,
                common_event: Some(common_id),
            },
            output_dst,
            return_var,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_query_124(
        &mut self,
        cmd: &RawCommand,
        world: &mut WorldState,
        ctx: VarContext,
        input: &InputState,
        subs: &mut VmSubsystems<'_>,
        fiber_idx: usize,
        pc: usize,
        prog_id: &ProgramId,
        report: &mut TickReport,
    ) -> Result<(), VmError> {
        if cmd.args.len() < 3 {
            return self.handle_fault(
                fiber_idx,
                "INVALID_124",
                format!("124 query requires at least 3 args, got {}", cmd.args.len()),
                format!("{prog_id:?}@{pc}"),
                report,
            );
        }
        let dst_raw = cmd.args[0];
        let flags = cmd.args[1] as u32;
        let category = flags & 0xF000;

        let value = match category {
            // Map / System / Pointer / Foreground-Event queries (`0x3000`, 3 args: `[dst, flags, selector]`)
            // Matches official WOLF RPG Editor `その他情報` & IDA `native_scene.rs:609-613`:
            // - 0: map ID (pending transfer map during transition)
            // - 7/8/9: Left/Right/Middle mouse button (`0`=up, `1`=held, `2`=newly pressed)
            // - 10: mouse wheel delta; 11/12: mouse delta X/Y from previous tick
            // - 15/16: map width/height (tiles); 17: this common event ID
            // - 18: active foreground (Main fiber) event ID (`500_000 + ce_id` or map event ID, `-1` if idle)
            // - 20/21: mouse screen X/Y; 26: tileset ID; 27: pointer inside viewport
            0x3000 => {
                let selector = world.resolve_operand(cmd.args[2], ctx)?;
                if matches!(selector, 7..=13 | 20 | 21 | 29 | 30) {
                    self.polled_input_device_mask_this_tick |= 0x08; // Mouse input query (#61)
                }
                let mouse_button_state = |bit: u8| -> i32 {
                    if input.blocked || !self.input_policy.mouse_enabled {
                        return 0;
                    }
                    let now = (input.pointer.buttons & bit) != 0;
                    let prev = (self.prev_input.pointer.buttons & bit) != 0;
                    if !now {
                        0
                    } else if !prev {
                        2
                    } else {
                        1
                    }
                };
                match selector {
                    // Native WOLF (`op=124 0x3000 sel=0`): always returns the CURRENTLY loaded map
                    // ID; never expose `pending_transfer.map_id` before `commit_map_transfer` runs
                    // (otherwise parallel map-change watchers like `いつか見た夢` CE#382 fire on
                    // the departing map and skip initializing the destination map!).
                    0 => subs.scene.as_deref().map_or(-1, |s| s.map_id as i32),
                    // Official WOLF 124 0x3000 audio queries:
                    // 1/2 = active BGM/BGS SysDB row (-1 if none/direct), 3/4 = playback position ms,
                    // 5/6 = total duration ms (0 in pure core without host duration).
                    1 => subs
                        .audio
                        .as_deref()
                        .map_or(-1, AudioController::active_bgm_row),
                    2 => subs
                        .audio
                        .as_deref()
                        .map_or(-1, AudioController::active_bgs_row),
                    3 => subs
                        .audio
                        .as_deref()
                        .map_or(0, AudioController::active_bgm_position_ms),
                    4 => subs
                        .audio
                        .as_deref()
                        .map_or(0, AudioController::active_bgs_position_ms),
                    5 => subs
                        .audio
                        .as_deref_mut()
                        .map_or(0, |a| a.active_bgm_duration_ms(subs.assets.as_deref_mut())),
                    6 => {
                        let ch = world.systems.number(99).max(0);
                        subs.audio.as_deref_mut().map_or(0, |a| {
                            a.active_bgs_duration_ms(ch, subs.assets.as_deref_mut())
                        })
                    }
                    7 => mouse_button_state(0x01),
                    8 => mouse_button_state(0x02),
                    9 => mouse_button_state(0x04),
                    10 => {
                        if input.blocked || !self.input_policy.mouse_enabled {
                            0
                        } else {
                            i32::from(input.pointer.wheel_delta)
                        }
                    }
                    11 => {
                        if input.blocked {
                            0
                        } else {
                            (input.pointer.position[0] as i32)
                                .saturating_sub(self.prev_input.pointer.position[0] as i32)
                        }
                    }
                    12 => {
                        if input.blocked {
                            0
                        } else {
                            (input.pointer.position[1] as i32)
                                .saturating_sub(self.prev_input.pointer.position[1] as i32)
                        }
                    }
                    // 13: MapEvent ID at current mouse cursor (without trigger expansion;
                    // IDA `kalwud_372` `sub_9FAD60`, #42).
                    13 => {
                        if input.blocked {
                            -1
                        } else if let Some(scene) = subs.scene.as_deref() {
                            let zoom = subs
                                .pictures
                                .as_deref()
                                .and_then(PictureManager::current_scene_zoom);
                            scene.event_at_screen_point(input.pointer.position, false, zoom)
                        } else {
                            -1
                        }
                    }
                    // 14: Current / calling map event ID on this fiber (`-1` if not in a map event;
                    // prefers `ctx.event_id` so cloned `MAKE_EVENT /COPY=` instances report their own ID).
                    14 => ctx
                        .event_id
                        .or_else(|| {
                            self.fibers[fiber_idx].stack.iter().rev().find_map(|f| {
                                f.ctx.event_id.or(match f.program {
                                    ProgramId::MapPage { event_id, .. } => Some(event_id),
                                    _ => None,
                                })
                            })
                        })
                        .map_or(-1, |id| id as i32),
                    15 => subs.scene.as_deref().map_or(0, |s| s.width as i32),
                    16 => subs.scene.as_deref().map_or(0, |s| s.height as i32),
                    17 => ctx.common_event.map_or(-1, |id| id as i32),
                    18 => self
                        .fibers
                        .iter()
                        .find(|f| matches!(f.kind, FiberKind::Main))
                        .and_then(|f| f.stack.last())
                        .map_or(-1, |frame| match frame.program {
                            ProgramId::Common(id) => 500_000 + id as i32,
                            ProgramId::MapPage { event_id, .. } => {
                                frame.ctx.event_id.unwrap_or(event_id) as i32
                            }
                            ProgramId::Named(_) => -1,
                        }),
                    // GamePro.exe `tbl_a02288`:
                    // 19 = active Main event PC (`-1` if idle), 25 = tileset_id, 26 = map event count.
                    19 => self
                        .fibers
                        .iter()
                        .find(|f| matches!(f.kind, FiberKind::Main))
                        .and_then(|f| f.stack.last())
                        .map_or(-1, |frame| frame.pc as i32),
                    20 => world
                        .script_mouse_override
                        .and_then(|o| o[0])
                        .unwrap_or(input.pointer.position[0] as i32),
                    21 => world
                        .script_mouse_override
                        .and_then(|o| o[1])
                        .unwrap_or(input.pointer.position[1] as i32),
                    // 22/23: Process working-set / available memory MB (`kalwud_372` `sub_9FAD60`).
                    22 => 64,
                    23 => 1024,
                    // 24: Game language ID from `Game.dat cfg[17]` (`1`=JP, `2`=EN, `3`=Other,
                    // `4`=zh-CN, `5`=zh-TW, `6`=KO; IDA `kalwud_372` `0x9FDBB9`).
                    24 => world.game_language_id,
                    25 => subs.scene.as_deref().map_or(0, |s| s.tileset_id as i32),
                    26 => subs.scene.as_deref().map_or(0, |s| s.events.len() as i32),
                    // 27: XInput gamepad connection status (`1`=connected, `-1`=absent; IDA `0x9FE0B0`).
                    27 => {
                        if input.pad_connected {
                            1
                        } else {
                            -1
                        }
                    }
                    // 28: Player/touch-triggered map event ID on the current frame (`-1` if none).
                    28 => self.last_triggered_event_id,
                    // 29: Mouse cursor inside logical game viewport (`kalwud_372` `sub_9FAD60`, #42).
                    29 => {
                        if input.blocked {
                            0
                        } else {
                            let [vp_w, vp_h] = subs
                                .pictures
                                .as_deref()
                                .map_or([320, 240], PictureManager::viewport);
                            let x = input.pointer.position[0];
                            let y = input.pointer.position[1];
                            let inside = input.pointer.inside_viewport
                                && x >= 0.0
                                && y >= 0.0
                                && x <= vp_w as f32
                                && y <= vp_h as f32;
                            i32::from(inside)
                        }
                    }
                    // 30: MapEvent ID at mouse cursor including trigger expansion (`kalwud_372`).
                    30 => {
                        if input.blocked {
                            -1
                        } else if let Some(scene) = subs.scene.as_deref() {
                            let zoom = subs
                                .pictures
                                .as_deref()
                                .and_then(PictureManager::current_scene_zoom);
                            scene.event_at_screen_point(input.pointer.position, true, zoom)
                        } else {
                            -1
                        }
                    }
                    // 31/32/33: Active map zoom scale % and zoom center X/Y.
                    31 => subs
                        .pictures
                        .as_deref()
                        .and_then(PictureManager::current_scene_zoom)
                        .map_or(100, |z| z.scale_percent.round() as i32),
                    32 => subs
                        .pictures
                        .as_deref()
                        .and_then(PictureManager::current_scene_zoom)
                        .map_or(0, |z| z.center[0].round() as i32),
                    33 => subs
                        .pictures
                        .as_deref()
                        .and_then(PictureManager::current_scene_zoom)
                        .map_or(0, |z| z.center[1].round() as i32),
                    // 34/35: Previous frame logic / draw time in 0.1 ms units (`us / 100`).
                    34 => self.prev_logic_us / 100,
                    35 => self.prev_draw_us / 100,
                    _ => 0,
                }
            }
            // Actor / Event queries (`0x1000`, 4 args: `[dst, flags, actor_id, field]`)
            0x1000 => {
                if cmd.args.len() < 4 {
                    return self.handle_fault(
                        fiber_idx,
                        "INVALID_124",
                        format!("124 actor query requires 4 args, got {}", cmd.args.len()),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                }
                // IDA A14CEF + A0AE50: resolve actor selector numerically (supports variable holding actor ID).
                let first = world.resolve_operand(cmd.args[2], ctx)?;
                let subject = if first >= 1_000_000 {
                    world.resolve_operand(first, ctx).unwrap_or(first)
                } else {
                    first
                };
                let field = world.resolve_operand(cmd.args[3], ctx)?;
                if let Some(scene) = subs.scene.as_deref() {
                    let resolved_id = if subject == THIS_EVENT_ACTOR_ID {
                        ctx.event_id.map_or(subject, |id| id as i32)
                    } else {
                        subject
                    };
                    let scene_zoom = subs
                        .pictures
                        .as_deref()
                        .and_then(PictureManager::current_scene_zoom);
                    let viewport = subs.pictures.as_deref().map(PictureManager::viewport);
                    scene
                        .query_actor_with_context(resolved_id, field, scene_zoom, viewport)
                        .unwrap_or(-1)
                } else {
                    -1
                }
            }
            // Tile / Coordinate queries (`0x2000`, 4 args: `[dst, flags, x, y]`)
            0x2000 => {
                if cmd.args.len() < 4 {
                    return self.handle_fault(
                        fiber_idx,
                        "INVALID_124",
                        format!("124 tile query requires 4 args, got {}", cmd.args.len()),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                }
                let x = world.resolve_operand_mut(cmd.args[2], ctx)?;
                let y = world.resolve_operand_mut(cmd.args[3], ctx)?;
                let sel = (flags >> 16) & 0xFF;
                if let Some(&legacy_sel) = cmd.args.get(4) {
                    let q_sel = world.resolve_operand_mut(legacy_sel, ctx)?;
                    subs.scene
                        .as_deref()
                        .map_or(0, |scene| scene.query_tile_or_map(x * 2, y * 2, q_sel))
                } else if matches!(sel, 156 | 157) {
                    // Frontmost (156: by draw_priority, id) or highest-ID (157) picture at `(x, y)`;
                    // native fallback when no picture matches is `-2_000_000_000`.
                    subs.pictures.as_deref().map_or(-2_000_000_000, |p| {
                        p.frontmost_picture_at(x as f32, y as f32, sel == 156)
                    })
                } else if matches!(sel, 158..=160) {
                    // Screen pixel R/G/B readback at logical `(x, y)` (DxLib `GetPixel` returns
                    // `-1 -> 0xFFFFFF` so out-of-bounds channels return `255`).
                    let [vw, vh] = subs
                        .pictures
                        .as_deref()
                        .map(PictureManager::viewport)
                        .unwrap_or_else(|| {
                            let w = u32::try_from(world.systems.number(116))
                                .ok()
                                .filter(|&v| v > 0)
                                .unwrap_or(320);
                            let h = u32::try_from(world.systems.number(117))
                                .ok()
                                .filter(|&v| v > 0)
                                .unwrap_or(240);
                            [w, h]
                        });
                    if x < 0 || y < 0 || x >= vw as i32 || y >= vh as i32 {
                        255
                    } else {
                        subs.assets
                            .as_deref()
                            .and_then(|a| a.screen_pixel_rgb(x, y))
                            .map_or(0, |rgb| i32::from(rgb[(sel - 158) as usize]))
                    }
                } else if let Some(scene) = subs.scene.as_deref() {
                    let zoom = subs
                        .pictures
                        .as_deref()
                        .and_then(PictureManager::current_scene_zoom);
                    scene.query_tile_124_ext(flags, x, y, zoom)
                } else {
                    0
                }
            }
            // Picture queries (`0x4000`, 4 args: `[dst, flags, pic_id, selector]`, IDA `993B90`)
            0x4000 => {
                if cmd.args.len() < 4 {
                    return self.handle_fault(
                        fiber_idx,
                        "INVALID_124",
                        format!("124 picture query requires 4 args, got {}", cmd.args.len()),
                        format!("{prog_id:?}@{pc}"),
                        report,
                    );
                }
                let subject = world.resolve_operand_mut(cmd.args[2], ctx)?;
                let selector = world.resolve_operand_mut(cmd.args[3], ctx)?;
                let effect_pos = (flags & 0x40) != 0;
                if let Some(pics) = subs.pictures.as_deref() {
                    // Official WOLF `124 0x4000` picture selectors (`kalwud_372` `sub_97AC90`):
                    // 0/1 = X/Y, 2/3 = base W/H, 4 = pattern cell (1-based), 5 = opacity (0..=255),
                    // 6 = rotation angle, 7 = scale %, 8 = mouse hit (-1 missing, 0/1),
                    // 9 = exists (0/1), 10 = text reveal finished (0/1/-1), 11/12 = scale X/Y %,
                    // 13..=20 = free corners, 21/22 = movie pos/dur ms, 23 = draw priority,
                    // 24 = anchor code, 25/26 = divisions, 27..=29 = RGB, 30 = blend mode,
                    // 31 = map_relative, 32 = move total duration, 33 = remaining move frames,
                    // 34/35 = min/max pending delay frames, 36/37 = prev/next existing picture ID.
                    match selector {
                        0 | 1 => {
                            let pos = if effect_pos {
                                pics.picture_effect_position(subject)?
                            } else {
                                pics.picture_position(subject)?
                            };
                            pos.map_or(-1, |p| p[selector as usize])
                        }
                        2 => pics
                            .picture_dimensions(subject)
                            .map_or(-1, |[w, _]| w as i32),
                        3 => pics
                            .picture_dimensions(subject)
                            .map_or(-1, |[_, h]| h as i32),
                        4 => pics.picture_pattern_cell(subject).unwrap_or(-1),
                        5 => pics.picture_opacity(subject).unwrap_or(-1),
                        6 => pics.picture_rotation(subject).unwrap_or(-1),
                        7 => pics.picture_scale(subject).map_or(-1, |[sx, _]| sx),
                        8 => {
                            self.polled_input_device_mask_this_tick |= 0x08; // Mouse hover/hit query (#61)
                            if !pics.picture_exists_active(subject) {
                                -1
                            } else {
                                i32::from(
                                    !input.blocked
                                        && pics.picture_contains_point(
                                            subject,
                                            input.pointer.position,
                                        ),
                                )
                            }
                        }
                        9 => i32::from(pics.picture_exists(subject)),
                        10 => pics.picture_text_finished(subject),
                        11 => pics.picture_scale(subject).map_or(-1, |[sx, _]| sx),
                        12 => pics.picture_scale(subject).map_or(-1, |[_, sy]| sy),
                        13..=20 => pics
                            .picture_free_corner(subject, ((selector - 13) / 2) as usize)
                            .map_or(-1, |pt| pt[((selector - 13) % 2) as usize]),
                        // 21/22: Movie playback position & total duration in ms (`kalwud_372`, #32).
                        21 => pics.picture_movie_position_ms(subject).unwrap_or(-1),
                        22 => pics.picture_movie_duration_ms(subject).unwrap_or(-1),
                        23 => pics.picture_draw_priority(subject).unwrap_or(-1),
                        24 => pics.picture_anchor_code(subject).unwrap_or(-1),
                        25 => pics.picture_divisions(subject).map_or(-1, |[dx, _]| dx),
                        26 => pics.picture_divisions(subject).map_or(-1, |[_, dy]| dy),
                        27 => pics.picture_color_rgb(subject).map_or(-1, |[r, _, _]| r),
                        28 => pics.picture_color_rgb(subject).map_or(-1, |[_, g, _]| g),
                        29 => pics.picture_color_rgb(subject).map_or(-1, |[_, _, b]| b),
                        30 => pics.picture_blend_mode(subject).unwrap_or(-1),
                        31 => pics.picture_map_relative(subject).map_or(-1, i32::from),
                        32 => pics.picture_move_duration(subject).unwrap_or(-1),
                        33 => pics.picture_remaining_frames(subject).unwrap_or(-1),
                        34 => pics.picture_min_delay_frames(subject),
                        35 => pics.picture_max_delay_frames(subject),
                        36 => pics.prev_picture_id(subject),
                        37 => pics.next_picture_id(subject),
                        _ => -1,
                    }
                } else {
                    0
                }
            }
            // IDA `0x9FDB30..0x9FF5E2`: only categories `0x1000..=0x4000` write; `0x0000` and
            // `0x5000..=0xF000` silently return without modifying the destination variable.
            _ => return Ok(()),
        };

        // Universal compound assignment operator in bits `8..=11` (`(flags >> 8) & 0x0F`, IDA
        // `0x9FF590`): `0`=`=`, `1`=`+=`, `2`=`-=`, `3`=`*=`, `4`=`/=`, `5`=`%=`, `6`=Max,
        // `7`=Min, `8`=Abs, `9..=15`=silent no-op without writing!
        let update_op = match (flags >> 8) & 0x0F {
            0 => UpdateOp::Set,
            1 => UpdateOp::Add,
            2 => UpdateOp::Sub,
            3 => UpdateOp::Mul,
            4 => UpdateOp::Div,
            5 => UpdateOp::Rem,
            6 => UpdateOp::Max,
            7 => UpdateOp::Min,
            8 => UpdateOp::Abs,
            _ => return Ok(()),
        };
        // Bit `0x10` in WOLF `124` (`セット変数＋`, IDA `0x9FF572`) means indirect destination
        // pointer: resolve `dst_raw`, and map raw values `< 1_000_000` to `V[raw]` (`+ 2_000_000`).
        let effective_dst = if (flags & 0x10) != 0 {
            let raw = world.resolve_operand_mut(dst_raw, ctx)?;
            if raw < 1_000_000 {
                raw.wrapping_add(2_000_000)
            } else {
                raw
            }
        } else {
            dst_raw
        };
        let Some(dst) = decode_write_numeric_compat_logged(
            effective_dst,
            ctx,
            self.config.execution_mode,
            world,
        )?
        else {
            return Ok(());
        };
        let clamp_999999 = (flags & 0x01) != 0;
        let old = if matches!(update_op, UpdateOp::Set | UpdateOp::Abs) {
            0
        } else {
            world.read_number(dst, ctx)?
        };
        let final_val = WolfInteger::apply_update(old, value, update_op, clamp_999999)?;
        write_numeric_with_scene(world, subs.scene.as_deref_mut(), dst, final_val, ctx)?;
        Ok(())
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
    dst: crate::arithmetic::VarAddress,
    value: i32,
    ctx: VarContext,
) -> Result<(), VmError> {
    if let crate::arithmetic::VarAddress::ActorProp { actor_slot, field } = dst {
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

/// Parses an optional leading `@<integer>` face/window prefix line from an expanded `101` message.
///
/// In WOLF RPG Editor, starting a message with `@<N>\n` (or `@<N>` alone) sets `Sys[0] = N`
/// and strips that prefix line from the displayed text. Lines without a pure integer `@<N>`
/// prefix return `(None, text)` so the previous `Sys[0]` remains unchanged.
fn parse_message_face_prefix(text: &str) -> (Option<i32>, &str) {
    let Some(after_at) = text.strip_prefix('@') else {
        return (None, text);
    };
    let (first_line, rest) = match after_at.find('\n') {
        Some(nl) => (&after_at[..nl], &after_at[nl + 1..]),
        None => (after_at, ""),
    };
    let trimmed = first_line.strip_suffix('\r').unwrap_or(first_line);
    if trimmed.is_empty() {
        return (None, text);
    }
    let digits = trimmed.strip_prefix('-').unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return (None, text);
    }
    match trimmed.parse::<i32>() {
        Ok(id) => (Some(id), rest),
        Err(_) => (None, text),
    }
}

fn eval_common_condition(
    cond: &CommonCondition,
    common_id: u32,
    world: &WorldState,
) -> Result<bool, VmError> {
    let encoded = if (1_600_000..=1_699_999).contains(&cond.encoded_lhs) {
        let slot = (cond.encoded_lhs % 100) as u32;
        15_000_000 + (common_id * 100 + slot) as i32
    } else {
        cond.encoded_lhs
    };
    let lhs = world.resolve_operand(encoded, VarContext::default())?;
    let rhs = cond.raw_rhs;
    Ok(match cond.comparison_op() {
        0 => lhs > rhs,
        1 => lhs >= rhs,
        2 => lhs == rhs,
        3 => lhs <= rhs,
        4 => lhs < rhs,
        5 => lhs != rhs,
        6 => (lhs & rhs) == rhs,
        _ => false,
    })
}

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

    let perm_kb_down = |bit: usize| -> bool {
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
    };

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
                let kb_holds = perm_kb_down(bit) || out.is_key_down(effective_kb_dik(bit));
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
                if !perm_kb_down(bit) && !pad_holds {
                    out.logical.buttons &= !mask;
                }
            }
            if out.is_key_down(eff_dik) {
                out.logical.buttons |= mask;
            }
        }
    }

    out.logical.button_repeat &= out.logical.buttons;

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

    if pad_gated || has_numpad_diag {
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

    out
}

fn mask_cancel_input(input: &InputState, world: &WorldState) -> InputState {
    let mut masked = *input;
    masked.logical.buttons &= !0x02;
    masked.logical.button_repeat &= !0x02;
    masked.pointer.buttons &= !0x02;
    // Clear standard WOLF cancel scan codes (Escape=1, Backspace=14, X=45, Numpad0=82)
    // plus any custom Sys[53] cancel key binding and Sys[56]/302 cancel gamepad button.
    for dik in [1u8, 14, 45, 82] {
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

fn extract_ui_inputs_6(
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

fn extract_ui_inputs(input: &InputState, policy: InputPolicy) -> (bool, bool, bool, bool) {
    let (up, down, _, _, confirm, cancel) = extract_ui_inputs_6(input, policy);
    (up, down, confirm, cancel)
}

fn simulated_direction_for_selector(simulated: u8, selector: i32) -> i32 {
    let down = (simulated & 0x10) != 0;
    let left = (simulated & 0x20) != 0;
    let right = (simulated & 0x40) != 0;
    let up = (simulated & 0x80) != 0;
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
struct InputHoldCounts<'a> {
    mouse: &'a [u32; 3],
    keys: &'a BTreeMap<u8, u32>,
    pad: &'a [u32; 20],
    logical_btn: &'a [u32; 3],
    logical_dir: &'a [u32; 8],
}

#[cfg_attr(not(test), allow(dead_code))]
fn sample_input_123(
    flags: i32,
    key_filter: i32,
    input: &InputState,
    prev: &InputState,
    policy: InputPolicy,
    waiting: bool,
    sys38: i32,
) -> i32 {
    sample_input_123_with_holds(
        flags, key_filter, input, prev, policy, waiting, sys38, [0; 3],
    )
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn sample_input_123_with_holds(
    flags: i32,
    key_filter: i32,
    input: &InputState,
    prev: &InputState,
    policy: InputPolicy,
    waiting: bool,
    sys38: i32,
    mouse_hold_ticks: [u32; 3],
) -> i32 {
    static EMPTY_KEYS: BTreeMap<u8, u32> = BTreeMap::new();
    let zero_pad = [0u32; 20];
    let zero_btn = [0u32; 3];
    let zero_dir = [0u32; 8];
    sample_input_123_with_all_holds(
        flags,
        key_filter,
        input,
        prev,
        policy,
        waiting,
        sys38,
        InputHoldCounts {
            mouse: &mouse_hold_ticks,
            keys: &EMPTY_KEYS,
            pad: &zero_pad,
            logical_btn: &zero_btn,
            logical_dir: &zero_dir,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn sample_input_123_with_all_holds(
    flags: i32,
    key_filter: i32,
    input: &InputState,
    prev: &InputState,
    policy: InputPolicy,
    waiting: bool,
    sys38: i32,
    holds: InputHoldCounts<'_>,
) -> i32 {
    if input.blocked {
        return 0;
    }
    let device = flags & 0x0F00;
    let mode = ((flags >> 16) & 15) as u8;
    let matches_bool = |now: bool, old: bool| -> bool {
        match mode {
            0 | 1 if waiting => now && !old,
            0 | 1 => now,
            2 => now && !old,
            3 => !now && old,
            _ => false,
        }
    };

    match device {
        // Logical input (`0x000`): directions (`flags & 0x0F`) + confirm (10) / cancel (11) / sub (12)
        0x000 => {
            let now_buttons = policy.effective_logical_buttons(input.logical.buttons);
            let old_buttons = prev.logical.buttons & (policy.logical_mask & 0x07);
            if key_filter > 0 {
                return match key_filter {
                    1..=8 => {
                        let idx = (key_filter - 1) as usize;
                        if mode == 4 {
                            return holds.logical_dir[idx].min(i32::MAX as u32) as i32;
                        }
                        let phys = input.logical.directions[idx];
                        let cur = if phys != 0 && policy.logical_allows_direction(phys) {
                            phys
                        } else {
                            simulated_direction_for_selector(policy.simulated_buttons, key_filter)
                        };
                        let old_phys = prev.logical.directions[idx];
                        let old = if old_phys != 0 && policy.logical_allows_direction(old_phys) {
                            old_phys
                        } else {
                            0
                        };
                        i32::from(matches_bool(cur != 0, old != 0))
                    }
                    10..=12 => {
                        let idx = (key_filter - 10) as usize;
                        if mode == 4 {
                            return holds.logical_btn[idx].min(i32::MAX as u32) as i32;
                        }
                        let bit = 1u8 << idx;
                        i32::from(matches_bool(
                            (now_buttons & bit) != 0,
                            (old_buttons & bit) != 0,
                        ))
                    }
                    _ => 0,
                };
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
                let mut best = 0u32;
                for bit in 0..3u8 {
                    let btn_flag = 0x10 << bit;
                    if explicit_mask != 0 && (flags & btn_flag) == 0 {
                        continue;
                    }
                    let mask = 1u8 << bit;
                    let simulated = (policy.simulated_buttons & mask) != 0;
                    if !simulated && (policy.logical_mask & mask) == 0 {
                        continue;
                    }
                    best = best.max(holds.logical_btn[usize::from(bit)]);
                }
                if (1..=8).contains(&eff_selector)
                    && ((policy.logical_mask | policy.simulated_buttons) & 0xF0) != 0
                {
                    best = best.max(holds.logical_dir[(eff_selector - 1) as usize]);
                }
                return best.min(i32::MAX as u32) as i32;
            }
            let mut direction_allowed = true;
            for bit in 0..3u8 {
                let btn_flag = 0x10 << bit;
                if explicit_mask != 0 && (flags & btn_flag) == 0 {
                    continue;
                }
                let mask = 1u8 << bit;
                let simulated = (policy.simulated_buttons & mask) != 0;
                if !simulated && (policy.logical_mask & mask) == 0 {
                    continue;
                }
                let down = (now_buttons & mask) != 0;
                let old = (old_buttons & mask) != 0;
                let pressed = down && !old;
                let accepted = match mode {
                    0 | 1 if waiting => {
                        pressed
                            || (bit < 2
                                && (input.logical.repeat_enabled & mask) != 0
                                && (input.logical.button_repeat & mask) != 0
                                && direction_allowed)
                    }
                    0 | 1 => down,
                    2 => pressed,
                    3 => !down && old,
                    _ => false,
                };
                if mode <= 1 && bit < 2 {
                    direction_allowed &= !(down && (input.logical.repeat_enabled & mask) != 0);
                }
                if accepted {
                    return 10 + i32::from(bit);
                }
            }

            if (1..=8).contains(&eff_selector)
                && ((policy.logical_mask | policy.simulated_buttons) & 0xF0) != 0
            {
                let idx = (eff_selector - 1) as usize;
                let phys = input.logical.directions[idx];
                let cur = if phys != 0 && policy.logical_allows_direction(phys) {
                    phys
                } else {
                    simulated_direction_for_selector(policy.simulated_buttons, eff_selector)
                };
                let old_phys = prev.logical.directions[idx];
                let old = if old_phys != 0 && policy.logical_allows_direction(old_phys) {
                    old_phys
                } else {
                    0
                };
                return match mode {
                    0 | 1 if waiting => {
                        let repeat = input.logical.waiting_directions[idx] != 0
                            || input.logical.waiting_directions[0] != 0;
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
                };
            }
            0
        }
        // Keyboard (`0x100`): DirectInput/WOLF key codes (`0..=255` or `100..=355` shifted by +100)
        0x100 => {
            let key_now = |code: u8| policy.effective_key_down(input.is_key_down(code), code);
            let key_old = |code: u8| prev.is_key_down(code) && policy.is_key_enabled(code);
            if (100..=355).contains(&key_filter) {
                let code = (key_filter - 100) as u8;
                if mode == 4 {
                    return holds
                        .keys
                        .get(&code)
                        .copied()
                        .unwrap_or(0)
                        .min(i32::MAX as u32) as i32;
                }
                if matches_bool(key_now(code), key_old(code)) {
                    key_filter
                } else {
                    0
                }
            } else if (1..=255).contains(&key_filter) {
                let code = key_filter as u8;
                if mode == 4 {
                    return holds
                        .keys
                        .get(&code)
                        .copied()
                        .unwrap_or(0)
                        .min(i32::MAX as u32) as i32;
                }
                i32::from(matches_bool(key_now(code), key_old(code)))
            } else {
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
                        best_hold = best_hold.max(holds.keys.get(&code).copied().unwrap_or(0));
                    } else if matches_bool(key_now(code), key_old(code)) {
                        return 100 + i32::from(code);
                    }
                }
                if mode == 4 {
                    return best_hold.min(i32::MAX as u32) as i32;
                }
                // `Sys[38]` (`キー入力待ち時にマウス/パッド反応`): when waiting on unrestricted
                // keyboard input (`device == 0x100`, `key_filter == 0`), bit 0 allows mouse clicks
                // (`20..=22`) and bit 1 allows gamepad buttons (`301..=320`).
                if waiting {
                    if (sys38 & 1) != 0 && policy.mouse_enabled {
                        for bit in 0..3u8 {
                            let mask = 1u8 << bit;
                            if matches_bool(
                                (input.pointer.buttons & mask) != 0,
                                (prev.pointer.buttons & mask) != 0,
                            ) {
                                return 20 + i32::from(bit);
                            }
                        }
                    }
                    if (sys38 & 2) != 0 && policy.pad_enabled {
                        for code in 301..=320 {
                            if matches_bool(
                                input.is_pad_button_down(code),
                                prev.is_pad_button_down(code),
                            ) {
                                return code;
                            }
                        }
                    }
                }
                0
            }
        }
        // Gamepad (`0x200`): WOLF pad button codes `301..=320` (IDA `sub_93F740`)
        0x200 => {
            if !policy.pad_enabled {
                return 0;
            }
            if (301..=320).contains(&key_filter) {
                if mode == 4 {
                    return holds.pad[(key_filter - 301) as usize].min(i32::MAX as u32) as i32;
                }
                if matches_bool(
                    input.is_pad_button_down(key_filter),
                    prev.is_pad_button_down(key_filter),
                ) {
                    key_filter
                } else {
                    0
                }
            } else if mode == 4 {
                holds
                    .pad
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0)
                    .min(i32::MAX as u32) as i32
            } else {
                for code in 301..=320 {
                    if matches_bool(
                        input.is_pad_button_down(code),
                        prev.is_pad_button_down(code),
                    ) {
                        return code;
                    }
                }
                0
            }
        }
        // Mouse / Pointer (`0x300`, IDA `sub_9ED7E0` `0x9EDA33..0x9EDC31`):
        // Low nibble 1=X, 2=Y, 3=Wheel; bits 4..=6 (`0x10` Left / `0x20` Right / `0x40` Middle)
        // gate which mouse buttons are sampled; `mode == 4` returns held-frame count.
        0x300 => {
            if (flags & 0x0F) == 1 {
                return input.pointer.position[0].round() as i32;
            }
            if (flags & 0x0F) == 2 {
                return input.pointer.position[1].round() as i32;
            }
            if !policy.mouse_enabled {
                return 0;
            }
            let now = input.pointer.buttons;
            let old = prev.pointer.buttons;
            if (flags & 0x0F) == 3 {
                return i32::from(input.pointer.wheel_delta);
            }
            let btn_mask = flags & 0x70;
            if mode == 4 {
                let mut best = 0u32;
                for (bit, &held) in holds.mouse.iter().enumerate() {
                    if btn_mask != 0 && (btn_mask & (0x10 << bit)) == 0 {
                        continue;
                    }
                    best = best.max(held);
                }
                return best.min(i32::MAX as u32) as i32;
            }
            for bit in 0..3u8 {
                if btn_mask != 0 && (btn_mask & (0x10 << bit)) == 0 {
                    continue;
                }
                let mask = 1u8 << bit;
                if matches_bool((now & mask) != 0, (old & mask) != 0) {
                    return 20 + i32::from(bit);
                }
            }
            0
        }
        _ => 0,
    }
}

pub(crate) struct AssetBackedTextMetrics<'a, 'b, 'c> {
    pub(crate) assets: Option<&'a mut (dyn AssetHost + 'b)>,
    pub(crate) text_metrics: Option<&'a mut (dyn TextMetricsProvider + 'c)>,
    pub(crate) icon_table: Option<&'a BTreeMap<u32, String>>,
}

impl TextMetricsProvider for AssetBackedTextMetrics<'_, '_, '_> {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        if let Some(provider) = self.text_metrics.as_deref_mut()
            && let Ok(metrics) = provider.measure_text(text, style)
        {
            return Ok(metrics);
        }
        if let Some(host) = self.assets.as_deref_mut()
            && let Ok(Some(metrics)) = host.measure_text(text, style)
        {
            return Ok(metrics);
        }
        ProportionalTextMetrics.measure_text(text, style)
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        if let Some(provider) = self.text_metrics.as_deref_mut()
            && let Ok(dims) = provider.measure_inline_image(path)
        {
            return Ok(dims);
        }
        if let Some(host) = self.assets.as_deref_mut()
            && let Ok(dims) = host.image_dimensions(path)
        {
            return Ok(dims);
        }
        // Native WOLF (`cappy_game.exe` `0x4a0e1a..0x4a0e66`): missing inline images/icons are
        // skipped cleanly rather than emitting phantom 16x16 placeholder boxes.
        Err(HostError::NotFound(path.to_owned()))
    }

    fn resolve_icon_path(&mut self, icon_id: u32) -> Option<String> {
        if let Some(path) = self.icon_table.and_then(|table| table.get(&icon_id))
            && self.assets.as_deref().is_none_or(|host| host.exists(path))
        {
            return Some(path.clone());
        }
        if let Some(host) = self.assets.as_deref() {
            let candidates = [
                format!("BasicData/icon{icon_id}.png"),
                format!("BasicData/icon{icon_id:03}.png"),
                format!("BasicData/icon{icon_id:04}.png"),
                format!("BasicData/icon{icon_id}.bmp"),
                format!("BasicData/icon{icon_id:03}.bmp"),
            ];
            for candidate in candidates {
                if host.exists(&candidate) {
                    return Some(candidate);
                }
            }
            return None;
        }
        if let Some(provider) = self.text_metrics.as_deref_mut() {
            return provider.resolve_icon_path(icon_id);
        }
        None
    }
}

fn exec_picture_command(
    cmd: &RawCommand,
    pictures: &mut PictureManager,
    scene: Option<&mut MapScene>,
    world: &mut WorldState,
    ctx: VarContext,
    mut assets: Option<&mut (dyn AssetHost + '_)>,
    text_metrics: Option<&mut (dyn TextMetricsProvider + '_)>,
) -> Result<MediaOutcome, VmError> {
    let mut resolved = cmd.args.clone();
    match cmd.opcode {
        150 => {
            let flags = resolved.first().copied().unwrap_or(0) as u32;
            let op = flags & 15;
            let variant = (flags >> 4) & 15;
            for (i, v) in resolved.iter_mut().enumerate().skip(1) {
                // Skip raw string-var selector `args[11]`, extended format word `args[12]`,
                // and range-delete packed RGB padding `args[4]` on `op == 2` (`6579300`).
                if matches!(i, 11 | 12) || (op == 2 && i == 4) {
                    continue;
                }
                *v = world.resolve_operand_mut(*v, ctx)?;
            }
            let text = if op == 0 {
                match variant {
                    0 | 2 | 3 => {
                        let raw = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                        world.expand_text(raw, ctx)?
                    }
                    1 | 4 => {
                        let addr_raw = resolved.get(11).copied().unwrap_or(0);
                        let raw = world.read_encoded_as_text(addr_raw, ctx)?;
                        world.expand_text(&raw, ctx)?
                    }
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            if op == 0 && world.systems.number(123) != 0 {
                pictures.set_next_picture_sharp(true);
                world.systems.set_number(123, 0);
            }
            if op == 0 && variant == 2 {
                let rate = world.systems.number(11);
                let instant = rate <= 0 || rate >= 1_000_000;
                let sys8 = world.systems.number(8);
                let viewport_h = u32::try_from(world.systems.number(117))
                    .ok()
                    .filter(|&h| h > 0)
                    .unwrap_or(480);
                let default_font_size = resolve_default_text_font_size(sys8, viewport_h);
                let eff_ver = world.effective_behavior_version();
                let reset_line_height_on_ay = eff_ver == 0 || eff_ver >= 220;
                let skip_leading_newline = eff_ver > 0 && eff_ver <= 202;
                let cursor_scale = resolve_rich_text_cursor_scale(
                    pictures.viewport(),
                    pictures.base_screen_scale(),
                );
                let mut metrics = AssetBackedTextMetrics {
                    assets,
                    text_metrics,
                    icon_table: Some(&world.icon_table),
                };
                let layout = layout_rich_text_lenient(
                    &text,
                    LayoutOptions {
                        default_font_size,
                        default_line_spacing: world.default_line_spacing,
                        spacing_scale: world.spacing_scale,
                        progressive: !instant,
                        reset_line_height_on_ay,
                        cursor_scale,
                        char_spacing_squeeze: world.default_char_spacing_squeeze,
                        snap_integer_coords: pictures.snap_text_coords(),
                        ruby_font_size: world.systems.number(23).clamp(0, 999) as u32,
                        skip_leading_newline,
                    },
                    &mut metrics,
                )?;
                let palette = world.text_color_palette();
                let shadow_offset = world.systems.number(21).clamp(-8, 8);
                let mut reveal = TextReveal::from_layout_styled_with_shadow(
                    &layout,
                    rate,
                    &palette,
                    0,
                    shadow_offset,
                );
                if instant {
                    reveal.reveal_all();
                }
                Ok(pictures.execute_text(&cmd.args, &resolved, &text, reveal)?)
            } else {
                let xy_img = if op == 0 && matches!(variant, 0 | 1) {
                    world.build_xy_image_rgba(&text)
                } else {
                    None
                };
                let has_xy_img = xy_img.is_some();
                if has_xy_img {
                    pictures.set_pending_dynamic_rgba(xy_img);
                }
                let viewport = pictures.viewport();
                let mut dims = |path: &str| -> Result<[u32; 2], String> {
                    match assets.as_deref_mut() {
                        Some(host) => {
                            if crate::video_probe::is_video_picture_path(path) {
                                if !host.exists(path) {
                                    return Err(format!("asset not found: {path}"));
                                }
                                if let Some(d) =
                                    host.video_dimensions(path).map_err(|e| e.to_string())?
                                {
                                    return Ok(d);
                                }
                                if let Ok(bytes) = host.read_bytes(path)
                                    && let Some(d) =
                                        crate::video_probe::probe_video_dimensions(&bytes)
                                {
                                    return Ok(d);
                                }
                                return Ok(viewport);
                            }
                            host.image_dimensions(path).map_err(|e| e.to_string())
                        }
                        None => Ok([48, 48]),
                    }
                };
                let res = pictures.execute(150, &cmd.args, &resolved, &text, &mut dims);
                if has_xy_img && res.is_err() {
                    pictures.set_pending_dynamic_rgba(None);
                }
                Ok(res?)
            }
        }
        151 | 290 => {
            let flags = resolved.first().copied().unwrap_or(0);
            let target = flags & 0x0F;
            // IDA `sub_A12A00` (`0xA12A51`, `0xA12FA5`, `0xA13BD3`, `0xA13C75`):
            // bits `4..=11` (`(flags >> 4) & 0xFF`) select mode; bits `12..=31` are ignored in ALL targets.
            let mode = ((flags as u32) >> 4) & 0xFF;
            let is_char_effect = cmd.opcode == 290 && target == 1;
            let is_screen_mask = cmd.opcode == 290 && target == 3;
            let path = if is_char_effect || (is_screen_mask && matches!(mode, 5 | 6)) {
                let raw = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
                world.expand_text(raw, ctx)?
            } else {
                String::new()
            };
            for (idx, v) in resolved.iter_mut().enumerate().skip(1) {
                // IDA §3.1 RAW literal slots (not passed through `sub_9EB6D0`):
                // - `chara` modes `8, 10..=14, 18`: `args[4]` (`param0`) is RAW
                // - `chara` mode `52` (`0x341`): `args[5]` (`layer_mode`) & `args[6]` (`ignore_zoom`) are RAW
                // - `mask` modes `5, 6`: `args[6]` (`origin`) is RAW
                let is_raw_slot = (is_char_effect && matches!(mode, 8 | 10..=14 | 18) && idx == 4)
                    || (is_char_effect && mode == 52 && matches!(idx, 5 | 6))
                    || (is_screen_mask && matches!(mode, 5 | 6) && idx == 6);
                if is_raw_slot {
                    continue;
                }
                *v = world.resolve_operand_mut(*v, ctx)?;
            }
            if is_char_effect {
                if let Some(map_scene) = scene {
                    if mode == 52 {
                        // `290[chara] 0x341`: Attach / detach picture to/from actor (`kalwud_372`
                        // `loc_A13B91 -> sub_9EA6E0 / sub_9D75B0 / sub_98D4C0`, §3.4).
                        let raw_target = resolved
                            .get(2)
                            .copied()
                            .unwrap_or(crate::scene::PLAYER_ACTOR_ID);
                        let pic_id = resolved.get(4).copied().unwrap_or(0);
                        let raw_layer_mode = resolved.get(5).copied().unwrap_or(0);
                        let raw_ignore_zoom = resolved.get(6).copied().unwrap_or(0);
                        if let Some(actor_id) =
                            map_scene.resolve_actor_id_for_context(raw_target, ctx)
                        {
                            pictures.execute_actor_picture_attach_ext(
                                actor_id,
                                pic_id,
                                raw_layer_mode,
                                raw_ignore_zoom != 0,
                            );
                            pictures.sync_attached_actor_positions_ext(|aid, ground| {
                                if ground {
                                    map_scene.actor_ground_screen_position(aid)
                                } else {
                                    map_scene.actor_screen_position(aid)
                                }
                            });
                        }
                    } else {
                        map_scene.execute_character_effect_290(
                            flags & 0x0FFF,
                            &resolved,
                            &path,
                            ctx,
                        );
                        map_scene.sync_actor_props_to_world(world);
                    }
                }
                return Ok(MediaOutcome::Applied);
            }
            let mut dims = |path: &str| -> Result<[u32; 2], String> {
                match assets.as_deref_mut() {
                    Some(host) => host.image_dimensions(path).map_err(|e| e.to_string()),
                    None => Ok([48, 48]),
                }
            };
            let mut raw_for_pic;
            let raw_slice: &[i32] =
                if cmd.opcode == 290 && !cmd.args.is_empty() && (flags & !0x0FFF) != 0 {
                    raw_for_pic = cmd.args.clone();
                    raw_for_pic[0] = flags & 0x0FFF;
                    &raw_for_pic
                } else {
                    &cmd.args
                };
            if cmd.opcode == 290 && !resolved.is_empty() {
                resolved[0] = flags & 0x0FFF;
            }
            let outcome = pictures.execute(cmd.opcode, raw_slice, &resolved, &path, &mut dims)?;
            if is_screen_mask && let Some(map_scene) = scene {
                // IDA `sub_A12A00` (`0xA13D09..0xA143C8`, §3.2.2):
                // - `0x03` clears ONLY picture masks & mask buffer (NOT `actor.masked` or `map_masked`)!
                // - `0x73`/`0x83` toggles `actor.masked` with `-1` -> `ctx.event_id` self resolution.
                // - `0x93`/`0xA3` toggles `map_masked` (synced from `pictures.map_masked()`).
                if matches!(mode, 7 | 8) && resolved.len() >= 4 {
                    map_scene.set_actors_masked_with_self(
                        resolved[2],
                        resolved[3],
                        mode == 7,
                        ctx.event_id,
                    );
                }
                map_scene.set_map_masked(pictures.map_masked());
            }
            Ok(outcome)
        }
        160..=162 => {
            if cmd.opcode == 160 && resolved.len() > 2 {
                resolved[2] = world.resolve_operand_mut(resolved[2], ctx)?;
            }
            let path = if cmd.opcode == 160 && resolved.first().is_some_and(|&k| k >= 0) {
                world
                    .databases
                    .read_text(crate::arithmetic::DatabaseAddress {
                        kind: crate::arithmetic::DatabaseKind::System,
                        type_id: 11,
                        row: resolved[0] as usize,
                        field: 0,
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let mut dims = |path: &str| -> Result<[u32; 2], String> {
                match assets.as_deref_mut() {
                    Some(host) => host.image_dimensions(path).map_err(|e| e.to_string()),
                    None => Ok([48, 48]),
                }
            };
            Ok(pictures.execute(cmd.opcode, &cmd.args, &resolved, &path, &mut dims)?)
        }
        _ => Ok(MediaOutcome::Applied),
    }
}

/// Translates DirectInput (`DIK_*`) scancodes into printable ASCII characters for interactive
/// `op=122 source_mode == 3` text input (`#37`, CLI scancodes & raw keyboard fallback).
fn dik_to_ascii(code: u8, shift: bool) -> Option<char> {
    let ch = match (code, shift) {
        (2, false) => '1',
        (2, true) => '!',
        (3, false) => '2',
        (3, true) => '@',
        (4, false) => '3',
        (4, true) => '#',
        (5, false) => '4',
        (5, true) => '$',
        (6, false) => '5',
        (6, true) => '%',
        (7, false) => '6',
        (7, true) => '^',
        (8, false) => '7',
        (8, true) => '&',
        (9, false) => '8',
        (9, true) => '*',
        (10, false) => '9',
        (10, true) => '(',
        (11, false) => '0',
        (11, true) => ')',
        (12, false) => '-',
        (12, true) => '_',
        (13, false) => '=',
        (13, true) => '+',
        (16, s) => {
            if s {
                'Q'
            } else {
                'q'
            }
        }
        (17, s) => {
            if s {
                'W'
            } else {
                'w'
            }
        }
        (18, s) => {
            if s {
                'E'
            } else {
                'e'
            }
        }
        (19, s) => {
            if s {
                'R'
            } else {
                'r'
            }
        }
        (20, s) => {
            if s {
                'T'
            } else {
                't'
            }
        }
        (21, s) => {
            if s {
                'Y'
            } else {
                'y'
            }
        }
        (22, s) => {
            if s {
                'U'
            } else {
                'u'
            }
        }
        (23, s) => {
            if s {
                'I'
            } else {
                'i'
            }
        }
        (24, s) => {
            if s {
                'O'
            } else {
                'o'
            }
        }
        (25, s) => {
            if s {
                'P'
            } else {
                'p'
            }
        }
        (26, false) => '[',
        (26, true) => '{',
        (27, false) => ']',
        (27, true) => '}',
        (30, s) => {
            if s {
                'A'
            } else {
                'a'
            }
        }
        (31, s) => {
            if s {
                'S'
            } else {
                's'
            }
        }
        (32, s) => {
            if s {
                'D'
            } else {
                'd'
            }
        }
        (33, s) => {
            if s {
                'F'
            } else {
                'f'
            }
        }
        (34, s) => {
            if s {
                'G'
            } else {
                'g'
            }
        }
        (35, s) => {
            if s {
                'H'
            } else {
                'h'
            }
        }
        (36, s) => {
            if s {
                'J'
            } else {
                'j'
            }
        }
        (37, s) => {
            if s {
                'K'
            } else {
                'k'
            }
        }
        (38, s) => {
            if s {
                'L'
            } else {
                'l'
            }
        }
        (39, false) => ';',
        (39, true) => ':',
        (40, false) => '\'',
        (40, true) => '"',
        (41, false) => '`',
        (41, true) => '~',
        (43, false) => '\\',
        (43, true) => '|',
        (44, s) => {
            if s {
                'Z'
            } else {
                'z'
            }
        }
        (45, s) => {
            if s {
                'X'
            } else {
                'x'
            }
        }
        (46, s) => {
            if s {
                'C'
            } else {
                'c'
            }
        }
        (47, s) => {
            if s {
                'V'
            } else {
                'v'
            }
        }
        (48, s) => {
            if s {
                'B'
            } else {
                'b'
            }
        }
        (49, s) => {
            if s {
                'N'
            } else {
                'n'
            }
        }
        (50, s) => {
            if s {
                'M'
            } else {
                'm'
            }
        }
        (51, false) => ',',
        (51, true) => '<',
        (52, false) => '.',
        (52, true) => '>',
        (53, false) => '/',
        (53, true) => '?',
        (57, _) => ' ',
        (71, _) => '7',
        (72, _) => '8',
        (73, _) => '9',
        (74, _) => '-',
        (75, _) => '4',
        (76, _) => '5',
        (77, _) => '6',
        (78, _) => '+',
        (79, _) => '1',
        (80, _) => '2',
        (81, _) => '3',
        (82, _) => '0',
        (83, _) => '.',
        _ => return None,
    };
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture::PictureManager;
    use wolf_data::{CommonMetadata, CommonTail, Span, TextEncoding, WolfString};

    fn ws(s: &str) -> WolfString {
        WolfString {
            span: Span::new(0, 0),
            raw: s.as_bytes().to_vec(),
            text: s.to_owned(),
            encoding: TextEncoding::Utf8,
        }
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

    fn common_event(
        id: u32,
        name: &str,
        cond_flags: u8,
        lhs: i32,
        rhs: i32,
        commands: Vec<RawCommand>,
        return_var: Option<i32>,
    ) -> CommonEvent {
        CommonEvent {
            span: Span::new(0, 0),
            id,
            unknown1: 0,
            unknown2: [0; 7],
            condition: CommonCondition {
                flags: cond_flags,
                encoded_lhs: lhs,
                raw_rhs: rhs,
                remaining: [0, 0],
            },
            name: ws(name),
            commands,
            metadata: CommonMetadata {
                unknown11: ws(""),
                description: ws(""),
                arg_names: vec![],
                arg_special_types: vec![],
                arg_choice_strings: vec![],
                arg_choice_values: vec![],
                unknown7: vec![],
                local_names: vec![],
                section_tail_marker: 0x91,
                unknown9: None,
                tail_marker: 0x92,
                tail: return_var.map(|rv| CommonTail {
                    label: ws("ret"),
                    return_var: rv,
                }),
            },
        }
    }

    #[test]
    fn compute_121_direct_indirect_range_and_branches_111_112() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();
        world.globals.set_string(0, "hello_wolf".into()).unwrap();

        // Program:
        // 0: V[0..=2] = 10 + 5 (ranged 121)
        // 1: V[10] = 2_000_002 (pointer to V[2])
        // 2: *V[10] += 7 (indirect dst -> V[2] = 22)
        // 3: 111 branch: if V[2] == 22 -> case 1 (set V[3] = 100) else V[3] = 999
        // 4: 112 string branch: if S[0] contains "wolf" -> set V[4] = 77
        let prog = vec![
            cmd(
                121,
                vec![2_000_000, 10, 5, 0x10000 | 0x04 | 0x08, 2],
                0,
                vec![],
            ),
            cmd(121, vec![2_000_010, 2_000_002, 0, 0x04 | 0x08], 0, vec![]),
            cmd(
                121,
                vec![2_000_010, 7, 0, 0x10 | 0x04 | 0x08 | (1 << 8)],
                0,
                vec![],
            ),
            cmd(111, vec![1, 2_000_002, 22, 0x10 | 2], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_003, 100, 0, 0x04 | 0x08], 1, vec![]),
            cmd(420, vec![0], 0, vec![]),
            cmd(121, vec![2_000_003, 999, 0, 0x04 | 0x08], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            cmd(
                112,
                vec![1, ((2u32 << 28) | 3_000_000) as i32],
                0,
                vec!["wolf"],
            ),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_004, 77, 0, 0x04 | 0x08], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ];
        lib.register_program(ProgramId::Named("calc".into()), "calc", prog);

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("calc".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        let report = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert!(report.diagnostics.is_empty());
        assert_eq!(world.globals.number(0), 15);
        assert_eq!(world.globals.number(1), 15);
        assert_eq!(world.globals.number(2), 22);
        assert_eq!(world.globals.number(3), 100);
        assert_eq!(world.globals.number(4), 77);
    }

    #[test]
    fn loops_break_continue_and_dynamic_variable_expanded_label_jump() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();
        world.globals.set_number(9, 2); // target suffix "L2"

        // Counted loop 5 times: skip iter when V[0]==3 (continue), break when V[0]==4,
        // then dynamically jump to label "L\v[9]" (matching dynamic label `212 "L\v[9]"`!)
        let prog = vec![
            cmd(179, vec![5], 0, vec![]), // pc 0: loop 5 times
            cmd(
                121,
                vec![2_000_000, 1, 0, 0x04 | 0x08 | (1 << 8)],
                1,
                vec![],
            ), // V[0] += 1
            cmd(111, vec![1, 2_000_000, 3, 0x10 | 2], 1, vec![]), // if V[0] == 3
            cmd(401, vec![1], 1, vec![]),
            cmd(176, vec![], 2, vec![]), // continue
            cmd(499, vec![], 1, vec![]),
            cmd(111, vec![1, 2_000_000, 4, 0x10 | 2], 1, vec![]), // if V[0] == 4
            cmd(401, vec![1], 1, vec![]),
            cmd(171, vec![], 2, vec![]), // break
            cmd(499, vec![], 1, vec![]),
            cmd(
                121,
                vec![2_000_001, 1, 0, 0x04 | 0x08 | (1 << 8)],
                1,
                vec![],
            ), // V[1] += 1 (iters 1, 2)
            cmd(498, vec![], 0, vec![]),
            // Dynamic label jump
            cmd(213, vec![], 0, vec!["L\\v[9]"]),
            cmd(121, vec![2_000_002, 999, 0, 0x04 | 0x08], 0, vec![]), // skipped!
            cmd(212, vec![], 0, vec!["L\\v[9]"]),
            cmd(121, vec![2_000_002, 42, 0, 0x04 | 0x08], 0, vec![]),
        ];
        lib.register_program(ProgramId::Named("loop_label".into()), "loop_label", prog);

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("loop_label".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(0), 4);
        assert_eq!(world.globals.number(1), 2);
        assert_eq!(world.globals.number(2), 42);
    }

    #[test]
    fn common_call_210_300_arg_binding_return_writeback_and_211_reserve() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();

        // Common 1 ("AddTwo"): cself[10] = cself[0] + cself[1]; return cself[10]
        let callee = common_event(
            1,
            "AddTwo",
            0,
            0,
            0,
            vec![
                cmd(121, vec![1_600_010, 1_600_000, 1_600_001, 0], 0, vec![]),
                cmd(172, vec![], 0, vec![]),
            ],
            Some(1_600_010),
        );
        // Common 2 (reserved via 211): sets V[50] = 555
        let reserved = common_event(
            2,
            "Deferred",
            0,
            0,
            0,
            vec![cmd(121, vec![2_000_050, 555, 0, 0x04 | 0x08], 0, vec![])],
            None,
        );
        // Caller: calls Common 1 by name (300) with args (13, 29) -> V[20], then reserves 500_002
        let caller = vec![
            cmd(
                300,
                vec![0, 0x100_0000 | 2, 13, 29, 2_000_020],
                0,
                vec!["AddTwo"],
            ),
            cmd(211, vec![500_002, 0], 0, vec![]),
        ];
        lib.register_common_event(&callee);
        lib.register_common_event(&reserved);
        lib.register_program(ProgramId::Named("caller".into()), "caller", caller);

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("caller".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        // Tick 1 executes caller + synchronous 300 call + enqueues 211 reservation
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(20), 42);
        assert_eq!(world.globals.number(50), 0);
        // Tick 2 schedules and runs reserved Common 2 on Main fiber
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(50), 555);
    }

    #[test]
    fn message_101_reveal_confirm_and_choice_102_with_cancel_421() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();
        world.systems.set_number(9, 30); // 1 unit per tick (Sys[9] controls 101 message speed)
        world.globals.set_string(0, "Hero".into()).unwrap();

        let prog = vec![
            cmd(101, vec![], 0, vec!["Hi \\s[0]!"]), // 8 chars ("Hi Hero!")
            cmd(102, vec![0x50 | 2], 0, vec!["Yes", "No"]), // 2 choices, cancel -> 421
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_001, 1, 0, 0x04 | 0x08], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_001, 2, 0, 0x04 | 0x08], 1, vec![]),
            cmd(421, vec![0], 0, vec![]),
            cmd(121, vec![2_000_001, 99, 0, 0x04 | 0x08], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ];
        lib.register_program(ProgramId::Named("ui".into()), "ui", prog);

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("ui".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        // Tick 1 enters 101 message; Sys[13] becomes 1
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.systems.number(13), 1);
        assert_eq!(vm.active_message().unwrap().expanded_text, "Hi Hero!");
        assert!(!vm.active_message().unwrap().is_fully_revealed());

        // First confirm edge fast-forwards reveal; because `101` is immediately followed by `102`,
        // completing reveal attaches `101` to `102` Choice immediately without an extra confirm!
        let mut confirm_in = InputState::default();
        confirm_in.logical.buttons = 1;
        // Release once so confirm edge is detected cleanly
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        vm.tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_message().unwrap().is_fully_revealed());
        assert_eq!(world.systems.number(12), 1);

        // Now simultaneously displaying the attached `101` message AND `102` Choice ["Yes", "No"]
        let ch = vm.active_choice().unwrap();
        assert_eq!(ch.options, vec!["Yes", "No"]);

        // Press cancel -> jumps to 421 cancel branch setting V[1] = 99 and closing both 102 & attached 101
        let mut cancel_in = InputState::default();
        cancel_in.logical.buttons = 2;
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        vm.tick(&lib, &mut world, &cancel_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_choice().is_none());
        assert!(vm.active_message().is_none());
        assert_eq!(world.systems.number(12), 0);
        assert_eq!(world.globals.number(1), 99);
    }

    #[test]
    fn input_123_wait_query_124_multifiber_budget_and_strict_vs_compat() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();

        // Parallel always common event (trigger_mode = 3) increments V[90] every tick after 180 wait(1)
        let parallel = common_event(
            5,
            "Counter",
            3,
            0,
            0,
            vec![
                cmd(
                    121,
                    vec![2_000_090, 1, 0, 0x04 | 0x08 | (1 << 8)],
                    0,
                    vec![],
                ),
                cmd(180, vec![1], 0, vec![]),
            ],
            None,
        );
        lib.register_common_event(&parallel);

        // Main waits for key 28 (123 keyboard wait) then queries picture 7 existence (124)
        let main_prog = vec![
            cmd(123, vec![2_000_000, 0x1000 | 0x100 | 0x80, 28], 0, vec![]),
            cmd(124, vec![2_000_001, 0x4000, 7, 9], 0, vec![]),
            cmd(9999, vec![], 0, vec![]), // unknown opcode to test Strict vs Compat
        ];
        lib.register_program(ProgramId::Named("main".into()), "main", main_prog);

        // Create undivided picture 7 so 124 returns 1
        let mut pics = PictureManager::new(320, 240).unwrap();
        let create_pic7 = [0, 7, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        pics.execute(150, &create_pic7, &create_pic7, "Picture/test.png", |_| {
            Ok([32, 32])
        })
        .unwrap();

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("main".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        // Tick 1: Main blocks on 123 key wait; Parallel common 5 spawns & increments V[90] to 1
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        let r1 = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert!(r1.diagnostics.is_empty());
        assert_eq!(world.globals.number(0), 0);
        assert_eq!(world.globals.number(90), 1);

        // Tick 2: Press key 28 -> Main wakes, runs 124 (V[1]=1), hits opcode 9999 -> Compat warning
        let mut inp = InputState::default();
        inp.set_key(28, true);
        let r2 = vm.tick(&lib, &mut world, &inp, &mut subs).unwrap();
        assert_eq!(world.globals.number(0), 1);
        assert_eq!(world.globals.number(1), 1);
        assert_eq!(r2.diagnostics.len(), 1);
        assert_eq!(r2.diagnostics[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(r2.diagnostics[0].code, "UNSUPPORTED_OPCODE");

        // Strict mode faults immediately on opcode 9999
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        lib.register_program(
            ProgramId::Named("bad".into()),
            "bad",
            vec![cmd(9999, vec![], 0, vec![])],
        );
        strict_vm
            .spawn(
                FiberKind::Main,
                ProgramId::Named("bad".into()),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        let err = strict_vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap_err();
        assert!(matches!(err, VmError::StrictFault { code, .. } if code == "UNSUPPORTED_OPCODE"));
    }

    #[test]
    fn global_instruction_budget_preempts_infinite_loop_and_resumes_cleanly() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();
        // Infinite 170 loop incrementing V[0] every pass
        let prog = vec![
            cmd(170, vec![], 0, vec![]),
            cmd(
                121,
                vec![2_000_000, 1, 0, 0x04 | 0x08 | (1 << 8)],
                1,
                vec![],
            ),
            cmd(498, vec![], 0, vec![]),
        ];
        lib.register_program(ProgramId::Named("spin".into()), "spin", prog);

        let mut vm = Vm::new(VmConfig {
            instruction_budget_per_tick: 50,
            ..VmConfig::default()
        });
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("spin".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let r1 = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert!(r1.budget_exhausted);
        assert_eq!(r1.instructions_executed, 50);
        let count_after_1 = world.globals.number(0);
        assert!(count_after_1 > 0);

        let r2 = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert!(r2.budget_exhausted);
        assert!(world.globals.number(0) > count_after_1);
    }

    #[test]
    fn end_to_end_vm_scene_audio_save_store_integration() {
        use crate::host::InMemorySaveStore;
        use crate::scene::{MapScene, PLAYER_ACTOR_ID};
        use wolf_data::{Map, MoveData, RouteCommand, TileSet};

        let mut world = WorldState::new();
        let mut audio = AudioController::new();
        let mut save_store = InMemorySaveStore::new();
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("Set"),
            images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
            tags: vec![0; 256],
            flags_marker: 0,
            flags: vec![0; 256],
        };
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("M0"),
            tileset: 0,
            width: 8,
            height: 8,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 64]),
            tiles_span: Span::new(0, 0),
            events: vec![],
        };
        let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();

        // Program: 201 move player right + 202 wait + 124 query player tile X + 130 transfer + 122 write save
        let mut move_cmd = cmd(201, vec![PLAYER_ACTOR_ID], 0, vec![]);
        move_cmd.terminator = 1;
        move_cmd.movement = Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 0x04,
            routes: vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 2, // right
                args: vec![],
            }],
        }));

        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Named("integration".into()),
            "integration",
            vec![
                move_cmd,
                cmd(202, vec![], 0, vec![]),
                cmd(124, vec![2_000_005, 0x1000, PLAYER_ACTOR_ID, 0], 0, vec![]), // player X tile
                cmd(130, vec![-1, 5, 6, 3, 0], 0, vec![]),
                cmd(122, vec![3_000_000, 0x000], 0, vec!["moved=\\v[5]"]),
                cmd(122, vec![3_000_000, 0x600], 0, vec!["Save/progress.txt"]),
            ],
        );

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("integration".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        for _ in 0..25 {
            scene
                .tick(&mut world, [320, 240], None, vm.input_policy, false)
                .unwrap();
            let mut subs = VmSubsystems {
                scene: Some(&mut scene),
                audio: Some(&mut audio),
                save_store: Some(&mut save_store),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap();
        }

        assert_eq!(world.globals.number(5), 3); // started at X=2, stepped right to X=3
        assert_eq!(scene.pending_transfer.as_ref().unwrap().map_id, 3);
        assert_eq!(
            save_store
                .read_named("Save/progress.txt")
                .unwrap()
                .as_deref(),
            Some(&b"moved=3"[..])
        );
    }

    #[test]
    fn message_rate_zero_does_not_stall_and_thresholds_are_one_based() {
        // Default Sys[11] == 0 => instant reveal, never stalls forever
        let mut msg_zero = MessageState::new("AB".into(), "AB".into(), 0, false).unwrap();
        assert!(msg_zero.is_fully_revealed());
        assert_eq!(msg_zero.visible_text(), "AB");
        assert!(msg_zero.tick(true)); // first confirm dismisses immediately

        // Progressive rate = 30 (1 unit/tick) with instant span and wait uses exact 1-based thresholds:
        // unit 0 is NOT visible at accumulator == 0.0; unit 1 ('A') appears on tick 1;
        // instant span \>BC\< jumps to 3 on tick 2; \w[2] pauses 2 ticks before 'D' (unit 4).
        let mut msg =
            MessageState::new(r"A\>BC\<\w[2]D".into(), r"A\>BC\<\w[2]D".into(), 30, false).unwrap();
        assert_eq!(msg.visible_text(), "");
        assert!(!msg.tick(false));
        assert_eq!(msg.visible_text(), "A");
        assert!(!msg.tick(false));
        assert_eq!(msg.visible_text(), "ABC");
        assert!(!msg.tick(false)); // wait frame 1
        assert_eq!(msg.visible_text(), "ABC");
        assert!(!msg.tick(false)); // wait frame 2
        assert_eq!(msg.visible_text(), "ABC");
        assert!(!msg.tick(false)); // resumes -> reveals 'D'
        assert_eq!(msg.visible_text(), "ABCD");
    }

    #[test]
    fn picture_150_uses_asset_host_dimensions_including_nine_slice_window() {
        use crate::host::HostError;

        struct MockAssets;
        impl AssetHost for MockAssets {
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                Err(HostError::NotFound(path.to_owned()))
            }
            fn exists(&self, _path: &str) -> bool {
                true
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
                match path {
                    "Picture/win.png" => Ok([36, 36]), // 36 % 3 == 0 valid 9-slice skin
                    "Picture/hero.png" => Ok([96, 128]),
                    _ => Err(HostError::NotFound(path.to_owned())),
                }
            }
        }

        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();
        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut assets = MockAssets;

        // 150 variant 0 (image) for pic 1 (96x128) + variant 3 (9-slice window 120x60) for pic 2 (36x36 skin)
        // + 124 query pic 1 width -> V[0], pic 1 height -> V[1], pic 2 width -> V[2]
        let prog = vec![
            cmd(
                150,
                vec![0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                0,
                vec!["Picture/hero.png"],
            ),
            cmd(
                150,
                vec![0x30, 2, 0, 120, 60, 0, 255, 10, 10, 100, 0],
                0,
                vec!["Picture/win.png"],
            ),
            cmd(124, vec![2_000_000, 0x4000, 1, 2], 0, vec![]),
            cmd(124, vec![2_000_001, 0x4000, 1, 3], 0, vec![]),
            cmd(124, vec![2_000_002, 0x4000, 2, 2], 0, vec![]),
        ];
        lib.register_program(ProgramId::Named("pics".into()), "pics", prog);

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("pics".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            assets: Some(&mut assets),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.globals.number(0), 96);
        assert_eq!(world.globals.number(1), 128);
        assert_eq!(world.globals.number(2), 120);
    }

    #[test]
    fn milestone2_opcodes_105_174_177_178_230_231_121_7arg_124_multiplexer_and_common_slot_return()
    {
        use crate::arithmetic::{DatabaseAddress, DatabaseKind};
        use crate::world::DatabaseValue;
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();
        // Load a 1-type Mutable DB so 7-arg 121 can write dynamically into CDB[0:1:0]
        world
            .databases
            .load(
                DatabaseKind::Mutable,
                &Database {
                    version: 0xC4,
                    is_utf8: true,
                    compressed: false,
                    had_guidelines_notice: false,
                    types: vec![DatabaseType {
                        span: Span::new(0, 0),
                        tag: 100_000,
                        extra: None,
                        fields: vec![1000],
                        rows: vec![
                            DatabaseRow {
                                span: Span::new(0, 0),
                                integers: vec![0],
                                strings: vec![],
                            },
                            DatabaseRow {
                                span: Span::new(0, 0),
                                integers: vec![10],
                                strings: vec![],
                            },
                        ],
                    }],
                    terminator: 0xC4,
                },
                None,
            )
            .unwrap();

        // Common 10: returns STRING cself[8] (native slot index `8`, NOT 1_600_008!)
        let str_ret = common_event(
            10,
            "ReturnStr",
            0,
            0,
            0,
            vec![
                cmd(122, vec![1_600_008, 0], 0, vec!["hello_\\cself[5]"]),
                // Query current common ID via 124 0x3000 3-arg selector 17 -> V[17]
                cmd(124, vec![2_000_017, 0x3000, 17], 0, vec![]),
            ],
            Some(8),
        );
        // Common 11: called relatively via 210 target `600_101` (cur_common=10 -> 10+1=11), returns NUMERIC slot `12`
        let num_ret = common_event(
            11,
            "ReturnNum",
            0,
            0,
            0,
            vec![cmd(121, vec![1_600_012, 321, 0, 0x04 | 0x08], 0, vec![])],
            Some(12),
        );
        // Common 10 wrapper calling Common 11 relatively (`600_101`) & testing 121 7-arg + 105/107/177/178/230/231/150/174
        let driver = common_event(
            10,
            "Driver",
            0,
            0,
            0,
            vec![
                // Call Common 11 relatively (600_101 = +1) -> V[30]
                cmd(210, vec![600_101, 0x0100_0000, 2_000_030], 0, vec![]),
                // Query current common ID (10) via 124 0x3000 3-arg selector 17 -> V[17]
                cmd(124, vec![2_000_017, 0x3000, 17], 0, vec![]),
                // 7-arg 121 dynamic write into Mutable DB base 1_100_000_000 (type=0, row=1, field=0) += 35 -> 45
                cmd(
                    121,
                    vec![1_100_000_000, 35, 0, 0x04 | 0x08 | (1 << 8), 0, 1, 0],
                    0,
                    vec![],
                ),
                // 150 variant 2 text picture with missing inline `\img[missing.png]` + 150 op=2 delete with args[4]=6579300
                cmd(
                    150,
                    vec![0x20, 5, 0, 1, 1, 1, 255, 10, 20, 100, 0],
                    0,
                    vec![r"\c[2]\E\img[missing.png]OK"],
                ),
                cmd(150, vec![0x0100_0002, 5, 0, 0, 6_579_300, 5], 0, vec![]),
                // 105, 107, 10001, 177, 178, 230, 231, 174
                cmd(105, vec![], 0, vec![]),
                cmd(107, vec![], 0, vec![]),
                cmd(10001, vec![], 0, vec![]),
                cmd(177, vec![], 0, vec![]),
                cmd(230, vec![], 0, vec![]),
                cmd(174, vec![], 0, vec![]),
            ],
            None,
        );
        // Register Common 9 for string-return test + Common 10/11
        let mut str_ret_ce = str_ret;
        str_ret_ce.id = 9;
        lib.register_common_event(&str_ret_ce);
        lib.register_common_event(&driver);
        lib.register_common_event(&num_ret);

        let caller = common_event(
            1,
            "Caller",
            0,
            0,
            0,
            vec![
                cmd(122, vec![1_600_005, 0], 0, vec!["wolf"]),
                // Call CE9 ("ReturnStr") passing cself[5] -> output into cself[5] (string return!)
                cmd(
                    300,
                    vec![0, 0x0100_0010, 1_600_005, 1_600_005],
                    0,
                    vec!["ReturnStr"],
                ),
                // Call CE10 ("Driver")
                cmd(210, vec![500_010, 0], 0, vec![]),
            ],
            None,
        );
        lib.register_common_event(&caller);

        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(1),
            VarContext {
                map_id: None,
                event_id: None,
                common_event: Some(1),
            },
            &lib,
        )
        .unwrap();
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        let report = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert!(report.diagnostics.is_empty());
        assert_eq!(world.commons.string(105), "hello_wolf");
        assert_eq!(world.globals.number(30), 321);
        assert_eq!(world.globals.number(17), 10);
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 1,
                    field: 0,
                })
                .unwrap(),
            DatabaseValue::Number(45)
        );
        assert!(!pics.picture_exists(5));
        assert!(vm.non_pic_paused);
        assert!(vm.allows_move_during_event());
        assert!(vm.return_to_title_requested);
    }

    #[test]
    fn milestone3_123_wait_yields_and_edge_gates_plus_102_empty_filter_and_offset_401() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();

        // 1. Loop { 123(wait, logical confirm 0x90) -> V[0]; V[1] += 1 }
        // Holding confirm across 5 ticks must NOT spin within a tick or repeat on held frames!
        let loop_prog = vec![
            cmd(170, vec![], 0, vec![]),
            cmd(123, vec![2_000_000, 0x90], 1, vec![]),
            cmd(
                121,
                vec![2_000_001, 1, 0, 0x04 | 0x08 | (1 << 8)],
                1,
                vec![],
            ),
            cmd(498, vec![], 0, vec![]),
        ];
        lib.register_program(ProgramId::Named("wait123".into()), "wait123", loop_prog);

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("wait123".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let mut confirm_in = InputState::default();
        confirm_in.logical.buttons = 1;
        // Tick 1: enters 123(wait) and yields immediately (even though confirm is down!)
        let r1 = vm
            .tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(!r1.budget_exhausted);
        assert_eq!(world.globals.number(1), 0);
        // Tick 2..4 while confirm stays held: already held on tick 1 -> no rising edge -> V[1] stays 0
        for _ in 0..3 {
            let r = vm
                .tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
                .unwrap();
            assert!(!r.budget_exhausted);
            assert_eq!(world.globals.number(1), 0);
        }
        // Tick 5: release confirm; Tick 6: press confirm -> rising edge wakes ONCE, increments V[1] to 1, yields at 123!
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        let r6 = vm
            .tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(!r6.budget_exhausted);
        assert_eq!(world.globals.number(0), 10);
        assert_eq!(world.globals.number(1), 1);
        // Tick 7 while confirm remains held: does NOT re-trigger!
        vm.tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(1), 1);

        // 2. 102 Choice with empty expanded options AND 2-based `401 args=[2, 3, 4, 5]` (Drago Noka / Shiori layout)
        let choice_prog = vec![
            cmd(
                102,
                vec![0x14], // count = 4, cancel = option 1 (orig index 0)
                0,
                vec!["", r"\E\f[50]Start", "", "Config"],
            ),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_010, 100, 0, 0x04 | 0x08], 1, vec![]),
            cmd(401, vec![3], 0, vec![]),
            cmd(121, vec![2_000_010, 200, 0, 0x04 | 0x08], 1, vec![]),
            cmd(401, vec![4], 0, vec![]),
            cmd(121, vec![2_000_010, 300, 0, 0x04 | 0x08], 1, vec![]),
            cmd(401, vec![5], 0, vec![]),
            cmd(121, vec![2_000_010, 400, 0, 0x04 | 0x08], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ];
        lib.register_program(
            ProgramId::Named("choice102".into()),
            "choice102",
            choice_prog,
        );

        let mut vm2 = Vm::default();
        vm2.spawn(
            FiberKind::Main,
            ProgramId::Named("choice102".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm2.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        let ch = vm2.active_choice().unwrap();
        // Empty slots hidden; cursor starts at visible index 0 ("\E\f[50]Start")
        assert_eq!(ch.options, vec![r"\E\f[50]Start", "Config"]);
        assert_eq!(ch.cursor, 0);
        // Confirming cursor 0 jumps to original option 1's branch (401 [3] -> V[10] = 200!)
        vm2.tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(10), 200);
    }

    #[test]
    fn input_control_126_nibble_layout_keeps_confirm_and_sub_while_blocking_dirs_and_cancel() {
        let mut world = WorldState::new();
        let mut lib = ProgramLibrary::new();
        // Matches The Boogie Man Map 1 Ev 1: `126 [754]` (`0x2F2`) disables dirs (0xF0) + Cancel (0x02),
        // keeping Confirm (0x01) + Sub (0x04) active for `123` polls and `101` message confirm!
        let prog = vec![
            cmd(126, vec![0x2F2], 0, vec![]),
            cmd(123, vec![2_000_001, 0x40], 0, vec![]), // poll Sub (0x40 -> 12)
            cmd(123, vec![2_000_002, 0x20], 0, vec![]), // poll Cancel (0x20 -> 0, masked by 0x02!)
            cmd(123, vec![2_000_003, 0x01], 0, vec![]), // poll dir4 (0x01 -> 0, masked by 0xF0!)
            cmd(123, vec![2_000_004, 0x10], 0, vec![]), // poll Confirm (0x10 -> 10)
        ];
        lib.register_program(ProgramId::Named("policy_test".into()), "policy_test", prog);
        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("policy_test".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let mut all_pressed = InputState::default();
        all_pressed.logical.buttons = 0x07; // Confirm + Cancel + Sub
        all_pressed.logical.directions[0] = 6; // Right
        vm.tick(&lib, &mut world, &all_pressed, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(1), 12); // Sub accepted!
        assert_eq!(world.globals.number(2), 0); // Cancel blocked!
        assert_eq!(world.globals.number(3), 0); // Direction blocked!
        assert_eq!(world.globals.number(4), 10); // Confirm accepted!
    }

    #[test]
    fn query_124_mouse_misc_3000_and_picture_hover_4000_selector8() {
        let mut world = WorldState::new();
        let mut lib = ProgramLibrary::new();
        let mut pics = PictureManager::new(1024, 576).unwrap();
        let create_btn = [0, 15_000, 0, 1, 1, 1, 255, 20, 500, 100, 0];
        pics.execute(150, &create_btn, &create_btn, "save_icon.png", |_| {
            Ok([64, 64])
        })
        .unwrap();

        // Main fiber running Common(65) paused on wait
        lib.register_program(
            ProgramId::Common(65),
            "MainMenu",
            vec![cmd(180, vec![10], 0, vec![])],
        );
        // Parallel fiber polling `124 0x3000` mouse/foreground-event & `124 0x4000` sel 8 hover
        lib.register_program(
            ProgramId::Common(223),
            "MousePoll",
            vec![
                cmd(124, vec![2_000_001, 0x3000, 7], 0, vec![]), // left click state (0/1/2)
                cmd(124, vec![2_000_002, 0x3000, 8], 0, vec![]), // right click state
                cmd(124, vec![2_000_003, 0x3000, 10], 0, vec![]), // wheel delta
                cmd(124, vec![2_000_004, 0x3000, 11], 0, vec![]), // delta X
                cmd(124, vec![2_000_005, 0x3000, 12], 0, vec![]), // delta Y
                cmd(124, vec![2_000_006, 0x3000, 18], 0, vec![]), // foreground Main event ID -> 500065
                cmd(124, vec![2_000_007, 0x3000, 20], 0, vec![]), // mouse X
                cmd(124, vec![2_000_008, 0x3000, 21], 0, vec![]), // mouse Y
                cmd(124, vec![2_000_009, 0x4000, 15_000, 8], 0, vec![]), // mouse on pic 15000
                cmd(180, vec![1], 0, vec![]),
            ],
        );

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(65),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.spawn(
            FiberKind::ParallelCommon { common_id: 223 },
            ProgramId::Common(223),
            VarContext {
                map_id: None,
                event_id: None,
                common_event: Some(223),
            },
            &lib,
        )
        .unwrap();

        // Tick 1: newly left-clicked on Save icon at (40, 536) with wheel +1
        let mut inp1 = InputState::default();
        inp1.pointer.position = [40.0, 536.0];
        inp1.pointer.buttons = 0x01;
        inp1.pointer.wheel_delta = 1;
        inp1.pointer.inside_viewport = true;
        {
            let mut subs = VmSubsystems {
                pictures: Some(&mut pics),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &inp1, &mut subs).unwrap();
        }
        assert_eq!(world.globals.number(1), 2); // newly pressed!
        assert_eq!(world.globals.number(2), 0);
        assert_eq!(world.globals.number(3), 1);
        assert_eq!(world.globals.number(4), 40);
        assert_eq!(world.globals.number(5), 536);
        assert_eq!(world.globals.number(6), 500_065);
        assert_eq!(world.globals.number(7), 40);
        assert_eq!(world.globals.number(8), 536);
        assert_eq!(world.globals.number(9), 1); // hovering over picture 15000!

        // Tick 2: still held, moved off picture to (200, 100)
        let mut inp2 = inp1;
        inp2.pointer.position = [200.0, 100.0];
        inp2.pointer.wheel_delta = 0;
        {
            let mut subs = VmSubsystems {
                pictures: Some(&mut pics),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &inp2, &mut subs).unwrap();
        }
        // Re-spawn parallel poll check on tick 3 (tick 2 woke from 180[1] and completed)
        vm.spawn(
            FiberKind::ParallelCommon { common_id: 223 },
            ProgramId::Common(223),
            VarContext {
                map_id: None,
                event_id: None,
                common_event: Some(223),
            },
            &lib,
        )
        .unwrap();
        let mut inp3 = inp2;
        inp3.pointer.position = [210.0, 90.0];
        {
            let mut subs = VmSubsystems {
                pictures: Some(&mut pics),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &inp3, &mut subs).unwrap();
        }
        assert_eq!(world.globals.number(1), 1); // held!
        assert_eq!(world.globals.number(4), 10); // delta X = 210 - 200
        assert_eq!(world.globals.number(5), -10); // delta Y = 90 - 100
        assert_eq!(world.globals.number(9), 0); // no longer inside pic 15000
    }

    #[test]
    fn keyboard_123_any_key_scan_returns_shifted_dik_codes() {
        let mut world = WorldState::new();
        let mut lib = ProgramLibrary::new();
        // `123 [dst, 0x100, 100]` (no `0x1000` filter -> any-key scan returning `100 + DIK_*`)
        // plus rising-edge mode (`0x20100`)
        let prog = vec![
            cmd(123, vec![2_000_001, 0x100, 100], 0, vec![]),
            cmd(123, vec![2_000_002, 0x20100, 100], 0, vec![]),
        ];
        lib.register_program(ProgramId::Common(66), "kb_scan", prog);

        let mut vm = Vm::default();
        // Tick 1: press X (`DIK_X = 45` -> `145`)
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(66),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        let mut inp = InputState::default();
        inp.set_key(45, true);
        vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(1), 145);
        assert_eq!(world.globals.number(2), 145);

        // Tick 2: still holding X (`145` on level poll, `0` on rising-edge poll)
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(66),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(1), 145);
        assert_eq!(world.globals.number(2), 0);

        // Tick 3: press Left Ctrl (`DIK_LCONTROL = 29` -> `129`) after releasing X
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(66),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        let mut inp_ctrl = InputState::default();
        inp_ctrl.set_key(29, true);
        vm.tick(&lib, &mut world, &inp_ctrl, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(1), 129);
        assert_eq!(world.globals.number(2), 129);
    }

    #[test]
    fn erase_event_173_resolves_target_stops_parallel_fiber_and_guards_map_mismatch() {
        use crate::scene::MapScene;
        use wolf_data::{
            Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
        };

        let make_page = |trigger: u8| Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: ws(""),
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions {
                trigger,
                conditions: [PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0x01,
            route_flags: 0,
            routes: vec![],
            commands: vec![],
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        };
        let make_ev = |id: u32, trigger: u8| MapEvent {
            span: Span::new(0, 0),
            id,
            name: ws(&format!("Ev{id}")),
            x: id,
            y: 0,
            pages: vec![make_page(trigger)],
        };
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("Set"),
            images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
            tags: vec![0; 256],
            flags_marker: 0,
            flags: vec![0; 256],
        };
        let map0 = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("M0"),
            tileset: 0,
            width: 8,
            height: 8,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 64]),
            tiles_span: Span::new(0, 0),
            events: vec![make_ev(0, 1), make_ev(1, 2), make_ev(2, 0)],
        };
        let mut world = WorldState::new();
        world.globals.set_number(50, 2); // variable-resolved erase target (`Ev 2`)
        let mut scene0 = MapScene::load(0, &map0, ts.clone(), None, [0, 0], &world).unwrap();

        let mut lib = ProgramLibrary::new();
        // Main (Map 0 Ev 0): erases explicit Ev 1 (`173 [1, 0]`), var-resolved Ev 2 (`173 [2_000_050, 0]`),
        // ignores player (`173 [-1, 0]`), warns gracefully on missing Ev 99 in Compat, then runs >64 ops
        // so round-robin would yield to ParallelMapEvent Ev 1 if `173` hadn't stopped it immediately!
        let mut main_cmds = vec![
            cmd(173, vec![1, 0], 0, vec![]),
            cmd(173, vec![2_000_050, 0], 0, vec![]),
            cmd(173, vec![-1, 0], 0, vec![]),
            cmd(173, vec![99, 0], 0, vec![]),
        ];
        for _ in 0..70 {
            main_cmds.push(cmd(121, vec![2_000_010, 1, 0, 0x100], 0, vec![])); // V[10] += 1
        }
        lib.register_program(
            ProgramId::MapPage {
                map_id: 0,
                event_id: 0,
                page_index: 0,
            },
            "m0_ev0",
            main_cmds,
        );
        // Parallel Ev 1 increments V[99] if it ever runs after Main erases it!
        lib.register_program(
            ProgramId::MapPage {
                map_id: 0,
                event_id: 1,
                page_index: 0,
            },
            "m0_ev1_parallel",
            vec![cmd(121, vec![2_000_099, 1, 0, 0x100], 0, vec![])],
        );

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 0,
                event_id: 0,
                page_index: 0,
            },
            VarContext {
                map_id: Some(0),
                event_id: Some(0),
                common_event: None,
            },
            &lib,
        )
        .unwrap();
        vm.spawn(
            FiberKind::ParallelMapEvent {
                map_id: 0,
                event_id: 1,
                page_index: 0,
            },
            ProgramId::MapPage {
                map_id: 0,
                event_id: 1,
                page_index: 0,
            },
            VarContext {
                map_id: Some(0),
                event_id: Some(1),
                common_event: None,
            },
            &lib,
        )
        .unwrap();

        let report = {
            let mut subs = VmSubsystems {
                scene: Some(&mut scene0),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap()
        };
        assert!(scene0.actor(1).unwrap().erased);
        assert!(scene0.actor(2).unwrap().erased);
        assert!(!scene0.actor(0).unwrap().erased);
        assert_eq!(world.globals.number(10), 70);
        assert_eq!(
            world.globals.number(99),
            0,
            "erased parallel Ev 1 must not run in the same tick"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "UNKNOWN_ERASE_EVENT")
        );

        // Map-mismatch guard: Map 0 Ev 0 executing trailing `173 [-2, 0]` after transferring to Map 1
        // must NOT erase Map 1 Ev 0!
        let map1 = Map {
            events: vec![make_ev(0, 1)],
            ..map0
        };
        let mut scene1 = MapScene::load(1, &map1, ts, None, [0, 0], &world).unwrap();
        lib.register_program(
            ProgramId::MapPage {
                map_id: 0,
                event_id: 0,
                page_index: 1,
            },
            "m0_ev0_tail",
            vec![cmd(173, vec![-2, 0], 0, vec![])],
        );
        vm.spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 0,
                event_id: 0,
                page_index: 1,
            },
            VarContext {
                map_id: Some(0),
                event_id: Some(0),
                common_event: None,
            },
            &lib,
        )
        .unwrap();
        {
            let mut subs = VmSubsystems {
                scene: Some(&mut scene1),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap();
        }
        assert!(
            !scene1.actor(0).unwrap().erased,
            "trailing 173 [-2, 0] from Map 0 Ev 0 must not erase Map 1 Ev 0"
        );
    }

    #[test]
    fn missing_common_call_210_300_warns_and_skips_in_compat_but_faults_in_strict() {
        let mut lib = ProgramLibrary::new();
        // Calls missing CE by name (`300`, with output_dst `V[1]`) and missing CE by ID (`210`),
        // then sets `V[2] = 77` to confirm execution continues in Compat while preserving `V[1]`.
        let prog = vec![
            cmd(
                300,
                vec![0, 0x100_0000, 2_000_001],
                0,
                vec!["RenamedMissingCommonEvent"],
            ),
            cmd(210, vec![500_999, 0], 0, vec![]),
            cmd(121, vec![2_000_002, 77, 0, 0], 0, vec![]),
        ];
        lib.register_program(ProgramId::Common(10), "caller", prog);

        // Compat mode: emits Warning diagnostics (`MISSING_COMMON_EVENT`), preserves V[1], runs V[2]=77
        let mut world = WorldState::new();
        world.globals.set_number(1, 123);
        let mut vm_compat = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm_compat
            .spawn(
                FiberKind::Main,
                ProgramId::Common(10),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        let report = vm_compat
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert_eq!(world.globals.number(1), 123);
        assert_eq!(world.globals.number(2), 77);
        let missing_diags: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "MISSING_COMMON_EVENT")
            .collect();
        assert_eq!(missing_diags.len(), 2);

        // Strict mode: faults immediately on missing `300` target
        let mut strict_world = WorldState::new();
        let mut vm_strict = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        vm_strict
            .spawn(
                FiberKind::Main,
                ProgramId::Common(10),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        let err = vm_strict
            .tick(
                &lib,
                &mut strict_world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, VmError::StrictFault { ref code, .. } if code == "MISSING_COMMON_EVENT")
        );
    }

    #[test]
    fn call_event_210_invokes_map_event_page_and_preserves_self_vars_and_return() {
        let mut lib = ProgramLibrary::new();
        // Map 9 Ev 5 page 1 calls Ev 0 page 1 (`210 [0, 1]`), then calls itself page 2 (`210 [-1, 2]`),
        // then calls missing Ev 0 page 9 (`210 [0, 9]`, skipped in Compat), then sets V[30] = 999.
        lib.register_program(
            ProgramId::MapPage {
                map_id: 9,
                event_id: 5,
                page_index: 1,
            },
            "map9_ev5_p1",
            vec![
                cmd(210, vec![0, 1], 0, vec![]),
                cmd(210, vec![-1, 2], 0, vec![]),
                cmd(210, vec![0, 9], 0, vec![]),
                cmd(121, vec![2_000_030, 999, 0, 0], 0, vec![]),
            ],
        );
        // Map 9 Ev 0 page 1 reads its OWN Self[0] (`1_100_000`) -> copies to V[10]
        lib.register_program(
            ProgramId::MapPage {
                map_id: 9,
                event_id: 0,
                page_index: 1,
            },
            "map9_ev0_p1",
            vec![cmd(121, vec![2_000_010, 1_100_000, 0, 0], 0, vec![])],
        );
        // Map 9 Ev 5 page 2 reads Ev 5's Self[0] (`1_100_000`) -> copies to V[20]
        lib.register_program(
            ProgramId::MapPage {
                map_id: 9,
                event_id: 5,
                page_index: 2,
            },
            "map9_ev5_p2",
            vec![cmd(121, vec![2_000_020, 1_100_000, 0, 0], 0, vec![])],
        );

        let mut world = WorldState::new();
        world.set_active_map(9);
        world
            .write_number(
                VarAddress::Event(0),
                42,
                VarContext {
                    map_id: Some(9),
                    event_id: Some(0),
                    common_event: None,
                },
            )
            .unwrap();
        world
            .write_number(
                VarAddress::Event(0),
                77,
                VarContext {
                    map_id: Some(9),
                    event_id: Some(5),
                    common_event: None,
                },
            )
            .unwrap();

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 9,
                event_id: 5,
                page_index: 1,
            },
            VarContext {
                map_id: Some(9),
                event_id: Some(5),
                common_event: None,
            },
            &lib,
        )
        .unwrap();

        let report = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert_eq!(world.globals.number(10), 42);
        assert_eq!(world.globals.number(20), 77);
        assert_eq!(world.globals.number(30), 999);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "MISSING_MAP_EVENT_PAGE")
        );

        // Strict mode faults on missing map event page `210 [0, 9]`
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        strict_vm
            .spawn(
                FiberKind::Main,
                ProgramId::MapPage {
                    map_id: 9,
                    event_id: 5,
                    page_index: 1,
                },
                VarContext {
                    map_id: Some(9),
                    event_id: Some(5),
                    common_event: None,
                },
                &lib,
            )
            .unwrap();
        let err = strict_vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, VmError::StrictFault { ref code, .. } if code == "MISSING_MAP_EVENT_PAGE")
        );
    }

    #[test]
    fn query_124_indirect_destination_0x10_writes_layer_tiles_through_pointer_without_pixel_scaling()
     {
        use crate::scene::MapScene;
        use wolf_data::{Database, DatabaseRow, DatabaseType, Map, TileSet};

        let mut world = WorldState::new();
        let cdb = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![1000, 1001, 1002],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![0, 0, 0],
                    strings: vec![],
                }],
            }],
            terminator: 0xC4,
        };
        world
            .databases
            .load(crate::arithmetic::DatabaseKind::Mutable, &cdb, None)
            .unwrap();

        // 16-slot WOLF 2.x tileset, 4x4 map with 3 layers:
        // cell (2, 1) has layer 0 = base tile 8 (slot 24), layer 1 = autotile group 2 (slot 1), layer 2 = base tile 3 (slot 19)
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("Set2x"),
            images: (0..16).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
            tags: vec![0; 64],
            flags_marker: 0,
            flags: vec![0; 64],
        };
        let mut tiles = vec![100_000; 3 * 4 * 4];
        let tile_idx = |layer: usize, x: usize, y: usize| (layer * 4 + x) * 4 + y;
        tiles[tile_idx(0, 2, 1)] = 8;
        tiles[tile_idx(1, 2, 1)] = 204_444;
        tiles[tile_idx(2, 2, 1)] = 3;
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("Farm"),
            tileset: 0,
            width: 4,
            height: 4,
            unknown: None,
            layers: 3,
            tiles: Some(tiles),
            tiles_span: Span::new(0, 0),
            events: vec![],
        };
        let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();

        // Store CDB[0:0:0..=2] pointers in cself[30..=32] (`1_100_000_000..=1_100_000_002`),
        // then query layers 0..=2 at tile (2, 1) with `0x52010`, `0x62010`, `0x72010` (`flags & 0x10` = indirect dst!).
        let ctx = VarContext {
            map_id: Some(0),
            event_id: None,
            common_event: Some(1),
        };
        world
            .write_number(
                VarAddress::Common {
                    common_id: 1,
                    slot: 30,
                },
                1_100_000_000,
                ctx,
            )
            .unwrap();
        world
            .write_number(
                VarAddress::Common {
                    common_id: 1,
                    slot: 31,
                },
                1_100_000_001,
                ctx,
            )
            .unwrap();
        world
            .write_number(
                VarAddress::Common {
                    common_id: 1,
                    slot: 32,
                },
                1_100_000_002,
                ctx,
            )
            .unwrap();
        world
            .write_number(
                VarAddress::Common {
                    common_id: 1,
                    slot: 12,
                },
                2,
                ctx,
            )
            .unwrap();
        world
            .write_number(
                VarAddress::Common {
                    common_id: 1,
                    slot: 13,
                },
                1,
                ctx,
            )
            .unwrap();

        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Common(1),
            "copy_map_to_cdb",
            vec![
                cmd(
                    124,
                    vec![1_600_030, 0x52010, 1_600_012, 1_600_013],
                    0,
                    vec![],
                ),
                cmd(
                    124,
                    vec![1_600_031, 0x62010, 1_600_012, 1_600_013],
                    0,
                    vec![],
                ),
                cmd(
                    124,
                    vec![1_600_032, 0x72010, 1_600_012, 1_600_013],
                    0,
                    vec![],
                ),
            ],
        );

        let mut vm = Vm::default();
        vm.spawn(FiberKind::Main, ProgramId::Common(1), ctx, &lib)
            .unwrap();
        {
            let mut subs = VmSubsystems {
                scene: Some(&mut scene),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap();
        }
        // Pointers in cself[30..=32] must stay intact!
        assert_eq!(
            world
                .read_number(
                    VarAddress::Common {
                        common_id: 1,
                        slot: 30
                    },
                    ctx
                )
                .unwrap(),
            1_100_000_000
        );
        // CDB[0:0:0..=2] must receive the exact 16-slot tileset indices [24, 1, 19]!
        assert_eq!(
            world
                .read_number(
                    VarAddress::Database(
                        crate::arithmetic::DatabaseAddress::decode(1_100_000_000).unwrap()
                    ),
                    ctx
                )
                .unwrap(),
            24
        );
        assert_eq!(
            world
                .read_number(
                    VarAddress::Database(
                        crate::arithmetic::DatabaseAddress::decode(1_100_000_001).unwrap()
                    ),
                    ctx
                )
                .unwrap(),
            1
        );
        assert_eq!(
            world
                .read_number(
                    VarAddress::Database(
                        crate::arithmetic::DatabaseAddress::decode(1_100_000_002).unwrap()
                    ),
                    ctx
                )
                .unwrap(),
            19
        );
    }

    #[test]
    fn vm_290_screen_mask_0x73_0x83_targets_map_actors_not_pictures_and_0x03_clears_both() {
        use wolf_data::{
            Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, Span,
            TextEncoding, TileSet, WolfString,
        };
        let ws = |s: &str| {
            WolfString::from_raw(
                s.as_bytes().to_vec(),
                Span::new(0, 0),
                TextEncoding::Utf8,
                true,
            )
        };
        let mut world = WorldState::new();
        let page = Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: ws("CharaChip/ghost.png"),
                direction: 0,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions {
                raw: vec![],
                trigger: 0,
                conditions: [PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0,
            route_flags: 0,
            routes: vec![],
            commands: vec![],
            features_count: 0,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            extra_features: vec![],
            page_transfer: None,
        };
        let ev12 = MapEvent {
            span: Span::new(0, 0),
            id: 12,
            name: ws("<MASK>Ghost"),
            x: 1,
            y: 1,
            pages: vec![page],
        };
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("MaskMap"),
            tileset: 0,
            width: 4,
            height: 4,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 16]),
            tiles_span: Span::new(0, 0),
            events: vec![ev12],
        };
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("ts"),
            images: vec![ws(""); 16],
            tags: vec![0; 32],
            flags_marker: 0,
            flags: vec![0; 32],
        };
        let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
        let mut pictures = PictureManager::new(320, 240).unwrap();

        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Common(1),
            "mask_test",
            vec![
                // Create picture 12 (same numeric ID as MapEvent 12 to prove zero cross-talk!)
                cmd(
                    150,
                    vec![0, 12, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                    0,
                    vec!["ui.png"],
                ),
                // 0x73 enables ScreenMask ONLY on MapEvent 12 (NOT Picture 12!)
                cmd(290, vec![0x73, 0, 12, 12, 0, 0, 0], 0, vec![""]),
                // 0x13 enables ScreenMask on Picture 12
                cmd(290, vec![0x13, 0, 12, 12, 0, 0, 0], 0, vec![""]),
            ],
        );

        let ctx = VarContext {
            map_id: Some(0),
            event_id: None,
            common_event: Some(1),
        };
        let mut vm = Vm::default();
        vm.spawn(FiberKind::Main, ProgramId::Common(1), ctx, &lib)
            .unwrap();
        {
            let mut subs = VmSubsystems {
                scene: Some(&mut scene),
                pictures: Some(&mut pictures),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap();
        }
        assert!(scene.events[&12].actor.masked);
        assert!(pictures.emit_render_scene(vec![]).unwrap().quads[0].masked);

        // 0x83 disables ScreenMask on MapEvents 0..=9999 while keeping Picture 12 masked!
        lib.register_program(
            ProgramId::Common(2),
            "unmask_events",
            vec![cmd(290, vec![0x83, 0, 0, 9999, 0, 0, 0], 0, vec![""])],
        );
        vm.spawn(FiberKind::Main, ProgramId::Common(2), ctx, &lib)
            .unwrap();
        {
            let mut subs = VmSubsystems {
                scene: Some(&mut scene),
                pictures: Some(&mut pictures),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap();
        }
        assert!(!scene.events[&12].actor.masked);
        assert!(pictures.emit_render_scene(vec![]).unwrap().quads[0].masked);

        // Re-enable event 12 mask then run `0x03` (reset mask screen):
        // IDA `kalwud_exe/Game.exe` `sub_A12A00` `0xA13D09..0xA13E03` (§3.2.2):
        // `0x03` clears ONLY picture masks & mask buffer/cache, preserving `actor.masked` & `map_masked`.
        lib.register_program(
            ProgramId::Common(3),
            "clear_all",
            vec![
                cmd(290, vec![0x73, 0, 12, 12, 0, 0, 0], 0, vec![""]),
                cmd(290, vec![0x03, 0, 0, 0, 0, 0, 0], 0, vec![""]),
            ],
        );
        vm.spawn(FiberKind::Main, ProgramId::Common(3), ctx, &lib)
            .unwrap();
        {
            let mut subs = VmSubsystems {
                scene: Some(&mut scene),
                pictures: Some(&mut pictures),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap();
        }
        assert!(
            scene.events[&12].actor.masked,
            "IDA 0xA13D09: 290[mask] 0x03 clears picture masks only, preserving actor.masked"
        );
        assert!(!pictures.emit_render_scene(vec![]).unwrap().quads[0].masked);
    }

    #[test]
    fn parallel_common_cancels_when_trigger_condition_becomes_false() {
        let mut world = WorldState::new();
        let mut lib = ProgramLibrary::new();
        // Trigger: mode=2 (Parallel-if), op=2 (==), lhs=cself[99] (1_600_099), rhs=1.
        lib.commons.insert(
            132,
            CommonProgramMeta {
                id: 132,
                name: "skip_loop".to_owned(),
                condition: CommonCondition {
                    flags: 34, // (2 << 4) | 2 => op==2, mode==2
                    encoded_lhs: 1_600_099,
                    raw_rhs: 1,
                    remaining: [0, 0],
                },
                return_var: None,
            },
        );
        lib.register_program(
            ProgramId::Common(132),
            "skip_loop",
            vec![
                // Infinite loop incrementing V[0] (2_000_000) and waiting 1 tick
                cmd(170, vec![], 0, vec![]),
                cmd(121, vec![2_000_000, 1, 0, 256], 1, vec![]),
                cmd(180, vec![1], 1, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        );

        let ctx = VarContext::default();
        let mut vm = Vm::default();
        // Initially cself[99] == 0: parallel common must not spawn.
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 0);
        assert!(vm.fibers().is_empty());

        // Enable trigger (cself[99] = 1): parallel common spawns and increments V[0] each tick.
        world
            .write_number(
                VarAddress::Common {
                    common_id: 132,
                    slot: 99,
                },
                1,
                ctx,
            )
            .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 1);
        assert_eq!(vm.fibers().len(), 1);

        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 2);

        // Clear trigger (cself[99] = 0): parallel common MUST cancel immediately on the next tick
        // instead of surviving as a zombie fiber!
        world
            .write_number(
                VarAddress::Common {
                    common_id: 132,
                    slot: 99,
                },
                0,
                ctx,
            )
            .unwrap();
        for _ in 0..3 {
            vm.tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        }
        assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 2);
        assert!(vm.fibers().is_empty());

        // Re-enabling trigger spawns a fresh parallel common fiber.
        world
            .write_number(
                VarAddress::Common {
                    common_id: 132,
                    slot: 99,
                },
                1,
                ctx,
            )
            .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 3);
        assert_eq!(vm.fibers().len(), 1);
    }

    #[test]
    fn milestone6_sys12_sys13_sys20_same_tick_parallel_cancel_125_latch_and_face_prefix() {
        let mut world = WorldState::new();
        let mut lib = ProgramLibrary::new();
        let ctx = VarContext::default();

        // 1. Conditional ParallelCommon (CE#137, trigger_mode=2 when V[50]==1): increments V[51]
        //    and waits 1 tick. When Main sets V[50]=0 on the same tick, CE#137 must NOT run a stale step!
        lib.register_common_event(&common_event(
            137,
            "playtime",
            (2 << 4) | 2, // mode=2 (parallel if), op=2 (==)
            2_000_050,
            1,
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(121, vec![2_000_051, 1, 0, 256], 1, vec![]),
                cmd(180, vec![1], 1, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
            None,
        ));
        // 2. Always-parallel menu listener (CE#66, trigger_mode=3): if Sys[13]==0 && KeyX, sets V[66]+=1.
        //    When Main finishes on a tick where KeyX is held, Sys[13] must stay 1 during that tick's
        //    parallel pass so CE#66 never re-opens the menu on the closing tick!
        lib.register_common_event(&common_event(
            66,
            "menu_key",
            3, // mode=3 (always parallel)
            0,
            0,
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(111, vec![1, 9_000_013, 0, 0x10 | 2], 1, vec![]),
                cmd(401, vec![1], 1, vec![]),
                cmd(123, vec![2_000_065, 0x20], 2, vec![]), // poll Cancel (11)
                cmd(111, vec![1, 2_000_065, 11, 0x10 | 2], 2, vec![]),
                cmd(401, vec![1], 2, vec![]),
                cmd(121, vec![2_000_066, 1, 0, 256], 3, vec![]),
                cmd(499, vec![], 2, vec![]),
                cmd(499, vec![], 1, vec![]),
                cmd(180, vec![1], 1, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
            None,
        ));
        // 3. Main program: sets V[50]=0 (disabling CE#137 mid-tick!), shows `@3\nFirst`, then `Second`
        //    (preserving Sys[0]=3), then `@Alice: hi` (unstripped), then 102 Choice, then waits 1 tick.
        let main_prog = vec![
            cmd(121, vec![2_000_050, 0, 0, 0], 0, vec![]), // disable CE#137 on same tick!
            cmd(101, vec![], 0, vec!["@3\nFirst"]),
            cmd(101, vec![], 0, vec!["Second"]),
            cmd(101, vec![], 0, vec!["@Alice: hi"]),
            cmd(102, vec![0x02], 0, vec!["OptA", "OptB"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_070, 10, 0, 0], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_070, 20, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
        ];
        lib.register_program(ProgramId::Named("m6_main".into()), "m6_main", main_prog);

        // Start CE#137 active for 1 tick (V[50] = 1 -> V[51] becomes 1)
        world.globals.set_number(50, 1);
        let mut vm = Vm::default();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(51), 1);
        assert_eq!(world.systems.number(12), 0);
        assert_eq!(world.systems.number(13), 0);
        assert_eq!(world.systems.number(20), -1);

        // Spawn Main: on this same tick Main disables CE#137 (V[50]=0) and enters `@3\nFirst`!
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("m6_main".into()),
            ctx,
            &lib,
        )
        .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        // CE#137 must have been cancelled BEFORE stepping -> V[51] stays 1 (no stale increment)!
        assert_eq!(world.globals.number(51), 1);
        assert_eq!(world.systems.number(0), 3);
        assert_eq!(world.systems.number(12), 1);
        assert_eq!(world.systems.number(13), 1);
        assert_eq!(world.systems.number(20), -1);
        assert_eq!(vm.active_message().unwrap().expanded_text, "First");

        // Advance past "First" -> "Second" must preserve Sys[0] == 3
        let mut confirm = InputState::default();
        confirm.logical.buttons = 1;
        // Fast-forward & dismiss "First" (rate=0 -> instant reveal)
        vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.systems.number(0), 3);
        assert_eq!(world.systems.number(12), 1);
        assert_eq!(vm.active_message().unwrap().expanded_text, "Second");

        // Dismiss "Second" -> "@Alice: hi" must NOT strip non-integer prefix or clobber Sys[0];
        // because rate=0 (instant reveal) and it is immediately followed by `102`, it attaches
        // directly to the `102` Choice on the same tick (`Sys[12]=1, Sys[13]=1, Sys[20]=0`)!
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.systems.number(0), 3);
        assert_eq!(vm.active_message().unwrap().expanded_text, "@Alice: hi");
        assert_eq!(world.systems.number(12), 1);
        assert_eq!(world.systems.number(13), 1);
        assert_eq!(world.systems.number(20), 0);

        // Emit `125 [0x10]` (Down) via a parallel fiber on Tick N -> must latch into Tick N+1
        // and move 102 Choice cursor 0 -> 1 (`Sys[20] == 1`)!
        lib.register_common_event(&common_event(
            224,
            "sim_down",
            (2 << 4) | 2,
            2_000_080,
            1,
            vec![
                cmd(125, vec![0x10], 0, vec![]),
                cmd(121, vec![2_000_080, 0, 0, 0], 0, vec![]),
            ],
            None,
        ));
        world.globals.set_number(80, 1);
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        // Latched for next tick:
        assert_eq!(vm.input_policy.simulated_buttons, 0x10);
        assert_eq!(world.systems.number(20), 0);
        // Next tick: advance_waits consumes latched 0x10 -> cursor moves 0 -> 1, then clears!
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.systems.number(20), 1);
        assert_eq!(vm.input_policy.simulated_buttons, 0);

        // Confirm OptB via `125 [0x01]` -> enters final `180 [1]` wait (Sys[13] still 1, Sys[20] == -1!)
        vm.input_policy.simulated_buttons = 0x01;
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(70), 20);
        assert_eq!(world.systems.number(20), -1);
        assert_eq!(world.systems.number(13), 1);

        // Final tick: Main finishes while Cancel (KeyX) is pressed. Sys[13] MUST remain 1 during
        // that tick's parallel pass so CE#66 does NOT trigger (`V[66] == 0`), then drops to 0 at tick end!
        let mut cancel = InputState::default();
        cancel.logical.buttons = 2;
        vm.tick(&lib, &mut world, &cancel, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(
            world.globals.number(66),
            0,
            "CE#66 must not trigger on Main's closing tick"
        );
        assert_eq!(
            world.systems.number(13),
            0,
            "Sys[13] drops to 0 after Main finishes"
        );

        // Next tick with Cancel pressed while idle: NOW CE#66 sees Sys[13] == 0 and fires!
        vm.tick(&lib, &mut world, &cancel, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(66), 1);

        // 4. `150` variant-2 text picture honors `Sys[8]` default font size.
        world.systems.set_number(8, 10);
        let mut pics = PictureManager::new(320, 240).unwrap();
        let tp_cmd = cmd(
            150,
            vec![0x20, 50, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            0,
            vec!["TinyText"],
        );
        exec_picture_command(&tp_cmd, &mut pics, None, &mut world, ctx, None, None).unwrap();
        let sc = pics.emit_render_scene(vec![]).unwrap();
        let ov = sc
            .text_overlays
            .iter()
            .find(|o| o.picture_id == 50)
            .unwrap();
        assert_eq!(ov.font_size, 10);
    }

    #[test]
    fn wave2_124_compound_ops_official_4000_selectors_3000_audio_sel14_sys108_syss25_and_281_wait()
    {
        use wolf_data::{Database, DatabaseRow, DatabaseType, Map, TileSet};

        let mut world = WorldState::new();
        // Seed SysDB type 1 (BGM) row 2 and type 2 (BGS) row 4
        let make_audio_type = |path: &str, count: usize| DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![2000, 1000, 1001, 1002],
            rows: (0..count)
                .map(|_| DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![85, 110, 0],
                    strings: vec![ws(path)],
                })
                .collect(),
        };
        world
            .databases
            .load(
                crate::arithmetic::DatabaseKind::System,
                &Database {
                    version: 0xC4,
                    is_utf8: true,
                    compressed: false,
                    had_guidelines_notice: false,
                    types: vec![
                        make_audio_type("", 1),
                        make_audio_type("BGM/theme.ogg", 3),
                        make_audio_type("BGS/rain.ogg", 5),
                    ],
                    terminator: 0xC4,
                },
                None,
            )
            .unwrap();

        let mut audio = AudioController::new();
        let mut pics = PictureManager::new(640, 360).unwrap();
        // Create picture 10: 60x40 divided 3x2 (pattern cell=2), opacity=180, scale_x=150, scale_y=75, angle=450
        let create_p10 = [
            0x0030_0000,
            10,
            0,
            3,
            2,
            2,
            180,
            100,
            50,
            150,
            450,
            0,
            0,
            0,
            0,
            100,
            100,
            100,
            75,
        ];
        pics.execute(150, &create_p10, &create_p10, "Pic/box.png", |_| {
            Ok([180, 80])
        })
        .unwrap();

        // Map 12x10 with blocked base tile 1 at (2, 1) and (3, 1)
        let mut ts = TileSet {
            span: Span::new(0, 0),
            name: ws("TS"),
            images: vec![ws("base.png"); 32],
            tags: vec![0; 64],
            flags_marker: 0,
            flags: vec![0; 64],
        };
        ts.flags[33] = 0x0F; // base tile 1 blocked
        let mut tiles = vec![0i32; 12 * 10];
        tiles[2 * 10 + 1] = 1;
        tiles[3 * 10 + 1] = 1;
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("Wave2Map"),
            tileset: 0,
            width: 12,
            height: 10,
            unknown: None,
            layers: 1,
            tiles: Some(tiles),
            tiles_span: Span::new(0, 0),
            events: vec![],
        };
        let mut scene = MapScene::load(1, &map, ts, None, [5, 5], &world).unwrap();

        // Program called from MapPage(1, event_id=42, page=0) -> calls CE#7 which queries `124 0x3000 sel=14`!
        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Common(7),
            "CE7",
            vec![
                // 124 0x3000 sel=14 -> must return caller Map Event ID 42!
                cmd(124, vec![2_000_030, 0x3000, 14], 0, vec![]),
            ],
        );
        lib.register_program(
            ProgramId::MapPage {
                map_id: 1,
                event_id: 42,
                page_index: 0,
            },
            "MapEv42",
            vec![
                // Start BGM row 2 (seek=500) & BGS row 4 via `140`
                cmd(140, vec![0x0100_0000, 0, 2, 500], 0, vec![]),
                cmd(140, vec![0x0100_0010, 0, 4, 250], 0, vec![]),
                // Query 0x3000 audio selectors 1..=4
                cmd(124, vec![2_000_001, 0x3000, 1], 0, vec![]),
                cmd(124, vec![2_000_002, 0x3000, 2], 0, vec![]),
                cmd(124, vec![2_000_003, 0x3000, 3], 0, vec![]),
                cmd(124, vec![2_000_004, 0x3000, 4], 0, vec![]),
                // Query 0x4000 official selectors 2,3,4,5,6,7,11,12 (base cell is 180/3=60 x 80/2=40)
                cmd(124, vec![2_000_010, 0x4000, 10, 2], 0, vec![]), // width = 60
                cmd(124, vec![2_000_011, 0x4000, 10, 3], 0, vec![]), // height = 40
                cmd(124, vec![2_000_012, 0x4000, 10, 4], 0, vec![]), // pattern = 2
                cmd(124, vec![2_000_013, 0x4000, 10, 5], 0, vec![]), // opacity = 180
                cmd(124, vec![2_000_014, 0x4000, 10, 6], 0, vec![]), // rotation = 450
                cmd(124, vec![2_000_015, 0x4000, 10, 7], 0, vec![]), // scale = 150
                cmd(124, vec![2_000_016, 0x4000, 10, 11], 0, vec![]), // scale_x = 150
                cmd(124, vec![2_000_017, 0x4000, 10, 12], 0, vec![]), // scale_y = 75
                // Universal compound assignment:
                // - V[20] = 1200; 124 0x4400 (div by width 60) -> V[20] = 20!
                cmd(121, vec![2_000_020, 1200, 0, 0], 0, vec![]),
                cmd(124, vec![2_000_020, 0x4400, 10, 2], 0, vec![]),
                // - V[21] = 60; 124 0x4300 sel=11 (*= scale_x 150) -> V[21] = 9000!
                cmd(121, vec![2_000_021, 60, 0, 0], 0, vec![]),
                cmd(124, vec![2_000_021, 0x4300, 10, 11], 0, vec![]),
                // - V[22] = 0; 124 0x0002_2100 (+= blocked tile) on (2,1) & (3,1) -> V[22] = 2!
                cmd(121, vec![2_000_022, 0, 0, 0], 0, vec![]),
                cmd(124, vec![2_000_022, 0x0002_2100, 2, 1], 0, vec![]),
                cmd(124, vec![2_000_022, 0x0002_2100, 3, 1], 0, vec![]),
                // - V[23] = 100; 124 0x1200 (-= player tile X=5) -> V[23] = 95!
                cmd(121, vec![2_000_023, 100, 0, 0], 0, vec![]),
                cmd(124, vec![2_000_023, 0x1200, -2, 0], 0, vec![]),
                // Call CE#7 to test nested `124 0x3000 sel=14` -> V[30] = 42
                cmd(210, vec![500_007, 0], 0, vec![]),
                // Capture live `Sys[108]` per-tick instruction count into V[31] (must be > 0!)
                cmd(121, vec![2_000_031, 9_000_108, 0, 0], 0, vec![]),
                // `281` scroll right +2 tiles at speed=2 (4 px/tick = 16 ticks) WITH `0x100` wait!
                cmd(281, vec![0x0120, 2, 0], 0, vec![]),
                // Sets V[32] = 1 ONLY AFTER scroll finishes, then shows `101` message -> updates SysS[25]!
                cmd(121, vec![2_000_032, 1, 0, 0], 0, vec![]),
                cmd(101, vec![], 0, vec!["@3\nSaved to SysS25!"]),
            ],
        );

        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 1,
                event_id: 42,
                page_index: 0,
            },
            VarContext {
                map_id: Some(1),
                event_id: Some(42),
                common_event: None,
            },
            &lib,
        )
        .unwrap();

        let input = InputState::default();
        // Tick 1 executes everything up to `281 [0x0120, 2, 0]` and suspends on `FiberWait::CameraScroll`!
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pics),
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &input, &mut subs).unwrap();

        assert_eq!(world.globals.number(1), 2); // BGM row
        assert_eq!(world.globals.number(2), 4); // BGS row
        assert_eq!(world.globals.number(3), 500); // BGM seek_ms
        assert_eq!(world.globals.number(4), 250); // BGS seek_ms
        assert_eq!(world.systems.string(33), "BGM/theme.ogg");
        assert_eq!(world.systems.string(34), "BGS/rain.ogg");
        assert_eq!(world.systems.number(95), 85);
        assert_eq!(world.systems.number(96), 110);

        assert_eq!(world.globals.number(10), 60); // width
        assert_eq!(world.globals.number(11), 40); // height
        assert_eq!(world.globals.number(12), 2); // pattern cell
        assert_eq!(world.globals.number(13), 180); // opacity
        assert_eq!(world.globals.number(14), 450); // rotation
        assert_eq!(world.globals.number(15), 150); // scale
        assert_eq!(world.globals.number(16), 150); // scale_x
        assert_eq!(world.globals.number(17), 75); // scale_y

        assert_eq!(world.globals.number(20), 20); // 1200 /= 60
        assert_eq!(world.globals.number(21), 9000); // 60 *= 150
        assert_eq!(world.globals.number(22), 2); // 0 += 1 + 1 blocked tiles
        assert_eq!(world.globals.number(23), 95); // 100 -= 5
        assert_eq!(world.globals.number(30), 42); // nested caller event ID!
        assert!(
            world.globals.number(31) >= 20,
            "Sys[108] must track live tick commands"
        );
        assert_eq!(
            world.globals.number(32),
            0,
            "fiber must still be waiting on 281 0x100 scroll"
        );

        // Advance camera 15 ticks (60/64px): STILL waiting!
        for _ in 0..15 {
            scene.update_camera([320, 240]);
            let mut subs = VmSubsystems {
                scene: Some(&mut scene),
                pictures: Some(&mut pics),
                audio: Some(&mut audio),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
        }
        assert_eq!(world.globals.number(32), 0);

        // 16th tick completes 64px scroll -> fiber resumes, sets V[32]=1, runs `101`, sets SysS[25]!
        scene.update_camera([320, 240]);
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pics),
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
        assert_eq!(world.globals.number(32), 1);
        assert_eq!(world.systems.string(25), "Saved to SysS25!");
    }

    #[test]
    fn wave3_cancel_key_advances_101_without_leaking_to_parallel_123_or_auto_skipping() {
        let mut world = WorldState::new();
        // Progressive reveal rate = 30 (1 unit/tick via Sys[9])
        world.systems.set_number(9, 30);

        let mut lib = ProgramLibrary::new();
        // Main program: two chained `101` messages ("Hello" then "World"), then V[10]=1
        lib.register_program(
            ProgramId::Named("chained_msg".into()),
            "chained_msg",
            vec![
                cmd(101, vec![], 0, vec!["Hello"]),
                cmd(101, vec![], 0, vec!["World"]),
                cmd(121, vec![2_000_010, 1, 0, 0x04 | 0x08], 0, vec![]),
            ],
        );
        // Parallel menu listener (`CE 32` style, Always-Parallel trigger_mode == 3):
        //   V[92] = 123(logical cancel, rising edge)
        //   V[93] = 123(DIK_X=145, rising edge)
        //   if Sys[12] == 0:
        //     V[90] = 123(logical cancel)
        //     if V[90] == 11 -> V[99] = 1
        lib.register_common_event(&common_event(
            32,
            "ParallelMenuKey",
            3, // Always parallel (re-runs every tick!)
            0,
            0,
            vec![
                // Direct `123` edge poll for logical Cancel (`0x20020`, mode=2 rising edge, btn cancel=0x20)
                cmd(123, vec![2_000_092, 0x20020], 0, vec![]),
                // Direct `123` edge poll for DIK_X (`145`, flags=0x21100)
                cmd(123, vec![2_000_093, 0x21100, 145], 0, vec![]),
                // Guarded by Sys[12] == 0 (like PARANOIAC CE 32)
                cmd(111, vec![1, 9_000_012, 0, 0x12], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(123, vec![2_000_090, 0x0020], 1, vec![]),
                cmd(111, vec![1, 2_000_090, 11, 0x12], 1, vec![]),
                cmd(401, vec![1], 1, vec![]),
                cmd(121, vec![2_000_099, 1, 0, 0x04 | 0x08], 2, vec![]),
                cmd(499, vec![], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
            None,
        ));

        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("chained_msg".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let idle = InputState::default();
        let mut cancel_inp = InputState::default();
        cancel_inp.logical.buttons = 0x02; // Cancel
        cancel_inp.set_key(45, true); // DIK_X

        // Tick 1: opens "Hello" (partially revealed), Sys[12] == 1
        let mut subs = VmSubsystems::default();
        vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
        assert_eq!(world.systems.number(12), 1);
        assert!(!vm.active_message().unwrap().is_fully_revealed());

        // Tick 2: press KeyX -> fast-forwards reveal of "Hello" without dismissing or leaking!
        vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
        assert!(vm.active_message().unwrap().is_fully_revealed());
        assert_eq!(world.globals.number(92), 0);
        assert_eq!(world.globals.number(93), 0);
        assert_eq!(world.globals.number(99), 0);

        // Tick 3: release KeyX
        vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();

        // Tick 4: press KeyX -> dismisses "Hello" and opens "World" (MUST NOT auto-skip "World"!)
        vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
        assert_eq!(
            vm.active_message().map(|m| m.expanded_text.as_str()),
            Some("World")
        );
        assert_eq!(world.globals.number(92), 0);
        assert_eq!(world.globals.number(93), 0);
        assert_eq!(world.globals.number(99), 0);

        // Tick 5: still holding KeyX -> "World" stays open and keeps revealing (no auto-skip)
        vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
        assert!(vm.active_message().is_some());

        // Tick 6..=12: release KeyX and let "World" finish revealing
        for _ in 0..7 {
            vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
        }
        assert!(vm.active_message().unwrap().is_fully_revealed());

        // Tick 13: press KeyX -> dismisses "World" & sets V[10]=1; MUST NOT leak to parallel 123 or open menu!
        vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
        assert!(vm.active_message().is_none());
        assert_eq!(world.globals.number(10), 1);
        assert_eq!(
            world.systems.number(12),
            0,
            "Sys[12] drops to 0 post-parallel at end of tick"
        );
        assert_eq!(
            world.globals.number(92),
            0,
            "consumed KeyX must not trigger same-tick logical 123"
        );
        assert_eq!(
            world.globals.number(93),
            0,
            "consumed KeyX must not trigger same-tick DIK_X 123"
        );
        assert_eq!(
            world.globals.number(99),
            0,
            "CE 32 menu must NOT open on dialogue dismissal tick"
        );

        // Tick 14: still holding KeyX -> rising-edge `123` MUST stay 0 (prev_input recorded real KeyX!)
        vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
        assert_eq!(world.globals.number(92), 0);
        assert_eq!(world.globals.number(93), 0);

        // Tick 15: release KeyX; Tick 16: fresh KeyX press -> NOW menu opens cleanly!
        vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
        world.globals.set_number(99, 0);
        vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
        assert_eq!(
            world.globals.number(92),
            11,
            "fresh KeyX after dialogue must report logical cancel 11"
        );
        assert_eq!(
            world.globals.number(93),
            145,
            "fresh KeyX after dialogue must report DIK_X 145"
        );
        assert_eq!(
            world.globals.number(99),
            1,
            "fresh KeyX when Sys[12]==0 opens menu cleanly"
        );
    }

    #[test]
    fn wave4_p1_p2_sys9_reveal_sys10_opening_wait_and_121_actor_prop_writes() {
        let mut world = WorldState::new();
        // Sys[9]=120 (4 units/tick for 101), Sys[10]=10 (opening wait), Sys[11]=1_000_000 (150 only!).
        world.systems.set_number(9, 120);
        world.systems.set_number(10, 10);
        world.systems.set_number(11, 1_000_000);

        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Named("sys9_10".into()),
            "sys9_10",
            vec![
                // 121 indirect write to ev=3's shadow_graphic (9_100_035 = 5) & direction (9_100_036 = 8)
                cmd(121, vec![9_100_035, 5, 0, 0x04 | 0x08], 0, vec![]),
                cmd(121, vec![9_100_036, 8, 0, 0x04 | 0x08], 0, vec![]),
                cmd(121, vec![9_100_037, 12, 0, 0x04 | 0x08], 0, vec![]),
                cmd(121, vec![9_100_038, -4, 0, 0x04 | 0x08], 0, vec![]),
                // Read back into V[1..=4]
                cmd(121, vec![2_000_001, 9_100_035, 0, 0x08], 0, vec![]),
                cmd(121, vec![2_000_002, 9_100_036, 0, 0x08], 0, vec![]),
                cmd(121, vec![2_000_003, 9_100_037, 0, 0x08], 0, vec![]),
                cmd(121, vec![2_000_004, 9_100_038, 0, 0x08], 0, vec![]),
                // 101 Message with inline wait `\w[3]` ("ABCD\w[3]EFGH")
                cmd(101, vec![], 0, vec!["ABCD\\w[3]EFGH"]),
                cmd(121, vec![2_000_010, 77, 0, 0x04 | 0x08], 0, vec![]),
            ],
        );

        let page = wolf_data::Page {
            span: Span::new(0, 0),
            graphic: wolf_data::PageGraphic {
                name: ws("NPC.png"),
                tile_id: -1,
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: wolf_data::PageConditions {
                trigger: 0,
                conditions: [wolf_data::PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: wolf_data::PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 2,
            route_flags: 0,
            routes: vec![],
            commands: vec![],
            features_count: 4,
            shadow_graphic: 2,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        };
        let map = wolf_data::Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0,
            label: ws("Test"),
            tileset: 0,
            width: 5,
            height: 5,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 25]),
            tiles_span: Span::new(0, 0),
            events: vec![wolf_data::MapEvent {
                span: Span::new(0, 0),
                id: 3,
                name: ws("Shadow"),
                x: 2,
                y: 2,
                pages: vec![page],
            }],
        };
        let tileset = wolf_data::TileSet {
            span: Span::new(0, 0),
            name: ws("TS"),
            images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
            tags: vec![0; 33],
            flags_marker: 0,
            flags: vec![0; 33],
        };
        let mut scene = MapScene::load(1, &map, tileset, None, [2, 2], &world).unwrap();
        scene.sync_actor_props_to_world(&mut world);

        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("sys9_10".into()),
            VarContext {
                map_id: Some(1),
                event_id: None,
                common_event: None,
            },
            &lib,
        )
        .unwrap();

        let idle = InputState::default();
        let mut confirm = InputState::default();
        confirm.logical.buttons = 0x01;

        // Tick 1: executes 121 actor_prop writes + reads, opens 101 with Sys[10]=10 -> opening_wait_ticks=9!
        {
            let mut subs = VmSubsystems {
                scene: Some(&mut scene),
                ..Default::default()
            };
            vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
        }
        assert_eq!(world.globals.number(1), 5);
        assert_eq!(world.globals.number(2), 8);
        assert_eq!(world.globals.number(3), 12);
        assert_eq!(world.globals.number(4), -4);
        assert_eq!(scene.events[&3].actor.shadow_graphic, 5);
        assert_eq!(scene.events[&3].actor.direction, 8);
        assert_eq!(scene.events[&3].actor.offset_x, 12);
        assert_eq!(scene.events[&3].actor.offset_y, -4);

        // Immediately after open: opening_wait_ticks == 9, 0 visible text, not fully revealed!
        let msg = vm.active_message().unwrap();
        assert_eq!(msg.opening_wait_ticks, 9);
        assert_eq!(msg.visible_text(), "");
        assert_eq!(msg.visible_run_count(), 0);
        assert!(!msg.is_fully_revealed());

        // Press Confirm during opening wait (ticks 2..=10): MUST be ignored (0 chars, no fast-forward/dismiss)!
        for tick_i in 0..9 {
            let inp = if tick_i % 2 == 0 { &confirm } else { &idle };
            vm.tick(&lib, &mut world, inp, &mut VmSubsystems::default())
                .unwrap();
            let m = vm.active_message().unwrap();
            assert_eq!(
                m.visible_text(),
                "",
                "0 chars must show throughout Sys[10] wait (step {tick_i})"
            );
            assert!(!m.is_fully_revealed());
        }
        assert_eq!(vm.active_message().unwrap().opening_wait_ticks, 0);

        // Tick 11: opening wait finished -> Sys[9]=120 reveals 4 units ("ABCD") and hits `\w[3]`!
        vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(vm.active_message().unwrap().visible_text(), "ABCD");
        assert!(!vm.active_message().unwrap().is_fully_revealed());

        // Ticks 12..=14: `\w[3]` pauses reveal at "ABCD" for 3 ticks!
        for _ in 0..3 {
            vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
                .unwrap();
            assert_eq!(vm.active_message().unwrap().visible_text(), "ABCD");
        }

        // Tick 15: `\w[3]` complete -> reveals "ABCDEFGH" (4 more units)!
        vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(vm.active_message().unwrap().visible_text(), "ABCDEFGH");

        // Tick 16 (Confirm edge after reveal finished -> fast-forwards/finishes, then dismisses)
        vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_message().unwrap().is_fully_revealed());
        vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_message().is_none());
        assert_eq!(world.globals.number(10), 77);

        // Checkpoint backward-compatibility (`#316`): legacy MessageState JSON without `opening_wait_ticks`
        let msg_sample = MessageState::new("Hi".into(), "Hi".into(), 120, false).unwrap();
        let mut val = serde_json::to_value(&msg_sample).unwrap();
        val.as_object_mut().unwrap().remove("opening_wait_ticks");
        let legacy: MessageState = serde_json::from_value(val).unwrap();
        assert_eq!(legacy.opening_wait_ticks, 0);
    }

    #[test]
    fn wave7_op210_minus1_neg_page_op102_402_105_op126_125_123_op250_actor_prop_and_legacy_serde() {
        use crate::arithmetic::DatabaseKind;
        use crate::scene::{MapScene, PLAYER_ACTOR_ID};
        use wolf_data::{
            Database, DatabaseRow, DatabaseType, Map, MapEvent, Page, PageCondition,
            PageConditions, PageGraphic, PageMovement, Span, TextEncoding, TileSet, WolfString,
        };

        let ws = |s: &str| {
            let mut raw = s.as_bytes().to_vec();
            raw.push(0);
            WolfString::from_raw(raw, Span::new(0, 0), TextEncoding::Utf8, true)
        };
        let make_page = |trigger: u8| Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: ws(""),
                opacity: 255,
                render_mode: 0,
                direction: 2,
                frame: 1,
            },
            conditions: PageConditions {
                trigger,
                conditions: [PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0,
            route_flags: 0,
            routes: Vec::new(),
            commands: Vec::new(),
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: Vec::new(),
        };
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0,
            label: ws("Test"),
            tileset: 0,
            width: 8,
            height: 8,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 64]),
            tiles_span: Span::new(0, 0),
            events: vec![MapEvent {
                span: Span::new(0, 0),
                id: 0,
                name: ws("ev0"),
                x: 2,
                y: 2,
                pages: vec![make_page(0), make_page(0)],
            }],
        };
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("ts"),
            images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
            tags: vec![0; 33],
            flags_marker: 0,
            flags: vec![0; 33],
        };
        let mut world = WorldState::new();
        world.set_active_map(1);
        let mut scene = MapScene::load(1, &map, ts, None, [1, 1], &world).unwrap();
        // Force active page of Ev#0 to page 1 so `210 [-1, -2]` resolves page 1!
        scene.events.get_mut(&0).unwrap().actor.active_page = Some(1);

        // 1. `op=210`: `-1` = ThisEvent, any negative `page_val < 0` = active page, `-2` != ThisEvent.
        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 0,
            },
            "ev0_p0",
            vec![
                cmd(210, vec![-1, -2], 0, vec![]), // ThisEvent (`-1`) + negative page -> active page 1
                cmd(121, vec![2_000_002, 77, 0, 0], 0, vec![]),
            ],
        );
        lib.register_program(
            ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 1,
            },
            "ev0_p1",
            vec![cmd(121, vec![2_000_001, 42, 0, 0], 0, vec![])],
        );
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 0,
            },
            VarContext {
                map_id: Some(1),
                event_id: Some(0),
                common_event: None,
            },
            &lib,
        )
        .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.globals.number(1), 42);
        assert_eq!(world.globals.number(2), 77);

        // Strict verification that `-2` is NOT ThisEvent in `op=210` (`GamePro.exe 0x4b6ecb`).
        lib.register_program(
            ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 2,
            },
            "ev0_bad_minus2",
            vec![cmd(210, vec![-2, 1], 0, vec![])],
        );
        let mut vm_strict = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        vm_strict
            .spawn(
                FiberKind::Main,
                ProgramId::MapPage {
                    map_id: 1,
                    event_id: 0,
                    page_index: 2,
                },
                VarContext {
                    map_id: Some(1),
                    event_id: Some(0),
                    common_event: None,
                },
                &lib,
            )
            .unwrap();
        let mut subs_s = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        assert!(
            vm_strict
                .tick(&lib, &mut world, &InputState::default(), &mut subs_s)
                .is_err()
        );

        // 2. `op=102` high flags (`hi = 0x3` Left/Right + `hi = 0x4` ForcedExit) + `402 [100/101/102]` + `105`.
        lib.register_program(
            ProgramId::Common(700),
            "choice_lr_force",
            vec![
                // flags = 0x702: count=2, cancel=0, hi=0x7 (Left + Right + ForcedExit)
                cmd(102, vec![0x702], 0, vec!["OptA", "OptB"]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_010, 1, 0, 0], 1, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(121, vec![2_000_010, 2, 0, 0], 1, vec![]),
                cmd(402, vec![100], 0, vec![]),
                cmd(121, vec![2_000_010, 100, 0, 0], 1, vec![]),
                cmd(402, vec![101], 0, vec![]),
                cmd(121, vec![2_000_010, 101, 0, 0], 1, vec![]),
                cmd(402, vec![102], 0, vec![]),
                cmd(121, vec![2_000_010, 102, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        // Test Left (`402 [100]`)
        let mut vm_l = Vm::new(VmConfig::default());
        vm_l.spawn(
            FiberKind::Main,
            ProgramId::Common(700),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm_l.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        let ch = vm_l.active_choice().expect("choice active");
        assert_eq!(ch.options, vec!["OptA", "OptB"]);
        assert_eq!(ch.targets, vec![2, 4]);
        assert_eq!(ch.left_target, Some(6));
        assert_eq!(ch.right_target, Some(8));
        assert_eq!(ch.force_exit_target, Some(10));
        let mut left_in = InputState::default();
        left_in.logical.directions[0] = 4;
        left_in.logical.directions[4] = 4;
        vm_l.tick(&lib, &mut world, &left_in, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(10), 100);

        // Test Right (`402 [101]`)
        let mut vm_r = Vm::new(VmConfig::default());
        vm_r.spawn(
            FiberKind::Main,
            ProgramId::Common(700),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm_r.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        let mut right_in = InputState::default();
        right_in.logical.directions[0] = 6;
        right_in.logical.directions[5] = 6;
        vm_r.tick(&lib, &mut world, &right_in, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(10), 101);

        // Test ForcedExit (`402 [102]`) triggered by parallel `op=105`
        lib.register_program(
            ProgramId::Common(701),
            "force_stop_choice",
            vec![cmd(105, vec![], 0, vec![])],
        );
        let mut vm_f = Vm::new(VmConfig::default());
        vm_f.spawn(
            FiberKind::Main,
            ProgramId::Common(700),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm_f.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        vm_f.spawn(
            FiberKind::ParallelCommon { common_id: 701 },
            ProgramId::Common(701),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm_f.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(10), 102);

        // 3. `op=126` raw mode + `op=123` filter + `op=124` mouse filter + `op=125` raw keycode simulate.
        lib.register_program(
            ProgramId::Common(702),
            "raw_input_test",
            vec![
                // Disable key 150 (code 50), disable mouse (`0x10000101`), disable pad (`0x10000102`)
                cmd(126, vec![0x1000_0100_u32 as i32, 150], 0, vec![]),
                cmd(126, vec![0x1000_0101_u32 as i32], 0, vec![]),
                cmd(126, vec![0x1000_0102_u32 as i32], 0, vec![]),
                // Poll key 150 (blocked -> 0), key 145 (allowed -> 145), pad 301 (blocked -> 0),
                // mouse buttons (`123 0x300` -> 0), `124 0x3000 sel=7` (blocked -> 0)
                cmd(123, vec![2_000_020, 0x1100, 150], 0, vec![]),
                cmd(123, vec![2_000_021, 0x1100, 145], 0, vec![]),
                cmd(123, vec![2_000_022, 0x1200, 301], 0, vec![]),
                cmd(123, vec![2_000_023, 0x0300], 0, vec![]),
                cmd(124, vec![2_000_024, 0x3000, 7], 0, vec![]),
                // Simulate raw keycode 142 (`code 42`) for next tick
                cmd(125, vec![0x1000_0000_u32 as i32, 142], 0, vec![]),
                cmd(180, vec![1], 0, vec![]),
                // Next tick: `123 0x1100 142` MUST see simulated key 142!
                cmd(123, vec![2_000_025, 0x1100, 142], 0, vec![]),
                cmd(180, vec![1], 0, vec![]),
                // Tick after that: latched simulated key must be cleared -> 0!
                cmd(123, vec![2_000_026, 0x1100, 142], 0, vec![]),
            ],
        );
        let mut raw_in = InputState::default();
        raw_in.set_key(50, true);
        raw_in.set_key(45, true);
        raw_in.set_pad_button(301, true);
        raw_in.pointer.buttons = 0x01;
        let mut vm_raw = Vm::new(VmConfig::default());
        vm_raw
            .spawn(
                FiberKind::Main,
                ProgramId::Common(702),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        for _ in 0..3 {
            vm_raw
                .tick(&lib, &mut world, &raw_in, &mut VmSubsystems::default())
                .unwrap();
        }
        assert_eq!(world.globals.number(20), 0); // key 150 blocked by 126
        assert_eq!(world.globals.number(21), 145); // key 145 still allowed
        assert_eq!(world.globals.number(22), 0); // pad blocked by 126
        assert_eq!(world.globals.number(23), 0); // mouse 123 blocked by 126
        assert_eq!(world.globals.number(24), 0); // mouse 124 sel=7 blocked by 126
        assert_eq!(world.globals.number(25), 142); // raw 125 simulated key observed on Tick N+1
        assert_eq!(world.globals.number(26), 0); // cleared on Tick N+2

        // 4. `op=250` Read-mode writing into `ActorProp` (`9_180_002` half-tile X, `9_180_006` dir).
        let mut_db = Database {
            version: 1,
            compressed: false,
            had_guidelines_notice: false,
            is_utf8: true,
            types: vec![DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![1000],
                rows: vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![11],
                        strings: vec![],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![8],
                        strings: vec![],
                    },
                ],
            }],
            terminator: 0xC1,
        };
        world
            .databases
            .load(DatabaseKind::Mutable, &mut_db, None)
            .unwrap();
        lib.register_program(
            ProgramId::Common(703),
            "db250_actor_prop",
            vec![
                // Read Mutable[0][0][0] (= 11) into Player half-tile X (`9_180_002`)
                cmd(250, vec![0, 0, 0, 0x1000, 9_180_002], 0, vec![]),
                // Read Mutable[0][1][0] (= 8) into Player direction (`9_180_006`)
                cmd(250, vec![0, 1, 0, 0x1000, 9_180_006], 0, vec![]),
            ],
        );
        let mut vm_db = Vm::new(VmConfig::default());
        vm_db
            .spawn(
                FiberKind::Main,
                ProgramId::Common(703),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        let mut subs_db = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm_db
            .tick(&lib, &mut world, &InputState::default(), &mut subs_db)
            .unwrap();
        assert_eq!(scene.actor(PLAYER_ACTOR_ID).unwrap().position[0], 11);
        assert_eq!(scene.actor(PLAYER_ACTOR_ID).unwrap().direction, 8);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][2], 11);
        assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][6], 8);

        // 5. `#316` legacy JSON deserialization of `ChoiceState` without new 402 fields.
        let legacy_choice: ChoiceState = serde_json::from_str(
            r#"{"options":["A"],"targets":[1],"cancel_mode":"Disallow","exit_pc":2,"cursor":0,"prev_up":false,"prev_down":false,"prev_confirm":false,"prev_cancel":false}"#,
        )
        .unwrap();
        assert_eq!(legacy_choice.left_target, None);
        assert_eq!(legacy_choice.right_target, None);
        assert_eq!(legacy_choice.force_exit_target, None);
        assert!(!legacy_choice.prev_left);
        assert!(!legacy_choice.prev_right);
    }

    #[test]
    fn wave8_auto_map_priority_missing_pic_compat_direction_selectors_and_icon_table() {
        use crate::host::{AssetHost, HostError};
        use crate::scene::MapScene;
        use wolf_data::{
            Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
        };

        // 1. Auto Map (`trigger == 1`) claims `Main` BEFORE Auto Common (`trigger_mode == 1`)
        //    on Tick 1 (`PEDESTAL Remake` `MapEv#0` vs `CE#370`), while `211` Reserved Common
        //    still preempts Auto Map!
        let mut world = WorldState::new();
        let mut lib = ProgramLibrary::new();
        let ce_auto = common_event(
            370,
            "auto_save_overwrite",
            0x21, // trigger_mode=1 (Auto), op=2 (==)
            2_000_001,
            0,
            vec![
                // V[1] = 1 (would skip language select if it ran before Auto Map!)
                cmd(121, vec![2_000_001, 1, 0, 0], 0, vec![]),
                // V[2] = 370 (records who ran first when V[2]==0)
                cmd(121, vec![2_000_002, 370, 0, 0], 0, vec![]),
            ],
            None,
        );
        lib.register_common_event(&ce_auto);
        let map_cmds = vec![
            // Copy V[1] into V[10] to observe whether Auto Common ran first (must be 0!)
            cmd(121, vec![2_000_010, 2_000_001, 0, 0], 0, vec![]),
            // Set V[1] = 99 to prove Auto Map ran first!
            cmd(121, vec![2_000_001, 99, 0, 0], 0, vec![]),
        ];
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0,
            label: ws("Title"),
            tileset: 0,
            width: 5,
            height: 5,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 25]),
            tiles_span: Span::new(0, 0),
            events: vec![MapEvent {
                span: Span::new(0, 0),
                id: 0,
                name: ws("Title"),
                x: 0,
                y: 0,
                pages: vec![Page {
                    span: Span::new(0, 0),
                    graphic: PageGraphic {
                        tile_id: -1,
                        name: ws(""),
                        opacity: 255,
                        render_mode: 0,
                        direction: 2,
                        frame: 1,
                    },
                    conditions: PageConditions {
                        trigger: 1, // Auto Map
                        conditions: [PageCondition {
                            op: 0,
                            var: 0,
                            value: 0,
                        }; 4],
                        raw: vec![0; 37],
                    },
                    movement: PageMovement {
                        animation_speed: 2,
                        move_speed: 3,
                        move_frequency: 3,
                        move_type: 0,
                    },
                    flags: 0,
                    route_flags: 0,
                    routes: Vec::new(),
                    commands: map_cmds.clone(),
                    features_count: 4,
                    shadow_graphic: 0,
                    collision_width: 0,
                    collision_height: 0,
                    page_transfer: None,
                    extra_features: Vec::new(),
                }],
            }],
        };
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("ts"),
            images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
            tags: vec![0; 33],
            flags_marker: 0,
            flags: vec![0; 33],
        };
        let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
        lib.register_program(
            ProgramId::MapPage {
                map_id: 0,
                event_id: 0,
                page_index: 0,
            },
            "map0_ev0",
            map_cmds,
        );
        let mut vm = Vm::new(VmConfig::default());
        vm.schedule_events_for_scene(&lib, &world, Some(&scene))
            .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(
            world.globals.number(10),
            0,
            "Auto Map must run BEFORE Auto Common so V[1] is still 0"
        );
        assert_eq!(world.globals.number(1), 99);
        assert_eq!(
            world.globals.number(2),
            0,
            "Auto Common condition V[1]==0 now false"
        );

        // 2. `op=150` missing asset warns & continues in Compat mode, faults in Strict mode
        struct EmptyAssets;
        impl AssetHost for EmptyAssets {
            fn exists(&self, _path: &str) -> bool {
                false
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                Err(HostError::NotFound(path.into()))
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
                Err(HostError::NotFound(path.into()))
            }
            fn list_paths(&self) -> Vec<String> {
                vec![]
            }
        }
        lib.register_program(
            ProgramId::Named("missing_pic".into()),
            "missing_pic",
            vec![
                cmd(
                    150,
                    vec![0x00, 1, 1, 1, 0, 1, 255, 0, 0, 100, 0],
                    0,
                    vec!["SystemFile/Missing.png"],
                ),
                cmd(121, vec![2_000_050, 777, 0, 0], 0, vec![]),
            ],
        );
        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut empty_assets = EmptyAssets;
        let mut vm_compat = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm_compat
            .spawn(
                FiberKind::Main,
                ProgramId::Named("missing_pic".into()),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        let rep = vm_compat
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems {
                    pictures: Some(&mut pics),
                    assets: Some(&mut empty_assets),
                    ..VmSubsystems::default()
                },
            )
            .unwrap();
        assert_eq!(
            world.globals.number(50),
            777,
            "Compat must skip missing pic and run tail"
        );
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.code == "MISSING_PICTURE_ASSET")
        );

        let mut vm_strict = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        vm_strict
            .spawn(
                FiberKind::Main,
                ProgramId::Named("missing_pic".into()),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        assert!(matches!(
            vm_strict.tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems {
                    pictures: Some(&mut pics),
                    assets: Some(&mut empty_assets),
                    ..VmSubsystems::default()
                },
            ),
            Err(VmError::StrictFault { ref code, .. }) if code == "MISSING_PICTURE_ASSET"
        ));

        // 3. `op=123` direction selectors `3=Up(8), 4=Down(2), 5=Left(4), 6=Right(6)` (`ユキホシインパクト` CE#007)
        //    match native WOLF for BOTH live `InputState.logical.directions[2..=5]` and `op=125` simulation!
        let prev = InputState::default();
        for (sel, idx, val, sim_bit) in [
            (3i32, 2usize, 8i32, 0x80u8), // Up
            (4, 3, 2, 0x10),              // Down
            (5, 4, 4, 0x20),              // Left
            (6, 5, 6, 0x40),              // Right
        ] {
            let mut live = InputState::default();
            live.logical.directions[idx] = val;
            assert_eq!(
                sample_input_123(sel, 0, &live, &prev, InputPolicy::default(), false, 0),
                val
            );
            let sim_pol = InputPolicy {
                simulated_buttons: sim_bit,
                ..InputPolicy::default()
            };
            assert_eq!(
                sample_input_123(sel, 0, &prev, &prev, sim_pol, false, 0),
                val
            );
            // Adjacent selector must read 0
            let other = if sel == 6 { 3 } else { sel + 1 };
            assert_eq!(
                sample_input_123(other, 0, &live, &prev, InputPolicy::default(), false, 0),
                0
            );
        }

        // 4. `AssetBackedTextMetrics` resolves unpadded icons & returns Err(NotFound) for missing inline images
        struct IconAssets;
        impl AssetHost for IconAssets {
            fn exists(&self, path: &str) -> bool {
                path == "BasicData/icon7.png" || path == "BasicData/icon_custom_42.png"
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                Err(HostError::NotFound(path.into()))
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
                if self.exists(path) {
                    Ok([12, 12])
                } else {
                    Err(HostError::NotFound(path.into()))
                }
            }
            fn list_paths(&self) -> Vec<String> {
                vec![]
            }
        }
        let icon_table = BTreeMap::from([(42u32, "BasicData/icon_custom_42.png".to_owned())]);
        let mut icon_assets = IconAssets;
        let mut metrics = AssetBackedTextMetrics {
            assets: Some(&mut icon_assets),
            text_metrics: None,
            icon_table: Some(&icon_table),
        };
        assert_eq!(
            metrics.resolve_icon_path(42).as_deref(),
            Some("BasicData/icon_custom_42.png")
        );
        assert_eq!(
            metrics.resolve_icon_path(7).as_deref(),
            Some("BasicData/icon7.png")
        );
        assert_eq!(metrics.resolve_icon_path(99), None);
        assert_eq!(
            metrics.measure_inline_image("BasicData/icon7.png").unwrap(),
            [12, 12]
        );
        assert!(
            metrics
                .measure_inline_image("BasicData/absent.png")
                .is_err()
        );
    }

    #[test]
    fn wave9_vm_emits_warning_diagnostics_for_221_empty_target_and_250_oob_read_in_compat() {
        let mut world = WorldState::new();
        world.execution_mode = ExecutionMode::Compat;
        world.globals.set_number(1, 55);
        world.globals.set_number(2, 66);

        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Named("wave9_diag".into()),
            "wave9_diag",
            vec![
                // 221 reading from empty string var S[0] (`3_000_000`) into V[1] (`2_000_001`)
                cmd(221, vec![2_000_001, 3_000_000, 9_000_024, 0], 0, vec![]),
                // 250 reading OOB User[0][0][73] (`0x1200`) into V[2] (`2_000_002`)
                cmd(250, vec![0, 0, 73, 0x1200, 2_000_002], 0, vec![]),
            ],
        );

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("wave9_diag".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        let report = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert_eq!(world.globals.number(1), 0);
        assert_eq!(world.globals.number(2), 0);
        let codes: Vec<&str> = report.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(codes, vec!["SAVE_221_EMPTY_TARGET", "DB_250_OOB_READ"]);
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| d.severity == DiagnosticSeverity::Warning)
        );
    }

    #[test]
    fn wave10_askgear_123_gamepad_key_filter_sys55_57_circle_syss40_49_and_sys1_4_defaults() {
        // 1. `Askgear Reboost Demo` CE#92: `op=123` `0x1200` Gamepad `key_filter = 301..=315`
        //    must return `key_filter` itself (not `1`) when pressed, and `0` when unpressed!
        let mut pad_in = InputState::default();
        pad_in.set_pad_button(301, true);
        pad_in.set_pad_button(312, true);
        let prev = InputState::default();
        assert_eq!(
            sample_input_123(
                0x1200,
                301,
                &pad_in,
                &prev,
                InputPolicy::default(),
                false,
                0
            ),
            301
        );
        assert_eq!(
            sample_input_123(
                0x1200,
                312,
                &pad_in,
                &prev,
                InputPolicy::default(),
                false,
                0
            ),
            312
        );
        assert_eq!(
            sample_input_123(
                0x1200,
                302,
                &pad_in,
                &prev,
                InputPolicy::default(),
                false,
                0
            ),
            0
        );

        // 2. `Sys[55..=57]` PlayStation preset (`Confirm=302, Cancel=301`): remaps `0x000` Basic
        //    logical buttons even when host pre-populated default `301=Confirm / 302=Cancel`!
        let mut world = WorldState::new();
        world.systems.set_number(55, 302);
        world.systems.set_number(56, 301);
        world.systems.set_number(57, 303);
        let mut ps_confirm = InputState::default();
        ps_confirm.set_pad_button(302, true);
        ps_confirm.logical.buttons = 0x02; // host default mapped 302 -> Cancel
        let remapped = apply_system_button_bindings(&ps_confirm, &world, InputPolicy::default());
        assert_eq!(remapped.logical.buttons, 0x01); // now Confirm (10)!
        assert_eq!(
            sample_input_123(0x000, 0, &remapped, &prev, InputPolicy::default(), false, 0),
            10
        );
        let mut ps_cancel = InputState::default();
        ps_cancel.set_pad_button(301, true);
        ps_cancel.logical.buttons = 0x01; // host default mapped 301 -> Confirm
        let remapped_cancel =
            apply_system_button_bindings(&ps_cancel, &world, InputPolicy::default());
        assert_eq!(remapped_cancel.logical.buttons, 0x02); // now Cancel (11)!
        assert_eq!(
            sample_input_123(
                0x000,
                0,
                &remapped_cancel,
                &prev,
                InputPolicy::default(),
                false,
                0
            ),
            11
        );

        // 3. `Circle.zip` CE#4: `op=102` clears `SysS[40..=49]` and populates `SysS[40 + i]`.
        let mut choice_world = WorldState::new();
        choice_world
            .systems
            .set_string(42, "StaleOption".into())
            .unwrap();
        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Named("circle_choice".into()),
            "circle_choice",
            vec![
                cmd(102, vec![18], 0, vec!["English", "Japanese"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("circle_choice".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.tick(
            &lib,
            &mut choice_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(choice_world.systems.string(40), "English");
        assert_eq!(choice_world.systems.string(41), "Japanese");
        assert_eq!(choice_world.systems.string(42), "");
        assert_eq!(choice_world.systems.string(49), "");

        // 4. `A Long Stroll.zip`: `Sys[1..=4]` `-1` reset resolves native viewport/tile defaults.
        let mut stroll_world = WorldState::new();
        stroll_world.systems.set_number(116, 320);
        stroll_world.systems.set_number(117, 240);
        stroll_world.systems.set_number(118, 16);
        for idx in 1..=4 {
            stroll_world.write_system_number(idx, -1).unwrap();
        }
        assert_eq!(stroll_world.systems.number(1), 8);
        assert_eq!(stroll_world.systems.number(2), 152);
        assert_eq!(stroll_world.systems.number(3), 160);
        assert_eq!(stroll_world.systems.number(4), 85);

        let mut std_world = WorldState::new();
        std_world.systems.set_number(116, 640);
        std_world.systems.set_number(117, 480);
        std_world.systems.set_number(118, 32);
        for idx in 1..=4 {
            std_world.write_system_number(idx, -1).unwrap();
        }
        assert_eq!(std_world.systems.number(1), 16);
        assert_eq!(std_world.systems.number(2), 304);
        assert_eq!(std_world.systems.number(3), 320);
        assert_eq!(std_world.systems.number(4), 170);
    }

    #[test]
    fn wave10_cooperative_fibers_do_not_preempt_shared_ce_cself_mid_loop() {
        // Reproduces `Fire Embrace II` (`#591`): `Main` and `ParallelCommon` both invoke CE#79
        // on the same tick. CE#79 runs a 25-iteration loop (>64 instructions total!) mutating
        // its shared `cself[21]`. Cooperative execution runs Main's call to completion before
        // ParallelCommon enters CE#79, so `cself[21]` never races or overflows past 25.
        let mut lib = ProgramLibrary::new();
        // CE#79: cself[21]=0; cself[22]=0; loop 25 { cself[21]+=1; cself[22]+=cself[21]; };
        // if V[20]==0 { V[20]=cself[21]; V[21]=cself[22]; } else { V[22]=cself[21]; V[23]=cself[22]; }
        lib.register_program(
            ProgramId::Common(79),
            "ce79",
            vec![
                cmd(121, vec![1_600_021, 0, 0, 0], 0, vec![]),
                cmd(121, vec![1_600_022, 0, 0, 0], 0, vec![]),
                cmd(179, vec![25], 0, vec![]),
                cmd(121, vec![1_600_021, 1, 0, 0x100], 1, vec![]), // cself[21] += 1
                cmd(121, vec![1_600_022, 1_600_021, 0, 0x100], 1, vec![]), // cself[22] += cself[21]
                cmd(498, vec![], 0, vec![]),
                cmd(111, vec![0x11, 2_000_020, 0, 2], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_020, 1_600_021, 0, 0], 1, vec![]),
                cmd(121, vec![2_000_021, 1_600_022, 0, 0], 1, vec![]),
                cmd(420, vec![0], 0, vec![]),
                cmd(121, vec![2_000_022, 1_600_021, 0, 0], 1, vec![]),
                cmd(121, vec![2_000_023, 1_600_022, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        lib.register_program(
            ProgramId::Named("main_caller".into()),
            "main_caller",
            vec![cmd(210, vec![500_079, 0], 0, vec![])],
        );
        lib.register_program(
            ProgramId::Common(48),
            "ce48",
            vec![cmd(210, vec![500_079, 0], 0, vec![])],
        );

        let mut world = WorldState::new();
        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("main_caller".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.spawn(
            FiberKind::ParallelCommon { common_id: 48 },
            ProgramId::Common(48),
            VarContext {
                common_event: Some(48),
                ..Default::default()
            },
            &lib,
        )
        .unwrap();

        let rep = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert!(!rep.budget_exhausted);
        assert!(rep.instructions_executed > 150);
        // Both calls saw clean 1..=25 (sum = 325) with zero interleaving corruption!
        assert_eq!(world.globals.number(20), 25);
        assert_eq!(world.globals.number(21), 325);
        assert_eq!(world.globals.number(22), 25);
        assert_eq!(world.globals.number(23), 325);
    }

    #[test]
    fn wave10_op121_real_math_mode_bit_0x02_scales_rpg_damage_across_all_paths() {
        use crate::arithmetic::DatabaseKind;
        use wolf_data::{Database, DatabaseRow, DatabaseType, Span};

        // Reproduces `GhostParty` `CE#165` (`#584`): standard WOLF Basic System RPG battle
        // formulas use `flags & 0x02` (`実数計算`) with `bin=Div (3), upd=Mul (3)` (`0x3302` / `0x330a`)
        // so `damage *= 50 / 100` evaluates `damage * 0.5` instead of integer-truncating `50/100` to `0`.
        let mut lib = ProgramLibrary::new();
        lib.register_program(
            ProgramId::Named("real_math_121".into()),
            "real_math_121",
            vec![
                // Direct path: V[0] = 200; V[0] *= 50 / 100 (flags = 0x330a: div + mul + real + lit_rhs) -> 100
                cmd(121, vec![2_000_000, 200, 0, 0x0000], 0, vec![]),
                cmd(121, vec![2_000_000, 50, 100, 0x330a], 0, vec![]),
                // Direct path: V[0] *= 25 / 100 -> 25
                cmd(121, vec![2_000_000, 25, 100, 0x330a], 0, vec![]),
                // Direct path: V[0] /= 50 / 100 (flags = 0x340a) -> 50
                cmd(121, vec![2_000_000, 50, 100, 0x340a], 0, vec![]),
                // Direct path with div-by-zero -> divisor 1 (`V[1] = 80; V[1] *= 1 / 0` -> 80)
                cmd(121, vec![2_000_001, 80, 0, 0x0000], 0, vec![]),
                cmd(121, vec![2_000_001, 1, 0, 0x330a], 0, vec![]),
                // Saturation clamp at ±2_000_000_000 + optional ±999_999 clamp (`0x03`)
                cmd(121, vec![2_000_002, 1_500_000, 0, 0x0004], 0, vec![]),
                cmd(121, vec![2_000_002, 3, 2, 0x330b], 0, vec![]), // 1_500_000 * 1.5 -> clamped to 999_999
                // Indirect destination (`0x10`): V[10] = 2_000_003; V[3] = 100; *V[10] *= 75 / 100 -> 75
                cmd(121, vec![2_000_010, 2_000_003, 0, 0x0004], 0, vec![]),
                cmd(121, vec![2_000_003, 100, 0, 0x0000], 0, vec![]),
                cmd(121, vec![2_000_010, 75, 100, 0x331a], 0, vec![]),
                // 7-arg dynamic Mutable DB destination (`CDB[0][0][0] = 120; *= 50 / 100` -> 60)
                cmd(
                    121,
                    vec![1_100_000_000, 50, 100, 0x330a, 0, 0, 0],
                    0,
                    vec![],
                ),
                // Contrast integer path (`real_mode = false`, `0x3308`): V[4] = 200; *= 50/100 -> 0
                cmd(121, vec![2_000_004, 200, 0, 0x0000], 0, vec![]),
                cmd(121, vec![2_000_004, 50, 100, 0x3308], 0, vec![]),
            ],
        );

        let mut world = WorldState::new();
        let cdb = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: true,
            had_guidelines_notice: false,
            types: vec![DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![1000],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![120],
                    strings: vec![],
                }],
            }],
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::Mutable, &cdb, None)
            .unwrap();

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("real_math_121".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();

        assert_eq!(world.globals.number(0), 50);
        assert_eq!(world.globals.number(1), 80);
        assert_eq!(world.globals.number(2), 999_999);
        assert_eq!(world.globals.number(3), 75);
        assert_eq!(world.globals.number(4), 0);
        assert_eq!(
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            60
        );
    }

    #[test]
    fn wave11_op101_followed_by_op102_attaches_message_without_extra_confirm_and_legacy_serde() {
        let mut lib = ProgramLibrary::new();
        let mut world = WorldState::new();
        world.systems.set_number(9, 120); // 4 units/tick progressive reveal

        // Progressive 101 immediately followed by 102 (`Fire Embrace II` `@20 -> @21` pattern)
        lib.register_program(
            ProgramId::Named("fe2_attach".into()),
            "fe2_attach",
            vec![
                cmd(101, vec![], 0, vec!["Ask?"]), // 4 units -> finishes after 1 reveal tick
                cmd(102, vec![0x02], 0, vec!["Yes", "No"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_001, 10, 0, 0], 1, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_001, 20, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("fe2_attach".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let empty = InputState::default();
        // Tick 1: enters 101 ("Ask?", 0 revealed) -> Sys[12]=1, Sys[20]=-1
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.systems.number(12), 1);
        assert_eq!(world.systems.number(20), -1);
        assert!(vm.active_choice().is_none());

        // Tick 2 (no input): 4 units reveal (acc=4, last_step=4 -> 4-4+1=1 < 4, 1 more tick to finish)
        // Tick 3 (no input): finishes naturally -> attaches to 102 WITHOUT any confirm press!
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(
            world.systems.number(12),
            1,
            "attached 101 must keep Sys[12] == 1"
        );
        assert_eq!(
            world.systems.number(20),
            0,
            "102 choice must open automatically on reveal end"
        );
        assert_eq!(vm.active_message().unwrap().expanded_text, "Ask?");
        assert_eq!(vm.active_choice().unwrap().options, vec!["Yes", "No"]);

        // Down selects option 1 ("No") while keeping attached 101 open; Confirm resolves both!
        let mut down = InputState::default();
        down.logical.directions[0] = 2;
        vm.tick(&lib, &mut world, &down, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.systems.number(20), 1);
        assert_eq!(world.systems.number(12), 1);

        let mut confirm = InputState::default();
        confirm.logical.buttons = 1;
        vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(1), 20);
        assert_eq!(world.systems.number(12), 0);
        assert_eq!(world.systems.number(20), -1);
        assert!(vm.active_message().is_none());
        assert!(vm.active_choice().is_none());

        // Non-adjacent 101 -> 121 -> 102 does NOT attach: requires normal confirm dismiss on 101.
        world.systems.set_number(9, 1_000_000); // instant reveal
        lib.register_program(
            ProgramId::Named("non_adjacent".into()),
            "non_adjacent",
            vec![
                cmd(101, vec![], 0, vec!["Plain"]),
                cmd(121, vec![2_000_002, 1, 0, 0], 0, vec![]),
                cmd(102, vec![0x02], 0, vec!["A", "B"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("non_adjacent".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.systems.number(12), 1);
        assert_eq!(world.systems.number(20), -1);
        assert!(vm.active_choice().is_none());

        // #316 checkpoint compat: legacy JSON without `followed_by_choice` / `attached_message`.
        let msg_json = serde_json::to_string(vm.active_message().unwrap()).unwrap();
        let legacy_msg_json = msg_json.replace(",\"followed_by_choice\":false", "");
        let restored_msg: MessageState = serde_json::from_str(&legacy_msg_json).unwrap();
        assert!(!restored_msg.followed_by_choice);
        let fiber_json = serde_json::to_string(&vm.fibers()[0]).unwrap();
        let legacy_fiber_json = fiber_json.replace(",\"attached_message\":null", "");
        let restored_fiber: Fiber = serde_json::from_str(&legacy_fiber_json).unwrap();
        assert!(restored_fiber.attached_message.is_none());
    }

    #[test]
    fn wave12_op112_op250_db_string_address_expansion_and_op210_db_string_args() {
        use crate::arithmetic::DatabaseKind;
        use wolf_data::{Database, DatabaseRow, DatabaseType, Span};

        let empty_type = || DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("")],
            }],
        };

        // Build UserDB mimicking `PEDESTAL Remake`:
        // - `UserDB[40][164][0]` = `"???"`, `UserDB[40][165][0]` = `"Search the room"`
        // - `UserDB[22][0][0]` = `"\udb[40:165:0]"` (unlocked To-Do slot)
        // - `UserDB[22][1][0]` = `"\udb[40:164:0]"` (locked To-Do slot)
        // - `UserDB[22][10][0]` = `"\udb[40:164:0]"` (`1_022_001_000` locked sentinel)
        let mut user_types: Vec<DatabaseType> = (0..=40).map(|_| empty_type()).collect();
        let mut udb22_rows: Vec<DatabaseRow> = (0..=10)
            .map(|_| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("")],
            })
            .collect();
        udb22_rows[0].strings[0] = ws(r"\udb[40:165:0]");
        udb22_rows[1].strings[0] = ws(r"\udb[40:164:0]");
        udb22_rows[10].strings[0] = ws(r"\udb[40:164:0]");
        user_types[22] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: udb22_rows,
        };
        let mut udb40_rows: Vec<DatabaseRow> = (0..=165)
            .map(|_| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("")],
            })
            .collect();
        udb40_rows[164].strings[0] = ws("???");
        udb40_rows[165].strings[0] = ws("Search the room");
        user_types[40] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: udb40_rows,
        };
        let user_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: user_types,
            terminator: 0xC4,
        };

        // Build CDataBase mimicking `Hifuu Fragment Demo`:
        // - `CDataBase[2][4][1]` (`1_102_000_401`) = `"Shrine"`
        let mut cdb_types: Vec<DatabaseType> = (0..=2).map(|_| empty_type()).collect();
        let mut cdb2_rows: Vec<DatabaseRow> = (0..=4)
            .map(|_| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![0],
                strings: vec![ws("")],
            })
            .collect();
        cdb2_rows[4].strings[0] = ws("Shrine");
        cdb_types[2] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![1000, 2000],
            rows: cdb2_rows,
        };
        let cdb = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: cdb_types,
            terminator: 0xC4,
        };

        let mut world = WorldState::new();
        world.execution_mode = ExecutionMode::Compat;
        world
            .databases
            .load(DatabaseKind::User, &user_db, None)
            .unwrap();
        world
            .databases
            .load(DatabaseKind::Mutable, &cdb, None)
            .unwrap();

        let mut lib = ProgramLibrary::new();
        let mut reg_common =
            |id: u32, name: &str, commands: Vec<RawCommand>, return_var: Option<i32>| {
                lib.commons_by_name.insert(name.to_owned(), id);
                lib.commons.insert(
                    id,
                    CommonProgramMeta {
                        id,
                        name: name.to_owned(),
                        condition: wolf_data::CommonCondition {
                            flags: 0,
                            encoded_lhs: 0,
                            raw_rhs: 0,
                            remaining: [0, 0],
                        },
                        return_var,
                    },
                );
                lib.register_program(ProgramId::Common(id), name, commands);
            };
        // CE#35: reads `UserDB[22][V[0]][0]` into `cself[6]` via `op=250`, then runs `op=112`
        // comparing `cself[6]` (`1_600_006`) against `1_022_001_000` (`UserDB[22][10][0]`, rhs_mode=1).
        // Locked slot -> V[1] = 1; unlocked slot -> V[1] = 2.
        let packed_cself6_eq_var = (0x0100_0000u32 | 1_600_006u32) as i32;
        reg_common(
            35,
            "pedestal_todo",
            vec![
                // op=250 Read UserDB (0x1200): type=22, row=V[0] (2_000_000), field=0 -> cself[6] (1_600_006)
                cmd(250, vec![22, 2_000_000, 0, 0x1200, 1_600_006], 0, vec![]),
                // op=112: count=1, packed=(op=0, rhs_mode=1, lhs=cself[6]), rhs_addr=1_022_001_000
                cmd(112, vec![1, packed_cself6_eq_var, 1_022_001_000], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_001, 1, 0, 0], 1, vec![]),
                cmd(420, vec![], 0, vec![]),
                cmd(121, vec![2_000_001, 2, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
            None,
        );

        // CE#20: `Hifuu Fragment Demo` `op=112` comparing `S[0]` against `CDataBase[2][4][1]`
        // (`1_102_000_401`) plus Compat OOB `CDataBase[2][99][1]` (`1_102_009_901`) -> `""`.
        let packed_s0_eq_var = (0x0100_0000u32 | 3_000_000u32) as i32;
        reg_common(
            20,
            "hifuu_cdb_112",
            vec![
                cmd(112, vec![1, packed_s0_eq_var, 1_102_000_401], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_002, 10, 0, 0], 1, vec![]),
                cmd(420, vec![], 0, vec![]),
                cmd(121, vec![2_000_002, 20, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
                // OOB CDataBase cell in Compat resolves to `""` without crashing.
                cmd(112, vec![1, packed_s0_eq_var, 1_102_009_901], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_003, 99, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
            None,
        );

        // CE#50: receives non-literal DB string arg in `cself[5]`, copies to `S[5]`, returns `cself[5]`.
        reg_common(
            50,
            "raw_db_arg_callee",
            vec![
                // op=122 mode 1 (raw copy): S[5] = cself[5]
                cmd(122, vec![3_000_005, 0x01, 1_600_005], 0, vec![]),
            ],
            Some(5),
        );
        // Caller invokes CE#50 via `op=210` passing non-literal `1_022_001_000` (`UserDB[22][10][0]`)
        // and writing string return value into mutable `CDataBase[2][4][1]` (`1_102_000_401`)!
        lib.register_program(
            ProgramId::Named("op210_db_caller".into()),
            "op210_db_caller",
            vec![
                // flags: 0 numeric, 1 string (`0x10`), non-literal (`literals=0`), has_output (`0x0100_0000`)
                // `500_050` = Common Event #50 (`500_000 + id`).
                cmd(
                    210,
                    vec![500_050, 0x0100_0010, 1_022_001_000, 1_102_000_401],
                    0,
                    vec![],
                ),
            ],
        );

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        let input = InputState::default();

        // 1. Locked slot (row 1): `op=250` expands `"\udb[40:164:0]"` -> `"???"` in `cself[6]`;
        //    `op=112` expands `1_022_001_000` -> `"???"` -> MATCHES branch 1 (`V[1] == 1`)!
        world.globals.set_number(0, 1);
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(35),
            VarContext {
                common_event: Some(35),
                ..VarContext::default()
            },
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(
            world.globals.number(1),
            1,
            "locked slot must match branch 1"
        );
        assert_eq!(world.commons.string(35 * 100 + 6), "???");

        // 2. Unlocked slot (row 0): `op=250` expands `"\udb[40:165:0]"` -> `"Search the room"`;
        //    `op=112` compares `"Search the room" == "???"` -> DOES NOT MATCH -> branch else (`V[1] == 2`)!
        world.globals.set_number(0, 0);
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(35),
            VarContext {
                common_event: Some(35),
                ..VarContext::default()
            },
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(
            world.globals.number(1),
            2,
            "unlocked slot must fall through to else branch"
        );
        assert_eq!(world.commons.string(35 * 100 + 6), "Search the room");

        // 3. `Hifuu Fragment Demo` `CDataBase[2][4][1]` (`1_102_000_401`) match & mismatch + OOB `""`.
        world.globals.set_string(0, "Shrine".into()).unwrap();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(20),
            VarContext {
                common_event: Some(20),
                ..VarContext::default()
            },
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(2), 10);
        assert_eq!(world.globals.number(3), 0);

        world.globals.set_string(0, String::new()).unwrap();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(20),
            VarContext {
                common_event: Some(20),
                ..VarContext::default()
            },
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(2), 20);
        assert_eq!(
            world.globals.number(3),
            99,
            "Compat OOB DB cell compares as empty string"
        );

        // 4. `op=210` non-literal `DatabaseAddress` passes RAW without expanding (GamePro `0xa0759d`),
        //    and common-event string return value writes directly into mutable `CDataBase[2][4][1]`.
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("op210_db_caller".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.string(5), r"\udb[40:164:0]");
        assert_eq!(
            world
                .databases
                .read_text(DatabaseAddress::decode(1_102_000_401).unwrap())
                .unwrap(),
            r"\udb[40:164:0]"
        );
    }

    #[test]
    fn wave12_map_event_cself_args_in_op300_op210_op112_degrade_in_compat_and_fail_in_strict() {
        // Exact `Misao - 2024 HD Remaster` `Map#17 Ev#1 p2[83]` Library Girl ("小图书") repro:
        // MapEvent (`common_event == None`) calls `op=300` by name `"選択肢"` with
        // `flags = 24643 (0x6043)` (`numeric_count = 3`, `string_count = 4`, `literals = 0b0110`),
        // passing `[2, 2, 0, 3_000_010, 0, 0, 1_600_005]` and strings `["選択肢", "", "是", "否", ""]`.
        // String arg `i=3` is `1_600_005` (`cself[5]`) from a MapEvent!
        let mut world = WorldState::new();
        world.execution_mode = ExecutionMode::Compat;
        world
            .globals
            .set_string(10, "要改变小图书的名字吗？（需要键盘操作）".to_owned())
            .unwrap();

        let mut lib = ProgramLibrary::new();
        // Callee CE#7 ("選択肢"): copies received cself[0..=2] and cself[5..=8] to globals for inspection.
        lib.commons_by_name.insert("選択肢".to_owned(), 7);
        lib.commons.insert(
            7,
            CommonProgramMeta {
                id: 7,
                name: "選択肢".to_owned(),
                condition: wolf_data::CommonCondition {
                    flags: 0,
                    encoded_lhs: 0,
                    raw_rhs: 0,
                    remaining: [0, 0],
                },
                return_var: None,
            },
        );
        lib.register_program(
            ProgramId::Common(7),
            "選択肢",
            vec![
                cmd(121, vec![2_000_010, 1_600_000, 0, 0], 0, vec![]),
                cmd(121, vec![2_000_011, 1_600_001, 0, 0], 0, vec![]),
                cmd(121, vec![2_000_012, 1_600_002, 0, 0], 0, vec![]),
                cmd(122, vec![3_000_020, 0x01, 1_600_005], 0, vec![]),
                cmd(122, vec![3_000_021, 0x01, 1_600_006], 0, vec![]),
                cmd(122, vec![3_000_022, 0x01, 1_600_007], 0, vec![]),
                cmd(122, vec![3_000_023, 0x01, 1_600_008], 0, vec![]),
            ],
        );
        // MapEvent program (executed with `common_event: None`):
        // 1) Exact `op=300` from `Misao HD` `Map#17 Ev#1 p2[83]`
        // 2) `op=210` passing numeric `1_600_000` (`cself[0]`) + string `1_600_005` (`cself[5]`)
        // 3) `op=112` comparing `cself[5]` (`1_600_005`) against `""`
        let packed_cself5_eq_lit = 1_600_005i32;
        let map_prog = ProgramId::MapPage {
            map_id: 17,
            event_id: 1,
            page_index: 2,
        };
        lib.register_program(
            map_prog.clone(),
            "library_girl",
            vec![
                cmd(
                    300,
                    vec![0, 24643, 2, 2, 0, 3_000_010, 0, 0, 1_600_005],
                    0,
                    vec!["選択肢", "", "是", "否", ""],
                ),
                cmd(112, vec![1, packed_cself5_eq_lit], 0, vec![""]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_020, 1, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        lib.register_program(
            ProgramId::Named("map_op210_cself_num".into()),
            "map_op210_cself_num",
            vec![cmd(
                210,
                vec![500_007, 0x11, 1_600_000, 1_600_005],
                0,
                vec![],
            )],
        );

        let map_ctx = VarContext {
            map_id: Some(17),
            event_id: Some(1),
            common_event: None,
        };
        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        let input = InputState::default();

        // 1. Compat mode: `Misao HD` `op=300` + `op=112` succeed with zero error/faults!
        vm.spawn(FiberKind::Main, map_prog.clone(), map_ctx, &lib)
            .unwrap();
        let report = vm
            .tick(&lib, &mut world, &input, &mut VmSubsystems::default())
            .unwrap();
        assert!(
            report.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            report.diagnostics
        );
        assert_eq!(world.globals.number(10), 2);
        assert_eq!(world.globals.number(11), 2);
        assert_eq!(world.globals.number(12), 0);
        assert_eq!(
            world.globals.string(20),
            "要改变小图书的名字吗？（需要键盘操作）"
        );
        assert_eq!(world.globals.string(21), "是");
        assert_eq!(world.globals.string(22), "否");
        assert_eq!(world.globals.string(23), "");
        assert_eq!(
            world.globals.number(20),
            1,
            "cself[5] outside common event compares as empty string"
        );

        // 2. Compat mode: numeric `1_600_000` + string `1_600_005` in `op=210` degrade to `0` and `""`.
        vm.spawn(
            FiberKind::Main,
            ProgramId::Named("map_op210_cself_num".into()),
            map_ctx,
            &lib,
        )
        .unwrap();
        vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(10), 0);
        assert_eq!(world.globals.string(20), "");

        // 3. Strict mode: `MissingCommonContext(1_600_005)` remains a strict fault!
        let mut strict_world = WorldState::new();
        strict_world.execution_mode = ExecutionMode::Strict;
        strict_world
            .globals
            .set_string(10, "prompt".to_owned())
            .unwrap();
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        strict_vm
            .spawn(FiberKind::Main, map_prog, map_ctx, &lib)
            .unwrap();
        let err = strict_vm.tick(
            &lib,
            &mut strict_world,
            &input,
            &mut VmSubsystems::default(),
        );
        assert!(
            err.is_err(),
            "Strict mode must still reject MissingCommonContext on MapEvent op=300 cself arg"
        );
    }

    #[test]
    fn wave13_syss26_27_message_wrap_sys7_cursor_and_sys17_19_choice_se() {
        use crate::arithmetic::DatabaseKind;
        use crate::host::AudioCommand;
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        let mut world = WorldState::new();
        // SysDB type 3 (SE bank): rows 0=Confirm, 1=Move, 2=Cancel (`[path, vol, pitch, loop_start]`).
        let make_se_row = |path: &str| DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![100, 100, 0],
            strings: vec![ws(path)],
        };
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![],
                    rows: vec![],
                },
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![],
                    rows: vec![],
                },
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![],
                    rows: vec![],
                },
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![2000, 1000, 1001, 1002],
                    rows: vec![
                        make_se_row("SE/ok.ogg"),
                        make_se_row("SE/cursor.ogg"),
                        make_se_row("SE/cancel.ogg"),
                    ],
                },
            ],
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();
        world.globals.set_string(1, "Hero".into()).unwrap();
        world.systems.set_string(26, r"[\s[1]] ".into()).unwrap();
        world.systems.set_string(27, " !".into()).unwrap();
        world.systems.set_number(9, 1_000_000);
        world.systems.set_number(17, 0); // Confirm SE -> row 0
        world.systems.set_number(18, 1); // Move SE -> row 1
        world.systems.set_number(19, 2); // Cancel SE -> row 2
        world.systems.set_number(7, 2); // Initial choice cursor = 2

        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("wave13_ui".into());
        lib.register_program(
            prog.clone(),
            "wave13_ui",
            vec![
                // 0: 101 Message with `@4\n` face prefix
                cmd(101, vec![], 0, vec!["@4\nHello"]),
                // 1: 102 Choice (3 options, cancel=option 3 (`0x33`))
                cmd(102, vec![0x33], 0, vec!["A", "B", "C"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_000, 1, 0, 0x04], 1, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_000, 2, 0, 0x04], 1, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(121, vec![2_000_000, 3, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
                // 9: Second 102 Choice (2 options, cancel=CancelBranch 0x52) to verify Sys[7] reset to 0 & Confirm SE
                cmd(102, vec![0x52], 0, vec!["Yes", "No"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_001, 10, 0, 0x04], 1, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_001, 20, 0, 0x04], 1, vec![]),
                cmd(421, vec![], 0, vec![]),
                cmd(121, vec![2_000_001, 99, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );

        let mut vm = Vm::default();
        let mut audio = AudioController::new();
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let idle = InputState::default();

        // Tick 1: `101` wraps with `SysS[26]`/`SysS[27]` after `@4\n` strip and opens immediately
        // attached to `102` (instant reveal + followed_by_choice!).
        let mut subs = VmSubsystems {
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
        assert_eq!(world.systems.number(0), 4);
        assert_eq!(world.systems.string(25), "[Hero] Hello !");
        assert_eq!(vm.active_message().unwrap().expanded_text, "[Hero] Hello !");
        // Choice 1 opened with Sys[7] == 2, and consumed Sys[7] back to 0!
        assert_eq!(vm.active_choice().unwrap().cursor, 2);
        assert_eq!(world.systems.number(7), 0);

        // Tick 2: Press Up -> cursor moves 2 -> 1, plays Sys[18] ("SE/cursor.ogg").
        let mut up_in = InputState::default();
        up_in.logical.directions[0] = 8;
        let mut subs = VmSubsystems {
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &up_in, &mut subs).unwrap();
        assert_eq!(vm.active_choice().unwrap().cursor, 1);
        let cmds = audio.drain_commands();
        assert!(
            cmds.iter().any(
                |c| matches!(c, AudioCommand::StartVoice { path, .. } if path == "SE/cursor.ogg")
            ),
            "expected Sys[18] move SE, got {cmds:?}"
        );

        // Tick 3: Press Cancel on `ChoiceCancelMode::SelectOption(2)` -> selects option 3 AND
        // plays Sys[19] Cancel SE ("SE/cancel.ogg"), NOT Confirm SE!
        let mut cancel_in = InputState::default();
        cancel_in.logical.buttons = 0x02;
        let mut subs = VmSubsystems {
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &cancel_in, &mut subs).unwrap();
        assert_eq!(world.globals.number(0), 3);
        let cmds = audio.drain_commands();
        assert!(
            cmds.iter().any(
                |c| matches!(c, AudioCommand::StartVoice { path, .. } if path == "SE/cancel.ogg")
            ),
            "expected Sys[19] cancel SE on SelectOption cancel, got {cmds:?}"
        );
        // Second choice opened with cursor == 0 (since Sys[7] was reset).
        assert_eq!(vm.active_choice().unwrap().cursor, 0);

        // Tick 4: Press Confirm -> selects option 0 ("Yes") and plays Sys[17] ("SE/ok.ogg").
        let mut ok_in = InputState::default();
        ok_in.logical.buttons = 0x01;
        let mut subs = VmSubsystems {
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &ok_in, &mut subs).unwrap();
        assert_eq!(world.globals.number(1), 10);
        let cmds = audio.drain_commands();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, AudioCommand::StartVoice { path, .. } if path == "SE/ok.ogg")),
            "expected Sys[17] confirm SE, got {cmds:?}"
        );
    }

    #[test]
    fn wave13_sys59_60_confirm_cancel_key_repeat_and_sys15_16_timing() {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("wait_key_loop".into());
        lib.register_program(
            prog.clone(),
            "wait_key_loop",
            vec![
                // Infinite loop: `123` Wait-for-Key (`0x80 | 0x30` = wait for Confirm/Cancel) -> V[0], V[1] += 1
                cmd(170, vec![], 0, vec![]),
                cmd(123, vec![2_000_000, 0xB0], 1, vec![]),
                cmd(121, vec![2_000_001, 1, 0, 0x104], 1, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        );

        let mut world = WorldState::new();
        world.systems.set_number(15, 4); // initial delay = 4 ticks
        world.systems.set_number(16, 2); // repeat interval = 2 ticks
        world.systems.set_number(59, 0); // Confirm repeat DISABLED
        world.systems.set_number(60, 0); // Cancel repeat DISABLED

        let mut vm = Vm::default();
        vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
            .unwrap();
        // Enter the first `123` wait on tick 1 with no keys pressed.
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();

        // Hold Confirm with host falsely advertising `repeat_enabled = 0x03, button_repeat = 0x01`:
        // Because `Sys[59] == 0`, VM MUST fire ONLY ONCE (on rising edge) across 10 held ticks!
        let mut confirm_held = InputState::default();
        confirm_held.logical.buttons = 0x01;
        confirm_held.logical.repeat_enabled = 0x03;
        confirm_held.logical.button_repeat = 0x01;
        for _ in 0..10 {
            vm.tick(
                &lib,
                &mut world,
                &confirm_held,
                &mut VmSubsystems::default(),
            )
            .unwrap();
        }
        assert_eq!(world.globals.number(0), 10);
        assert_eq!(
            world.globals.number(1),
            1,
            "Sys[59]==0 must suppress Confirm repeat even when host sets button_repeat"
        );

        // Release for 1 tick, then enable `Sys[59] = 1` (Confirm repeat) and hold for 9 ticks:
        // Tick 1 (held=1): rising edge -> count=2
        // Ticks 2..=4 (held=2,3,4): delay
        // Tick 5 (held=5, delay=4): repeat 1 -> count=3
        // Tick 6 (held=6): interval gap
        // Tick 7 (held=7): repeat 2 -> count=4
        // Tick 8 (held=8): interval gap
        // Tick 9 (held=9): repeat 3 -> count=5
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        world.systems.set_number(59, 1);
        for _ in 0..9 {
            vm.tick(
                &lib,
                &mut world,
                &confirm_held,
                &mut VmSubsystems::default(),
            )
            .unwrap();
        }
        assert_eq!(world.globals.number(1), 5);

        // Now test `Sys[60] = 1` (Cancel repeat) with Cancel held for 7 ticks:
        // Tick 1 (held=1) -> +1, Tick 5 (held=5) -> +1, Tick 7 (held=7) -> +1 => +3 total (8).
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        world.systems.set_number(60, 1);
        let mut cancel_held = InputState::default();
        cancel_held.logical.buttons = 0x02;
        for _ in 0..7 {
            vm.tick(&lib, &mut world, &cancel_held, &mut VmSubsystems::default())
                .unwrap();
        }
        assert_eq!(world.globals.number(0), 11);
        assert_eq!(world.globals.number(1), 8);

        // #316 Serde round-trip & legacy JSON missing `button_hold_ticks`.
        let json = serde_json::to_string(&vm).unwrap();
        let legacy = json.replace(",\"button_hold_ticks\":[0,7]", "");
        let restored: Vm = serde_json::from_str(&legacy).unwrap();
        assert_eq!(restored.button_hold_ticks, [0, 0]);
    }

    #[test]
    fn wave13_op112_regex_branch_op252_op255_and_mapevent_cself_write_compat() {
        use crate::arithmetic::DatabaseKind;
        use wolf_data::{Database, DatabaseRow, DatabaseType};

        let mut lib = ProgramLibrary::new();
        // Helper CE#2 that returns cself[0] = 77 via CommonTail.return_var = 0.
        let ce2 = common_event(
            2,
            "Ret77",
            0,
            0,
            0,
            vec![cmd(121, vec![1_600_000, 77, 0, 0x04], 0, vec![])],
            Some(0),
        );
        lib.register_common_event(&ce2);

        // 1. Program exercising op=112 op==6 regex, op=252 CDB insert/sort, and op=255 XY array.
        let main_prog = ProgramId::Named("wave13_ops".into());
        lib.register_program(
            main_prog.clone(),
            "wave13_ops",
            vec![
                // op=112 with op=6 (0x6000_0000 | 3_000_000 = S[0]) matching `^Hero-[0-9]+$`
                cmd(
                    112,
                    vec![1, (6u32 << 28 | 3_000_000) as i32],
                    0,
                    vec!["^Hero-[0-9]+$"],
                ),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_000, 1, 0, 0x04], 1, vec![]),
                cmd(420, vec![], 0, vec![]),
                cmd(121, vec![2_000_000, 2, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
                // op=252: sort Mutable type 0 rows 0..2 ascending by field 0
                cmd(252, vec![0, 0, 0, 0x3000, 2], 0, vec![]),
                // op=255: write XY[1](3, 4) = 88, then read into V[1]
                cmd(255, vec![1, 3, 4, 0x0000, 88], 0, vec![]),
                cmd(255, vec![1, 3, 4, 0x1000, 2_000_001], 0, vec![]),
            ],
        );

        let mut world = WorldState::new();
        let cdb = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![1000],
                rows: vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![50],
                        strings: vec![],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![10],
                        strings: vec![],
                    },
                ],
            }],
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::Mutable, &cdb, None)
            .unwrap();
        world.globals.set_string(0, "Hero-42".into()).unwrap();

        let mut vm = Vm::default();
        vm.spawn(FiberKind::Main, main_prog, VarContext::default(), &lib)
            .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(0), 1, "op=112 op==6 regex must match");
        assert_eq!(
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            10,
            "op=252 sort via VM must reorder CDB rows"
        );
        assert_eq!(
            world.globals.number(1),
            88,
            "op=255 XY array via VM must round-trip"
        );

        // 2. MapEvent `cself` write Compat degradation across `121`, `123` poll, `124`, and `210` return writeback!
        let cself_prog = ProgramId::Named("map_cself_writes".into());
        lib.register_program(
            cself_prog.clone(),
            "map_cself_writes",
            vec![
                // 121 direct write to `cself[0]`
                cmd(121, vec![1_600_000, 99, 0, 0x04], 0, vec![]),
                // 123 non-wait poll into `cself[1]`
                cmd(123, vec![1_600_001, 0x0010], 0, vec![]),
                // 124 query into `cself[2]`
                cmd(124, vec![1_600_002, 0x3000, 17], 0, vec![]),
                // 210 call CE#2 with return output into `cself[3]` (`has_output = 0x100_0000`)
                cmd(210, vec![500_002, 0x100_0000, 1_600_003], 0, vec![]),
                // Sentinel write to V[9] = 1234 proving execution continued cleanly!
                cmd(121, vec![2_000_009, 1234, 0, 0x04], 0, vec![]),
            ],
        );
        let map_ctx = VarContext {
            map_id: Some(1),
            event_id: Some(5),
            common_event: None,
        };

        // Compat: zero errors, sentinel V[9] == 1234!
        let mut compat_world = WorldState::new();
        compat_world.execution_mode = ExecutionMode::Compat;
        let mut compat_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        compat_vm
            .spawn(FiberKind::Main, cself_prog.clone(), map_ctx, &lib)
            .unwrap();
        compat_vm
            .tick(
                &lib,
                &mut compat_world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert_eq!(compat_world.globals.number(9), 1234);

        // Strict: fails immediately on `121` MapEvent `cself[0]` write!
        let mut strict_world = WorldState::new();
        let mut strict_vm = Vm::default();
        strict_vm
            .spawn(FiberKind::Main, cself_prog, map_ctx, &lib)
            .unwrap();
        assert!(
            strict_vm
                .tick(
                    &lib,
                    &mut strict_world,
                    &InputState::default(),
                    &mut VmSubsystems::default()
                )
                .is_err()
        );
    }

    #[test]
    fn wave13b_210_compact_literal_args_and_111_short_clauses() {
        let mut lib = ProgramLibrary::new();
        // Callee CE#700: copies cself[0] -> V[0] and cself[5] -> S[0], cself[6] -> S[1], returns 77.
        let callee = common_event(
            700,
            "VoiceHelper",
            1,
            2,
            0,
            vec![
                cmd(121, vec![2_000_000, 1_600_000, 0, 0], 0, vec![]),
                cmd(122, vec![3_000_000, 0x001, 1_600_005], 0, vec![]),
                cmd(122, vec![3_000_001, 0x001, 1_600_006], 0, vec![]),
                cmd(121, vec![1_600_010, 77, 0, 0x04], 0, vec![]),
            ],
            Some(10),
        );
        lib.register_common_event(&callee);

        // Compact WOLF 2.x `op=210` matching GIA CE#397[110]:
        // `flags=0x1011` (`ints=1, strs=1, literals=0b1, has_output=false`), `rest=[42]` (len 1 < 2),
        // literal string 0 in `cmd.strings[1]`.
        let caller_gia = common_event(
            397,
            "CallerGIA",
            0,
            0,
            0,
            vec![
                cmd(
                    210,
                    vec![500_700, 0x1011, 42],
                    0,
                    vec!["(", "ep11_007/ep11_007_068"],
                ),
                // Compact mixed call with `ints=1, strs=2, literals=0b01` (str0 literal, str1 var S[5]),
                // `has_output=true` -> `V[2]`, compact `rest=[99, 3_000_005, 2_000_002]` (len 3 < 4).
                cmd(
                    210,
                    vec![500_700, 0x0100_1021, 99, 3_000_005, 2_000_002],
                    0,
                    vec!["", "lit0"],
                ),
            ],
            None,
        );
        lib.register_common_event(&caller_gia);

        let mut world = WorldState::new();
        world.globals.set_string(5, "var_str1".into()).unwrap();
        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            ProgramId::Common(397),
            VarContext {
                common_event: Some(397),
                ..VarContext::default()
            },
            &lib,
        )
        .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world.globals.number(0), 99);
        assert_eq!(world.globals.string(0), "lit0");
        assert_eq!(world.globals.string(1), "var_str1");
        assert_eq!(world.globals.number(2), 77);

        // Also test standalone GIA `0x1011` call directly!
        let caller_single = ProgramId::Named("gia_single".into());
        lib.register_program(
            caller_single.clone(),
            "gia_single",
            vec![cmd(
                210,
                vec![500_700, 0x1011, 42],
                0,
                vec!["(", "ep11_007/ep11_007_068"],
            )],
        );
        let mut world2 = WorldState::new();
        let mut vm2 = Vm::default();
        vm2.spawn(FiberKind::Main, caller_single, VarContext::default(), &lib)
            .unwrap();
        vm2.tick(
            &lib,
            &mut world2,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(world2.globals.number(0), 42);
        assert_eq!(world2.globals.string(0), "ep11_007/ep11_007_068");

        // `op=111` short clauses matching Wonderland CE#116[183]: `args=[2, 2_000_010, 1, 2]` (count=2, 1 clause).
        let short_111 = ProgramId::Named("short_111".into());
        lib.register_program(
            short_111.clone(),
            "short_111",
            vec![
                cmd(111, vec![2, 2_000_010, 1, 0x12], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_011, 123, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );

        // Strict rejects short 111.
        let mut strict_w = WorldState::new();
        strict_w.globals.set_number(10, 1);
        let mut strict_vm = Vm::default();
        strict_vm
            .spawn(
                FiberKind::Main,
                short_111.clone(),
                VarContext::default(),
                &lib,
            )
            .unwrap();
        assert!(
            strict_vm
                .tick(
                    &lib,
                    &mut strict_w,
                    &InputState::default(),
                    &mut VmSubsystems::default()
                )
                .is_err()
        );

        // Compat clamps to available clause 1, branches into 401[1], and logs `SHORT_111_CLAUSES`.
        let mut compat_w = WorldState::new();
        compat_w.execution_mode = ExecutionMode::Compat;
        compat_w.globals.set_number(10, 1);
        let mut compat_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        compat_vm
            .spawn(FiberKind::Main, short_111, VarContext::default(), &lib)
            .unwrap();
        let report = compat_vm
            .tick(
                &lib,
                &mut compat_w,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert_eq!(compat_w.globals.number(11), 123);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "SHORT_111_CLAUSES"),
            "expected SHORT_111_CLAUSES diagnostic, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn wave13b_124_selectors_0x1000_0x3000_0x4000_and_sys123_sharp() {
        use wolf_data::{
            Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
        };
        let mut world = WorldState::new();
        let mut pics = PictureManager::new(320, 240).unwrap();

        // Build a minimal 10x10 map with tileset=7 and 2 map events.
        let dummy_event = |id: u32, name: &str| MapEvent {
            span: Span::new(0, 0),
            id,
            name: ws(name),
            x: 1,
            y: 1,
            pages: vec![Page {
                span: Span::new(0, 0),
                graphic: PageGraphic {
                    tile_id: -1,
                    name: ws(""),
                    opacity: 255,
                    render_mode: 0,
                    direction: 2,
                    frame: 1,
                },
                conditions: PageConditions {
                    trigger: 0,
                    conditions: [PageCondition {
                        op: 0,
                        var: 0,
                        value: 0,
                    }; 4],
                    raw: vec![0; 37],
                },
                movement: PageMovement {
                    animation_speed: 2,
                    move_speed: 3,
                    move_frequency: 3,
                    move_type: 0,
                },
                flags: 0,
                route_flags: 0,
                routes: Vec::new(),
                commands: Vec::new(),
                features_count: 4,
                shadow_graphic: 0,
                collision_width: 0,
                collision_height: 0,
                page_transfer: None,
                extra_features: Vec::new(),
            }],
        };
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0,
            label: ws("TestMap"),
            tileset: 7,
            width: 10,
            height: 10,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 100]),
            tiles_span: Span::new(0, 0),
            events: vec![dummy_event(0, "Ev0"), dummy_event(1, "Ev1")],
        };
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("ts7"),
            images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
            tags: vec![0; 33],
            flags_marker: 0,
            flags: vec![0; 33],
        };
        let mut scene = MapScene::load(1, &map, ts, None, [5, 4], &world).unwrap();

        // Set `Sys[123] = 1` before `150` Show picture #10 (map_relative | free_deform `0x0600_0000`,
        // 4x2 divisions, color RGB 50/100/180, free corners TL=(10,20), TR=(110,25), BL=(15,80), BR=(120,90)).
        let mut free_args = vec![0_i32; 25];
        free_args[0] = 0x0600_0000;
        free_args[1] = 10;
        free_args[3] = 4;
        free_args[4] = 2;
        free_args[5] = 1;
        free_args[6] = 255;
        free_args[7] = 10;
        free_args[8] = 20;
        free_args[9] = 100;
        free_args[12] = 0x0200_0000;
        free_args[15] = 50;
        free_args[16] = 100;
        free_args[17] = 180;
        free_args[19] = 110;
        free_args[20] = 25;
        free_args[21] = 15;
        free_args[22] = 80;
        free_args[23] = 120;
        free_args[24] = 90;

        world.systems.set_number(123, 1);
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("wave13b_124".into());
        lib.register_program(
            prog.clone(),
            "wave13b_124",
            vec![
                // [0] Show pic 10 (free-deform + map-relative + RGB tint + Sys[123] sharp)
                cmd(150, free_args, 0, vec!["Picture/hero.png"]),
                // [1] Show pic 11 WITHOUT setting Sys[123] again (proves one-shot reset to 0!)
                cmd(
                    150,
                    vec![0x0100, 11, 0, 1, 1, 1, 255, 10, 10, 100, 0],
                    0,
                    vec!["Picture/hero.png"],
                ),
                // [2] Move pic 11 over 10 frames so `picture_remaining_frames(11) == 10`!
                cmd(
                    150,
                    vec![0x0001, 11, 10, 0, 0, 0, 255, 80, 90, 100, 0],
                    0,
                    vec![],
                ),
                // [3..=5] Query `124 0x3000`: sel 19 (active Main PC == 3), 25 (tileset_id == 7), 26 (events.len == 2).
                cmd(124, vec![2_000_019, 0x3000, 19], 0, vec![]),
                cmd(124, vec![2_000_025, 0x3000, 25], 0, vec![]),
                cmd(124, vec![2_000_026, 0x3000, 26], 0, vec![]),
                // [6..=20] Query `124 0x4000` pic 10: 13..=20 (all 4 corners), 23 (priority), 25/26 (divs),
                // 27/28/29 (RGB 50/100/180), 31 (map_rel == 1), and pic 11 sel 32 (rem_frames == 10).
                cmd(124, vec![2_000_030, 0x4000, 10, 13], 0, vec![]),
                cmd(124, vec![2_000_031, 0x4000, 10, 14], 0, vec![]),
                cmd(124, vec![2_000_044, 0x4000, 10, 15], 0, vec![]),
                cmd(124, vec![2_000_045, 0x4000, 10, 16], 0, vec![]),
                cmd(124, vec![2_000_046, 0x4000, 10, 17], 0, vec![]),
                cmd(124, vec![2_000_047, 0x4000, 10, 18], 0, vec![]),
                cmd(124, vec![2_000_048, 0x4000, 10, 19], 0, vec![]),
                cmd(124, vec![2_000_049, 0x4000, 10, 20], 0, vec![]),
                cmd(124, vec![2_000_032, 0x4000, 10, 23], 0, vec![]),
                cmd(124, vec![2_000_033, 0x4000, 10, 25], 0, vec![]),
                cmd(124, vec![2_000_034, 0x4000, 10, 26], 0, vec![]),
                cmd(124, vec![2_000_035, 0x4000, 10, 27], 0, vec![]),
                cmd(124, vec![2_000_036, 0x4000, 10, 28], 0, vec![]),
                cmd(124, vec![2_000_037, 0x4000, 10, 29], 0, vec![]),
                cmd(124, vec![2_000_038, 0x4000, 10, 31], 0, vec![]),
                cmd(124, vec![2_000_039, 0x4000, 11, 32], 0, vec![]),
                // Activate 200% zoom around `(160, 120)` via `290` `op=2`, then query Player (-2) `124 0x1000` sel 6, 7, 28, 29!
                cmd(290, vec![0x0002, 0, 0, 0, 160, 120, 200], 0, vec![]),
                cmd(124, vec![2_000_040, 0x1000, -2, 6], 0, vec![]),
                cmd(124, vec![2_000_041, 0x1000, -2, 28], 0, vec![]),
                cmd(124, vec![2_000_042, 0x1000, -2, 7], 0, vec![]),
                cmd(124, vec![2_000_043, 0x1000, -2, 29], 0, vec![]),
            ],
        );

        let mut vm = Vm::default();
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();

        // `Sys[123]` one-shot sharp flag consumed by pic 10 and cleared before pic 11.
        assert_eq!(world.systems.number(123), 0);
        assert_eq!(pics.picture_sharp(10), Some(true));
        assert_eq!(pics.picture_sharp(11), Some(false));

        // `124 0x3000`: sel 19 == active Main PC (3), sel 25 == tileset_id (7), sel 26 == events.len (2).
        assert_eq!(world.globals.number(19), 3);
        assert_eq!(world.globals.number(25), 7);
        assert_eq!(world.globals.number(26), 2);

        // `124 0x4000` pic 10 getters match PictureManager exactly (all 4 corners TL/TR/BL/BR, RGB, divs, map_rel, rem).
        assert_eq!(
            [world.globals.number(30), world.globals.number(31)],
            [10, 20]
        );
        assert_eq!(
            [world.globals.number(44), world.globals.number(45)],
            [110, 25]
        );
        assert_eq!(
            [world.globals.number(46), world.globals.number(47)],
            [15, 80]
        );
        assert_eq!(
            [world.globals.number(48), world.globals.number(49)],
            [120, 90]
        );
        assert_eq!(world.globals.number(32), 0);
        assert_eq!(world.globals.number(33), 4);
        assert_eq!(world.globals.number(34), 2);
        assert_eq!(world.globals.number(35), 50);
        assert_eq!(world.globals.number(36), 100);
        assert_eq!(world.globals.number(37), 180);
        assert_eq!(world.globals.number(38), 1);
        assert_eq!(world.globals.number(39), 10);

        // `124 0x1000` sel 28/29 apply active 200% zoom around (160, 120): `s + (s - center)`.
        let base_x = world.globals.number(40);
        let zoom_x = world.globals.number(41);
        let base_y = world.globals.number(42);
        let zoom_y = world.globals.number(43);
        assert_eq!(zoom_x, base_x + (base_x - 160));
        assert_eq!(zoom_y, base_y + (base_y - 120));
    }

    #[test]
    fn message_auto_close_and_inline_wait_confirm_match_gamepro_under_disabled_input() {
        // 1. Misao HD `toilet_f.mps` EV#3 P1[20..29]: `op=126(759)` disables ALL logical/player
        //    input, then `op=101` runs `\E\f[25]来～玩～吧～\.\.\.\.\.\.\.\.\^` with `SysS[26]` `\>`
        //    prefix. Must reveal immediately, hold across all 8 `\.` waits (~120 ticks), then
        //    auto-close WITHOUT input so `op=126(247)` and the post-cutscene script execute!
        let mut world = WorldState::new();
        world.systems.set_number(9, 1_000_000); // instant base rate
        world
            .systems
            .set_string(26, "\\-[2]\\wE[3]\\>".into())
            .unwrap();
        world.systems.set_string(27, "\\>".into()).unwrap();
        let prog_id = ProgramId::Named("hanako_autoclose".into());
        let mut lib = ProgramLibrary::default();
        lib.register_program(
            prog_id.clone(),
            "hanako_autoclose",
            vec![
                cmd(126, vec![759], 0, vec![]),
                cmd(
                    101,
                    vec![],
                    0,
                    vec!["\\E\\f[25]来～玩～吧～\\.\\.\\.\\.\\.\\.\\.\\.\\^"],
                ),
                cmd(126, vec![247], 0, vec![]),
                cmd(121, vec![2_000_000, 777, 0, 0], 0, vec![]),
            ],
        );
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(FiberKind::Main, prog_id, VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems::default();
        // Press Confirm/Cancel continuously while op=126(759) is active — must remain ignored
        // until the 8 `\.` waits complete, after which `\^` auto-closes cleanly.
        let mut pressed_input = InputState::default();
        pressed_input.logical.buttons = 0x03;

        // Tick 0: executes `126(759)` and opens `101` message.
        vm.tick(&lib, &mut world, &pressed_input, &mut subs)
            .unwrap();
        assert_eq!(vm.input_policy.logical_mask, 0);
        assert!(vm.active_message().is_some());
        assert_eq!(world.globals.number(0), 0);

        // First ~115 ticks: message stays visible ("来～玩～吧～") during the 8 `\.` waits.
        for t in 1..=110 {
            vm.tick(&lib, &mut world, &pressed_input, &mut subs)
                .unwrap();
            let msg = vm
                .active_message()
                .unwrap_or_else(|| panic!("message closed too early at tick {t}"));
            assert_eq!(msg.visible_text(), "来～玩～吧～");
            assert_eq!(world.globals.number(0), 0);
        }

        // Within the next ~20 ticks, all 8 `\.` waits finish, `\^` auto-closes, `126(247)`
        // re-enables all input, and V[0] = 777 executes without deadlocking!
        for _ in 0..25 {
            vm.tick(&lib, &mut world, &pressed_input, &mut subs)
                .unwrap();
        }
        assert!(
            vm.active_message().is_none(),
            "\\^ message must auto-close even when op=126(759) disabled input"
        );
        assert_eq!(vm.input_policy.logical_mask, 0xF7);
        assert_eq!(world.globals.number(0), 777);

        // 2. Inline `\!` pauses inside `\>` instant prefix (`Misao HD` `memory_toilet_m.mps`):
        //    `"好可怕\\!好脏\\!好痛"` must pause at each `\!` and resume only on Confirm edge.
        let mut msg = MessageState::new(
            "好可怕\\!好脏\\!好痛".into(),
            "\\>好可怕\\!好脏\\!好痛".into(),
            30,
            false,
        )
        .unwrap();
        assert!(!msg.tick(false));
        assert_eq!(msg.visible_text(), "好可怕");
        assert!(msg.waiting_for_confirm);
        assert!(!msg.is_fully_revealed());
        // Holding false stays paused on first `\!`.
        assert!(!msg.tick(false));
        assert_eq!(msg.visible_text(), "好可怕");
        // Confirm edge resumes from first `\!` without dismissing.
        assert!(!msg.tick(true));
        assert!(!msg.waiting_for_confirm);
        // Next tick reveals up to second `\!` and pauses.
        assert!(!msg.tick(false));
        assert_eq!(msg.visible_text(), "好可怕好脏");
        assert!(msg.waiting_for_confirm);
        // Confirm edge resumes from second `\!`.
        assert!(!msg.tick(true));
        assert!(!msg.tick(false));
        assert_eq!(msg.visible_text(), "好可怕好脏好痛");
        assert!(!msg.waiting_for_confirm);
        assert!(msg.is_fully_revealed());
        // Final Confirm edge dismisses.
        assert!(msg.tick(true));

        // 3. `\!` followed by `\^` (`"Foo\\!\\^"`) pauses on `\!`, then auto-closes after Confirm.
        let mut wait_then_auto =
            MessageState::new("Foo\\!\\^".into(), "\\>Foo\\!\\^".into(), 30, false).unwrap();
        assert!(!wait_then_auto.tick(false));
        assert_eq!(wait_then_auto.visible_text(), "Foo");
        assert!(wait_then_auto.waiting_for_confirm);
        assert!(!wait_then_auto.tick(true)); // clears `\!`
        assert!(wait_then_auto.tick(false)); // finishes & auto-closes via `\^`

        // 4. Mid-instant `\.` (`"\\>AB\\.CD"`) must NOT leak `"CD"` before the 15-frame wait drains!
        let mut instant_wait =
            MessageState::new("\\>AB\\.CD".into(), "\\>AB\\.CD".into(), 30, false).unwrap();
        assert!(!instant_wait.tick(false));
        assert_eq!(instant_wait.visible_text(), "AB");
        for _ in 0..14 {
            assert!(!instant_wait.tick(false));
            assert_eq!(instant_wait.visible_text(), "AB");
        }
        assert!(!instant_wait.tick(false)); // wait_remaining hits 0
        assert!(!instant_wait.tick(false)); // reveals "CD"
        assert_eq!(instant_wait.visible_text(), "ABCD");

        // 5. `#316` serde backward compatibility: legacy MessageState JSON without new fields loads cleanly.
        let mut json_val = serde_json::to_value(&msg).unwrap();
        for key in [
            "confirm_waits",
            "next_confirm_wait_index",
            "waiting_for_confirm",
            "auto_close",
        ] {
            json_val.as_object_mut().unwrap().remove(key);
        }
        let legacy: MessageState = serde_json::from_value(json_val).unwrap();
        assert!(legacy.confirm_waits.is_empty());
        assert!(!legacy.waiting_for_confirm);
        assert!(!legacy.auto_close);
    }

    #[test]
    fn op122_special_queries_and_video_picture_compat_diagnostics() {
        // Issue #4: implemented op=122 queries (`<<GET_COMMONEVENT_ID_FROM_NAME>>`,
        // `<<GET_COMMONEVENT_NAME_FROM_ID>>`, `<<GET_TITLE>>`, `<<GET_TITLE_PLUS>>`) succeed
        // in both Strict and Compat modes, while unsupported `<<...>>` queries degrade cleanly
        // with `UNSUPPORTED_122_QUERY` in Compat mode and fail in Strict mode.
        let mut world = WorldState::new();
        world
            .systems
            .set_string(60, "Wolfarl's Sample Game".to_owned())
            .unwrap();
        world.common_event_names.insert(42, "PirateTalk".to_owned());

        let prog_id = ProgramId::Named("issue4_11_compat".into());
        let mut lib = ProgramLibrary::default();
        lib.register_program(
            prog_id.clone(),
            "issue4_11_compat",
            vec![
                // S[0] = <<GET_COMMONEVENT_ID_FROM_NAME>>PirateTalk
                cmd(
                    122,
                    vec![3_000_000, 0x500],
                    0,
                    vec!["<<GET_COMMONEVENT_ID_FROM_NAME>>PirateTalk"],
                ),
                // S[1] = <<GET_COMMONEVENT_ID_FROM_NAME>>MissingEvent
                cmd(
                    122,
                    vec![3_000_001, 0x500],
                    0,
                    vec!["<<GET_COMMONEVENT_ID_FROM_NAME>>MissingEvent"],
                ),
                // S[2] = <<GET_COMMONEVENT_NAME_FROM_ID>>42
                cmd(
                    122,
                    vec![3_000_002, 0x500],
                    0,
                    vec!["<<GET_COMMONEVENT_NAME_FROM_ID>>42"],
                ),
                // S[3] = <<GET_TITLE>>
                cmd(122, vec![3_000_003, 0x500], 0, vec!["<<GET_TITLE>>"]),
                // S[4] = <<MS_VOICE_PLAY>>hello (recognized WOLF 3.72 no-op -> "1", zero warning!)
                cmd(
                    122,
                    vec![3_000_004, 0x40200],
                    0,
                    vec!["<<MS_VOICE_PLAY>>hello"],
                ),
                // S[6] = <<UNKNOWN_FUTURE_DIRECTIVE>>hello (0x40200 unknown -> compat degrade)
                cmd(
                    122,
                    vec![3_000_006, 0x40200],
                    0,
                    vec!["<<UNKNOWN_FUTURE_DIRECTIVE>>hello"],
                ),
                // S[5] = <<FIND_PATH_DIR>>1,2,3,4 (0x500 special query -> "<<NoPath>>" in compat)
                cmd(
                    122,
                    vec![3_000_005, 0x500],
                    0,
                    vec!["<<FIND_PATH_DIR>>1,2,3,4"],
                ),
                // Issue #11: op=150 referencing a missing video file emits MISSING_PICTURE_ASSET
                // (while an existing video file creates PictureSource::Video + VideoCommand::Open).
                cmd(
                    150,
                    vec![0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                    0,
                    vec!["Movie/intro.mp4"],
                ),
            ],
        );

        struct MissingAssets;
        impl AssetHost for MissingAssets {
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, crate::host::HostError> {
                Err(crate::host::HostError::NotFound(path.to_owned()))
            }
            fn exists(&self, _path: &str) -> bool {
                false
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], crate::host::HostError> {
                Err(crate::host::HostError::NotFound(path.to_owned()))
            }
        }

        let mut pictures = crate::picture::PictureManager::new(320, 240).unwrap();
        let mut assets = MissingAssets;
        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(FiberKind::Main, prog_id, VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems {
            pictures: Some(&mut pictures),
            assets: Some(&mut assets),
            ..Default::default()
        };
        let rep = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.globals.string(0), "42");
        assert_eq!(world.globals.string(1), "-1");
        assert_eq!(world.globals.string(2), "PirateTalk");
        assert_eq!(world.globals.string(3), "Wolfarl's Sample Game");
        assert_eq!(world.globals.string(4), "1");
        assert_eq!(world.globals.string(6), "");
        assert_eq!(world.globals.string(5), "<<NoPath>>");
        let codes: Vec<&str> = rep.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(
            codes
                .iter()
                .filter(|&&c| c == "UNSUPPORTED_122_QUERY")
                .count(),
            2
        );
        assert!(codes.contains(&"MISSING_PICTURE_ASSET"));

        // Strict mode still rejects unknown op=122 special queries.
        let strict_id = ProgramId::Named("issue4_strict".into());
        let mut strict_lib = ProgramLibrary::default();
        strict_lib.register_program(
            strict_id.clone(),
            "issue4_strict",
            vec![cmd(
                122,
                vec![3_000_000, 0x500],
                0,
                vec!["<<UNKNOWN_FUTURE_DIRECTIVE>>hello"],
            )],
        );
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        strict_vm
            .spawn(
                FiberKind::Main,
                strict_id,
                VarContext::default(),
                &strict_lib,
            )
            .unwrap();
        let mut empty_subs = VmSubsystems::default();
        assert!(
            strict_vm
                .tick(
                    &strict_lib,
                    &mut world,
                    &InputState::default(),
                    &mut empty_subs
                )
                .is_err()
        );
    }

    #[test]
    fn op_260_offline_fast_fails_with_sys48_neg1_and_zero_byte_counts() {
        let mut world = WorldState::new();
        assert_eq!(
            world.systems.number(48),
            1,
            "Sys[48] must boot idle (1), not downloading (0)"
        );
        world.systems.set_number(43, 123);
        world.systems.set_number(44, 456);

        let prog_id = ProgramId::Named("op260_fast_fail".into());
        let mut lib = ProgramLibrary::default();
        lib.register_program(
            prog_id.clone(),
            "op260_fast_fail",
            vec![
                cmd(260, vec![0], 0, vec!["https://example.invalid/camp.txt"]),
                // Write Sys[48] into V[0] right after op=260 to prove immediate visibility.
                cmd(121, vec![2_000_000, 9_000_048, 0, 0], 0, vec![]),
            ],
        );

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(FiberKind::Main, prog_id, VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems::default();
        let rep = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.systems.number(48), -1);
        assert_eq!(world.systems.number(43), 0);
        assert_eq!(world.systems.number(44), 0);
        assert_eq!(world.globals.number(0), -1);
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.code == "OPTIONAL_EXTERNAL_OPCODE"),
            "op=260 must record an OPTIONAL_EXTERNAL_OPCODE diagnostic"
        );
    }

    #[test]
    fn cross_map_transfer_kills_departing_parallel_map_event_same_tick() {
        let mut world = WorldState::new();
        let ts = wolf_data::TileSet {
            span: Span::new(0, 0),
            name: ws("Set"),
            images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
            tags: vec![0; 256],
            flags_marker: 0,
            flags: vec![0; 256],
        };
        let map = wolf_data::Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("M0"),
            tileset: 0,
            width: 8,
            height: 8,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 64]),
            tiles_span: Span::new(0, 0),
            events: Vec::new(),
        };
        let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();

        let main_prog = ProgramId::MapPage {
            map_id: 0,
            event_id: 1,
            page_index: 0,
        };
        let par_prog = ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        };
        let mut lib = ProgramLibrary::default();
        // Main (Map 0): clear V[0]=0 (simulating title picture delete), then transfer Player to Map 4.
        lib.register_program(
            main_prog.clone(),
            "title_autorun",
            vec![
                cmd(121, vec![2_000_000, 0, 0, 0], 0, vec![]),
                cmd(130, vec![-1, 5, 5, 4, 0], 0, vec![]),
            ],
        );
        // Parallel Map Event (Map 0): if it ran after Map 0 transferred away, it would rewrite V[0]=99!
        lib.register_program(
            par_prog.clone(),
            "title_parallel",
            vec![cmd(121, vec![2_000_000, 99, 0, 0], 0, vec![])],
        );

        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(FiberKind::Main, main_prog, VarContext::default(), &lib)
            .unwrap();
        vm.spawn(
            FiberKind::ParallelMapEvent {
                map_id: 0,
                event_id: 0,
                page_index: 0,
            },
            par_prog,
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..Default::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(
            scene.pending_transfer.as_ref().map(|r| r.map_id),
            Some(4),
            "op=130 must queue Map 4 transfer"
        );
        assert_eq!(
            world.globals.number(0),
            0,
            "departing Map 0 ParallelMapEvent must NOT execute after op=130 queues Map 4 transfer"
        );
    }

    #[test]
    fn issue17_parallel_map_event_calling_177_stop_non_pic_resumes_after_wait() {
        let mut world = WorldState::new();
        let par_prog = ProgramId::MapPage {
            map_id: 75,
            event_id: 0,
            page_index: 0,
        };
        let mut lib = ProgramLibrary::default();
        lib.register_program(
            par_prog.clone(),
            "op_movie_parallel",
            vec![
                cmd(177, vec![], 0, vec![]),                    // StopNonPic
                cmd(180, vec![2], 0, vec![]),                   // Wait 2 ticks
                cmd(121, vec![2_000_000, 42, 0, 0], 0, vec![]), // V[0] = 42
                cmd(178, vec![], 0, vec![]),                    // ResumeNonPic
            ],
        );

        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(
            FiberKind::ParallelMapEvent {
                map_id: 75,
                event_id: 0,
                page_index: 0,
            },
            par_prog,
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let mut subs = VmSubsystems::default();
        // Tick 1: executes 177 and suspends on 180(2).
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert!(vm.is_non_pic_paused());
        assert_eq!(world.globals.number(0), 0);

        // Ticks 2..=3: wait drains, ParallelMapEvent resumes despite non_pic_paused, sets V[0]=42 & clears 177.
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.globals.number(0), 42);
        assert!(!vm.is_non_pic_paused());
    }

    #[test]
    fn wolf35_op104_force_stop_choice_compat_dst_zero_and_124_0x3000_selectors() {
        let mut world = WorldState::new();
        world.execution_mode = ExecutionMode::Compat;
        let mut lib = ProgramLibrary::default();
        // Main fiber opens a 2-option choice; parallel CE calls `op=104` (ForceStopChoice) on tick 2.
        let main_prog = ProgramId::Named("choice_main".into());
        lib.register_program(
            main_prog.clone(),
            "choice_main",
            vec![
                cmd(102, vec![0x02], 0, vec!["Yes", "No"]),
                cmd(401, vec![0], 0, vec![]),
                cmd(121, vec![2_000_000, 11, 0, 0], 1, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_000, 22, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
                // #32 compat invalid dst=0 degrades cleanly without aborting fiber
                cmd(121, vec![0, 99, 0, 0], 0, vec![]),
                // #42 `124:0x3000` selectors 22/23/24/29/31
                cmd(124, vec![2_000_001, 0x3000, 24], 0, vec![]),
                cmd(124, vec![2_000_002, 0x3000, 29], 0, vec![]),
                cmd(124, vec![2_000_003, 0x3000, 22], 0, vec![]),
                cmd(124, vec![2_000_004, 0x3000, 31], 0, vec![]),
            ],
        );
        let killer_prog = ProgramId::Named("choice_killer".into());
        lib.register_program(
            killer_prog.clone(),
            "choice_killer",
            vec![cmd(180, vec![1], 0, vec![]), cmd(104, vec![], 0, vec![])],
        );

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(FiberKind::Main, main_prog, VarContext::default(), &lib)
            .unwrap();
        vm.spawn(
            FiberKind::ParallelCommon { common_id: 1 },
            killer_prog,
            VarContext::default(),
            &lib,
        )
        .unwrap();

        let mut subs = VmSubsystems::default();
        let input = InputState {
            pointer: crate::host::PointerState {
                position: [100.0, 100.0],
                inside_viewport: true,
                ..Default::default()
            },
            ..InputState::default()
        };
        // Tick 1: choice opens; killer waits 1 tick.
        vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
        assert!(vm.active_choice().is_some());
        // Tick 2..3: killer runs `op=104`, clearing active choice; main continues and queries 124.
        vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
        vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
        assert!(vm.active_choice().is_none());
        // IDA `kalwud_exe/Game.exe` `0x9FDBB9`: `124 0x3000 sel=24` returns Game Language ID (`1`=JP default).
        assert_eq!(world.globals.number(1), 1, "sel=24 game language ID (JP=1)");
        assert_eq!(world.globals.number(2), 1, "sel=29 mouse inside viewport");
        assert!(world.globals.number(3) > 0, "sel=22 free RAM MB");
        assert_eq!(world.globals.number(4), 100, "sel=31 default map zoom pct");
    }

    #[test]
    fn issue37_op122_mode3_interactive_text_input_via_dialog_stream_and_dik_scancodes() {
        let mut lib = ProgramLibrary::default();
        let prog = ProgramId::Named("text_entry".into());
        lib.register_program(
            prog.clone(),
            "text_entry",
            vec![
                // Prompt 1: dialog confirm (`flags = 0x1003` -> mode=3, cancelable=true, max=16)
                cmd(122, vec![3_000_000, 0x1003, 16], 0, vec![]),
                // Prompt 2: DIK scancode typing + Enter (`flags = 0x0003` -> non-cancelable, max=12)
                cmd(122, vec![3_000_001, 0x0003, 12], 0, vec![]),
                // Prompt 3: prefill + cancel (`flags = 0x3003` -> prefill=true, cancelable=true)
                cmd(122, vec![3_000_002, 0x3003, 16], 0, vec![]),
            ],
        );

        let mut world = WorldState::new();
        world.globals.set_string(2, "KeepMe".into()).unwrap();
        let mut vm = Vm::default();
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems::default();

        // Tick 1: enters Prompt 1, sets Sys[39] = 1, exposes active_text_input.
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.systems.number(39), 1);
        assert!(vm.active_text_input().is_some());

        // Deliver IME/Japanese dialog submission -> completes Prompt 1 and enters Prompt 2!
        vm.submit_text_input(Some("アヤ".into()));
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.globals.string(0), "アヤ");
        assert_eq!(world.systems.number(39), 1);

        // Prompt 2: type "hi" via raw DIK scancodes (`DIK_H=35`, `DIK_I=23`) + `DIK_RETURN=28`!
        let mut k_h = InputState::default();
        k_h.set_key(35, true);
        vm.tick(&lib, &mut world, &k_h, &mut subs).unwrap();
        assert_eq!(world.globals.string(1), "h");

        let mut k_i = InputState::default();
        k_i.set_key(23, true);
        vm.tick(&lib, &mut world, &k_i, &mut subs).unwrap();
        assert_eq!(world.globals.string(1), "hi");

        let mut k_enter = InputState::default();
        k_enter.set_key(28, true);
        vm.tick(&lib, &mut world, &k_enter, &mut subs).unwrap();
        assert_eq!(world.globals.string(1), "hi");

        // Prompt 3: prefilled "KeepMe", cancel via dialog `None` restores "KeepMe" & sets Sys[39] = -1.
        assert_eq!(
            vm.active_text_input().map(|a| a.current),
            Some("KeepMe".to_owned())
        );
        vm.submit_text_input(None);
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(world.globals.string(2), "KeepMe");
        assert_eq!(world.systems.number(39), -1);
        assert!(vm.active_text_input().is_none());
    }

    #[test]
    fn owh_duplicate_ce_name_last_wins_sys104_camera_and_indirect_actor_graphic() {
        // 1. Duplicate Common Event names resolve to the LAST (highest-ID) event,
        //    matching native `Game.exe` `sub_44E5F0`/`sub_4B2220`.
        let make_ce = |id: u32, name: &str, commands: Vec<RawCommand>| wolf_data::CommonEvent {
            span: Span::new(0, 0),
            id,
            unknown1: 0,
            unknown2: [0; 7],
            condition: CommonCondition {
                flags: 32,
                encoded_lhs: 2_000_000,
                raw_rhs: 0,
                remaining: [0, 0],
            },
            name: ws(name),
            commands,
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
                tail_marker: 0x91,
                tail: None,
            },
        };
        let mut lib = ProgramLibrary::new();
        lib.register_common_event(&make_ce(
            5,
            "主人公アクション",
            vec![cmd(121, vec![2_000_000, 5, 0, 0], 0, vec![])],
        ));
        lib.register_common_event(&make_ce(
            304,
            "主人公アクション",
            vec![cmd(121, vec![2_000_000, 304, 0, 0], 0, vec![])],
        ));
        assert_eq!(lib.common_id_by_name("主人公アクション"), Some(304));

        // 2. Program executes `op=300` by name, `op=281` lock + `Sys[104/105]` writes + immediate
        //    `op=124` screen-coord query, and indirect `op=122` (`flags = 0x11`) writing
        //    `9_100_000 + 10*EvID + 9` (`ActorGraphic`) onto map event 2 and player (`9_180_009`)!
        let main_prog = ProgramId::Common(99);
        lib.register_program(
            main_prog.clone(),
            "owh_main",
            vec![
                // Call duplicated CE by name -> must invoke CE#304 (V[0] = 304)
                cmd(300, vec![0, 0], 0, vec!["主人公アクション"]),
                // Lock camera (`281 mode=2`) then set Sys[104]=320, Sys[105]=160
                cmd(281, vec![2, 0, 0], 0, vec![]),
                cmd(121, vec![9_000_104, 320, 0, 0], 0, vec![]),
                cmd(121, vec![9_000_105, 160, 0, 0], 0, vec![]),
                // Same-tick `124 0x1000` player scrX (sel=6) & scrY (sel=7) must reflect new camera!
                cmd(124, vec![2_000_001, 0x1000, -2, 6], 0, vec![]),
                cmd(124, vec![2_000_002, 0x1000, -2, 7], 0, vec![]),
                // Indirect `op=122` (`flags = 17 = 0x11`) targeting `9_100_029` (ev=2 graphic)
                cmd(121, vec![1_600_010, 9_100_029, 0, 4], 0, vec![]),
                cmd(122, vec![1_600_009, 0], 0, vec!["CharaChip/Victor.png"]),
                cmd(122, vec![1_600_010, 17, 1_600_009], 0, vec![]),
                // Direct `op=122` targeting player graphic (`9_180_009`)
                cmd(122, vec![9_180_009, 0], 0, vec!["CharaChip/Heroine.png"]),
            ],
        );

        let mut world = WorldState::new();
        let page = wolf_data::Page {
            span: Span::new(0, 0),
            graphic: wolf_data::PageGraphic {
                name: ws(""),
                tile_id: -1,
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: wolf_data::PageConditions {
                trigger: 0,
                conditions: [wolf_data::PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: wolf_data::PageMovement {
                animation_speed: 3,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0,
            route_flags: 0,
            routes: Vec::new(),
            commands: Vec::new(),
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: Vec::new(),
        };
        let map = wolf_data::Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0,
            label: ws("OWH"),
            tileset: 0,
            width: 50,
            height: 30,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 50 * 30]),
            tiles_span: Span::new(0, 0),
            events: vec![wolf_data::MapEvent {
                span: Span::new(0, 0),
                id: 2,
                name: ws("Victor"),
                x: 12,
                y: 8,
                pages: vec![page],
            }],
        };
        let ts = wolf_data::TileSet {
            span: Span::new(0, 0),
            name: ws("ts"),
            images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
            tags: vec![0; 64],
            flags_marker: 0,
            flags: vec![0; 64],
        };
        let mut scene = MapScene::load(0, &map, ts, None, [15, 10], &world).unwrap();
        scene.update_camera([640, 480]);
        let mut pics = PictureManager::new(640, 480).unwrap();

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            main_prog,
            VarContext {
                map_id: Some(0),
                event_id: None,
                common_event: Some(99),
            },
            &lib,
        )
        .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();

        assert_eq!(
            world.globals.number(0),
            304,
            "duplicate CE name must call CE#304"
        );
        assert_eq!(scene.camera.position, [320, 160]);
        assert_eq!(pics.camera_offset(), [320, 160]);
        // Player at tile (15, 10) -> px (480, 320); with camera (320, 160):
        // scrX = 480 - 320 + 16 = 176, scrY = 320 - 160 + 32 = 192!
        assert_eq!(world.globals.number(1), 176);
        assert_eq!(world.globals.number(2), 192);
        assert_eq!(scene.events[&2].actor.graphic, "CharaChip/Victor.png");
        assert_eq!(scene.player.graphic, "CharaChip/Heroine.png");
    }

    #[test]
    fn phase2_op141_noop_and_16m_unmapped_compat_vs_strict() {
        let mut world = WorldState::new();
        world.execution_mode = ExecutionMode::Compat;
        // Pre-populate `15_000_005` (`CE#0 cself[5]`) to prove `16_000_005` NEVER aliases to `15_xxx_xxx`!
        world
            .write_number(
                VarAddress::Common {
                    common_id: 0,
                    slot: 5,
                },
                777,
                VarContext::default(),
            )
            .unwrap();

        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("phase2_16m".into());
        lib.register_program(
            prog.clone(),
            "phase2_16m",
            vec![
                // op=141 ObsoleteVoice1x -> clean no-op
                cmd(141, vec![1, 2, 3], 0, vec![]),
                // Compat write to unmapped 16_000_005 -> silent no-op + aggregated diagnostic
                cmd(121, vec![16_000_005, 999, 0, 0x04 | 0x08], 0, vec![]),
                // Compat write to another slot in 16M bank -> aggregates into same bank diagnostic
                cmd(121, vec![16_000_099, 123, 0, 0x04 | 0x08], 0, vec![]),
                // Compat read from 16_000_005 into V[1] -> returns 0 (NOT 777!)
                cmd(121, vec![2_000_001, 16_000_005, 0, 0x08], 0, vec![]),
            ],
        );

        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
            .unwrap();
        let rep = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();

        // `15_000_005` is completely untouched (`777`); read from `16_000_005` yielded `0`.
        assert_eq!(
            world
                .read_number(
                    VarAddress::Common {
                        common_id: 0,
                        slot: 5,
                    },
                    VarContext::default()
                )
                .unwrap(),
            777
        );
        assert_eq!(world.globals.number(1), 0);
        let unmapped_diags: Vec<&Diagnostic> = rep
            .diagnostics
            .iter()
            .filter(|d| d.code == "UNMAPPED_NUMERIC_ADDRESS")
            .collect();
        assert_eq!(
            unmapped_diags.len(),
            2,
            "expected 1 write + 1 read bank diag"
        );
        assert!(
            unmapped_diags
                .iter()
                .any(|d| d.message.contains("16M (write)") && d.count == 2)
        );
        assert!(
            unmapped_diags
                .iter()
                .any(|d| d.message.contains("16M (read)") && d.count == 1)
        );

        // Strict mode: op=141 succeeds, while 16_000_005 fails with InvalidAddress.
        let mut strict_world = WorldState::new();
        let mut strict_lib = ProgramLibrary::new();
        let p_ok = ProgramId::Named("op141_strict".into());
        strict_lib.register_program(
            p_ok.clone(),
            "op141_strict",
            vec![cmd(141, vec![], 0, vec![])],
        );
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        strict_vm
            .spawn(FiberKind::Main, p_ok, VarContext::default(), &strict_lib)
            .unwrap();
        strict_vm
            .tick(
                &strict_lib,
                &mut strict_world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();

        strict_vm
            .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        assert!(matches!(
            strict_vm.tick(
                &lib,
                &mut strict_world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            ),
            Err(VmError::Arithmetic(ArithmeticError::InvalidAddress(
                16_000_005
            )))
        ));
    }

    #[test]
    fn phase2_op124_shared_dispatch_0x2000_0x3000_0x4000() {
        struct PixelAudioHost;
        impl AssetHost for PixelAudioHost {
            fn exists(&self, _path: &str) -> bool {
                true
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                Err(HostError::NotFound(path.to_owned()))
            }
            fn image_dimensions(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
                Ok([64, 64])
            }
            fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
                if path.contains("bgm") {
                    Ok(Some(91_234))
                } else if path.contains("bgs") {
                    Ok(Some(12_345))
                } else {
                    Ok(None)
                }
            }
            fn screen_pixel_rgb(&self, x: i32, y: i32) -> Option<[u8; 3]> {
                if x == 10 && y == 20 {
                    Some([11, 22, 33])
                } else {
                    None
                }
            }
        }

        let mut world = WorldState::new();
        world.game_language_id = 4; // zh-CN
        world.globals.set_number(5, 50); // target for indirect V[5] via raw 5 -> 2_000_005
        world.globals.set_number(6, 500);
        world.globals.set_number(7, 500);
        world.globals.set_number(8, 999);
        world.globals.set_number(9, 777); // untouched by invalid category / op=9
        world.globals.set_number(40, 5); // indirect pointer = 5 (< 1_000_000 -> +2_000_000)

        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut assets = PixelAudioHost;
        let mut audio = AudioController::new();
        audio
            .apply_spec(
                crate::audio::AudioSpec {
                    bus: crate::host::AudioBus::Bgm,
                    path: Some("BGM/bgm_main.ogg".into()),
                    row: 1,
                    volume: 100,
                    pitch: 100,
                    duration: 0,
                    seek_ms: 0,
                    loop_start_ms: 0,
                    group: 0,
                    pan: 0,
                    action: 0,
                },
                false,
            )
            .unwrap();
        audio
            .apply_spec(
                crate::audio::AudioSpec {
                    bus: crate::host::AudioBus::Bgs,
                    path: Some("BGS/bgs_wind.ogg".into()),
                    row: 2,
                    volume: 100,
                    pitch: 100,
                    duration: 0,
                    seek_ms: 0,
                    loop_start_ms: 0,
                    group: 3,
                    pan: 0,
                    action: 0,
                },
                false,
            )
            .unwrap();
        world.systems.set_number(99, 3);

        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("phase2_124".into());
        lib.register_program(
            prog.clone(),
            "phase2_124",
            vec![
                // Create pic 10 (Add blend=1 at (0,0) 64x64, priority 0) and pic 20 (Normal blend=0 at (0,0) 64x64)
                // args: [flags, id, delay, divX, divY, pat, opacity, x, y, scale, rot]
                cmd(
                    150,
                    vec![0x0000_0100, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                    0,
                    vec!["Picture/a.png"],
                ),
                cmd(
                    150,
                    vec![0x0000_0000, 20, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                    0,
                    vec!["Picture/b.png"],
                ),
                // Move pic 10 over 10 frames then 4 frames with `blend_raw=15` (`0x0F01` = keep blend Add=1)
                cmd(
                    150,
                    vec![0x0F01, 10, 10, 0, 0, 0, 255, 20, 20, 100, 0],
                    0,
                    vec![],
                ),
                cmd(
                    150,
                    vec![0x0F01, 10, 4, 0, 0, 0, 255, 30, 30, 100, 0],
                    0,
                    vec![],
                ),
                // Shared dispatch checks:
                // 1) Invalid category 0x5000 -> silent no-op (V[9] remains 777)
                cmd(124, vec![2_000_009, 0x5000, 23], 0, vec![]),
                // 2) Compound op 9 -> silent no-op (V[9] remains 777)
                cmd(124, vec![2_000_009, 0x3900, 23], 0, vec![]),
                // 3) Indirect dst (`flags & 0x10`): V[40]=5 (<1M) -> V[5] = sel 23 (1024)
                cmd(124, vec![2_000_040, 0x3010, 23], 0, vec![]),
                // 4) Compound op 6 = MAX (V[6]=500 max 1024 -> 1024) & op 7 = MIN (V[7]=500 min 1024 -> 500)
                cmd(124, vec![2_000_006, 0x3600, 23], 0, vec![]),
                cmd(124, vec![2_000_007, 0x3700, 23], 0, vec![]),
                // 5) Compound op 8 = ABS on missing pic hit (-1) -> |-1| = 1
                cmd(124, vec![2_000_008, 0x4800, 999, 8], 0, vec![]),
                // 6) `flags & 0x01` clamp `±999_999` on Set: 0x2000 sel 157 miss (-2_000_000_000) -> -999_999!
                cmd(
                    124,
                    vec![2_000_010, (157 << 16) | 0x2001, 300, 200],
                    0,
                    vec![],
                ),
                // 0x2000 sel 156/157 hit & miss, sel 158..=160 RGB + OOB=255
                cmd(
                    124,
                    vec![2_000_011, (157 << 16) | 0x2000, 10, 10],
                    0,
                    vec![],
                ),
                cmd(
                    124,
                    vec![2_000_012, (157 << 16) | 0x2000, 300, 200],
                    0,
                    vec![],
                ),
                cmd(
                    124,
                    vec![2_000_013, (158 << 16) | 0x2000, 10, 20],
                    0,
                    vec![],
                ),
                cmd(
                    124,
                    vec![2_000_014, (159 << 16) | 0x2000, 10, 20],
                    0,
                    vec![],
                ),
                cmd(
                    124,
                    vec![2_000_015, (160 << 16) | 0x2000, 10, 20],
                    0,
                    vec![],
                ),
                cmd(124, vec![2_000_016, (158 << 16) | 0x2000, -1, 0], 0, vec![]),
                // 0x3000 sel 5, 6, 23, 24, 27, 28, 34, 35, unknown 99
                cmd(124, vec![2_000_020, 0x3000, 5], 0, vec![]),
                cmd(124, vec![2_000_021, 0x3000, 6], 0, vec![]),
                cmd(124, vec![2_000_022, 0x3000, 23], 0, vec![]),
                cmd(124, vec![2_000_023, 0x3000, 24], 0, vec![]),
                cmd(124, vec![2_000_024, 0x3000, 27], 0, vec![]),
                cmd(124, vec![2_000_025, 0x3000, 28], 0, vec![]),
                cmd(124, vec![2_000_026, 0x3000, 34], 0, vec![]),
                cmd(124, vec![2_000_027, 0x3000, 35], 0, vec![]),
                cmd(124, vec![2_000_028, 0x3000, 99], 0, vec![]),
                // 0x4000 sel 8 (missing=-1, active hit=1), sel 30 (blend), sel 32/33, sel 36/37
                cmd(124, vec![2_000_030, 0x4000, 999, 8], 0, vec![]),
                cmd(124, vec![2_000_031, 0x4000, 10, 8], 0, vec![]),
                cmd(124, vec![2_000_032, 0x4000, 10, 30], 0, vec![]),
                cmd(124, vec![2_000_033, 0x4000, 999, 30], 0, vec![]),
                cmd(124, vec![2_000_034, 0x4000, 20, 36], 0, vec![]),
                cmd(124, vec![2_000_035, 0x4000, 10, 37], 0, vec![]),
                // Wait 3 ticks while pic 10 ticks down (not ticked by vm alone, so check 32/33 directly below)
                cmd(124, vec![2_000_036, 0x4000, 10, 32], 0, vec![]),
                cmd(124, vec![2_000_037, 0x4000, 10, 33], 0, vec![]),
            ],
        );

        let mut vm = Vm::default();
        vm.set_last_triggered_event_id(17);
        vm.set_prev_frame_timings_us(3450, 1290);
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let mut inp = InputState {
            pad_connected: true,
            ..InputState::default()
        };
        inp.pointer.position = [10.0, 10.0];
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            audio: Some(&mut audio),
            assets: Some(&mut assets),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &inp, &mut subs).unwrap();

        assert_eq!(
            world.globals.number(9),
            777,
            "invalid cat / op=9 must not write"
        );
        assert_eq!(
            world.globals.number(5),
            1024,
            "0x10 indirect <1M adds +2_000_000"
        );
        assert_eq!(world.globals.number(6), 1024, "op=6 must be MAX");
        assert_eq!(world.globals.number(7), 500, "op=7 must be MIN");
        assert_eq!(world.globals.number(8), 1, "op=8 must be ABS(|-1|)");
        assert_eq!(world.globals.number(10), -999_999, "0x01 must clamp Set");
        assert_eq!(
            world.globals.number(11),
            20,
            "0x2000 sel 157 highest pic ID"
        );
        assert_eq!(
            world.globals.number(12),
            -2_000_000_000,
            "0x2000 sel 157 miss"
        );
        assert_eq!(
            [
                world.globals.number(13),
                world.globals.number(14),
                world.globals.number(15)
            ],
            [11, 22, 33]
        );
        assert_eq!(world.globals.number(16), 255, "0x2000 sel 158 OOB -> 255");
        assert_eq!(
            world.globals.number(20),
            91_234,
            "0x3000 sel 5 BGM duration ms"
        );
        assert_eq!(
            world.globals.number(21),
            12_345,
            "0x3000 sel 6 BGS[Sys99] duration ms"
        );
        assert_eq!(
            world.globals.number(22),
            1024,
            "0x3000 sel 23 free memory MB"
        );
        assert_eq!(world.globals.number(23), 4, "0x3000 sel 24 language ID");
        assert_eq!(
            world.globals.number(24),
            1,
            "0x3000 sel 27 XInput connected"
        );
        assert_eq!(
            world.globals.number(25),
            17,
            "0x3000 sel 28 triggered event ID"
        );
        assert_eq!(world.globals.number(26), 34, "0x3000 sel 34 logic 0.1ms");
        assert_eq!(world.globals.number(27), 12, "0x3000 sel 35 draw 0.1ms");
        assert_eq!(world.globals.number(28), 0, "0x3000 unknown -> 0");
        assert_eq!(
            world.globals.number(30),
            -1,
            "0x4000 sel 8 missing pic -> -1"
        );
        assert_eq!(world.globals.number(31), 1, "0x4000 sel 8 active hit -> 1");
        assert_eq!(world.globals.number(32), 1, "0x4000 sel 30 Add blend == 1");
        assert_eq!(world.globals.number(33), -1, "0x4000 sel 30 missing -> -1");
        assert_eq!(
            world.globals.number(34),
            10,
            "0x4000 sel 36 prev pic of 20 -> 10"
        );
        assert_eq!(
            world.globals.number(35),
            20,
            "0x4000 sel 37 next pic of 10 -> 20"
        );
        assert_eq!(
            world.globals.number(36),
            4,
            "0x4000 sel 32 total move duration"
        );
        assert_eq!(
            world.globals.number(37),
            4,
            "0x4000 sel 33 remaining frames"
        );

        // Tick pictures 2 frames and verify sel 32 (duration=4) vs sel 33 (remaining=2) diverge,
        // and verify `pad_connected == false` returns `-1` for `0x3000 sel 27`!
        pics.tick(2).unwrap();
        let prog2 = ProgramId::Named("phase2_124_after".into());
        lib.register_program(
            prog2.clone(),
            "phase2_124_after",
            vec![
                cmd(124, vec![2_000_036, 0x4000, 10, 32], 0, vec![]),
                cmd(124, vec![2_000_037, 0x4000, 10, 33], 0, vec![]),
                cmd(124, vec![2_000_024, 0x3000, 27], 0, vec![]),
            ],
        );
        vm.spawn(FiberKind::Main, prog2, VarContext::default(), &lib)
            .unwrap();
        let mut subs2 = VmSubsystems {
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs2)
            .unwrap();
        assert_eq!(world.globals.number(36), 4, "sel 32 stays total duration 4");
        assert_eq!(world.globals.number(37), 2, "sel 33 decrements to 2");
        assert_eq!(world.globals.number(24), -1, "sel 27 disconnected -> -1");
    }

    #[test]
    fn phase2_op290_raw_slots_mask_self_op150_xy_image_and_op270_overlays() {
        let mut world = WorldState::new();
        // Set XY arrays (`grid[x][y]`) for 2x1 dynamic `<XY_IMAGE/XSIZE=2/YSIZE=1/R=1/G=2>`
        world.xy_arrays_num.insert(
            1,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 255)])),
                (1, BTreeMap::from([(0, 64)])),
            ]),
        );
        world.xy_arrays_num.insert(
            2,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 128)])),
                (1, BTreeMap::from([(0, 32)])),
            ]),
        );
        // Set V[0]=999 to verify RAW literal slots are NOT variable-resolved!
        world.globals.set_number(0, 999);

        let ws = |s: &str| wolf_data::WolfString {
            text: s.into(),
            raw: s.as_bytes().to_vec(),
            encoding: wolf_data::TextEncoding::Utf8,
            span: wolf_data::Span::new(0, 0),
        };
        let page = wolf_data::Page {
            span: wolf_data::Span::new(0, 0),
            graphic: wolf_data::PageGraphic {
                name: ws("CharaChip/npc.png"),
                tile_id: -1,
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: wolf_data::PageConditions {
                trigger: 0,
                conditions: [wolf_data::PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: wolf_data::PageMovement {
                animation_speed: 3,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0,
            route_flags: 0,
            routes: vec![],
            commands: vec![],
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        };
        let map = wolf_data::Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("M"),
            tileset: 0,
            width: 5,
            height: 5,
            unknown: None,
            layers: 1,
            tiles_span: wolf_data::Span::new(0, 0),
            tiles: Some(vec![0; 25]),
            events: vec![wolf_data::MapEvent {
                span: wolf_data::Span::new(0, 0),
                id: 7,
                name: ws("SelfEv"),
                x: 2,
                y: 2,
                pages: vec![page],
            }],
        };
        let ts = wolf_data::TileSet {
            span: wolf_data::Span::new(0, 0),
            name: ws("TS"),
            images: vec![ws(""); 16],
            tags: vec![0; 64],
            flags_marker: 0xFF,
            flags: vec![0; 64],
        };
        let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();
        // Attach overlays on Player (-2, slot 1) and Follower 1 (-3, slot 2)
        scene
            .actor_mut(-2)
            .unwrap()
            .overlay_graphics
            .insert(5, "CharaChip/cape.png".into());
        scene
            .party_characters
            .insert(1, ("CharaChip/p1.png".into(), String::new()));
        scene
            .party_characters
            .insert(2, ("CharaChip/p2.png".into(), String::new()));

        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::MapPage {
            map_id: 0,
            event_id: 7,
            page_index: 0,
        };
        lib.register_program(
            prog.clone(),
            "phase2_290_150_270",
            vec![
                // 1. op=150 `<XY_IMAGE/...>` creates picture 5 from XY arrays
                cmd(
                    150,
                    vec![0x0000, 5, 0, 1, 1, 1, 255, 10, 10, 100, 0],
                    0,
                    vec!["<XY_IMAGE/XSIZE=2/YSIZE=1/R=1/G=2>"],
                ),
                // 2. op=290[mask] `0x73` with upper garbage bits (`0xF073`) and `-1` self-event -> masks event 7!
                cmd(290, vec![0xF073, 0, -1, -1, 0, 0, 0], 0, vec![]),
                // 3. op=290[mask] `0x93` -> enables map tile masking synced onto `scene.map_masked()`
                cmd(290, vec![0x0093, 0, 0, 0, 0, 0, 0], 0, vec![]),
                // 4. op=270 mode 4 sub 0x50 (0x54 hide all) must NOT clear overlays
                cmd(270, vec![0x54], 0, vec![]),
                // 5. op=270 mode 2 set slot 1 -> clears Player (-2) overlays!
                cmd(270, vec![2, 1], 0, vec!["CharaChip/new_hero.png"]),
            ],
        );

        let mut vm = Vm::default();
        vm.spawn(
            FiberKind::Main,
            prog,
            VarContext {
                map_id: Some(0),
                event_id: Some(7),
                common_event: None,
            },
            &lib,
        )
        .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();

        assert_eq!(pics.picture_dimensions(5), Some([2, 1]));
        let rendered = pics.emit_render_scene(vec![]).unwrap();
        assert_eq!(rendered.dynamic_images.len(), 1);
        let dyn_img = rendered.dynamic_images.values().next().unwrap();
        assert_eq!(dyn_img.rgba, vec![255, 128, 0, 255, 64, 32, 0, 255]);
        assert!(
            scene.events[&7].actor.masked,
            "0xF073 with -1 must mask self event 7"
        );
        assert!(
            scene.map_masked(),
            "0x93 must sync map_masked onto MapScene"
        );
        assert!(
            scene.actor(-2).unwrap().overlay_graphics.is_empty(),
            "op=270 mode 2 on slot 1 must clear Player overlays"
        );
    }

    #[test]
    fn phase2_input_sys38_key_wait_sys134_135_pad_gating_and_cfg40_numpad_diagonal() {
        let mut world = WorldState::new();
        let policy = InputPolicy::default();
        let prev = InputState::default();

        // 1. `Sys[38]` keyboard-wait (`0x180`, key_filter=0) mouse/pad gating.
        let mut mouse_click = InputState::default();
        mouse_click.pointer.buttons = 0x01; // left click
        let mut pad_press = InputState::default();
        pad_press.set_pad_button(301, true);
        assert_eq!(
            sample_input_123(0x180, 0, &mouse_click, &prev, policy, true, 0),
            0
        );
        assert_eq!(
            sample_input_123(0x180, 0, &mouse_click, &prev, policy, true, 1),
            20
        );
        assert_eq!(
            sample_input_123(0x180, 0, &pad_press, &prev, policy, true, 1),
            0
        );
        assert_eq!(
            sample_input_123(0x180, 0, &pad_press, &prev, policy, true, 2),
            301
        );
        assert_eq!(
            sample_input_123(0x180, 0, &mouse_click, &prev, policy, true, 3),
            20
        );
        assert_eq!(
            sample_input_123(0x180, 0, &pad_press, &prev, policy, true, 3),
            301
        );

        // 2. `Sys[134]` (POV) and `Sys[135]` (L-stick) independent direction gating.
        let mut pad_dir = InputState::default();
        pad_dir.set_pad_pov_dpad(0x01); // POV Up
        pad_dir.set_pad_lstick_dpad(0x08); // L-stick Right
        pad_dir.logical.directions = [8, 9, 8, 0, 0, 6, 8, 6];
        // Both enabled (default 1/1) -> Up+Right (dir8 = 9)
        let both_on = apply_system_button_bindings(&pad_dir, &world, policy);
        assert_eq!(both_on.logical.directions[1], 9);
        // Disable POV (`Sys[134] = 0`) -> only L-stick Right remains (dir8 = 6)
        world.write_system_number(134, 0).unwrap();
        let lstick_only = apply_system_button_bindings(&pad_dir, &world, policy);
        assert_eq!(lstick_only.logical.directions[1], 6);
        // Disable L-stick too (`Sys[135] = 0`) -> zeroed!
        world.write_system_number(135, 0).unwrap();
        let both_off = apply_system_button_bindings(&pad_dir, &world, policy);
        assert_eq!(both_off.logical.directions[1], 0);

        // 3. `Game.dat cfg[40]` numpad diagonal keys (`Num1=0x4F`, `Num3=0x51`, `Num7=0x47`, `Num9=0x49`).
        for (dik, expected_dir8) in [(0x4Fu8, 1), (0x51, 3), (0x47, 7), (0x49, 9)] {
            let mut key_in = InputState::default();
            key_in.set_key(dik, true);
            world.numpad_diagonal_enabled = false;
            assert_eq!(
                apply_system_button_bindings(&key_in, &world, policy)
                    .logical
                    .directions[1],
                0
            );
            world.numpad_diagonal_enabled = true;
            assert_eq!(
                apply_system_button_bindings(&key_in, &world, policy)
                    .logical
                    .directions[1],
                expected_dir8
            );
        }
    }

    #[test]
    fn op150_unresolved_resource_path_degrades_in_compat_and_faults_in_strict() {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("op150_unresolved".into());
        lib.register_program(
            prog.clone(),
            "op150_unresolved",
            vec![
                cmd(
                    150,
                    vec![0x00, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                    0,
                    vec!["<<NotFound>>.png"],
                ),
                cmd(121, vec![2_000_000, 77, 0, 0], 0, vec![]),
            ],
        );

        // Strict mode faults immediately.
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        assert!(
            strict_vm
                .spawn_main_if_idle(prog.clone(), VarContext::default(), &lib)
                .unwrap()
                .is_some()
        );
        let mut strict_world = WorldState::new();
        let mut strict_pics = PictureManager::new(320, 240).unwrap();
        let err = strict_vm
            .tick(
                &lib,
                &mut strict_world,
                &InputState::default(),
                &mut VmSubsystems {
                    pictures: Some(&mut strict_pics),
                    ..VmSubsystems::default()
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            VmError::StrictFault { ref code, .. } if code == "MISSING_PICTURE_ASSET"
        ));

        // Compat mode records a diagnostic and executes the following command.
        let mut compat_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        assert!(
            compat_vm
                .spawn_main_if_idle(prog, VarContext::default(), &lib)
                .unwrap()
                .is_some()
        );
        let mut compat_world = WorldState::new();
        let mut compat_pics = PictureManager::new(320, 240).unwrap();
        let rep = compat_vm
            .tick(
                &lib,
                &mut compat_world,
                &InputState::default(),
                &mut VmSubsystems {
                    pictures: Some(&mut compat_pics),
                    ..VmSubsystems::default()
                },
            )
            .unwrap();
        assert_eq!(compat_world.globals.number(0), 77);
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.code == "MISSING_PICTURE_ASSET")
        );
    }

    #[test]
    fn issue47_auto_common_wait1_exit_runs_every_tick_and_mouse_masks_and_sys73() {
        // 1. Auto-Run CE ending in `op=180 [1]` + `op=172` must run every single tick (60 Hz,
        //    zero dead-gap ticks) so rising-edge clicks on BOTH even and odd ticks succeed (#47).
        for click_tick in [4u64, 5u64] {
            let mut lib = ProgramLibrary::new();
            let ce = common_event(
                0,
                "LoadingPoll",
                17, // trigger_mode=1 (Auto-Run), cmp=1 (>=)
                2_000_000,
                0,
                vec![
                    // V[1] = poll mouse left rising edge (0x20310)
                    cmd(123, vec![2_000_001, 0x20310], 0, vec![]),
                    // if V[1] == 20 -> set V[0] = -1 (stop Auto-Run) and V[3] = 1 (clicked!)
                    cmd(111, vec![1, 2_000_001, 20, 2], 0, vec![]),
                    cmd(401, vec![1], 0, vec![]),
                    cmd(121, vec![2_000_000, -1, 0, 0x04], 1, vec![]),
                    cmd(121, vec![2_000_003, 1, 0, 0x04], 1, vec![]),
                    cmd(172, vec![], 1, vec![]),
                    cmd(499, vec![], 0, vec![]),
                    // V[2] += 1 (frame counter)
                    cmd(121, vec![2_000_002, 1, 0, 0x0104], 0, vec![]),
                    cmd(180, vec![1], 0, vec![]),
                    cmd(172, vec![], 0, vec![]),
                ],
                None,
            );
            lib.register_common_event(&ce);
            let mut world = WorldState::new();
            let mut vm = Vm::new(VmConfig::default());
            for tick in 1..=8u64 {
                let mut inp = InputState::default();
                if tick == click_tick || tick == click_tick + 1 {
                    inp.pointer.buttons = 0x01; // 2-tick left hold starting on click_tick
                }
                vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                    .unwrap();
                if tick == click_tick - 1 {
                    assert_eq!(
                        world.globals.number(2) as u64,
                        tick,
                        "Auto-Run Wait(1)+Exit must run every tick before click (click_tick={click_tick})"
                    );
                }
            }
            assert_eq!(
                world.globals.number(3),
                1,
                "left-click rising edge on tick {click_tick} must never be dropped"
            );
        }

        // 2. `op=123` `0x300` mouse button mask (`0x10`/`0x20`/`0x40`) and `mode == 4` hold frames.
        let prev = InputState::default();
        let mut left_in = InputState::default();
        left_in.pointer.buttons = 0x01;
        let mut right_in = InputState::default();
        right_in.pointer.buttons = 0x02;
        let mut mid_in = InputState::default();
        mid_in.pointer.buttons = 0x04;
        let pol = InputPolicy::default();
        assert_eq!(
            sample_input_123_with_holds(0x20310, 0, &left_in, &prev, pol, false, 0, [1, 0, 0]),
            20
        );
        assert_eq!(
            sample_input_123_with_holds(0x20310, 0, &right_in, &prev, pol, false, 0, [0, 1, 0]),
            0
        );
        assert_eq!(
            sample_input_123_with_holds(0x00320, 0, &left_in, &prev, pol, false, 0, [1, 0, 0]),
            0
        );
        assert_eq!(
            sample_input_123_with_holds(0x00320, 0, &right_in, &prev, pol, false, 0, [0, 1, 0]),
            21
        );
        assert_eq!(
            sample_input_123_with_holds(0x20350, 0, &mid_in, &prev, pol, false, 0, [0, 0, 1]),
            22
        );
        assert_eq!(
            sample_input_123_with_holds(0x20350, 0, &right_in, &prev, pol, false, 0, [0, 1, 0]),
            0
        );
        assert_eq!(
            sample_input_123_with_holds(0x40310, 0, &left_in, &left_in, pol, false, 0, [17, 5, 0]),
            17
        );
        assert_eq!(
            sample_input_123_with_holds(0x40320, 0, &left_in, &left_in, pol, false, 0, [17, 5, 0]),
            5
        );

        // 3. `Sys[73]` (`マウスで文章送り`) advances `op=101` message only when `Sys[73] == 1`.
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("sys73_msg".into());
        lib.register_program(
            prog.clone(),
            "sys73_msg",
            vec![
                cmd(101, vec![], 0, vec!["Hello"]),
                cmd(121, vec![2_000_000, 99, 0, 0x04], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        world.systems.set_number(11, 0); // instant reveal
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert!(vm.active_message().is_some());
        // Sys[73] == 0 -> left click does NOT dismiss
        vm.tick(&lib, &mut world, &left_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_message().is_some());
        assert_eq!(world.globals.number(0), 0);
        // Release mouse, enable Sys[73] = 1, click again -> dismisses immediately!
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        world.systems.set_number(73, 1);
        vm.tick(&lib, &mut world, &left_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_message().is_none());
        assert_eq!(world.globals.number(0), 99);
    }

    #[test]
    fn issue48_sys73_choice_mouse_hover_click_cancel_cloned_124_and_op122_diag_and_wait_trace() {
        // 1. `Sys[73] == 1` + `op=126(759)` bans all keyboard controls while mouse hover selects
        //    built-in `op=102` rows, left click confirms hovered row, and right click cancels (`六面体`).
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::MapPage {
            map_id: 0,
            event_id: 1,
            page_index: 0,
        };
        lib.register_program(
            prog.clone(),
            "sys73_choice",
            vec![
                cmd(126, vec![759], 0, vec![]), // Ban Confirm/Cancel/Sub/Dirs (mouse still enabled!)
                cmd(102, vec![0x52], 0, vec!["Start", "Quit"]), // 2 opts, cancel=CancelBranch
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_000, 11, 0, 0x04], 1, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_000, 22, 0, 0x04], 1, vec![]),
                cmd(421, vec![], 0, vec![]),
                cmd(121, vec![2_000_000, 99, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        world.systems.set_number(73, 1);
        let mut vm = Vm::new(VmConfig::default());
        // Spawn with cloned `ctx.event_id = Some(42)` on template `MapPage { event_id: 1 }`.
        vm.spawn_main_if_idle(
            prog.clone(),
            VarContext {
                map_id: Some(0),
                event_id: Some(42),
                common_event: None,
            },
            &lib,
        )
        .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert!(vm.active_choice().is_some());
        let trace = vm.wait_trace_snapshot();
        assert_eq!(trace.len(), 1);
        assert!(trace[0].wait_reason.starts_with("Choice(cursor=0/2"));
        vm.set_choice_row_rects(vec![
            [100.0, 100.0, 120.0, 24.0],
            [100.0, 124.0, 120.0, 24.0],
        ]);

        // Hover row 1 (`Quit`) -> cursor moves from 0 to 1 without clicking!
        world.systems.set_number(71, 150);
        world.systems.set_number(72, 130);
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        assert_eq!(vm.active_choice().unwrap().cursor, 1);

        // Left-click confirms row 1 (`V[0] = 22`) even though `op=126(759)` banned keyboard!
        let mut left_click = InputState::default();
        left_click.pointer.buttons = 0x01;
        vm.tick(&lib, &mut world, &left_click, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_choice().is_none());
        assert_eq!(world.globals.number(0), 22);

        // Re-run and right-click cancel -> enters `421` branch (`V[0] = 99`).
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        let mut right_click = InputState::default();
        right_click.pointer.buttons = 0x02;
        vm.tick(&lib, &mut world, &right_click, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(0), 99);

        // 2. `124 0x3000 sel 14` & `sel 18` report cloned `ctx.event_id` (42), not template ID (1);
        //    and degraded `op=122 0x40200` (`<<GET_IMAGE_SIZE>>missing.png`) emits `OP122_QUERY_DEGRADED`.
        let prog_clone = ProgramId::MapPage {
            map_id: 0,
            event_id: 1,
            page_index: 1,
        };
        lib.register_program(
            prog_clone.clone(),
            "clone_124_and_122_diag",
            vec![
                cmd(124, vec![2_000_001, 0x3000, 14], 0, vec![]),
                cmd(124, vec![2_000_002, 0x3000, 18], 0, vec![]),
                cmd(
                    122,
                    vec![3_000_000, 0x40200],
                    0,
                    vec!["<<GET_IMAGE_SIZE>>missing.png"],
                ),
            ],
        );
        let mut world2 = WorldState::new();
        let mut vm2 = Vm::new(VmConfig::default());
        vm2.spawn_main_if_idle(
            prog_clone,
            VarContext {
                map_id: Some(0),
                event_id: Some(42),
                common_event: None,
            },
            &lib,
        )
        .unwrap();
        let report = vm2
            .tick(
                &lib,
                &mut world2,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert_eq!(world2.globals.number(1), 42);
        assert_eq!(world2.globals.number(2), 42);
        assert_eq!(world2.globals.string(0), "<NotFound>");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "OP122_QUERY_DEGRADED"),
            "degraded 0x40200 query must emit OP122_QUERY_DEGRADED diagnostic: {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn cmp3x_p0_op124_current_map_id_ignores_pending_transfer() {
        use crate::scene::{MapScene, MapTransferRequest};
        use wolf_data::{Map, TileSet};

        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(0);
        lib.register_program(
            prog.clone(),
            "check_map_id_during_pending_transfer",
            vec![cmd(124, vec![2_000_000, 0x3000, 0], 0, vec![])],
        );

        let mut world = WorldState::new();
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("Map1"),
            tileset: 0,
            width: 8,
            height: 8,
            unknown: None,
            layers: 1,
            tiles: Some(vec![0; 64]),
            tiles_span: Span::new(0, 0),
            events: Vec::new(),
        };
        let ts = TileSet {
            span: Span::new(0, 0),
            name: ws("ts"),
            images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
            tags: vec![0; 256],
            flags_marker: 0,
            flags: vec![0; 256],
        };
        let mut scene = MapScene::load(1, &map, ts, None, [2, 2], &world).unwrap();
        scene.pending_transfer = Some(MapTransferRequest {
            map_id: 2,
            x_half_tiles: 10,
            y_half_tiles: 10,
            transition: 0,
            direction: None,
        });

        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert_eq!(
            world.globals.number(0),
            1,
            "124 0x3000 sel=0 must report active map 1, not pending_transfer map 2"
        );
    }

    #[test]
    fn cmp3x_commit5a_op123_unrestricted_scan_bounds_pad320_and_mode4_holds() {
        let policy = InputPolicy::default();
        let prev = InputState::default();

        // Unrestricted 0x100 scan skips ArrowLeft (203), Escape (1), Space (57), Return (28),
        // and returns 100 + DIK for regular keys inside 2..=146 (e.g. A = 30 -> 130).
        let mut arrow_only = InputState::default();
        arrow_only.set_key(203, true); // DIK_LEFT -> must NOT collide with pad 303!
        arrow_only.set_key(1, true); // ESC
        arrow_only.set_key(57, true); // SPACE
        arrow_only.set_key(28, true); // RETURN
        assert_eq!(
            sample_input_123(0x100, 0, &arrow_only, &prev, policy, false, 0),
            0
        );

        let mut key_a = InputState::default();
        key_a.set_key(30, true); // DIK_A
        assert_eq!(
            sample_input_123(0x100, 0, &key_a, &prev, policy, false, 0),
            130
        );

        // Gamepad 0x200 supports full 301..=320 range without colliding with POV/LStick bits.
        let mut pad20 = InputState::default();
        pad20.set_pad_pov_dpad(0x05);
        pad20.set_pad_lstick_dpad(0x0A);
        pad20.set_pad_button(316, true);
        pad20.set_pad_button(320, true);
        assert_eq!(pad20.pad_pov_dpad(), 0x05);
        assert_eq!(pad20.pad_lstick_dpad(), 0x0A);
        assert_eq!(
            sample_input_123(0x1200, 316, &pad20, &prev, policy, false, 0),
            316
        );
        assert_eq!(
            sample_input_123(0x1200, 320, &pad20, &prev, policy, false, 0),
            320
        );

        // Mode 4 hold-tick counters across Logical, Keyboard, Gamepad, and Mouse.
        let mut keys = BTreeMap::new();
        keys.insert(30u8, 11u32);
        let mut pad = [0u32; 20];
        pad[19] = 9; // button 320
        let holds = InputHoldCounts {
            mouse: &[7, 0, 0],
            keys: &keys,
            pad: &pad,
            logical_btn: &[15, 0, 0],
            logical_dir: &[4, 0, 0, 0, 0, 0, 0, 0],
        };
        assert_eq!(
            sample_input_123_with_all_holds(0x41100, 130, &key_a, &key_a, policy, false, 0, holds),
            11
        );
        assert_eq!(
            sample_input_123_with_all_holds(0x41200, 320, &pad20, &pad20, policy, false, 0, holds),
            9
        );
        assert_eq!(
            sample_input_123_with_all_holds(0x40010, 0, &prev, &prev, policy, false, 0, holds),
            15
        );
        assert_eq!(
            sample_input_123_with_all_holds(0x40001, 0, &prev, &prev, policy, false, 0, holds),
            4
        );
        assert_eq!(
            sample_input_123_with_all_holds(0x40310, 0, &prev, &prev, policy, false, 0, holds),
            7
        );
    }
}
