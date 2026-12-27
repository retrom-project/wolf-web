//! Read-only `RTXTTHK1` display-boundary translation hook for WOLF RPG Editor.
//!
//! Parses compiled `RTXTTHK1` binary dictionaries strictly and resolves display text
//! without ever mutating WOLF databases (`UDB`/`CDB`/`SDB`) or script string variables
//! (`S[n]`/`cself[n]`).

mod template;

use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::world::find_matching_closing_bracket;
use template::TemplateIndex;

pub const TEXT_HOOK_MAGIC: &[u8; 8] = b"RTXTTHK1";
pub const TEXT_HOOK_VERSION: u32 = 1;
pub const TEXT_HOOK_FLAG_FONT_PRIORITY: u32 = 1 << 0;

/// Maximum accepted `RTXTTHK1` binary size (`64 MiB`).
pub const MAX_TEXT_HOOK_BYTES: usize = 64 * 1024 * 1024;
const MAX_SECTION_ENTRIES: usize = 2_000_000;
const MAX_STRING_BYTES: usize = 1_048_576;
const MAX_RESOLVE_DEPTH: usize = 4;

/// Errors returned while parsing a `RTXTTHK1` binary payload.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TextHookError {
    #[error("{0}")]
    Parse(String),
}

/// Zero-latency read-only `RTXTTHK1` translation dictionary mounted at WOLF display boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextHook {
    active: bool,
    font_priority: bool,
    speakers: HashMap<String, String>,
    by_id: HashMap<String, String>,
    by_id_scoped: HashMap<String, String>,
    by_id_basename: HashMap<String, Option<String>>,
    by_text: HashMap<String, String>,
    templates: TemplateIndex,
    translated_values: HashSet<String>,
}

impl TextHook {
    /// Strictly parses a `RTXTTHK1` binary payload, rejecting invalid magic, unsupported
    /// versions, truncated/oversized payloads (`> 64 MiB`), invalid UTF-8, or trailing bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, TextHookError> {
        if bytes.len() < 28 || bytes.len() > MAX_TEXT_HOOK_BYTES {
            return Err(TextHookError::Parse(format!(
                "RTXTTHK1 payload size {} is out of bounds",
                bytes.len()
            )));
        }
        if &bytes[..8] != TEXT_HOOK_MAGIC {
            return Err(TextHookError::Parse("RTXTTHK1 has invalid magic".into()));
        }
        let version = read_u32_le(bytes, 8, "version")?;
        if version != TEXT_HOOK_VERSION {
            return Err(TextHookError::Parse(format!(
                "RTXTTHK1 unsupported version {version}"
            )));
        }
        let flags = read_u32_le(bytes, 12, "flags")?;
        let font_priority = (flags & TEXT_HOOK_FLAG_FONT_PRIORITY) != 0;

        let mut pos = 16usize;
        let speakers = read_section(bytes, &mut pos, "speakers")?;
        let by_id = read_section(bytes, &mut pos, "by_id")?;
        let by_text = read_section(bytes, &mut pos, "by_text")?;
        if pos != bytes.len() {
            return Err(TextHookError::Parse(format!(
                "RTXTTHK1 has {} trailing bytes",
                bytes.len() - pos
            )));
        }

