use super::database_mutate::is_db_oob_error;
use super::vars::{check_string_limit, common_flat_key, parse_nonneg_index};
use super::{
    ExecLocation, MAX_EXPANSION_PASSES, MAX_STRING_BYTES, VarContext, WorldError, WorldState,
};
use crate::arithmetic::{DatabaseAddress, DatabaseKind, StringVarAddress, VarAddress, WolfInteger};
use crate::host::ExecutionMode;
use crate::text_hook::TextHook;

impl WorldState {
    /// Full WOLF variable text expansion (`94FC50`):
    /// expands `\v[n]`, `\s[n]`, `\cself[n]`, `\self[n]`, `\sys[n]`, `\sysS[n]`,
    /// `\udb[t:r:f]`, `\cdb[t:r:f]`, and `\sdb[t:r:f]` while preserving all WOLF rich-text
    /// display control sequences (`\f[]`, `\c[]`, `\font[]`, `\mx[]`, `\my[]`, `\ax[]`,
    /// `\img[]`, `\space[]`, `\cE[]`, `\wE[]`, `\-[ ]`, `\w[]`, `\>`, `\<`, `\|`, `\.`,
    /// `<L>`, `<C>`, `<R>`).
    ///
    /// When `Sys[150] != 0` (WOLF 3.72 `sub_937D70` `0x937FE8`), skips inline variable escape
    /// expansion and returns the CR-stripped text verbatim.
    pub fn expand_text(&self, source: &str, ctx: VarContext) -> Result<String, WorldError> {
        if source.len() <= MAX_STRING_BYTES
            && !source
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, 1 | b'\r' | b'\\'))
        {
            return Ok(source.to_owned());
        }
        let cleaned = self.prepare_expand_source(source)?;
        if self.systems.number(150) != 0 {
            return Ok(cleaned);
        }
        let mut visiting = Vec::new();
        self.expand_text_with_stack(&cleaned, ctx, &mut visiting, 0)
    }

    /// Borrowed fast-path variant of [`Self::expand_text`] avoiding heap allocation when `source`
    /// contains no escape/CR control bytes (hot path for by-name `op=250` DB selectors).
    pub(super) fn expand_text_cow<'a>(
        &self,
        source: &'a str,
        ctx: VarContext,
    ) -> Result<std::borrow::Cow<'a, str>, WorldError> {
        if source.len() <= MAX_STRING_BYTES
            && !source
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, 1 | b'\r' | b'\\'))
        {
            return Ok(std::borrow::Cow::Borrowed(source));
        }
        Ok(std::borrow::Cow::Owned(self.expand_text(source, ctx)?))
    }

    /// Validates expansion input limits / control bytes and strips CR bytes matching `94FE82`.
    pub(crate) fn prepare_expand_source(&self, source: &str) -> Result<String, WorldError> {
        check_string_limit(source)?;
        if source.bytes().any(|b| b == 1) {
            return Err(WorldError::Expansion(
                "source text contains forbidden control byte 0x01".into(),
            ));
        }
        Ok(source.replace('\r', ""))
    }

    /// Safe read-only variable expansion for WOLF display boundaries (`101`, `102`, `150` variant 2).
    ///
    /// Inside `[...]` parameter payloads (`raw_payload`) and `\img[...]` / `\imgS[...]` /
    /// `\font[...]` (and other non-ruby display-control) arguments, ALWAYS uses the original
    /// untranslated [`Self::expand_text_with_stack`] so DB lookups like `\cdb[KeyCfg:決定:0]`
    /// or `\udb[\s[0]:\cself[5]:0]` and image/font paths never break.
    ///
    /// Only applies read-only `TextHook` lookup to top-level expanded display text emitted from
    /// `\s`, `\cself` (string slots `5..=9`), `\sysS`, `\udb`, `\cdb`, and `\sdb`.
    pub fn expand_text_for_display(
        &self,
        source: &str,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        self.expand_text_for_display_tracked(source, ctx)
            .map(|(text, _)| text)
    }

    /// Like [`Self::expand_text_for_display`], also reporting whether any expanded string
    /// variable was already marked translated by a pre-slice `op=122` typewriter hook so callers
    /// suppress redundant post-expansion `by_text` lookup on single-glyph draws.
    pub(crate) fn expand_text_for_display_tracked(
        &self,
        source: &str,
        ctx: VarContext,
    ) -> Result<(String, bool), WorldError> {
        let cleaned = self.prepare_expand_source(source)?;
        if self.systems.number(150) != 0 {
            return Ok((cleaned, false));
        }
        let Some(hook) = self.text_hook.as_deref().filter(|h| h.is_active()) else {
            let mut visiting = Vec::new();
            let expanded = self.expand_text_with_stack(&cleaned, ctx, &mut visiting, 0)?;
            return Ok((expanded, false));
        };
        let mut visiting = Vec::new();
        let mut used_translated_var = false;
        let expanded = self.expand_text_for_display_with_stack(
            &cleaned,
            ctx,
            &mut visiting,
            0,
            hook,
            &mut used_translated_var,
        )?;
        Ok((expanded, used_translated_var))
    }

    /// Resolves a display template against the active `TextHook`: tries file-scoped `by_id`
    /// using the active VM execution location first (when scoped IDs exist), then falls back
    /// to `by_text` / `speakers` lookup.
    pub(crate) fn resolve_display_template(
        &self,
        template: &str,
        option_index: Option<usize>,
    ) -> Option<String> {
        let hook = self.text_hook.as_deref().filter(|h| h.is_active())?;
        if hook.has_scoped_ids()
            && let Some(loc) = self.current_exec_location.as_ref()
            && let Some(mapped) = self.resolve_scoped_by_id_for_location(hook, loc, option_index)
        {
            return Some(mapped.to_owned());
        }
        hook.resolve_text(template)
    }

    /// Translates and expands display text at non-face-prefixed WOLF display boundaries
    /// (`102` choices and `150` variant 2 text pictures) without mutating game state.
    pub(crate) fn translate_display_text(
        &self,
        raw: &str,
        ctx: VarContext,
        option_index: Option<usize>,
    ) -> Result<String, WorldError> {
        if self.text_hook.as_deref().is_none_or(|h| !h.is_active()) {
            return self.expand_text(raw, ctx);
        }
        let cleaned = self.prepare_expand_source(raw)?;
        let template_mapped = self.resolve_display_template(&cleaned, option_index);
        let template = template_mapped.as_deref().unwrap_or(&cleaned);
        let (expanded, used_translated_var) =
            self.expand_text_for_display_tracked(template, ctx)?;
        if template_mapped.is_none()
            && !used_translated_var
            && let Some(hook) = self.text_hook.as_deref()
            && let Some(post) = hook.resolve_text(&expanded)
        {
            return Ok(post);
        }
        Ok(expanded)
    }

    fn resolve_scoped_by_id_for_location<'a>(
        &self,
        hook: &'a TextHook,
        loc: &ExecLocation,
        option_index: Option<usize>,
    ) -> Option<&'a str> {
        let (files, ids) = match loc {
            ExecLocation::MapPage {
                map_id,
                event_id,
                page_index,
                pc,
            } => {
                let mut files = Vec::with_capacity(5);
                if let Ok(path) = crate::engine::resolve_map_path(self, *map_id) {
                    files.push(path);
                }
                files.push(format!("Map{map_id:03}.mps"));
                files.push(format!("Map{map_id:04}.mps"));
                files.push(format!("Map{map_id}.mps"));
                files.push(format!("map/{map_id}"));
                let ids = match option_index {
                    Some(opt) => vec![
                        format!("ev{event_id}_p{page_index}_pc{pc}_opt{opt}"),
                        format!("{event_id}:{page_index}:{pc}:{opt}"),
                    ],
                    None => vec![
                        format!("ev{event_id}_p{page_index}_pc{pc}"),
                        format!("ev{event_id}_p{}_line{}", page_index + 1, pc + 1),
                        format!("{event_id}:{page_index}:{pc}"),
                    ],
                };
                (files, ids)
            }
            ExecLocation::Common { common_id, pc } => {
                let files = vec![
                    "CommonEvent.dat".to_owned(),
                    "BasicData/CommonEvent.dat".to_owned(),
                    format!("common/{common_id}"),
                    format!("CEv{common_id}"),
                ];
                let ids = match option_index {
                    Some(opt) => vec![
                        format!("ce{common_id}_pc{pc}_opt{opt}"),
                        format!("{common_id}:{pc}:{opt}"),
                    ],
                    None => vec![
                        format!("ce{common_id}_pc{pc}"),
                        format!("ce{common_id}_line{}", pc + 1),
                        format!("{common_id}:{pc}"),
                    ],
                };
                (files, ids)
            }
            ExecLocation::Named { name, pc } => {
                let files = vec![name.clone()];
                let ids = match option_index {
                    Some(opt) => vec![format!("pc{pc}_opt{opt}"), format!("{pc}:{opt}")],
                    None => vec![format!("pc{pc}"), pc.to_string()],
                };
                (files, ids)
            }
        };
        for file in &files {
            for id in &ids {
                if let Some(mapped) = hook.resolve_scoped_by_id(file, id) {
                    return Some(mapped);
                }
            }
        }
        None
    }

    fn expand_text_for_display_with_stack(
        &self,
        input: &str,
        ctx: VarContext,
        visiting: &mut Vec<ExpansionSourceKey>,
        depth: usize,
        hook: &TextHook,
        used_translated_var: &mut bool,
    ) -> Result<String, WorldError> {
        if depth >= MAX_EXPANSION_PASSES || !input.contains('\\') {
            return Ok(input.to_owned());
        }
        let mut out = String::with_capacity(input.len());
        let mut cursor = 0;
        while let Some(offset) = input[cursor..].find('\\') {
            let start = cursor + offset;
            let suffix = &input[start..];

            // Keep `\img[...]`, `\imgS[...]`, `\font[...]`, and other non-ruby control payloads
            // strictly untranslated so asset paths and font/layout parameters never break.
            if let Some(ctrl_prefix_len) = classify_protected_display_control_prefix(suffix) {
                let rest = &suffix[ctrl_prefix_len..];
                if let Some(rel_end) = find_matching_closing_bracket(rest) {
                    let raw_arg = &rest[..rel_end];
                    let end = start + ctrl_prefix_len + rel_end + 1;
                    let arg_buf;
                    let expanded_arg = if raw_arg.contains('\\') {
                        arg_buf = self.expand_text_with_stack(raw_arg, ctx, visiting, depth + 1)?;
                        arg_buf.as_str()
                    } else {
                        raw_arg
                    };
                    let literal_prefix = &input[cursor..start];
                    let ctrl_head = &suffix[..ctrl_prefix_len];
                    append_checked_slices(
                        &mut out,
                        &[literal_prefix, ctrl_head, expanded_arg, "]"],
                    )?;
                    cursor = end;
                    continue;
                }
            }

            let Some((token_kind, prefix_len)) = classify_expansion_prefix(suffix) else {
                out.push_str(&input[cursor..=start]);
                cursor = start + 1;
                continue;
            };
            let rest = &suffix[prefix_len..];
            let Some(rel_end) = find_matching_closing_bracket(rest) else {
                if self.execution_mode == ExecutionMode::Compat {
                    out.push_str(&input[cursor..=start]);
                    cursor = start + 1;
                    continue;
                }
                return Err(WorldError::Expansion(format!(
                    "unterminated expansion token near {:?}",
                    &suffix[..suffix.len().min(32)]
                )));
            };
            let raw_payload = &rest[..rel_end];
            let end = start + prefix_len + rel_end + 1;
            let payload_buf;
            let payload = if raw_payload.contains('\\') {
                // CRITICAL: Always use untranslated expansion inside `[...]` lookup payloads!
                payload_buf = self.expand_text_with_stack(raw_payload, ctx, visiting, depth + 1)?;
                payload_buf.as_str()
            } else {
                raw_payload
            };
            let (raw_value, source_key) =
                self.eval_expansion_token(token_kind, payload, ctx, depth)?;
            let piece = self.finish_display_expansion_piece(
                DisplayExpansionPiece {
                    token_kind,
                    raw_value,
                    source_key,
                    original_token: &input[start..end],
                },
                ctx,
                visiting,
                depth,
                hook,
                used_translated_var,
            )?;
            append_checked_slices(&mut out, &[&input[cursor..start], &piece])?;
            cursor = end;
        }
        append_checked_slices(&mut out, &[&input[cursor..]])?;
        Ok(out)
    }

    fn finish_display_expansion_piece(
        &self,
        piece: DisplayExpansionPiece<'_>,
        ctx: VarContext,
        visiting: &mut Vec<ExpansionSourceKey>,
        depth: usize,
        hook: &TextHook,
        used_translated_var: &mut bool,
    ) -> Result<String, WorldError> {
        let DisplayExpansionPiece {
            token_kind,
            raw_value,
            source_key,
            original_token,
        } = piece;
        if let Some(key) = source_key
            && visiting.contains(&key)
        {
            return Ok(original_token.to_owned());
        }
        let is_display_string = matches!(
            token_kind,
            ExpansionKind::GlobalStr
                | ExpansionKind::GlobalStrBank(_)
                | ExpansionKind::SystemStr
                | ExpansionKind::Database(_)
        ) || (matches!(token_kind, ExpansionKind::CommonSelf)
            && source_key.is_some());
        if !is_display_string {
            return Ok(raw_value);
        }
        let already_translated_var = source_key
            .and_then(string_addr_for_expansion_key)
            .is_some_and(|addr| self.translated_string_vars.contains(&addr));
        if already_translated_var {
            *used_translated_var = true;
            if raw_value.contains('\\') {
                if let Some(key) = source_key {
                    visiting.push(key);
                }
                let res = self.expand_text_for_display_with_stack(
                    &raw_value,
                    ctx,
                    visiting,
                    depth + 1,
                    hook,
                    used_translated_var,
                );
                if source_key.is_some() {
                    visiting.pop();
                }
                return res;
            }
            return Ok(raw_value);
        }
        let pre_translated = hook.resolve_text(&raw_value);
        let candidate = pre_translated.as_deref().unwrap_or(&raw_value);
        if candidate.contains('\\') {
            if let Some(key) = source_key {
                visiting.push(key);
            }
            let res = self.expand_text_for_display_with_stack(
                candidate,
                ctx,
                visiting,
                depth + 1,
                hook,
                used_translated_var,
            );
            if source_key.is_some() {
                visiting.pop();
            }
            let expanded = res?;
            if pre_translated.is_none()
                && let Some(post) = hook.resolve_text(&expanded)
            {
                return Ok(post);
            }
            Ok(expanded)
        } else {
            Ok(pre_translated.unwrap_or(raw_value))
        }
    }

    pub(super) fn expand_text_with_stack(
        &self,
        input: &str,
        ctx: VarContext,
        visiting: &mut Vec<ExpansionSourceKey>,
        depth: usize,
    ) -> Result<String, WorldError> {
        if depth >= MAX_EXPANSION_PASSES || !input.contains('\\') {
            return Ok(input.to_owned());
        }
        let mut out = String::with_capacity(input.len());
        let mut cursor = 0;
        while let Some(offset) = input[cursor..].find('\\') {
            let start = cursor + offset;
            let suffix = &input[start..];
            let Some((token_kind, prefix_len)) = classify_expansion_prefix(suffix) else {
                out.push_str(&input[cursor..=start]);
                cursor = start + 1;
                continue;
            };
            let rest = &suffix[prefix_len..];
            let Some(rel_end) = find_matching_closing_bracket(rest) else {
                // Native WOLF does not abort on unterminated variable prefixes (such as
                // character-by-character typewriter text pictures revealing `\s[` / `\s[1`
                // before `]` is appended): leave the backslash literal and continue in Compat.
                if self.execution_mode == ExecutionMode::Compat {
                    out.push_str(&input[cursor..=start]);
                    cursor = start + 1;
                    continue;
                }
                return Err(WorldError::Expansion(format!(
                    "unterminated expansion token near {:?}",
                    &suffix[..suffix.len().min(32)]
                )));
            };
            let raw_payload = &rest[..rel_end];
            let end = start + prefix_len + rel_end + 1;
            let payload_buf;
            let payload = if raw_payload.contains('\\') {
                payload_buf = self.expand_text_with_stack(raw_payload, ctx, visiting, depth + 1)?;
                payload_buf.as_str()
            } else {
                raw_payload
            };
            let (raw_value, source_key) =
                self.eval_expansion_token(token_kind, payload, ctx, depth)?;
            let piece = match source_key {
                Some(key) if visiting.contains(&key) => input[start..end].to_owned(),
                Some(key) if raw_value.contains('\\') => {
                    visiting.push(key);
                    let res = self.expand_text_with_stack(&raw_value, ctx, visiting, depth + 1);
                    visiting.pop();
                    res?
                }
                _ => raw_value,
            };
            let literal_prefix = &input[cursor..start];
            let next_len = out
                .len()
                .checked_add(literal_prefix.len())
                .and_then(|n| n.checked_add(piece.len()))
                .ok_or(WorldError::StringLimit {
                    limit: MAX_STRING_BYTES,
                })?;
            if next_len > MAX_STRING_BYTES {
                return Err(WorldError::StringLimit {
                    limit: MAX_STRING_BYTES,
                });
            }
            out.push_str(literal_prefix);
            out.push_str(&piece);
            cursor = end;
        }
        let tail = &input[cursor..];
        if out.len().saturating_add(tail.len()) > MAX_STRING_BYTES {
            return Err(WorldError::StringLimit {
                limit: MAX_STRING_BYTES,
            });
        }
        out.push_str(tail);
        Ok(out)
    }

    pub(super) fn eval_expansion_token(
        &self,
        kind: ExpansionKind,
        payload: &str,
        ctx: VarContext,
        depth: usize,
    ) -> Result<(String, Option<ExpansionSourceKey>), WorldError> {
        match kind {
            ExpansionKind::GlobalNum => {
                let idx = parse_nonneg_index(payload, 999_999)?;
                Ok((self.globals.number(idx).to_string(), None))
            }
            ExpansionKind::GlobalNumBank(bank) => {
                let idx = parse_nonneg_index(payload, 99_999)?;
                Ok((
                    self.globals
                        .number(i32::from(bank) * 100_000 + idx)
                        .to_string(),
                    None,
                ))
            }
            ExpansionKind::GlobalStr => {
                let idx = parse_nonneg_index(payload, 999_999)?;
                Ok((
                    self.globals.string(idx).to_owned(),
                    Some(ExpansionSourceKey::GlobalStr(idx)),
                ))
            }
            ExpansionKind::GlobalStrBank(bank) => {
                let idx = parse_nonneg_index(payload, 99_999)?;
                let full_idx = i32::from(bank) * 100_000 + idx;
                Ok((
                    self.globals.string(full_idx).to_owned(),
                    Some(ExpansionSourceKey::GlobalStr(full_idx)),
                ))
            }
            ExpansionKind::CommonSelf => {
                let slot = parse_nonneg_index(payload, 99)? as u8;
                let Some(common_id) = ctx.common_event else {
                    if self.execution_mode == ExecutionMode::Compat {
                        let fallback = if (5..=9).contains(&slot) {
                            String::new()
                        } else {
                            "0".to_owned()
                        };
                        return Ok((fallback, None));
                    }
                    return Err(WorldError::Expansion(
                        "cself expansion without active common event".into(),
                    ));
                };
                let key = common_flat_key(common_id, slot)?;
                if (5..=9).contains(&slot) {
                    Ok((
                        self.commons.string(key).to_owned(),
                        Some(ExpansionSourceKey::CommonStr { common_id, slot }),
                    ))
                } else {
                    Ok((self.commons.number(key).to_string(), None))
                }
            }
            ExpansionKind::EventSelf => {
                let slot = parse_nonneg_index(payload, 9)?;
                let val = self.read_number(VarAddress::Event(slot), ctx)?;
                Ok((val.to_string(), None))
            }
            ExpansionKind::SystemNum => {
                let idx = parse_nonneg_index(payload, 99_999)?;
                if idx == 110 {
                    Ok((self.rng.state().to_string(), None))
                } else {
                    Ok((self.systems.number(idx).to_string(), None))
                }
            }
            ExpansionKind::SystemStr => {
                let idx = parse_nonneg_index(payload, 99_999)?;
                Ok((
                    self.read_system_string(idx),
                    Some(ExpansionSourceKey::SystemStr(idx)),
                ))
            }
            ExpansionKind::Database(db_kind) => {
                self.eval_database_expansion_token(db_kind, payload, ctx, depth)
            }
            ExpansionKind::XyNum => Ok((self.eval_xy_expansion_token(payload, false), None)),
            ExpansionKind::XyStr => Ok((self.eval_xy_expansion_token(payload, true), None)),
        }
    }

    fn eval_database_expansion_token(
        &self,
        db_kind: DatabaseKind,
        payload: &str,
        ctx: VarContext,
        depth: usize,
    ) -> Result<(String, Option<ExpansionSourceKey>), WorldError> {
        let mut parts = payload.splitn(3, ':');
        let (Some(t_raw), Some(r_raw), f_opt) = (parts.next(), parts.next(), parts.next()) else {
            if self.execution_mode == ExecutionMode::Compat {
                return Ok((String::new(), None));
            }
            return Err(WorldError::Expansion(format!(
                "database expansion expects type:row[:field], got {payload:?}"
            )));
        };
        let lookup = (|| -> Result<(String, Option<ExpansionSourceKey>), WorldError> {
            let type_id = match t_raw.trim().parse::<usize>() {
                Ok(n) => n,
                Err(_) => self.resolve_type_name_expanded(db_kind, t_raw.trim(), ctx, depth)?,
            };
            let row = match r_raw.trim().parse::<usize>() {
                Ok(n) => n,
                Err(_) => {
                    self.resolve_row_name_expanded(db_kind, type_id, r_raw.trim(), ctx, depth)?
                }
            };
            if let Some(f_raw) = f_opt {
                let field = match f_raw.trim().parse::<usize>() {
                    Ok(n) => n,
                    Err(_) => self.resolve_field_name_expanded(
                        db_kind,
                        type_id,
                        f_raw.trim(),
                        ctx,
                        depth,
                    )?,
                };
                let addr = DatabaseAddress {
                    kind: db_kind,
                    type_id,
                    row,
                    field,
                };
                Ok((
                    self.databases.read_text(addr)?,
                    Some(ExpansionSourceKey::Database(addr)),
                ))
            } else {
                // Native WOLF (`Game.exe` `sub_41E0E0` -> `sub_47E300`): two-segment
                // `\udb[type:row]` / `\cdb[type:row]` / `\sdb[type:row]` resolves the
                // row display name (`DatabaseBank::row_name`).
                let name = self.databases.row_name(db_kind, type_id, row)?;
                Ok((name, None))
            }
        })();
        match lookup {
            Ok(res) => Ok(res),
            Err(err) if self.execution_mode == ExecutionMode::Compat && is_db_oob_error(&err) => {
                Ok((String::new(), None))
            }
            Err(err) => Err(err),
        }
    }

    fn eval_xy_expansion_token(&self, payload: &str, is_named: bool) -> String {
        let parts: Vec<&str> = if payload.contains(':') {
            payload.split(':').collect()
        } else {
            payload.split(',').collect()
        };
        if parts.len() < 3 {
            return "0".to_owned();
        }
        let x = WolfInteger::parse_native_integer(parts[1].trim()).unwrap_or(-1);
        let y = WolfInteger::parse_native_integer(parts[2].trim()).unwrap_or(-1);
        if x < 0 || y < 0 {
            return "0".to_owned();
        }
        let rows = if is_named {
            self.xy_arrays_str.get(parts[0])
        } else {
            let id = WolfInteger::parse_native_integer(parts[0].trim()).unwrap_or(0);
            self.xy_arrays_num.get(&id)
        };
        rows.and_then(|grid| grid.get(&(x as u32)))
            .and_then(|row| row.get(&(y as u32)))
            .copied()
            .unwrap_or(0)
            .to_string()
    }
}

