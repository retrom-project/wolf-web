use super::expansion::{
    ExpansionSourceKey, classify_expansion_prefix, classify_protected_display_control_prefix,
    find_matching_closing_bracket, string_addr_for_expansion_key,
};
use super::text_utils::wolf_rich_text_token_len;
use super::{DatabaseValue, MAX_EXPANSION_PASSES, VarContext, WorldState};
use crate::arithmetic::{
    DatabaseAddress, StringVarAddress, decode_numeric_address, decode_string_address,
};
use wolf_data::{RawCommand, WolfString};

/// Returns the byte length of a neutral WOLF display/escape control token at the start of `rest`
/// (`\\`, `\n`, full bracketed display controls such as `\img[icon.png]` / `\imgS[...]` /
/// `\cE[...]` / `\wE[...]` / `\f[...]` / `\c[...]`, and short rich-text codes like `\E`/`<C>`).
fn neutral_control_token_len(rest: &str) -> Option<usize> {
    if rest.starts_with("\\\\") || rest.starts_with("\\n") {
        return Some(2);
    }
    if let Some(prefix_len) = classify_protected_display_control_prefix(rest)
        && let Some(rel_end) = find_matching_closing_bracket(&rest[prefix_len..])
    {
        return Some(prefix_len + rel_end + 1);
    }
    wolf_rich_text_token_len(rest)
}

/// Returns `true` when `text` contains no alphabetic/CJK letters outside neutral WOLF display
/// control tokens (`\\`, `\n`, `\img[...]`, `\imgS[...]`, `\c[...]`, `\f[...]`, `\E`, `<C>`, etc.).
///
/// Used so appending or prefixing neutral punctuation/whitespace/control codes with an
/// already-translated string variable preserves its `translated_string_vars` marker, while
/// mixing untranslated narrative words clears the marker so mixed strings remain translatable.
pub(super) fn is_neutral_slice_text(text: &str) -> bool {
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(tok_len) = neutral_control_token_len(rest) {
            i += tok_len;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch.is_alphabetic() {
            return false;
        }
        i += ch.len_utf8();
    }
    true
}

impl WorldState {
    /// Returns `true` when `addr` currently holds pre-slice translated display text.
    #[inline]
    pub(crate) fn is_string_var_translated(&self, addr: StringVarAddress) -> bool {
        self.translated_string_vars.contains(&addr)
    }

    /// Marks `addr` as holding pre-slice translated display text (preventing redundant single-char
    /// re-translation across chained variable moves, CE calls/returns, and display boundaries).
    #[inline]
    pub(crate) fn mark_string_var_translated(&mut self, addr: StringVarAddress) {
        self.translated_string_vars.insert(addr);
    }

    /// Resolves an `op=122` source-mode `2` indirect variable-ID operand into the target variable
    /// pointer `ptr` (matching IDA `Thicc Rogue.exe` `0x45632e..0x47060b`).
    pub(super) fn resolve_122_mode2_ptr(&self, raw_val: i32, ctx: VarContext) -> i32 {
        if let Some(db_addr) = DatabaseAddress::decode(raw_val) {
            match self.databases.read_value(db_addr) {
                Ok(DatabaseValue::Number(n)) => n,
                _ => raw_val,
            }
        } else if decode_string_address(raw_val, ctx.common_event).is_ok() {
            raw_val
        } else if let Ok(num_addr) = decode_numeric_address(raw_val, ctx.common_event) {
            self.read_number(num_addr, ctx).unwrap_or(0)
        } else {
            raw_val
        }
    }

    /// Returns `true` when an `op=122` source operand (`mode 0` literal expansion, `mode 1` direct
    /// variable, or `mode 2` indirect pointer dereference) derives exclusively from
    /// `translated_string_vars` (plus optional neutral whitespace/punctuation/control codes).
    pub(super) fn is_122_source_translated(
        &self,
        cmd: &RawCommand,
        mode: u32,
        str_idx: usize,
        arg_idx: usize,
        ctx: VarContext,
    ) -> bool {
        if self.translated_string_vars.is_empty() {
            return false;
        }
        match mode {
            0 => {
                let raw = cmd.strings.get(str_idx).map_or("", WolfString::as_str);
                self.literal_expands_only_translated_vars(raw, ctx)
            }
            1 => cmd
                .args
                .get(arg_idx)
                .and_then(|&raw| decode_string_address(raw, ctx.common_event).ok())
                .is_some_and(|addr| self.translated_string_vars.contains(&addr)),
            2 => {
                let Some(&raw_val) = cmd.args.get(arg_idx) else {
                    return false;
                };
                let ptr = self.resolve_122_mode2_ptr(raw_val, ctx);
                ptr >= 1_000_000
                    && decode_string_address(ptr, ctx.common_event)
                        .ok()
                        .is_some_and(|addr| self.translated_string_vars.contains(&addr))
            }
            _ => false,
        }
    }

