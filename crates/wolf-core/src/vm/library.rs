//! Pre-indexed WOLF command programs and [`ProgramLibrary`] registry.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wolf_data::{CommonCondition, CommonEvent, CommonEvents, Map, RawCommand};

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
                    let Some(block) = stack.pop() else {
                        continue;
                    };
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
    pub(super) programs: BTreeMap<ProgramId, Program>,
    pub(super) commons: BTreeMap<u32, CommonProgramMeta>,
    pub(super) commons_by_name: BTreeMap<String, u32>,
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
