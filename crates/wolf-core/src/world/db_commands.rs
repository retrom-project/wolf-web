use std::borrow::Cow;

use super::database_mutate::{apply_db_operator, apply_numeric_db_operator, is_250_oob_error};
use super::{
    DatabaseValue, DbCommandOutcome, MAX_EXPANSION_PASSES, VarContext, WorldError, WorldState,
};
use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, DatabaseKind, VarAddress, WolfInteger,
    decode_numeric_address, decode_string_address, is_unmapped_numeric_address,
};
use crate::host::ExecutionMode;
use wolf_data::RawCommand;

#[derive(Debug)]
enum DbSelector<'a> {
    Number(i32),
    Text(Cow<'a, str>),
}

impl<'a> DbSelector<'a> {
    fn from_value(value: &'a DatabaseValue) -> Self {
        match value {
            DatabaseValue::Number(n) => Self::Number(*n),
            DatabaseValue::Text(s) => Self::Text(Cow::Borrowed(s.as_str())),
        }
    }
}

impl WorldState {
    /// Reads a direct WOLF `250` operand as its native [`DatabaseValue`] (DB ref, string variable
    /// such as `S[n]`/`\cself[5..=9]`/`SysS[n]`/`ActorGraphic`, or numeric variable/literal).
    pub(super) fn read_250_operand(
        &self,
        raw: i32,
        ctx: VarContext,
    ) -> Result<DatabaseValue, WorldError> {
        if let Some(db_src) = DatabaseAddress::decode(raw) {
            self.databases.read_value(db_src)
        } else if let Ok(str_addr) = decode_string_address(raw, ctx.common_event) {
            Ok(DatabaseValue::Text(
                self.read_string_with_ctx(str_addr, ctx)?,
            ))
        } else {
            Ok(DatabaseValue::Number(self.resolve_operand(raw, ctx)?))
        }
    }

    /// Executes WOLF native opcode `250` (Database Read / Write / Reset / Count / RowName).
    ///
    /// Matches GamePro `A0C450` flag packing:
    /// - `args = [type_sel, row_sel, field_sel, flags, dst_or_src]`
    /// - `bank = flags & 0xF00` (`0x000` Mutable, `0x100` System, `0x200` User)
    /// - `mode = flags & 0xF000` (`0x0000` Write/Reset, `0x1000` Read)
    /// - `source_mode = flags & 0xF` (`0` direct numeric, `1` variable/indirect, `2` literal string)
    /// - `operator = (flags >> 4) & 0xF` (`0..=7`: set, +, -, *, /, %, max, min)
    /// - `name_flags`: bit `0x10000 << i` selects `strings[i + 1]` (expanded) as name selector
    ///   for `type` (`i=0`), `row` (`i=1`), `field` (`i=2`).
    pub fn execute_database_command(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        self.execute_database_command_with_actor_write(cmd, ctx)
            .map(|_| ())
    }

