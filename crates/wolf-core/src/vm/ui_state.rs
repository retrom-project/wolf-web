//! Built-in `101` Message and `102` Choice UI state machines.

use super::VmError;
use crate::rich_text::{
    LONG_WAIT_FRAMES, RevealSpeedChange, RevealWait, RichTextToken, SHORT_WAIT_FRAMES, TextReveal,
    parse_rich_text_lenient,
};
use serde::{Deserialize, Serialize};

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

struct MessageTimeline {
    unit_texts: Vec<String>,
    run_thresholds: Vec<u32>,
    reveal_units: u32,
    instant_ranges: Vec<[u32; 2]>,
    waits: Vec<RevealWait>,
    speed_changes: Vec<RevealSpeedChange>,
    confirm_waits: Vec<ConfirmWait>,
    auto_close: bool,
}

fn extract_message_timeline(tokens: &[RichTextToken]) -> MessageTimeline {
    let mut unit_texts = Vec::new();
    let mut run_thresholds = Vec::new();
    let mut reveal_units = 0u32;
    let mut instant_ranges = Vec::new();
    let mut waits = Vec::new();
    let mut speed_changes = Vec::new();
    let mut confirm_waits = Vec::new();
    let mut auto_close = false;
    let mut instant_start: Option<u32> = None;

    for tok in tokens {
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
                    waits.push(RevealWait {
                        at_unit: reveal_units,
                        frames: *frames,
                    });
                }
            }
            RichTextToken::WaitShort => {
                waits.push(RevealWait {
                    at_unit: reveal_units,
                    frames: SHORT_WAIT_FRAMES,
                });
            }
            RichTextToken::WaitLong => {
                waits.push(RevealWait {
                    at_unit: reveal_units,
                    frames: LONG_WAIT_FRAMES,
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
                speed_changes.push(RevealSpeedChange {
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

    MessageTimeline {
        unit_texts,
        run_thresholds,
        reveal_units,
        instant_ranges,
        waits,
        speed_changes,
        confirm_waits,
        auto_close,
    }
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
        let timeline = extract_message_timeline(&tokens);
        let effective_rate = if rate <= 0 { 1_000_000 } else { rate };
        let instant_no_waits = (rate <= 0 || rate >= 1_000_000)
            && opening_wait_ticks == 0
            && timeline.waits.is_empty()
            && timeline.speed_changes.is_empty()
            && timeline.confirm_waits.is_empty();
        let mut reveal = TextReveal {
            width: 1,
            height: 1,
            run_thresholds: timeline.run_thresholds,
            units: timeline.reveal_units,
            instant_ranges: timeline.instant_ranges,
            wait_points: timeline.waits,
            speed_changes: timeline.speed_changes,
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
            default_font_size: 0,
        };
        if instant_no_waits {
            reveal.reveal_all();
        }
        Ok(Self {
            raw_text,
            expanded_text,
            tokens,
            reveal,
            unit_texts: timeline.unit_texts,
            confirm_was_down: confirm_initially_down,
            opening_wait_ticks,
            followed_by_choice: false,
            confirm_waits: timeline.confirm_waits,
            next_confirm_wait_index: 0,
            waiting_for_confirm: false,
            auto_close: timeline.auto_close,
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

/// Cancel behavior decoded from WOLF `102` `cancel_nibble` (`(flags >> 4) & 0x0F`, where native
/// `Game.exe` computes `cancel_cursor = cancel_nibble - 2`: `0` -> `-2` CancelBranch `421`,
/// `1` -> `-1` Disallow, `2..=15` -> `0..=13` option index).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChoiceCancelMode {
    Disallow,
    SelectOption(usize),
    SelectTarget { index: usize, target_pc: usize },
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
    /// Optional `402 [102]` Forced-exit branch PC (`102` `flags & 0x400`, triggered by `104`).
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
    /// Choice window position `[Sys[3], Sys[4]]` latched when `op=102` opens so subsequent
    /// parallel-event writes to `Sys[3]/Sys[4]` do not shift an already-displayed choice box (#75).
    #[serde(default)]
    pub latched_sys_pos: Option<[i32; 2]>,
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
                ChoiceCancelMode::SelectTarget { index, target_pc } => {
                    return Some(ChoiceResolution::Selected { index, target_pc });
                }
                ChoiceCancelMode::CancelBranch(pc) => {
                    return Some(ChoiceResolution::Cancelled { target_pc: pc });
                }
            }
        }
        None
    }
}

/// Parses an optional leading `@<integer>` face/window prefix line from an expanded `101` message.
///
/// In WOLF RPG Editor, starting a message with `@<N>\n` (or `@<N>` alone) sets `Sys[0] = N`
/// and strips that prefix line from the displayed text. Lines without a pure integer `@<N>`
/// prefix return `(None, text)` so the previous `Sys[0]` remains unchanged.
pub(super) fn parse_message_face_prefix(text: &str) -> (Option<i32>, &str) {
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