    /// Returns `true` when `raw` (a WOLF literal string subject to `\s`/`\cself`/`\sysS` expansion)
    /// expands at least one `translated_string_vars` entry and contains zero untranslated
    /// alphabetic/CJK text (either directly in `raw` or via nested expansion tokens inside a
    /// translated variable's value).
    pub(crate) fn literal_expands_only_translated_vars(&self, raw: &str, ctx: VarContext) -> bool {
        if self.translated_string_vars.is_empty()
            || !raw.contains('\\')
            || self.systems.number(150) != 0
        {
            return false;
        }
        let mut visiting = Vec::new();
        self.scan_translated_expansion_tokens(raw, ctx, &mut visiting, 0, true)
    }

    /// Scans expansion tokens in `input`:
    /// - When `require_neutral_literals` is `true` (top-level untranslated literal), every literal
    ///   segment outside tokens must be neutral (`is_neutral_slice_text`) and at least one token
    ///   must resolve to a `translated_string_vars` entry.
    /// - When `require_neutral_literals` is `false` (nested content of a variable already marked in
    ///   `translated_string_vars`), surrounding literal text is already translated and only nested
    ///   expansion tokens are validated against untranslated non-neutral content.
    fn scan_translated_expansion_tokens(
        &self,
        input: &str,
        ctx: VarContext,
        visiting: &mut Vec<ExpansionSourceKey>,
        depth: usize,
        require_neutral_literals: bool,
    ) -> bool {
        if depth >= MAX_EXPANSION_PASSES {
            return false;
        }
        let mut cursor = 0usize;
        let mut saw_translated_var = !require_neutral_literals;
        while let Some(offset) = input[cursor..].find('\\') {
            let start = cursor + offset;
            if require_neutral_literals && !is_neutral_slice_text(&input[cursor..start]) {
                return false;
            }
            let suffix = &input[start..];
            if let Some(tok_len) = neutral_control_token_len(suffix) {
                cursor = start + tok_len;
                continue;
            }
            let Some((token_kind, prefix_len)) = classify_expansion_prefix(suffix) else {
                cursor = start + 1;
                continue;
            };
            let rest = &suffix[prefix_len..];
            let Some(rel_end) = find_matching_closing_bracket(rest) else {
                return false;
            };
            let raw_payload = &rest[..rel_end];
            let end = start + prefix_len + rel_end + 1;
            let payload_buf;
            let payload = if raw_payload.contains('\\') {
                let Ok(expanded) =
                    self.expand_text_with_stack(raw_payload, ctx, visiting, depth + 1)
                else {
                    return false;
                };
                payload_buf = expanded;
                payload_buf.as_str()
            } else {
                raw_payload
            };
            let Ok((raw_value, source_key)) =
                self.eval_expansion_token(token_kind, payload, ctx, depth)
            else {
                return false;
            };
            if let Some(key) = source_key
                && visiting.contains(&key)
            {
                cursor = end;
                continue;
            }
            if source_key
                .and_then(string_addr_for_expansion_key)
                .is_some_and(|addr| self.translated_string_vars.contains(&addr))
            {
                if raw_value.contains('\\') {
                    if let Some(key) = source_key {
                        visiting.push(key);
                    }
                    let nested_clean = self.scan_translated_expansion_tokens(
                        &raw_value,
                        ctx,
                        visiting,
                        depth + 1,
                        false,
                    );
                    if source_key.is_some() {
                        visiting.pop();
                    }
                    if !nested_clean {
                        return false;
                    }
                }
                saw_translated_var = true;
            } else if !is_neutral_slice_text(&raw_value) {
                return false;
            } else if raw_value.contains('\\') {
                if let Some(key) = source_key {
                    visiting.push(key);
                }
                let nested_clean = self.scan_translated_expansion_tokens(
                    &raw_value,
                    ctx,
                    visiting,
                    depth + 1,
                    true,
                );
                if source_key.is_some() {
                    visiting.pop();
                }
                if !nested_clean && !is_neutral_slice_text(&raw_value) {
                    return false;
                }
            }
            cursor = end;
        }
        saw_translated_var && (!require_neutral_literals || is_neutral_slice_text(&input[cursor..]))
    }
}
