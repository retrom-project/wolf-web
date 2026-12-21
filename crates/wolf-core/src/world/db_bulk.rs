use super::database_mutate::{is_db_oob_error, parse_csv_records};
use super::text_utils::{normalize_virtual_save_path, reject_protected_write_path};
use super::{DatabaseValue, DbCommandOutcome, VarContext, WorldError, WorldState};
use crate::arithmetic::DatabaseKind;
use crate::host::{AssetHost, ExecutionMode, SaveStore};
use wolf_data::{RawCommand, WolfString};

impl WorldState {
    /// Executes WOLF opcode `251` (`ImportDatabase` — loads CSV rows from [`AssetHost`] into a
    /// User, Mutable, or System database table).
    ///
    /// Returns `Ok(true)` if the CSV file existed and was imported, or `Ok(false)` if the asset
    /// was absent or no [`AssetHost`] was attached (allowing non-fatal degradation).
    pub fn execute_import_database_251(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<bool, WorldError> {
        self.execute_database_csv_251(cmd, ctx, assets, None)
    }

    /// Executes WOLF opcode `251` (`CSV入出力`: Import when `flags & 0x1000 == 0`, Export to
    /// [`SaveStore`] when `flags & 0x1000 != 0`).
    ///
    /// Per WOLF RPG Editor's CSV specification, line 0 of every database CSV is the column-name
    /// header row and actual data rows start at line 1 (`records[1..]`). When `args[4]` is
    /// provided and resolves to a positive count, import/export is bounded to at most that many
    /// rows starting at `args[1]`.
    pub fn execute_database_csv_251(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        assets: Option<&mut (dyn AssetHost + '_)>,
        save_store: Option<&mut (dyn SaveStore + '_)>,
    ) -> Result<bool, WorldError> {
        if cmd.opcode != 251 || cmd.args.len() < 4 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("251 requires at least 4 args, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[3] as u32;
        let is_export = (flags & 0x1000) != 0;
        let kind = match flags & 0xF00 {
            0x000 => DatabaseKind::Mutable,
            0x100 => DatabaseKind::System,
            _ => DatabaseKind::User,
        };
        let type_id = if (flags & 0x10000) != 0 {
            let raw_name = cmd.strings.get(1).map_or("", WolfString::as_str);
            let name = self.expand_text(raw_name, ctx)?;
            self.resolve_type_name_expanded(kind, &name, ctx, 0)?
        } else {
            let n = self.resolve_operand(cmd.args[0], ctx)?;
            usize::try_from(n).map_err(|_| WorldError::InvalidCommand {
                opcode: 251,
                reason: format!("negative 251 type_id {n}"),
            })?
        };
        let start_row = self.resolve_operand(cmd.args[1], ctx)?.max(0) as usize;
        let row_limit = match cmd.args.get(4).copied() {
            Some(raw_count) => {
                let n = self.resolve_operand(raw_count, ctx)?;
                (n > 0).then_some(n as usize)
            }
            None => None,
        };
        let raw_path = cmd.strings.first().map_or("", WolfString::as_str);
        let path = self.expand_text(raw_path, ctx)?;
        let trimmed = path.trim().replace('\\', "/");

        if is_export {
            let Some(store) = save_store else {
                return Ok(false);
            };
            if self.databases.table(kind, type_id).is_err() {
                return Ok(false);
            }
            let normalized = normalize_virtual_save_path(&trimmed)?;
            reject_protected_write_path(&normalized)?;
            let csv = self
                .databases
                .export_csv_rows(kind, type_id, start_row, row_limit)?;
            store.write_named(&normalized, csv.as_bytes())?;
            return Ok(true);
        }

        if !is_export && kind == DatabaseKind::System {
            // Consistent SysDB read-only policy (#99): CSV import cannot mutate SystemDB.
            return Err(WorldError::ReadOnlyBank(kind));
        }

        // Import: check SaveStore first (for runtime-exported CSVs like `Save/CDB*.csv`),
        // then fall back to AssetHost (VFS, stripping optional leading `Data/`).
        let bytes = if let Some(store) = save_store
            && let Ok(normalized) = normalize_virtual_save_path(&trimmed)
            && let Some(saved_bytes) = store.read_named(&normalized)?
        {
            saved_bytes
        } else if let Some(host) = assets {
            let candidate = if host.exists(&trimmed) {
                trimmed
            } else if let Some(stripped) = trimmed
                .strip_prefix("Data/")
                .or_else(|| trimmed.strip_prefix("data/"))
                && host.exists(stripped)
            {
                stripped.to_owned()
            } else {
                return Ok(false);
            };
            host.read_bytes(&candidate)?
        } else {
            return Ok(false);
        };

        let (text, _) = wolf_data::decode_text_document(&bytes, wolf_data::TextEncoding::Auto);
        let records = parse_csv_records(&text);
        // Line 0 of every WOLF DB CSV is the column header row; data rows begin at index 1.
        let data_rows = records.get(1..).unwrap_or(&[]);
        let bounded = match row_limit {
            Some(limit) => &data_rows[..data_rows.len().min(limit)],
            None => data_rows,
        };
        if !bounded.is_empty() && self.databases.table(kind, type_id).is_ok() {
            self.databases
                .import_csv_rows(kind, type_id, start_row, bounded)?;
        }
        Ok(true)
    }

    /// Executes WOLF native opcode `252` (Mutable / Changeable Database Row Operations: Insert,
    /// Delete, Copy, Sort; IDA `GamePro.exe` `0xa10790..0xa11580`).
    ///
    /// Wire args: `[type_sel, dst_row_sel, sort_field_sel, flags, count_or_src_row]`.
    /// - `bank = (flags >> 8) & 0xF` (must be `0` = Mutable/CDB)
    /// - `mode = (flags >> 12) & 0xF`: `0` Insert, `1` Delete, `2` Copy (`args[4]` -> `args[1]`),
    ///   `3` Sort (`(flags >> 20) & 0xF`: `0` ascending, `1` descending)
    /// - Name flags: `0x10000` type (`strings[1]`), `0x20000` row (`strings[2]`), `0x40000` field (`strings[3]`)
    pub fn execute_database_row_op_252(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<DbCommandOutcome, WorldError> {
        if cmd.opcode != 252 || cmd.args.len() < 5 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("252 requires 5 args, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[3] as u32;
        let kind = match (flags >> 8) & 0xF {
            0 => DatabaseKind::Mutable,
            1 => DatabaseKind::System,
            2 => DatabaseKind::User,
            other => {
                return Err(WorldError::InvalidCommand {
                    opcode: 252,
                    reason: format!("unknown 252 database bank {other}"),
                });
            }
        };
        if kind != DatabaseKind::Mutable {
            return Err(WorldError::ReadOnlyBank(kind));
        }
        let mode = (flags >> 12) & 0xF;
        if mode > 3 {
            return Err(WorldError::InvalidCommand {
                opcode: 252,
                reason: format!("unsupported 252 row-op mode {mode}"),
            });
        }

        let mut selectors: [DatabaseValue; 3] = [
            DatabaseValue::Number(0),
            DatabaseValue::Number(0),
            DatabaseValue::Number(0),
        ];
        for (i, slot) in selectors.iter_mut().enumerate() {
            let by_name = (flags & (0x10000 << i)) != 0;
            *slot = if by_name {
                let raw_name = cmd
                    .strings
                    .get(i + 1)
                    .ok_or_else(|| WorldError::InvalidCommand {
                        opcode: 252,
                        reason: format!("missing 252 name selector string at index {}", i + 1),
                    })?
                    .as_str();
                DatabaseValue::Text(self.expand_text(raw_name, ctx)?)
            } else {
                DatabaseValue::Number(self.resolve_operand(cmd.args[i], ctx)?)
            };
        }
        let arg4_val = self.resolve_operand(cmd.args[4], ctx)?;

        let op_res = (|| -> Result<(), WorldError> {
            let type_id = self.resolve_db_type_compat(
                DatabaseKind::Mutable,
                &selectors[0],
                cmd.args[0],
                ctx,
            )?;
            let dst_row = match &selectors[1] {
                DatabaseValue::Number(n) => {
                    if *n < 0 {
                        return Ok(());
                    }
                    *n as usize
                }
                DatabaseValue::Text(_) => self.resolve_db_row_compat(
                    DatabaseKind::Mutable,
                    type_id,
                    &selectors[1],
                    cmd.args[1],
                    ctx,
                )?,
            };
            match mode {
                0 => {
                    if arg4_val > 0 {
                        self.databases
                            .insert_mutable_rows(type_id, dst_row, arg4_val as usize)?;
                    }
                    Ok(())
                }
                1 => {
                    if arg4_val > 0 {
                        self.databases
                            .delete_mutable_rows(type_id, dst_row, arg4_val as usize)?;
                    }
                    Ok(())
                }
                2 => {
                    let src_row = arg4_val.max(0) as usize;
                    self.databases.copy_mutable_row(type_id, dst_row, src_row)
                }
                3 => {
                    if arg4_val <= 1 {
                        return Ok(());
                    }
                    let sort_field = self.resolve_db_field_compat(
                        DatabaseKind::Mutable,
                        type_id,
                        &selectors[2],
                        cmd.args[2],
                        ctx,
                    )?;
                    let descending = ((flags >> 20) & 0xF) != 0;
                    self.databases.sort_mutable_rows(
                        type_id,
                        dst_row,
                        arg4_val as usize,
                        sort_field,
                        descending,
                    )
                }
                _ => unreachable!(),
            }
        })();

        match op_res {
            Ok(()) => Ok(DbCommandOutcome::default()),
            Err(err) if self.execution_mode == ExecutionMode::Compat && is_db_oob_error(&err) => {
                Ok(DbCommandOutcome {
                    actor_write: None,
                    warning: Some((
                        "DB_252_OOB_OP",
                        format!(
                            "252 OOB row op (mode={mode}, selectors={selectors:?}): {err}; skipped"
                        ),
                    )),
                })
            }
            Err(err) => Err(err),
        }
    }
}
