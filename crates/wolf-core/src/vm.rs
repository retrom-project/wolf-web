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
mod tests;
