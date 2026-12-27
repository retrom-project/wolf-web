use super::expansion::{
    classify_expansion_prefix, find_matching_closing_bracket, string_addr_for_expansion_key,
};
use super::text_utils::wolf_rich_text_token_len;
use super::{DatabaseValue, VarContext, WorldState};
use crate::arithmetic::{
    DatabaseAddress, StringVarAddress, decode_numeric_address, decode_string_address,
};
use wolf_data::{RawCommand, WolfString};

/// Returns `true` when `text` contains no alphabetic/CJK letters outside WOLF rich-text
/// display control tokens (e.g. `""`, `"\n"`, `" "`, `","`, `"\c[11]"`, `"\f[20]"`).
///
/// Used so appending or replacing neutral punctuation/whitespace/control codes onto an
/// already-translated string variable preserves its `translated_string_vars` marker, while
/// appending untranslated narrative words clears the marker so mixed strings remain translatable.
pub(super) fn is_neutral_slice_text(text: &str) -> bool {
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(tok_len) = wolf_rich_text_token_len(rest) {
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
    /// alphabetic/CJK text outside those translated variables.
    pub(crate) fn literal_expands_only_translated_vars(&self, raw: &str, ctx: VarContext) -> bool {
        if self.translated_string_vars.is_empty()
            || !raw.contains('\\')
            || self.systems.number(150) != 0
        {
            return false;
        }
        let mut cursor = 0usize;
        let mut saw_translated_var = false;
        let mut visiting = Vec::new();
        while let Some(offset) = raw[cursor..].find('\\') {
            let start = cursor + offset;
            if !is_neutral_slice_text(&raw[cursor..start]) {
                return false;
            }
            let suffix = &raw[start..];
            let Some((token_kind, prefix_len)) = classify_expansion_prefix(suffix) else {
                if let Some(tok_len) = wolf_rich_text_token_len(suffix) {
                    cursor = start + tok_len;
                    continue;
                }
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
                let Ok(expanded) = self.expand_text_with_stack(raw_payload, ctx, &mut visiting, 1)
                else {
                    return false;
                };
                payload_buf = expanded;
                payload_buf.as_str()
            } else {
                raw_payload
            };
            let Ok((raw_value, source_key)) =
                self.eval_expansion_token(token_kind, payload, ctx, 0)
            else {
                return false;
            };
            if source_key
                .and_then(string_addr_for_expansion_key)
                .is_some_and(|addr| self.translated_string_vars.contains(&addr))
            {
                saw_translated_var = true;
            } else if !is_neutral_slice_text(&raw_value) {
                return false;
            }
            cursor = end;
        }
        saw_translated_var && is_neutral_slice_text(&raw[cursor..])
    }
}
