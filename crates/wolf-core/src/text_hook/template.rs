//! Anchored WOLF variable-placeholder template matching for pre-expanded display text.
//!
//! Some WOLF events assign a template containing `\cself[n]`, `\v[n]`, `\s[n]`, etc. into a
//! string variable via `op=122` (which expands variables immediately) before displaying that
//! variable via `op=150` or `op=101`. This index lets read-only display translation match
//! anchored `by_text` templates against the already-expanded runtime text without mutating any
//! game variables.

use std::collections::HashMap;

use super::match_wolf_var_token_len;

const MAX_TEMPLATE_PLACEHOLDERS: usize = 6;
const MAX_CAPTURE_BYTES: usize = 256;
const MIN_STATIC_NON_WS_CHARS: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
enum OutputPart {
    Literal(String),
    Capture { index: usize, translate: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TemplateRule {
    literals: Vec<String>,
    output: Vec<OutputPart>,
    static_len: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TemplateIndex {
    rules: Vec<TemplateRule>,
    by_prefix_char: HashMap<char, Vec<usize>>,
    by_suffix_char: HashMap<char, Vec<usize>>,
}

impl TemplateIndex {
    pub(super) fn build(by_text: &HashMap<String, String>) -> Self {
        let mut rules = Vec::new();
        for (orig, trans) in by_text {
            if orig == trans || !orig.contains('\\') {
                continue;
            }
            if let Some(rule) = compile_template_rule(orig, trans) {
                rules.push(rule);
            }
        }
        // Sort longest static anchor text first (deterministic tie-break on literal bytes).
        rules.sort_by(|a, b| {
            b.static_len
                .cmp(&a.static_len)
                .then_with(|| a.literals.cmp(&b.literals))
        });
        let mut by_prefix_char: HashMap<char, Vec<usize>> = HashMap::new();
        let mut by_suffix_char: HashMap<char, Vec<usize>> = HashMap::new();
        for (idx, rule) in rules.iter().enumerate() {
            if let Some(first) = rule.literals.first().and_then(|s| s.chars().next()) {
                by_prefix_char.entry(first).or_default().push(idx);
            } else if let Some(last) = rule.literals.last().and_then(|s| s.chars().next_back()) {
                by_suffix_char.entry(last).or_default().push(idx);
            }
        }
        Self {
            rules,
            by_prefix_char,
            by_suffix_char,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub(super) fn resolve<F>(&self, text: &str, mut translate_capture: F) -> Option<String>
    where
        F: FnMut(&str) -> Option<String>,
    {
        if self.rules.is_empty() || text.is_empty() {
            return None;
        }
        if let Some(first) = text.chars().next()
            && let Some(indices) = self.by_prefix_char.get(&first)
            && let Some(out) = self.try_candidates(indices, text, &mut translate_capture)
        {
            return Some(out);
        }
        if let Some(last) = text.chars().next_back()
            && let Some(indices) = self.by_suffix_char.get(&last)
            && let Some(out) = self.try_candidates(indices, text, &mut translate_capture)
        {
            return Some(out);
        }
        None
    }

    fn try_candidates<F>(
        &self,
        indices: &[usize],
        text: &str,
        translate_capture: &mut F,
    ) -> Option<String>
    where
        F: FnMut(&str) -> Option<String>,
    {
        for &idx in indices {
            let Some(rule) = self.rules.get(idx) else {
                continue;
            };
            if let Some(captures) = match_rule_literals(&rule.literals, text) {
                let mut out = String::with_capacity(text.len() + 16);
                for part in &rule.output {
                    match part {
                        OutputPart::Literal(lit) => out.push_str(lit),
                        OutputPart::Capture { index, translate } => {
                            let &cap = captures.get(*index)?;
                            if *translate && let Some(mapped) = translate_capture(cap) {
                                out.push_str(&mapped);
                            } else {
                                out.push_str(cap);
                            }
                        }
                    }
                }
                if out != text {
                    return Some(out);
                }
            }
        }
        None
    }
}

fn split_var_tokens(input: &str) -> (Vec<String>, Vec<String>) {
    let mut literals = Vec::new();
    let mut tokens = Vec::new();
    let mut lit_start = 0usize;
    let mut cursor = 0usize;
    while cursor < input.len() {
        let Some(rel) = input[cursor..].find('\\') else {
            break;
        };
        let pos = cursor + rel;
        let sub = &input[pos..];
        if sub.starts_with("\\\\") {
            cursor = pos + 2;
            continue;
        }
        if let Some(tok_len) = match_wolf_var_token_len(sub) {
            literals.push(input[lit_start..pos].to_owned());
            tokens.push(input[pos..pos + tok_len].to_owned());
            cursor = pos + tok_len;
            lit_start = cursor;
        } else {
            cursor = pos + 1;
        }
    }
    literals.push(input[lit_start..].to_owned());
    (literals, tokens)
}

fn ends_with_control_arg_open(prefix: &str) -> bool {
    let Some(bs) = prefix.rfind('\\') else {
        return false;
    };
    let tail = &prefix[bs + 1..];
    tail.ends_with('[') && !tail.contains([']', '\n', '\r'])
}

fn is_numeric_only_var_token(tok: &str) -> bool {
    if tok.starts_with("\\v[")
        || tok.starts_with("\\self[")
        || tok.starts_with("\\sys[")
        || tok.starts_with("\\xy[")
        || tok.starts_with("\\xyN[")
    {
        return true;
    }
    let bytes = tok.as_bytes();
    bytes.len() >= 4
        && bytes[0] == b'\\'
        && bytes[1] == b'v'
        && (b'1'..=b'9').contains(&bytes[2])
        && bytes[3] == b'['
}

fn visible_static_chars(literals: &[String]) -> usize {
    let mut count = 0usize;
    for (idx, lit) in literals.iter().enumerate() {
        let mut s = lit.as_str();
        // If the previous placeholder was inside a control arg (e.g. `\sp[\cself[31]]`),
        // strip the closing `]` before counting visible narrative text.
        if idx > 0
            && literals
                .get(idx - 1)
                .is_some_and(|prev| ends_with_control_arg_open(prev))
        {
            s = s.strip_prefix(']').unwrap_or(s);
        }
        // Strip trailing control-arg opener (e.g. `\sp[`) before counting visible text.
        if ends_with_control_arg_open(s)
            && let Some(bs) = s.rfind('\\')
        {
            s = &s[..bs];
        }
        // Skip standalone WOLF display controls like `\f[20]`, `\c[1]`, `<C>` so control-only
        // entries never become wildcard templates.
        let mut cursor = 0usize;
        while cursor < s.len() {
            let sub = &s[cursor..];
            if let Some(after) = sub.strip_prefix('\\') {
                if let Some(bracket) = after.find('[')
                    && bracket <= 6
                    && after[..bracket]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && let Some(close) = after[bracket + 1..].find(']')
                {
                    cursor += 1 + bracket + 1 + close + 1;
                    continue;
                }
            } else if sub.starts_with("<L>") || sub.starts_with("<C>") || sub.starts_with("<R>") {
                cursor += 3;
                continue;
            }
            let Some(ch) = sub.chars().next() else {
                break;
            };
            if !ch.is_whitespace() {
                count += 1;
            }
            cursor += ch.len_utf8();
        }
    }
    count
}

fn compile_template_rule(orig: &str, trans: &str) -> Option<TemplateRule> {
    let (literals, orig_tokens) = split_var_tokens(orig);
    if orig_tokens.is_empty() || orig_tokens.len() > MAX_TEMPLATE_PLACEHOLDERS {
        return None;
    }
    // Every interior literal between adjacent placeholders must be non-empty.
    if literals[1..orig_tokens.len()].iter().any(String::is_empty) {
        return None;
    }
    // Require at least a leading or trailing anchor literal.
    if literals.first().is_none_or(String::is_empty) && literals.last().is_none_or(String::is_empty)
    {
        return None;
    }
    if visible_static_chars(&literals) < MIN_STATIC_NON_WS_CHARS {
        return None;
    }
    let static_len: usize = literals.iter().map(String::len).sum();

    let mut token_slots: HashMap<String, Vec<(usize, bool)>> = HashMap::new();
    for (idx, tok) in orig_tokens.iter().enumerate() {
        let in_control_arg = literals
            .get(idx)
            .is_some_and(|lit| ends_with_control_arg_open(lit));
        let translate = !in_control_arg && !is_numeric_only_var_token(tok);
        token_slots
            .entry(tok.clone())
            .or_default()
            .push((idx, translate));
    }

    let (trans_literals, trans_tokens) = split_var_tokens(trans);
    let mut used_counts: HashMap<&str, usize> = HashMap::new();
    let mut output = Vec::with_capacity(trans_literals.len() + trans_tokens.len());
    for (i, lit) in trans_literals.into_iter().enumerate() {
        if !lit.is_empty() {
            output.push(OutputPart::Literal(lit));
        }
        if let Some(tok) = trans_tokens.get(i) {
            let slots = token_slots.get(tok.as_str())?;
            let occ = used_counts.entry(tok.as_str()).or_insert(0);
            let &(slot_idx, translate) = slots.get(*occ).or_else(|| slots.last())?;
            *occ += 1;
            output.push(OutputPart::Capture {
                index: slot_idx,
                translate,
            });
        }
    }

    Some(TemplateRule {
        literals,
        output,
        static_len,
    })
}

fn match_rule_literals<'a>(literals: &[String], text: &'a str) -> Option<Vec<&'a str>> {
    let first = literals.first()?;
    let last = literals.last()?;
    if literals.len() < 2 || text.len() < first.len() + last.len() {
        return None;
    }
    let after_first = text.strip_prefix(first.as_str())?;
    let body = after_first.strip_suffix(last.as_str())?;

    let inner_count = literals.len() - 2;
    let mut captures = Vec::with_capacity(inner_count + 1);
    let mut rest = body;
    for lit in &literals[1..=inner_count] {
        let pos = rest.find(lit.as_str())?;
        let cap = &rest[..pos];
        if !is_valid_capture(cap) {
            return None;
        }
        captures.push(cap);
        rest = &rest[pos + lit.len()..];
    }
    if !is_valid_capture(rest) {
        return None;
    }
    captures.push(rest);
    Some(captures)
}

#[inline]
fn is_valid_capture(cap: &str) -> bool {
    cap.len() <= MAX_CAPTURE_BYTES && !cap.contains(['\n', '\r'])
}
