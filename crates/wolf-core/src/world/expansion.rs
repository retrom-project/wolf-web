use super::database_mutate::is_db_oob_error;
use super::vars::{check_string_limit, common_flat_key, parse_nonneg_index};
use super::{MAX_EXPANSION_PASSES, MAX_STRING_BYTES, VarContext, WorldError, WorldState};
use crate::arithmetic::{DatabaseAddress, DatabaseKind, StringVarAddress, VarAddress, WolfInteger};
use crate::host::ExecutionMode;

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
        check_string_limit(source)?;
        if source.bytes().any(|b| b == 1) {
            return Err(WorldError::Expansion(
                "source text contains forbidden control byte 0x01".into(),
            ));
        }
        // 94FE82..94FEC3 strips CR bytes; LF remains the line separator.
        let cleaned = source.replace('\r', "");
        if self.systems.number(150) != 0 {
            return Ok(cleaned);
        }
        let mut visiting = Vec::new();
        self.expand_text_with_stack(&cleaned, ctx, &mut visiting, 0)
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

    fn eval_expansion_token(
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
                    self.systems.string(idx).to_owned(),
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
enum ExpansionKind {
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
pub(super) fn find_matching_closing_bracket(rest: &str) -> Option<usize> {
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

fn classify_expansion_prefix(suffix: &str) -> Option<(ExpansionKind, usize)> {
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