    /// Executes WOLF opcode `250` (`Database`), returning `Ok(Some((actor_slot, field, value)))`
    /// when a Read-mode command targets a `9_100_000..=9_199_999` (`VarAddress::ActorProp`)
    /// destination so the VM can apply the mutation to the live `MapScene`.
    pub fn execute_database_command_with_actor_write(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<Option<(i32, u8, i32)>, WorldError> {
        Ok(self
            .execute_database_command_with_outcome(cmd, ctx)?
            .actor_write)
    }

    /// Executes WOLF opcode `250` (`Database`), returning both any live actor-property writeback
    /// and any non-fatal [`ExecutionMode::Compat`] OOB-read warning diagnostic.
    pub fn execute_database_command_with_outcome(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<DbCommandOutcome, WorldError> {
        if cmd.opcode != 250 || !matches!(cmd.args.len(), 4 | 5) {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("expected 4 or 5 args for 250, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[3] as u32;
        if flags & !0x7_1FFF != 0 {
            return Err(WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("unsupported 250 flags {flags:#x}"),
            });
        }
        let kind = match flags & 0xF00 {
            0x000 => DatabaseKind::Mutable,
            0x100 => DatabaseKind::System,
            0x200 => DatabaseKind::User,
            other => {
                return Err(WorldError::InvalidCommand {
                    opcode: 250,
                    reason: format!("unknown 250 database bank {other:#x}"),
                });
            }
        };
        let mode = flags & 0xF000;
        if !matches!(mode, 0x0000 | 0x1000) {
            return Err(WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("unsupported 250 mode {mode:#x}"),
            });
        }
        let source_mode = flags & 0xF;
        if source_mode > 2 {
            return Err(WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("unsupported 250 source mode {source_mode}"),
            });
        }
        let operator = ((flags >> 4) & 0xF) as u8;
        if operator > 7 {
            return Err(WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("unsupported 250 operator {operator}"),
            });
        }

        // Resolve the 3 selectors (numeric operand or borrowed/expanded name string in `strings[i+1]`).
        let mut selectors: [DbSelector<'_>; 3] = [
            DbSelector::Number(0),
            DbSelector::Number(0),
            DbSelector::Number(0),
        ];
        for (i, slot) in selectors.iter_mut().enumerate() {
            let by_name = (flags & (0x10000 << i)) != 0;
            *slot = if by_name {
                let raw_name = cmd
                    .strings
                    .get(i + 1)
                    .ok_or_else(|| WorldError::InvalidCommand {
                        opcode: 250,
                        reason: format!("missing 250 name selector string at index {}", i + 1),
                    })?
                    .as_str();
                DbSelector::Text(self.expand_text_cow(raw_name, ctx)?)
            } else {
                DbSelector::Number(self.resolve_operand(cmd.args[i], ctx)?)
            };
        }

        if mode == 0x0000 {
            return self.execute_250_write(cmd, ctx, kind, source_mode, operator, &selectors);
        }
        self.execute_250_read(cmd, ctx, kind, source_mode, operator, &selectors)
    }