        let active = !speakers.is_empty() || !by_id.is_empty() || !by_text.is_empty();
        let (by_id_scoped, by_id_basename) = build_scoped_id_index(&by_id);
        let templates = TemplateIndex::build(&by_text);
        let translated_values = collect_translated_values(&speakers, &by_id, &by_text);
        Ok(Self {
            active,
            font_priority,
            speakers,
            by_id,
            by_id_scoped,
            by_id_basename,
            by_text,
            templates,
            translated_values,
        })
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active
    }

    #[inline]
    pub fn font_priority(&self) -> bool {
        self.font_priority
    }

    #[inline]
    pub fn has_scoped_ids(&self) -> bool {
        !self.by_id_scoped.is_empty()
    }

    #[inline]
    pub fn speakers_len(&self) -> usize {
        self.speakers.len()
    }

    #[inline]
    pub fn by_id_len(&self) -> usize {
        self.by_id.len()
    }

    #[inline]
    pub fn by_text_len(&self) -> usize {
        self.by_text.len()
    }

    /// Returns `true` when `text` (or its whitespace-trimmed core) matches a known target
    /// translation string, preventing accidental double translation across chained boundaries.
    pub fn is_already_translated(&self, text: &str) -> bool {
        if self.translated_values.is_empty() || text.is_empty() {
            return false;
        }
        if self.translated_values.contains(text) {
            return true;
        }
        let trimmed = text.trim();
        !trimmed.is_empty() && trimmed != text && self.translated_values.contains(trimmed)
    }

    /// Collision-safe file-scoped `by_id` lookup.
    ///
    /// Accepts ONLY `<file>\0<id>` keys where `<file>` is non-empty and does NOT end with
    /// `.json`, preventing single-file flat-KV MTool sequential IDs from colliding with
    /// WOLF map/common-event instruction addresses.
    pub fn resolve_scoped_by_id(&self, file: &str, id: &str) -> Option<&str> {
        if !self.active || self.by_id_scoped.is_empty() {
            return None;
        }
        let file_candidates = script_name_candidates(file);
        if file_candidates.is_empty() {
            return None;
        }
        let id_candidates = id_key_candidates(id);
        if id_candidates.is_empty() {
            return None;
        }
        for file_cand in &file_candidates {
            for id_cand in &id_candidates {
                let exact_key = format!("{file_cand}\0{id_cand}");
                if let Some(mapped) = self.by_id.get(&exact_key) {
                    return Some(mapped.as_str());
                }
                let lower_key = format!(
                    "{}\0{}",
                    file_cand.to_ascii_lowercase(),
                    id_cand.to_ascii_lowercase()
                );
                if let Some(mapped) = self.by_id_scoped.get(&lower_key) {
                    return Some(mapped.as_str());
                }
            }
        }
        if let Some(basename) = script_basename_lower(file) {
            for id_cand in &id_candidates {
                let base_key = format!("{basename}\0{}", id_cand.to_ascii_lowercase());
                if let Some(Some(mapped)) = self.by_id_basename.get(&base_key) {
                    return Some(mapped.as_str());
                }
            }
        }
        None
    }

    /// Resolves a speaker name from `speakers`, falling back to `by_text`, `【...】`, and
    /// whitespace-preserving trimmed lookup while guarding against double translation.
    pub fn resolve_speaker(&self, name: &str) -> Option<String> {
        if !self.active || name.is_empty() || self.is_already_translated(name) {
            return None;
        }
        if let Some(mapped) = self.speakers.get(name).or_else(|| self.by_text.get(name)) {
            return Some(mapped.clone());
        }
        let (leading, trimmed, trailing) = split_whitespace(name);
        if trimmed.is_empty() {
            return None;
        }
        if let Some(inner) = trimmed
            .strip_prefix('\u{3010}')
            .and_then(|rest| rest.strip_suffix('\u{3011}'))
            && !inner.contains('\u{3011}')
            && !self.is_already_translated(inner)
            && let Some(mapped) = self.speakers.get(inner).or_else(|| self.by_text.get(inner))
        {
            return Some(format!("{leading}\u{3010}{mapped}\u{3011}{trailing}"));
        }
        if trimmed != name
            && let Some(mapped) = self
                .speakers
                .get(trimmed)
                .or_else(|| self.by_text.get(trimmed))
        {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        None
    }

    /// Resolves display text for pre-slice `op=122` typewriter interception (`0x300` line cut
    /// and `0x400` char cut) without mutating game databases or risking structured data, paths,
    /// DB lookup keys, or newline-delimited ID/item lists.
    ///
    /// Unlike [`Self::resolve_text`]:
    /// - Rejects filenames/paths, numeric/punctuation-only strings, structured `<array>`/`<<...>>`
    ///   payloads, and single-character fragments (`!require_multiline && chars < 2`).
    /// - When `require_multiline` is `true` (`0x300`), only matches genuinely multi-line whole
    ///   strings (`text.trim().contains('\n')`) and NEVER splits arbitrary lists line-by-line.
    pub fn resolve_slice_text(&self, text: &str, require_multiline: bool) -> Option<String> {
        if !self.active || text.is_empty() || self.is_already_translated(text) {
            return None;
        }
        if require_multiline {
            if !text.trim().contains('\n') {
                return None;
            }
        } else if text.chars().nth(1).is_none() {
            return None;
        }
        if is_non_dialogue_slice_input(text) {
            return None;
        }
        self.resolve_slice_depth(text, 0, !require_multiline)
    }

    fn resolve_slice_depth(
        &self,
        text: &str,
        depth: usize,
        allow_control_segmented: bool,
    ) -> Option<String> {
        if text.is_empty() || depth > MAX_RESOLVE_DEPTH || self.is_already_translated(text) {
            return None;
        }
        if let Some(mapped) = self.lookup_direct(text) {
            return Some(mapped);
        }
        let (leading, trimmed, trailing) = split_whitespace(text);
        if trimmed.is_empty() {
            return None;
        }
        if trimmed != text
            && let Some(mapped) = self.lookup_direct(trimmed)
        {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if let Some(mapped) = self.resolve_slice_speaker_prefix(trimmed, depth) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if let Some(mapped) = self.resolve_ruby_stripped(trimmed) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if let Some(mapped) = self.resolve_template(trimmed, depth) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if allow_control_segmented {
            return self.resolve_slice_control_segmented(text, depth);
        }
        None
    }

    fn resolve_slice_speaker_prefix(&self, trimmed: &str, depth: usize) -> Option<String> {
        let after_open = trimmed.strip_prefix('\u{3010}')?;
        let (speaker, rest) = after_open.split_once('\u{3011}')?;
        if speaker.is_empty() {
            return None;
        }
        let translated_speaker = self.resolve_speaker(speaker);
        if rest.is_empty() {
            return translated_speaker.map(|sp| format!("\u{3010}{sp}\u{3011}"));
        }
        let translated_rest = self.resolve_slice_depth(rest, depth + 1, false);
        if translated_speaker.is_none() && translated_rest.is_none() {
            return None;
        }
        let out_speaker = translated_speaker.as_deref().unwrap_or(speaker);
        let out_rest = translated_rest.as_deref().unwrap_or(rest);
        Some(format!("\u{3010}{out_speaker}\u{3011}{out_rest}"))
    }

    fn resolve_slice_control_segmented(&self, text: &str, depth: usize) -> Option<String> {
        if !text.contains('\\')
            && !text.contains("<L>")
            && !text.contains("<C>")
            && !text.contains("<R>")
        {
            return None;
        }
        let segments = tokenize_wolf_display_controls(text);
        if !segments
            .iter()
            .any(|seg| matches!(seg, TextSegment::Control(_)))
        {
            return None;
        }
        let mut changed = false;
        let mut out = String::with_capacity(text.len());
        for seg in segments {
            match seg {
                TextSegment::Control(ctrl) => out.push_str(ctrl),
                TextSegment::Text(slice) => {
                    if slice.len() < text.len()
                        && slice.chars().nth(1).is_some()
                        && !is_non_dialogue_slice_input(slice)
                        && let Some(mapped) = self.resolve_slice_depth(slice, depth + 1, false)
                    {
                        changed = true;
                        out.push_str(&mapped);
                    } else {
                        out.push_str(slice);
                    }
                }
            }
        }
        changed.then_some(out)
    }

    /// Localizes an engine-synthesized WOLF gamepad button label (`SysS[4..=6]`, codes `301..=320`)
    /// when this translation hook is active:
    /// 1. Exact lookup of `"ボタン<N>"` (or `"Button <N>"` when `ascii_ui_labels` is `true`),
    /// 2. Locale-agnostic stem lookup of `"ボタン"` -> `format!("{translated_stem}{n}")`,
    /// 3. Fallback `"Button <N>"` matching native non-Japanese `Game.exe` (`0x7c23d8`).
    pub fn resolve_pad_button_label(&self, code: i32, ascii_ui_labels: bool) -> Option<String> {
        if !self.active || !(301..=320).contains(&code) {
            return None;
        }
        let ascii_label = crate::world::wolf_pad_button_label_localized(code, true);
        if ascii_ui_labels {
            if let Some(exact) = self.resolve_text(ascii_label)
                && !exact.trim().is_empty()
            {
                return Some(exact);
            }
            return Some(ascii_label.to_owned());
        }
        let jp_label = crate::world::wolf_pad_button_label_localized(code, false);
        if let Some(exact) = self.resolve_text(jp_label)
            && !exact.trim().is_empty()
            && exact.trim() != jp_label
        {
            return Some(exact);
        }
        if let Some(stem_raw) = self.resolve_text("ボタン") {
            let stem = stem_raw.trim();
            if !stem.is_empty() && stem != "ボタン" {
                let n = code - 300;
                return Some(format!("{stem}{n}"));
            }
        }
        Some(ascii_label.to_owned())
    }

    /// Resolves display text using WOLF's read-only fallback hierarchy:
    /// 1. Exact match (`by_text` -> `speakers`, plus `\r\n` normalization)
    /// 2. Trimmed match (preserving leading/trailing whitespace)
    /// 3. Speaker prefix `【...】` (standalone or `【speaker】body`)
    /// 4. `\r[base,ruby]` ruby-stripped fallback
    /// 5. Anchored variable-placeholder template fallback (handles `op=122` pre-expanded text)
    /// 6. Multi-line per-line fallback (when `text` contains `\n`)
    /// 7. WOLF display control-code segmented fallback (`\c[...]`, `\f[...]`, `\img[...]`, etc.)
    pub fn resolve_text(&self, text: &str) -> Option<String> {
        if !self.active || text.is_empty() {
            return None;
        }
        self.resolve_text_depth(text, 0)
    }

    fn resolve_text_depth(&self, text: &str, depth: usize) -> Option<String> {
        if text.is_empty() || depth > MAX_RESOLVE_DEPTH || self.is_already_translated(text) {
            return None;
        }
        if let Some(mapped) = self.lookup_direct(text) {
            return Some(mapped);
        }
        let (leading, trimmed, trailing) = split_whitespace(text);
        if trimmed.is_empty() {
            return None;
        }
        if trimmed != text
            && let Some(mapped) = self.lookup_direct(trimmed)
        {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if let Some(mapped) = self.resolve_speaker_prefix(trimmed, depth) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if let Some(mapped) = self.resolve_ruby_stripped(trimmed) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if let Some(mapped) = self.resolve_template(trimmed, depth) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if text.contains('\n')
            && let Some(mapped) = self.resolve_multiline(text, depth)
        {
            return Some(mapped);
        }
        self.resolve_control_segmented(text, depth)
    }

    fn resolve_template(&self, trimmed: &str, depth: usize) -> Option<String> {
        if self.templates.is_empty() || depth >= MAX_RESOLVE_DEPTH {
            return None;
        }
        self.templates
            .resolve(trimmed, |cap| self.resolve_text_depth(cap, depth + 1))
    }

    fn lookup_direct(&self, text: &str) -> Option<String> {
        if let Some(mapped) = self.by_text.get(text) {
            return Some(mapped.clone());
        }
        if let Some(mapped) = self.speakers.get(text) {
            return Some(mapped.clone());
        }
        if text.contains("\r\n") {
            let normalized = text.replace("\r\n", "\n");
            if self.is_already_translated(&normalized) {
                return None;
            }
            if let Some(mapped) = self.by_text.get(&normalized) {
                return Some(mapped.clone());
            }
            if let Some(mapped) = self.speakers.get(&normalized) {
                return Some(mapped.clone());
            }
        }
        None
    }

    fn resolve_speaker_prefix(&self, trimmed: &str, depth: usize) -> Option<String> {
        let after_open = trimmed.strip_prefix('\u{3010}')?;
        let (speaker, rest) = after_open.split_once('\u{3011}')?;
        if speaker.is_empty() {
            return None;
        }
        let translated_speaker = self.resolve_speaker(speaker);
        if rest.is_empty() {
            return translated_speaker.map(|sp| format!("\u{3010}{sp}\u{3011}"));
        }
        let translated_rest = self.resolve_text_depth(rest, depth + 1);
        if translated_speaker.is_none() && translated_rest.is_none() {
            return None;
        }
        let out_speaker = translated_speaker.as_deref().unwrap_or(speaker);
        let out_rest = translated_rest.as_deref().unwrap_or(rest);
        Some(format!("\u{3010}{out_speaker}\u{3011}{out_rest}"))
    }

    fn resolve_ruby_stripped(&self, trimmed: &str) -> Option<String> {
        let stripped = strip_wolf_ruby_tags(trimmed)?;
        if self.is_already_translated(&stripped) {
            return None;
        }
        self.lookup_direct(&stripped)
    }

    fn resolve_control_segmented(&self, text: &str, depth: usize) -> Option<String> {
        if !text.contains('\\')
            && !text.contains("<L>")
            && !text.contains("<C>")
            && !text.contains("<R>")
        {
            return None;
        }
        let segments = tokenize_wolf_display_controls(text);
        let has_control = segments
            .iter()
            .any(|seg| matches!(seg, TextSegment::Control(_)));
        if !has_control {
            return None;
        }
        let mut changed = false;
        let mut out = String::with_capacity(text.len());
        for seg in segments {
            match seg {
                TextSegment::Control(ctrl) => out.push_str(ctrl),
                TextSegment::Text(slice) => {
                    if slice.len() < text.len()
                        && let Some(mapped) = self.resolve_text_depth(slice, depth + 1)
                    {
                        changed = true;
                        out.push_str(&mapped);
                    } else {
                        out.push_str(slice);
                    }
                }
            }
        }
        changed.then_some(out)
    }

    fn resolve_multiline(&self, text: &str, depth: usize) -> Option<String> {
        if !text.contains('\n') {
            return None;
        }
        let non_empty_lines = text
            .split('\n')
            .filter(|line| !line.trim().is_empty())
            .count();
        if non_empty_lines < 2 {
            return None;
        }
        let mut changed = false;
        let mut lines = Vec::new();
        for line in text.split('\n') {
            if line.len() < text.len()
                && let Some(mapped) = self.resolve_text_depth(line, depth + 1)
            {
                changed = true;
                lines.push(mapped);
            } else {
                lines.push(line.to_owned());
            }
        }
        changed.then(|| lines.join("\n"))
    }
}

/// Strips WOLF 3.x inline ruby tags (`\r[base,ruby]` -> `base`) while preserving escaped `\\`.
pub fn strip_wolf_ruby_tags(s: &str) -> Option<String> {
    if !s.contains("\\r[") {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut stripped_any = false;
    let mut cursor = 0usize;
    while cursor < s.len() {
        let rest = &s[cursor..];
        let Some(rel) = rest.find('\\') else {
            out.push_str(rest);
            break;
        };
        let bs = cursor + rel;
        out.push_str(&s[cursor..bs]);
        let tail = &s[bs..];
        if tail.starts_with("\\\\") {
            out.push_str("\\\\");
            cursor = bs + 2;
            continue;
        }
        if let Some(after_ruby) = tail.strip_prefix("\\r[")
            && let Some(close_rel) = after_ruby.find(']')
            && !after_ruby[..close_rel].contains(['\n', '\r'])
        {
            let inner = &after_ruby[..close_rel];
            let base = inner.split_once(',').map_or(inner, |(b, _)| b);
            out.push_str(base);
            stripped_any = true;
            cursor = bs + 3 + close_rel + 1;
            continue;
        }
        out.push('\\');
        cursor = bs + 1;
    }
    stripped_any.then_some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextSegment<'a> {
    Control(&'a str),
    Text(&'a str),
}

const DISPLAY_SIMPLE_CONTROLS: &[&str] = &[
    "\\>", "\\<", "\\|", "\\.", "\\!", "\\^", "\\N", "\\A+", "\\A-", "\\sh+", "\\sh-", "\\E",
    "\\e", "<L>", "<C>", "<R>",
];

const DISPLAY_BRACKET_CONTROLS: &[&str] = &[
    "\\f+[", "\\f[", "\\mx[", "\\my[", "\\imgS[", "\\img[", "\\font[", "\\c[", "\\space[", "\\ax[",
    "\\ay[", "\\cE[", "\\wE[", "\\cS[", "\\cR[", "\\-[", "\\w[", "\\at[", "\\iS[", "\\i[",
    "\\isize[", "\\sp[", "\\m[",
];

fn match_display_control_len(tail: &str) -> Option<usize> {
    for &simple in DISPLAY_SIMPLE_CONTROLS {
        if tail.starts_with(simple) {
            return Some(simple.len());
        }
    }
    for &prefix in DISPLAY_BRACKET_CONTROLS {
        if let Some(after) = tail.strip_prefix(prefix) {
            let rel_end = find_matching_closing_bracket(after)?;
            if after[..rel_end].contains(['\n', '\r']) {
                return None;
            }
            return Some(prefix.len() + rel_end + 1);
        }
    }
    None
}

const WOLF_VAR_PREFIXES: &[&str] = &[
    "\\cself[", "\\self[", "\\sysS[", "\\sys[", "\\udb[", "\\cdb[", "\\sdb[", "\\xyN[", "\\xy[",
    "\\v[", "\\s[",
];

pub(super) fn match_wolf_var_token_len(tail: &str) -> Option<usize> {
    for &prefix in WOLF_VAR_PREFIXES {
        if let Some(after) = tail.strip_prefix(prefix)
            && let Some(rel_end) = find_matching_closing_bracket(after)
        {
            return Some(prefix.len() + rel_end + 1);
        }
    }
    let bytes = tail.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'\\'
        && matches!(bytes[1], b'v' | b's')
        && (b'1'..=b'9').contains(&bytes[2])
        && bytes[3] == b'['
        && let Some(rel_end) = find_matching_closing_bracket(&tail[4..])
    {
        return Some(4 + rel_end + 1);
    }
    None
}

fn match_non_control_atomic_len(tail: &str) -> Option<usize> {
    if tail.starts_with("\\\\") || tail.starts_with("\\n") {
        return Some(2);
    }
    if let Some(after) = tail.strip_prefix("\\r[")
        && let Some(rel_end) = after.find(']')
        && !after[..rel_end].contains(['\n', '\r'])
    {
        return Some(3 + rel_end + 1);
    }
    // Keep WOLF variable expansion tokens (`\s[...]`, `\cdb[...]`, etc.) inside text segments
    // as atomic spans so nested brackets or paths inside `[...]` are never split.
    match_wolf_var_token_len(tail)
}

fn tokenize_wolf_display_controls(text: &str) -> Vec<TextSegment<'_>> {
    let mut segments = Vec::new();
    let mut text_start = 0usize;
    let mut cursor = 0usize;
    while cursor < text.len() {
        let tail = &text[cursor..];
        let Some(rel) = tail.find(['\\', '<']) else {
            break;
        };
        let pos = cursor + rel;
        let sub = &text[pos..];
        if let Some(atomic_len) = match_non_control_atomic_len(sub) {
            cursor = pos + atomic_len;
            continue;
        }
        if let Some(ctrl_len) = match_display_control_len(sub) {
            if pos > text_start {
                segments.push(TextSegment::Text(&text[text_start..pos]));
            }
            segments.push(TextSegment::Control(&text[pos..pos + ctrl_len]));
            cursor = pos + ctrl_len;
            text_start = cursor;
            continue;
        }
        cursor = pos + 1;
    }
    if text_start < text.len() {
        segments.push(TextSegment::Text(&text[text_start..]));
    }
    segments
}

fn split_whitespace(text: &str) -> (&str, &str, &str) {
    let trimmed_start = text.trim_start();
    let lead_len = text.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    let trail_start = lead_len + trimmed.len();
    (&text[..lead_len], trimmed, &text[trail_start..])
}

fn collect_translated_values(
    speakers: &HashMap<String, String>,
    by_id: &HashMap<String, String>,
    by_text: &HashMap<String, String>,
) -> HashSet<String> {
    let mut set = HashSet::with_capacity(speakers.len() + by_id.len() + by_text.len());
    for (k, v) in speakers.iter().chain(by_id.iter()).chain(by_text.iter()) {
        if v.is_empty() || v == k {
            continue;
        }
        set.insert(v.clone());
        let trimmed = v.trim();
        if !trimmed.is_empty() && trimmed != v.as_str() {
            set.insert(trimmed.to_owned());
        }
        if v.contains("\r\n") {
            let norm = v.replace("\r\n", "\n");
            let norm_trim = norm.trim().to_owned();
            set.insert(norm);
            if !norm_trim.is_empty() {
                set.insert(norm_trim);
            }
        }
    }
    set
}

fn normalize_script_path(script: &str) -> String {
    let mut normalized = script.trim().replace('\\', "/");
    while let Some(rest) = normalized
        .strip_prefix("./")
        .or_else(|| normalized.strip_prefix('/'))
    {
        normalized = rest.to_owned();
    }
    normalized
}

fn is_disallowed_script_path(path: &str) -> bool {
    path.is_empty()
        || path
            .get(path.len().saturating_sub(5)..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".json"))
}

fn push_unique_candidate(out: &mut Vec<String>, candidate: String) {
    if !is_disallowed_script_path(&candidate) && !out.iter().any(|existing| existing == &candidate)
    {
        out.push(candidate);
    }
}

fn script_name_candidates(script: &str) -> Vec<String> {
    let normalized = normalize_script_path(script);
    if is_disallowed_script_path(&normalized) {
        return Vec::new();
    }
    let mut out = Vec::new();
    push_unique_candidate(&mut out, normalized.clone());
    push_unique_candidate(&mut out, normalized.to_ascii_lowercase());
    if let Some((_, basename)) = normalized.rsplit_once('/') {
        push_unique_candidate(&mut out, basename.to_owned());
        push_unique_candidate(&mut out, basename.to_ascii_lowercase());
    }
    out
}

fn script_basename_lower(script: &str) -> Option<String> {
    let normalized = normalize_script_path(script);
    if is_disallowed_script_path(&normalized) {
        return None;
    }
    let basename = normalized
        .rsplit_once('/')
        .map_or(normalized.as_str(), |(_, name)| name);
    (!is_disallowed_script_path(basename)).then(|| basename.to_ascii_lowercase())
}

fn id_key_candidates(id: &str) -> Vec<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = vec![trimmed.to_owned()];
    let lower = trimmed.to_ascii_lowercase();
    if lower != trimmed {
        out.push(lower);
    }
    out
}

fn build_scoped_id_index(
    by_id: &HashMap<String, String>,
) -> (HashMap<String, String>, HashMap<String, Option<String>>) {
    let mut scoped = HashMap::new();
    let mut basename_index: HashMap<String, Option<String>> = HashMap::new();
    let mut basename_owner: HashMap<String, String> = HashMap::new();

    let mut keys: Vec<&String> = by_id.keys().collect();
    keys.sort();
    for key in keys {
        let Some((raw_script, raw_id)) = key.split_once('\0') else {
            continue;
        };
        let norm_script = normalize_script_path(raw_script);
        if is_disallowed_script_path(&norm_script) {
            continue;
        }
        let norm_script_lower = norm_script.to_ascii_lowercase();
        let norm_id_lower = raw_id.trim().to_ascii_lowercase();
        if norm_id_lower.is_empty() {
            continue;
        }
        let value = &by_id[key];
        let scoped_key = format!("{norm_script_lower}\0{norm_id_lower}");
        scoped.entry(scoped_key).or_insert_with(|| value.clone());
        if let Some(base) = script_basename_lower(&norm_script) {
            let base_key = format!("{base}\0{norm_id_lower}");
            match basename_owner.get(&base_key) {
                None => {
                    basename_owner.insert(base_key.clone(), norm_script_lower);
                    basename_index.insert(base_key, Some(value.clone()));
                }
                Some(prev_script) if prev_script != &norm_script_lower => {
                    basename_index.insert(base_key, None);
                }
                Some(_) => {}
            }
        }
    }
    (scoped, basename_index)
}

fn read_u32_le(bytes: &[u8], offset: usize, label: &str) -> Result<u32, TextHookError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| TextHookError::Parse(format!("RTXTTHK1 truncated reading {label}")))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| TextHookError::Parse(format!("RTXTTHK1 truncated reading {label}")))?;
    Ok(u32::from_le_bytes(arr))
}