#[derive(Clone, Copy)]
pub(super) enum ExpansionKind {
    GlobalNum,
    GlobalNumBank(u8),
    GlobalStr,
    GlobalStrBank(u8),
    CommonSelf,
    EventSelf,
    SystemNum,
    SystemStr,
    Database(DatabaseKind),
    XyNum,
    XyStr,
}

struct DisplayExpansionPiece<'a> {
    token_kind: ExpansionKind,
    raw_value: String,
    source_key: Option<ExpansionSourceKey>,
    original_token: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ExpansionSourceKey {
    GlobalStr(i32),
    CommonStr { common_id: u32, slot: u8 },
    SystemStr(i32),
    Database(DatabaseAddress),
}

/// Finds the closing `]` matching the opening `[` of an expansion token, respecting nested
/// `[`/`]` pairs (such as `\udb[\v[0]:\cself[\v[1]]:0]`) and falling back to the first `]` if
/// literal unbalanced `[` text appears inside a database name.
pub(crate) fn find_matching_closing_bracket(rest: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (idx, b) in rest.bytes().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    rest.find(']')
}

fn append_checked_slices(out: &mut String, slices: &[&str]) -> Result<(), WorldError> {
    let mut next_len = out.len();
    for slice in slices {
        next_len = next_len
            .checked_add(slice.len())
            .ok_or(WorldError::StringLimit {
                limit: MAX_STRING_BYTES,
            })?;
        if next_len > MAX_STRING_BYTES {
            return Err(WorldError::StringLimit {
                limit: MAX_STRING_BYTES,
            });
        }
    }
    for slice in slices {
        out.push_str(slice);
    }
    Ok(())
}