    fn execute_250_write(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        kind: DatabaseKind,
        source_mode: u32,
        operator: u8,
        selectors: &[DbSelector<'_>; 3],
    ) -> Result<DbCommandOutcome, WorldError> {
        enum Write250Action {
            ResetTable,
            ResetRow,
            Update(DatabaseValue),
        }

        // Write mode: handle `-2` reset before normal cell resolution.
        // Native `GamePro.exe 3.735` (`0xa350b1..0xa35107`) allows transient in-memory `250`
        // writes and resets across Mutable (`CDataBase`), System (`SysDatabase`), and User
        // (`UserDatabase`) banks; non-Mutable mutations track in `dirty_static_tables` without
        // altering `.dat` boot baselines. In `Compat` mode, OOB target writes degrade cleanly.
        let action = if matches!(selectors[1], DbSelector::Number(-2)) {
            Write250Action::ResetTable
        } else if matches!(selectors[2], DbSelector::Number(-2)) {
            Write250Action::ResetRow
        } else {
            let incoming = match source_mode {
                0 => {
                    let arg4 = *cmd.args.get(4).ok_or_else(|| WorldError::InvalidCommand {
                        opcode: 250,
                        reason: "250 direct write requires 5 args".into(),
                    })?;
                    self.read_250_operand(arg4, ctx)?
                }
                1 => {
                    let raw = *cmd.args.get(4).ok_or_else(|| WorldError::InvalidCommand {
                        opcode: 250,
                        reason: "250 indirect write requires 5 args".into(),
                    })?;
                    let ptr = self.resolve_operand(raw, ctx)?;
                    self.read_250_operand(ptr, ctx)?
                }
                2 => {
                    let raw_text = cmd
                        .strings
                        .first()
                        .ok_or_else(|| WorldError::InvalidCommand {
                            opcode: 250,
                            reason: "missing 250 literal string source at strings[0]".into(),
                        })?
                        .as_str();
                    DatabaseValue::Text(self.expand_text(raw_text, ctx)?)
                }
                _ => unreachable!(),
            };
            Write250Action::Update(incoming)
        };

        let write_res = (|| -> Result<(), WorldError> {
            let type_id =
                self.resolve_db_type_selector_compat(kind, &selectors[0], cmd.args[0], ctx)?;
            match action {
                Write250Action::ResetTable => self.databases.reset_table(kind, type_id, None),
                Write250Action::ResetRow => {
                    let row = self.resolve_db_row_selector_compat(
                        kind,
                        type_id,
                        &selectors[1],
                        cmd.args[1],
                        ctx,
                    )?;
                    self.databases.reset_table(kind, type_id, Some(row))
                }
                Write250Action::Update(incoming) => {
                    let row = self.resolve_db_row_selector_compat(
                        kind,
                        type_id,
                        &selectors[1],
                        cmd.args[1],
                        ctx,
                    )?;
                    let field = self.resolve_db_field_selector_compat(
                        kind,
                        type_id,
                        &selectors[2],
                        cmd.args[2],
                        ctx,
                    )?;
                    let address = DatabaseAddress {
                        kind,
                        type_id,
                        row,
                        field,
                    };
                    let current = self.databases.value_before_mutable_write(address)?;
                    let updated = apply_db_operator(
                        current,
                        incoming,
                        operator,
                        address,
                        self.db_250_type_coercion,
                    )?;
                    self.databases.write_mutable(address, updated)
                }
            }
        })();

        match write_res {
            Ok(()) => Ok(DbCommandOutcome::default()),
            Err(err) if self.execution_mode == ExecutionMode::Compat && is_250_oob_error(&err) => {
                Ok(DbCommandOutcome {
                    actor_write: None,
                    warning: Some((
                        "DB_250_OOB_WRITE",
                        format!(
                            "250 OOB write ({kind:?}, selectors={selectors:?}): {err}; skipped"
                        ),
                    )),
                })
            }
            Err(err) => Err(err),
        }
    }

    fn write_250_read_db_dst(
        &mut self,
        db_dst: DatabaseAddress,
        read_val: Option<DatabaseValue>,
        operator: u8,
        warning: Option<(&'static str, String)>,
    ) -> Result<DbCommandOutcome, WorldError> {
        let write_res = (|| -> Result<(), WorldError> {
            let current = self.databases.value_before_mutable_write(db_dst)?;
            let incoming = match &current {
                DatabaseValue::Text(_) => DatabaseValue::Text(match read_val {
                    Some(v) => v.into_text(),
                    None => String::new(),
                }),
                DatabaseValue::Number(_) => DatabaseValue::Number(match read_val {
                    Some(DatabaseValue::Number(n)) => n,
                    Some(DatabaseValue::Text(s)) => WolfInteger::parse_native_integer(&s)?,
                    None => 0,
                }),
            };
            let updated = apply_db_operator(
                current,
                incoming,
                operator,
                db_dst,
                self.db_250_type_coercion,
            )?;
            self.databases.write_mutable(db_dst, updated)
        })();
        match write_res {
            Ok(()) => Ok(DbCommandOutcome {
                actor_write: None,
                warning,
            }),
            Err(err) if self.execution_mode == ExecutionMode::Compat && is_250_oob_error(&err) => {
                Ok(DbCommandOutcome {
                    actor_write: None,
                    warning: Some((
                        "DB_250_WRITE_OOB",
                        format!("250 read destination {db_dst:?} degraded in compat mode: {err}"),
                    )),
                })
            }
            Err(err) => Err(err),
        }
    }

    fn execute_250_read(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        kind: DatabaseKind,
        source_mode: u32,
        operator: u8,
        selectors: &[DbSelector<'_>; 3],
    ) -> Result<DbCommandOutcome, WorldError> {
        // Read mode (`0x1000`): requires destination arg 4.
        let arg4 = *cmd.args.get(4).ok_or_else(|| WorldError::InvalidCommand {
            opcode: 250,
            reason: "250 read mode requires 5 args".into(),
        })?;
        // In Read mode (`A1FF30`), `source_mode == 1` indirects the destination variable address.
        let dst_raw = if source_mode == 1 {
            self.resolve_operand(arg4, ctx)?
        } else {
            arg4
        };
        // Resolve special metadata selectors (`-3` type/row/field name or name->index lookup,
        // `-1` row/field count) or normal cell read. In `Compat` mode, out-of-bounds bank/type/
        // row/field reads across System/User/Mutable degrade to `0` (numeric dst) or `""` (string
        // dst) with a Warning diagnostic, matching native WOLF's bounds-checked zero/empty reads.
        let (resolved_type_id, read_val, warning) = match self
            .read_250_source(kind, selectors, cmd, ctx)
        {
            Ok((tid, val)) => (tid, Some(val), None),
            Err(err) if self.execution_mode == ExecutionMode::Compat && is_250_oob_error(&err) => (
                0,
                None,
                Some((
                    "DB_250_OOB_READ",
                    format!(
                        "250 OOB read ({kind:?}, selectors={selectors:?}): {err}; returning default 0/\"\""
                    ),
                )),
            ),
            Err(err) => return Err(err),
        };

        // Write `read_val` (or OOB default `0`/`""`) into destination `args[4]`.
        if let Some(db_dst) = DatabaseAddress::decode(dst_raw) {
            self.write_250_read_db_dst(db_dst, read_val, operator, warning)
        } else {
            match decode_string_address(dst_raw, ctx.common_event) {
                Ok(str_addr) => {
                    let old = self.read_string(str_addr)?;
                    let incoming = DatabaseValue::Text(match read_val {
                        Some(v) => v.into_text(),
                        None => String::new(),
                    });
                    let updated = apply_db_operator(
                        DatabaseValue::Text(old),
                        incoming,
                        operator,
                        DatabaseAddress {
                            kind,
                            type_id: resolved_type_id,
                            row: 0,
                            field: 0,
                        },
                        self.db_250_type_coercion,
                    )?;
                    let DatabaseValue::Text(text) = updated else {
                        unreachable!()
                    };
                    self.write_string_with_ctx(str_addr, text, ctx)?;
                    Ok(DbCommandOutcome {
                        actor_write: None,
                        warning,
                    })
                }
                Err(ArithmeticError::MissingCommonContext(_))
                    if self.execution_mode == ExecutionMode::Compat =>
                {
                    Ok(DbCommandOutcome {
                        actor_write: None,
                        warning,
                    })
                }
                Err(_) => {
                    let dst = match decode_numeric_address(dst_raw, ctx.common_event) {
                        Ok(addr) => addr,
                        Err(ArithmeticError::MissingCommonContext(_))
                            if self.execution_mode == ExecutionMode::Compat =>
                        {
                            return Ok(DbCommandOutcome {
                                actor_write: None,
                                warning,
                            });
                        }
                        Err(ArithmeticError::InvalidAddress(a))
                            if self.execution_mode == ExecutionMode::Compat
                                && (dst_raw < 1_000_000 || is_unmapped_numeric_address(a)) =>
                        {
                            let diag_code = if is_unmapped_numeric_address(a) {
                                "UNMAPPED_NUMERIC_ADDRESS"
                            } else {
                                "DB_250_LITERAL_DST"
                            };
                            return Ok(DbCommandOutcome {
                                actor_write: None,
                                warning: warning.or_else(|| {
                                    Some((
                                        diag_code,
                                        format!(
                                            "250 read non-address destination {dst_raw}; skipped in compat mode"
                                        ),
                                    ))
                                }),
                            });
                        }
                        Err(err) => return Err(err.into()),
                    };
                    let old = self.read_number(dst, ctx)?;
                    let incoming_num = match read_val {
                        Some(DatabaseValue::Number(n)) => n,
                        Some(DatabaseValue::Text(s)) => WolfInteger::parse_native_integer(&s)?,
                        None => 0,
                    };
                    let updated = apply_numeric_db_operator(old, incoming_num, operator)?;
                    if let VarAddress::ActorProp { actor_slot, field } = dst {
                        return Ok(DbCommandOutcome {
                            actor_write: Some((actor_slot, field, updated)),
                            warning,
                        });
                    }
                    self.write_number(dst, updated, ctx)?;
                    Ok(DbCommandOutcome {
                        actor_write: None,
                        warning,
                    })
                }
            }
        }
    }

    pub(super) fn resolve_db_type_compat(
        &self,
        kind: DatabaseKind,
        sel: &DatabaseValue,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        self.resolve_db_type_selector_compat(kind, &DbSelector::from_value(sel), raw_arg, ctx)
    }

    fn resolve_db_type_selector_compat(
        &self,
        kind: DatabaseKind,
        sel: &DbSelector<'_>,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match sel {
            DbSelector::Number(n) => usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("negative 250 type selector {n}"),
            }),
            DbSelector::Text(name) => {
                match self.resolve_type_name_expanded(kind, name.as_ref(), ctx, 0) {
                    Ok(idx) => Ok(idx),
                    Err(err) if self.execution_mode == ExecutionMode::Compat => {
                        let fb = self.resolve_operand(raw_arg, ctx)?;
                        if let Ok(idx) = usize::try_from(fb)
                            && self.databases.table(kind, idx).is_ok()
                        {
                            Ok(idx)
                        } else {
                            Err(err)
                        }
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn read_250_source(
        &self,
        kind: DatabaseKind,
        selectors: &[DbSelector<'_>; 3],
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<(usize, DatabaseValue), WorldError> {
        let type_id =
            self.resolve_db_type_selector_compat(kind, &selectors[0], cmd.args[0], ctx)?;
        let val = match (&selectors[1], &selectors[2]) {
            (DbSelector::Number(-3), DbSelector::Number(-3)) => match &selectors[0] {
                DbSelector::Number(_) => {
                    let raw_name = self.databases.type_name(kind, type_id)?;
                    DatabaseValue::Text(self.expand_owned_if_needed(raw_name, ctx)?)
                }
                DbSelector::Text(_) => DatabaseValue::Number(
                    i32::try_from(type_id)
                        .map_err(|_| WorldError::DatabaseLimit("type index exceeds i32".into()))?,
                ),
            },
            (row_sel, DbSelector::Number(-3)) => {
                let row = self.resolve_db_row_selector_with_ctx(kind, type_id, row_sel, ctx)?;
                match row_sel {
                    DbSelector::Number(_) => {
                        // GamePro `A234C3 -> 947C80 -> 94FC50`: expand control/var refs in row name.
                        let raw_name = self.databases.row_name(kind, type_id, row)?;
                        DatabaseValue::Text(self.expand_owned_if_needed(raw_name, ctx)?)
                    }
                    DbSelector::Text(_) => {
                        DatabaseValue::Number(i32::try_from(row).map_err(|_| {
                            WorldError::DatabaseLimit("row index exceeds i32".into())
                        })?)
                    }
                }
            }
            (DbSelector::Number(-3), field_sel) => {
                let field =
                    self.resolve_db_field_selector_with_ctx(kind, type_id, field_sel, ctx)?;
                match field_sel {
                    DbSelector::Number(_) => {
                        let raw_name = self.databases.field_name(kind, type_id, field)?;
                        DatabaseValue::Text(self.expand_owned_if_needed(raw_name, ctx)?)
                    }
                    DbSelector::Text(_) => {
                        DatabaseValue::Number(i32::try_from(field).map_err(|_| {
                            WorldError::DatabaseLimit("field index exceeds i32".into())
                        })?)
                    }
                }
            }
            (DbSelector::Number(-1), _) => {
                DatabaseValue::Number(self.databases.row_count(kind, type_id)?)
            }
            (_, DbSelector::Number(-1)) => {
                DatabaseValue::Number(self.databases.field_count(kind, type_id)?)
            }
            (row_sel, field_sel) => {
                let row =
                    self.resolve_db_row_selector_compat(kind, type_id, row_sel, cmd.args[1], ctx)?;
                let field = self.resolve_db_field_selector_compat(
                    kind,
                    type_id,
                    field_sel,
                    cmd.args[2],
                    ctx,
                )?;
                match self.databases.read_value(DatabaseAddress {
                    kind,
                    type_id,
                    row,
                    field,
                })? {
                    DatabaseValue::Number(n) => DatabaseValue::Number(n),
                    // Native GamePro `0xa0f0c8` / `0xa0f391` / `0xa0f414` (`0x949060` / `94FC50`)
                    // and `wolf-rs` `native_values.rs:550`: `250` text cell reads expand variable
                    // tokens (`\udb[...]`, `\v[...]`, `\s[...]`, etc.) in the active event context.
                    DatabaseValue::Text(s) => {
                        DatabaseValue::Text(self.expand_owned_if_needed(s, ctx)?)
                    }
                }
            }
        };
        Ok((type_id, val))
    }

    fn expand_owned_if_needed(&self, text: String, ctx: VarContext) -> Result<String, WorldError> {
        if text.len() <= super::MAX_STRING_BYTES
            && !text
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, 1 | b'\r' | b'\\'))
        {
            return Ok(text);
        }
        self.expand_text(&text, ctx)
    }

    pub(super) fn resolve_db_row_compat(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        self.resolve_db_row_selector_compat(
            kind,
            type_id,
            &DbSelector::from_value(sel),
            raw_arg,
            ctx,
        )
    }

    fn resolve_db_row_selector_compat(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DbSelector<'_>,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match self.resolve_db_row_selector_with_ctx(kind, type_id, sel, ctx) {
            Ok(idx) => Ok(idx),
            Err(err)
                if self.execution_mode == ExecutionMode::Compat
                    && matches!(sel, DbSelector::Text(_)) =>
            {
                let fb = self.resolve_operand(raw_arg, ctx)?;
                if let Ok(idx) = usize::try_from(fb)
                    && let Ok(count) = self.databases.row_count(kind, type_id)
                    && (idx as i32) < count
                {
                    Ok(idx)
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn resolve_db_field_compat(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        self.resolve_db_field_selector_compat(
            kind,
            type_id,
            &DbSelector::from_value(sel),
            raw_arg,
            ctx,
        )
    }

    fn resolve_db_field_selector_compat(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DbSelector<'_>,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match self.resolve_db_field_selector_with_ctx(kind, type_id, sel, ctx) {
            Ok(idx) => Ok(idx),
            Err(err)
                if self.execution_mode == ExecutionMode::Compat
                    && matches!(sel, DbSelector::Text(_)) =>
            {
                let fb = self.resolve_operand(raw_arg, ctx)?;
                if let Ok(idx) = usize::try_from(fb)
                    && let Ok(count) = self.databases.field_count(kind, type_id)
                    && (idx as i32) < count
                {
                    Ok(idx)
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn resolve_type_name_expanded(
        &self,
        kind: DatabaseKind,
        name: &str,
        ctx: VarContext,
        depth: usize,
    ) -> Result<usize, WorldError> {
        match self.databases.resolve_type_name(kind, name) {
            Ok(idx) => Ok(idx),
            Err(err) => {
                if depth + 1 < MAX_EXPANSION_PASSES
                    && let Ok(tables) = self.databases.tables_in_bank(kind)
                {
                    let mut visiting = Vec::new();
                    for (idx, table) in tables.iter().enumerate() {
                        if table.name.contains('\\')
                            && let Ok(expanded) = self.expand_text_with_stack(
                                &table.name,
                                ctx,
                                &mut visiting,
                                depth + 1,
                            )
                            && expanded == name
                        {
                            return Ok(idx);
                        }
                    }
                }
                Err(err)
            }
        }
    }

    pub(super) fn resolve_row_name_expanded(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        name: &str,
        ctx: VarContext,
        depth: usize,
    ) -> Result<usize, WorldError> {
        match self.databases.resolve_row_name(kind, type_id, name) {
            Ok(idx) => Ok(idx),
            Err(err) => {
                if depth + 1 < MAX_EXPANSION_PASSES
                    && let Ok(count) = self.databases.row_count(kind, type_id)
                {
                    let mut visiting = Vec::new();
                    for idx in 0..(count.max(0) as usize) {
                        if let Ok(raw) = self.databases.row_name(kind, type_id, idx)
                            && raw.contains('\\')
                            && let Ok(expanded) =
                                self.expand_text_with_stack(&raw, ctx, &mut visiting, depth + 1)
                            && expanded == name
                        {
                            return Ok(idx);
                        }
                    }
                }
                Err(err)
            }
        }
    }

    pub(super) fn resolve_field_name_expanded(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        name: &str,
        ctx: VarContext,
        depth: usize,
    ) -> Result<usize, WorldError> {
        match self.databases.resolve_field_name(kind, type_id, name) {
            Ok(idx) => Ok(idx),
            Err(err) => {
                // Native WOLF (`がむしゃら勇者` etc.): `.project` field names may contain
                // dynamic `\udb[...]`/`\cdb[...]`/`\sdb[...]` references; expand them when
                // direct match fails so by-name `op=250` never silently falls back to field 0!
                if depth + 1 < MAX_EXPANSION_PASSES
                    && let Ok(table) = self.databases.table(kind, type_id)
                {
                    let mut visiting = Vec::new();
                    for (idx, raw) in table.field_names.iter().enumerate() {
                        if raw.contains('\\')
                            && let Ok(expanded) =
                                self.expand_text_with_stack(raw, ctx, &mut visiting, depth + 1)
                            && expanded == name
                        {
                            return Ok(idx);
                        }
                    }
                }
                Err(err)
            }
        }
    }

    fn resolve_db_row_selector_with_ctx(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DbSelector<'_>,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match sel {
            DbSelector::Number(n) => usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("negative 250 row selector {n}"),
            }),
            DbSelector::Text(name) => {
                self.resolve_row_name_expanded(kind, type_id, name.as_ref(), ctx, 0)
            }
        }
    }

    fn resolve_db_field_selector_with_ctx(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DbSelector<'_>,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match sel {
            DbSelector::Number(n) => usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("negative 250 field selector {n}"),
            }),
            DbSelector::Text(name) => {
                self.resolve_field_name_expanded(kind, type_id, name.as_ref(), ctx, 0)
            }
        }
    }
}