fn read_section(
    bytes: &[u8],
    pos: &mut usize,
    label: &str,
) -> Result<HashMap<String, String>, TextHookError> {
    let count = read_u32_le(bytes, *pos, &format!("{label} count"))? as usize;
    *pos += 4;
    if count > MAX_SECTION_ENTRIES {
        return Err(TextHookError::Parse(format!(
            "RTXTTHK1 {label} entry count {count} exceeds limit"
        )));
    }
    let remaining_pairs = (bytes.len() - *pos) / 8;
    if count > remaining_pairs {
        return Err(TextHookError::Parse(format!(
            "RTXTTHK1 truncated reading {label} entries"
        )));
    }
    let mut map = HashMap::with_capacity(count);
    for index in 0..count {
        let key = read_utf8_string(bytes, pos, label, index, "key")?;
        let value = read_utf8_string(bytes, pos, label, index, "value")?;
        map.insert(key, value);
    }
    Ok(map)
}

fn read_utf8_string(
    bytes: &[u8],
    pos: &mut usize,
    section: &str,
    index: usize,
    role: &str,
) -> Result<String, TextHookError> {
    let len = read_u32_le(bytes, *pos, &format!("{section}[{index}] {role} length"))? as usize;
    *pos += 4;
    if len > MAX_STRING_BYTES {
        return Err(TextHookError::Parse(format!(
            "RTXTTHK1 {section}[{index}] {role} length {len} exceeds limit"
        )));
    }
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| {
            TextHookError::Parse(format!(
                "RTXTTHK1 truncated reading {section}[{index}] {role}"
            ))
        })?;
    let text = std::str::from_utf8(&bytes[*pos..end]).map_err(|_| {
        TextHookError::Parse(format!(
            "RTXTTHK1 {section}[{index}] {role} contains invalid UTF-8"
        ))
    })?;
    *pos = end;
    Ok(text.to_owned())
}