/// Matches non-ruby WOLF display control prefixes whose `[...]` argument payload (e.g. image
/// path, font slot, numeric offset/color/wait) must always expand without display translation.
pub(super) fn classify_protected_display_control_prefix(suffix: &str) -> Option<usize> {
    const PROTECTED: &[&str] = &[
        "\\imgS[", "\\img[", "\\font[", "\\f+[", "\\f[", "\\mx[", "\\my[", "\\c[", "\\space[",
        "\\ax[", "\\ay[", "\\cE[", "\\wE[", "\\cS[", "\\cR[", "\\-[", "\\w[", "\\at[", "\\iS[",
        "\\i[", "\\isize[", "\\sp[", "\\m[",
    ];
    PROTECTED
        .iter()
        .find(|&&prefix| suffix.starts_with(prefix))
        .map(|prefix| prefix.len())
}

pub(super) fn classify_expansion_prefix(suffix: &str) -> Option<(ExpansionKind, usize)> {
    const TABLE: &[(&str, ExpansionKind)] = &[
        ("\\cself[", ExpansionKind::CommonSelf),
        ("\\self[", ExpansionKind::EventSelf),
        ("\\sysS[", ExpansionKind::SystemStr),
        ("\\sys[", ExpansionKind::SystemNum),
        ("\\udb[", ExpansionKind::Database(DatabaseKind::User)),
        ("\\cdb[", ExpansionKind::Database(DatabaseKind::Mutable)),
        ("\\sdb[", ExpansionKind::Database(DatabaseKind::System)),
        ("\\xyN[", ExpansionKind::XyStr),
        ("\\xy[", ExpansionKind::XyNum),
        ("\\v[", ExpansionKind::GlobalNum),
        ("\\s[", ExpansionKind::GlobalStr),
    ];
    for &(prefix, kind) in TABLE {
        if suffix.starts_with(prefix) {
            return Some((kind, prefix.len()));
        }
    }
    // Spare global variable banks `\v1[n]`..`\v9[n]` and `\s1[n]`..`\s9[n]` (`bank * 100_000 + n`).
    let bytes = suffix.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'\\'
        && (b'1'..=b'9').contains(&bytes[2])
        && bytes[3] == b'['
    {
        let bank = bytes[2] - b'0';
        match bytes[1] {
            b'v' => return Some((ExpansionKind::GlobalNumBank(bank), 4)),
            b's' => return Some((ExpansionKind::GlobalStrBank(bank), 4)),
            _ => {}
        }
    }
    None
}

pub(super) fn expansion_key_for_string_addr(addr: StringVarAddress) -> Option<ExpansionSourceKey> {
    match addr {
        StringVarAddress::Global(idx) => Some(ExpansionSourceKey::GlobalStr(idx)),
        StringVarAddress::System(idx) => Some(ExpansionSourceKey::SystemStr(idx)),
        StringVarAddress::Common { common_id, slot } => {
            Some(ExpansionSourceKey::CommonStr { common_id, slot })
        }
        StringVarAddress::ActorGraphic(_) => None,
    }
}

pub(super) fn string_addr_for_expansion_key(key: ExpansionSourceKey) -> Option<StringVarAddress> {
    match key {
        ExpansionSourceKey::GlobalStr(idx) => Some(StringVarAddress::Global(idx)),
        ExpansionSourceKey::SystemStr(idx) => Some(StringVarAddress::System(idx)),
        ExpansionSourceKey::CommonStr { common_id, slot } => {
            Some(StringVarAddress::Common { common_id, slot })
        }
        ExpansionSourceKey::Database(_) => None,
    }
}