const SLICE_ASSET_PREFIXES: &[&str] = &[
    "data/",
    "data\\",
    "picture/",
    "picture\\",
    "systemgraphic/",
    "systemgraphic\\",
    "systemfile/",
    "systemfile\\",
    "mapchip/",
    "mapchip\\",
    "charachip/",
    "charachip\\",
    "bgm/",
    "bgm\\",
    "se/",
    "se\\",
    "movie/",
    "movie\\",
    "save/",
    "save\\",
    "basicdata/",
    "basicdata\\",
];

const SLICE_FILE_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".bmp", ".gif", ".webp", ".ogg", ".wav", ".mp3", ".mid", ".midi",
    ".ogv", ".mp4", ".webm", ".txt", ".dat", ".sav", ".mps", ".tile", ".ttf", ".otf", ".ttc",
    ".woff", ".woff2", ".json", ".xml", ".csv", ".ini", ".cfg", ".exe", ".dll",
];

fn is_non_dialogue_slice_input(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.chars().any(char::is_alphabetic) {
        return true;
    }
    if trimmed.contains("<array>")
        || trimmed.contains("</array>")
        || trimmed.contains("<<ERROR>>")
        || trimmed.contains("<<NotFound>>")
        || trimmed.contains(":\\")
    {
        return true;
    }
    // Single-line path/filename guards: reject asset directory prefixes and known file extensions.
    if !trimmed.contains('\n') {
        let lower = trimmed.to_ascii_lowercase();
        if SLICE_ASSET_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
            || SLICE_FILE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod slice_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod ui_label_tests;
