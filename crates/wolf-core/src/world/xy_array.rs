use super::database_mutate::{apply_db_operator, apply_numeric_db_operator};
use super::text_utils::{
    normalize_virtual_save_path, reject_protected_write_path, resolve_vfs_candidate,
};
use super::{
    DatabaseValue, DbCommandOutcome, MAX_XY_ARRAY_CELLS, VarContext, WorldError, WorldState,
};
use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, DatabaseKind, VarAddress, WolfInteger,
    decode_numeric_address, decode_string_address,
};
use crate::host::{AssetHost, ExecutionMode, SaveStore};
use std::collections::BTreeMap;
use wolf_data::{RawCommand, WolfString};

pub(super) enum XyGridTarget {
    Num(i32),
    Str(String),
}

enum XyKey {
    Num(i32),
    Str(String),
}

impl WorldState {
    pub(super) fn total_xy_array_cells(&self) -> usize {
        let num_cells: usize = self
            .xy_arrays_num
            .values()
            .flat_map(|rows| rows.values())
            .map(BTreeMap::len)
            .sum();
        let str_cells: usize = self
            .xy_arrays_str
            .values()
            .flat_map(|rows| rows.values())
            .map(BTreeMap::len)
            .sum();
        num_cells.saturating_add(str_cells)
    }

    /// Executes WOLF 3.x native opcode `255` (Dynamic 2D `XY配列` Read/Write/Clear/Size;
    /// IDA `GamePro.exe` `0xa11590..0xa12680`).
    ///
    /// Wire args: `[key_sel, x_sel, y_sel, flags, dst_or_src]`.
    /// - Integer-keyed (`xy_arrays_num`) and string-keyed (`xy_arrays_str`) arrays live in
    ///   separate namespaces.
    /// - `mode = flags & 0xF000`:
    ///   - `0x0000` Write/Clear (`x == -2` clears array, `y == -2` clears row `x`, else updates cell
    ///     `(x, y)` using operator `(flags >> 4) & 0xF` in `0..=7`)
    ///   - `0x1000` Read/Size (`x == -1` returns X length, `y == -1` returns max Y length across rows,
    ///     else reads cell `(x, y)` defaulting to `0`)
    pub fn execute_xy_array_255(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<DbCommandOutcome, WorldError> {
        if cmd.opcode != 255 || cmd.args.len() < 4 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("255 requires at least 4 args, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[3] as u32;
        let mode = flags & 0xF000;
        if !matches!(mode, 0x0000 | 0x1000) {
            return Err(WorldError::InvalidCommand {
                opcode: 255,
                reason: format!("unsupported 255 mode {mode:#x}"),
            });
        }
        let source_mode = flags & 0xF;
        if source_mode > 2 {
            return Err(WorldError::InvalidCommand {
                opcode: 255,
                reason: format!("unsupported 255 source mode {source_mode}"),
            });
        }
        let operator = ((flags >> 4) & 0xF) as u8;
        if operator > 7 {
            return Err(WorldError::InvalidCommand {
                opcode: 255,
                reason: format!("unsupported 255 operator {operator}"),
            });
        }

        let key = self.resolve_xy_key(cmd, flags, ctx)?;
        let raw_x = self.resolve_operand(cmd.args[1], ctx)?;
        let raw_y = self.resolve_operand(cmd.args[2], ctx)?;

        if mode == 0x0000 {
            self.execute_xy_255_write(cmd, ctx, key, raw_x, raw_y, source_mode, operator)
        } else {
            self.execute_xy_255_read(cmd, ctx, &key, raw_x, raw_y, source_mode, operator)
        }
    }

    fn resolve_xy_key(
        &self,
        cmd: &RawCommand,
        flags: u32,
        ctx: VarContext,
    ) -> Result<XyKey, WorldError> {
        if (flags & 0x10000) != 0 {
            let raw_name = cmd.strings.get(1).map_or("", WolfString::as_str);
            Ok(XyKey::Str(self.expand_text(raw_name, ctx)?))
        } else if decode_string_address(cmd.args[0], ctx.common_event).is_ok()
            || DatabaseAddress::decode(cmd.args[0]).is_some_and(|db| {
                matches!(self.databases.read_value(db), Ok(DatabaseValue::Text(_)))
            })
        {
            Ok(XyKey::Str(self.read_encoded_as_text(cmd.args[0], ctx)?))
        } else {
            Ok(XyKey::Num(self.resolve_operand(cmd.args[0], ctx)?))
        }
    }

    fn execute_xy_255_write(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        key: XyKey,
        raw_x: i32,
        raw_y: i32,
        source_mode: u32,
        operator: u8,
    ) -> Result<DbCommandOutcome, WorldError> {
        if raw_x == -2 {
            match key {
                XyKey::Num(k) => {
                    self.xy_arrays_num.remove(&k);
                }
                XyKey::Str(k) => {
                    self.xy_arrays_str.remove(&k);
                }
            }
            return Ok(DbCommandOutcome::default());
        }
        if raw_x < 0 {
            return Ok(DbCommandOutcome::default());
        }
        let x = raw_x as u32;
        if raw_y == -2 {
            match key {
                XyKey::Num(k) => {
                    if let Some(rows) = self.xy_arrays_num.get_mut(&k) {
                        rows.remove(&x);
                        if rows.is_empty() {
                            self.xy_arrays_num.remove(&k);
                        }
                    }
                }
                XyKey::Str(k) => {
                    if let Some(rows) = self.xy_arrays_str.get_mut(&k) {
                        rows.remove(&x);
                        if rows.is_empty() {
                            self.xy_arrays_str.remove(&k);
                        }
                    }
                }
            }
            return Ok(DbCommandOutcome::default());
        }
        if raw_y < 0 {
            return Ok(DbCommandOutcome::default());
        }
        let y = raw_y as u32;

        let incoming = match source_mode {
            0 => {
                let arg4 = *cmd.args.get(4).ok_or_else(|| WorldError::InvalidCommand {
                    opcode: 255,
                    reason: "255 direct write requires 5 args".into(),
                })?;
                match self.read_250_operand(arg4, ctx)? {
                    DatabaseValue::Number(n) => n,
                    DatabaseValue::Text(s) => WolfInteger::parse_native_integer(&s)?,
                }
            }
            1 => {
                let raw = *cmd.args.get(4).ok_or_else(|| WorldError::InvalidCommand {
                    opcode: 255,
                    reason: "255 indirect write requires 5 args".into(),
                })?;
                let ptr = self.resolve_operand(raw, ctx)?;
                match self.read_250_operand(ptr, ctx)? {
                    DatabaseValue::Number(n) => n,
                    DatabaseValue::Text(s) => WolfInteger::parse_native_integer(&s)?,
                }
            }
            2 => {
                let raw_text = cmd.strings.first().map_or("", WolfString::as_str);
                let expanded = self.expand_text(raw_text, ctx)?;
                WolfInteger::parse_native_integer(&expanded)?
            }
            _ => unreachable!(),
        };

        let existing = match &key {
            XyKey::Num(k) => self
                .xy_arrays_num
                .get(k)
                .and_then(|rows| rows.get(&x))
                .and_then(|row| row.get(&y))
                .copied(),
            XyKey::Str(k) => self
                .xy_arrays_str
                .get(k)
                .and_then(|rows| rows.get(&x))
                .and_then(|row| row.get(&y))
                .copied(),
        };
        if existing.is_none() && self.total_xy_array_cells() >= MAX_XY_ARRAY_CELLS {
            return Err(WorldError::DatabaseLimit(format!(
                "XY array cell budget exceeded ({MAX_XY_ARRAY_CELLS} cells)"
            )));
        }
        let updated = apply_numeric_db_operator(existing.unwrap_or(0), incoming, operator)?;
        match key {
            XyKey::Num(k) => {
                self.xy_arrays_num
                    .entry(k)
                    .or_default()
                    .entry(x)
                    .or_default()
                    .insert(y, updated);
            }
            XyKey::Str(k) => {
                self.xy_arrays_str
                    .entry(k)
                    .or_default()
                    .entry(x)
                    .or_default()
                    .insert(y, updated);
            }
        }
        Ok(DbCommandOutcome::default())
    }

    fn execute_xy_255_read(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        key: &XyKey,
        raw_x: i32,
        raw_y: i32,
        source_mode: u32,
        operator: u8,
    ) -> Result<DbCommandOutcome, WorldError> {
        let arg4 = *cmd.args.get(4).ok_or_else(|| WorldError::InvalidCommand {
            opcode: 255,
            reason: "255 read mode requires 5 args".into(),
        })?;
        let dst_raw = if source_mode == 1 {
            self.resolve_operand(arg4, ctx)?
        } else {
            arg4
        };
        let rows_opt = match key {
            XyKey::Num(k) => self.xy_arrays_num.get(k),
            XyKey::Str(k) => self.xy_arrays_str.get(k),
        };
        let read_num = if raw_x == -1 {
            rows_opt
                .and_then(|rows| {
                    rows.keys()
                        .next_back()
                        .map(|&k| k.saturating_add(1).min(i32::MAX as u32) as i32)
                })
                .unwrap_or(0)
        } else if raw_y == -1 {
            rows_opt
                .and_then(|rows| {
                    rows.values()
                        .filter_map(|r| {
                            r.keys()
                                .next_back()
                                .map(|&k| k.saturating_add(1).min(i32::MAX as u32) as i32)
                        })
                        .max()
                })
                .unwrap_or(0)
        } else if raw_x < 0 || raw_y < 0 {
            0
        } else {
            rows_opt
                .and_then(|rows| rows.get(&(raw_x as u32)))
                .and_then(|row| row.get(&(raw_y as u32)))
                .copied()
                .unwrap_or(0)
        };

        if let Some(db_dst) = DatabaseAddress::decode(dst_raw) {
            let current = self.databases.value_before_mutable_write(db_dst)?;
            let incoming = match &current {
                DatabaseValue::Text(_) => DatabaseValue::Text(read_num.to_string()),
                DatabaseValue::Number(_) => DatabaseValue::Number(read_num),
            };
            let updated = apply_db_operator(
                current,
                incoming,
                operator,
                db_dst,
                self.db_250_type_coercion,
            )?;
            self.databases.write_mutable(db_dst, updated)?;
            Ok(DbCommandOutcome::default())
        } else {
            match decode_string_address(dst_raw, ctx.common_event) {
                Ok(str_addr) => {
                    let old = self.read_string(str_addr)?;
                    let updated = apply_db_operator(
                        DatabaseValue::Text(old),
                        DatabaseValue::Text(read_num.to_string()),
                        operator,
                        DatabaseAddress {
                            kind: DatabaseKind::Mutable,
                            type_id: 0,
                            row: 0,
                            field: 0,
                        },
                        self.db_250_type_coercion,
                    )?;
                    let DatabaseValue::Text(text) = updated else {
                        unreachable!()
                    };
                    self.write_string_with_ctx(str_addr, text, ctx)?;
                    Ok(DbCommandOutcome::default())
                }
                Err(ArithmeticError::MissingCommonContext(_))
                    if self.execution_mode == ExecutionMode::Compat =>
                {
                    Ok(DbCommandOutcome::default())
                }
                Err(_) => {
                    let dst = match decode_numeric_address(dst_raw, ctx.common_event) {
                        Ok(addr) => addr,
                        Err(
                            ArithmeticError::MissingCommonContext(_)
                            | ArithmeticError::InvalidAddress(_),
                        ) if self.execution_mode == ExecutionMode::Compat => {
                            return Ok(DbCommandOutcome::default());
                        }
                        Err(err) => return Err(err.into()),
                    };
                    let old = self.read_number(dst, ctx)?;
                    let updated = apply_numeric_db_operator(old, read_num, operator)?;
                    if let VarAddress::ActorProp { actor_slot, field } = dst {
                        return Ok(DbCommandOutcome {
                            actor_write: Some((actor_slot, field, updated)),
                            warning: None,
                        });
                    }
                    self.write_number(dst, updated, ctx)?;
                    Ok(DbCommandOutcome::default())
                }
            }
        }
    }

    /// Executes WOLF 3.5+ opcode `256` (XY Array CSV Import / Export; IDA `kalwud_372` `sub_A0ECC0`).
    pub fn execute_xy_array_csv_256(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        mut save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<DbCommandOutcome, WorldError> {
        if cmd.opcode != 256 || cmd.args.len() < 4 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("256 requires at least 4 args, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[3] as u32;
        let is_export = (flags & 0xF000) != 0;
        let start_x = self.resolve_operand(cmd.args[1], ctx)?;
        if start_x < 0 {
            return Ok(xy_256_warn(
                "XY_256_SKIPPED",
                format!("256 skipped negative start_x={start_x}"),
            ));
        }
        let max_rows = cmd
            .args
            .get(4)
            .map(|&a| self.resolve_operand(a, ctx))
            .transpose()?
            .unwrap_or(0);
        if max_rows <= 0 {
            return Ok(xy_256_warn(
                "XY_256_SKIPPED",
                format!("256 skipped non-positive max_rows={max_rows}"),
            ));
        }
        let key_str_opt = if (flags & 0x10000) != 0 {
            let raw_name = cmd.strings.get(1).map_or("", WolfString::as_str);
            Some(self.expand_text(raw_name, ctx)?)
        } else if decode_string_address(cmd.args[0], ctx.common_event).is_ok()
            || DatabaseAddress::decode(cmd.args[0]).is_some_and(|db| {
                matches!(self.databases.read_value(db), Ok(DatabaseValue::Text(_)))
            })
        {
            Some(self.read_encoded_as_text(cmd.args[0], ctx)?)
        } else {
            None
        };
        if key_str_opt.as_deref().is_some_and(|k| k.ends_with("<S>")) {
            return Ok(xy_256_warn(
                "XY_256_UNSUPPORTED_STRING_XY",
                format!(
                    "256 string XY array CSV {:?} not supported; skipped",
                    key_str_opt.as_deref().unwrap_or("")
                ),
            ));
        }
        let key_num = if key_str_opt.is_none() {
            self.resolve_operand(cmd.args[0], ctx)?
        } else {
            0
        };
        let raw_path = cmd.strings.first().map_or("", WolfString::as_str);
        let path = self.expand_text(raw_path, ctx)?;
        if path.trim().is_empty() {
            return Ok(xy_256_warn(
                "XY_256_SKIPPED",
                "256 skipped empty CSV path".into(),
            ));
        }
        let normalized = normalize_virtual_save_path(&path)?;

        if is_export {
            reject_protected_write_path(&normalized)?;
            let rows_opt = match &key_str_opt {
                Some(k) => self.xy_arrays_str.get(k),
                None => self.xy_arrays_num.get(&key_num),
            };
            let mut lines = Vec::new();
            let start = start_x as u32;
            let count = (max_rows as u32).min(100_000);
            if let Some(rows) = rows_opt {
                for offset in 0..count {
                    let x = start.saturating_add(offset);
                    if let Some(cols) = rows.get(&x) {
                        let max_y = cols.keys().next_back().copied().unwrap_or(0);
                        let mut cells = Vec::with_capacity((max_y + 1) as usize);
                        for y in 0..=max_y {
                            cells.push(cols.get(&y).copied().unwrap_or(0).to_string());
                        }
                        lines.push(cells.join(","));
                    } else {
                        lines.push(String::new());
                    }
                }
            }
            let payload = lines.join("\r\n");
            let Some(store) = save_store.as_deref_mut() else {
                return Ok(xy_256_warn(
                    "XY_256_NO_SAVE_STORE",
                    format!("256 export to {normalized:?} skipped without SaveStore"),
                ));
            };
            store.write_named(&normalized, payload.as_bytes())?;
            return Ok(DbCommandOutcome::default());
        }

        // Import CSV into XY array starting at `start_x`.
        let bytes = if let Some(store) = save_store.as_deref()
            && let Some(b) = store.read_named(&normalized)?
        {
            Some(b)
        } else if let Some(host) = assets
            && let Some(cand) = resolve_vfs_candidate(host, &normalized)
        {
            Some(host.read_bytes(&cand)?)
        } else {
            None
        };
        let Some(raw_bytes) = bytes else {
            return Ok(xy_256_warn(
                "XY_256_MISSING_CSV",
                format!("256 CSV import target {normalized:?} not found; skipped"),
            ));
        };
        let decoded = wolf_data::decode_text_document(&raw_bytes, wolf_data::TextEncoding::Auto).0;
        let text = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
        let mut parsed_rows: Vec<(u32, BTreeMap<u32, i32>)> = Vec::new();
        let mut added_cells = 0usize;
        for (idx, raw_line) in text.lines().take(max_rows as usize).enumerate() {
            let line = raw_line.trim_end_matches('\r');
            let mut row_map = BTreeMap::new();
            for (y, cell) in line.split(',').enumerate() {
                let val = WolfInteger::parse_native_integer(cell.trim()).unwrap_or(0);
                row_map.insert(y as u32, val);
                added_cells += 1;
            }
            parsed_rows.push(((start_x as u32).saturating_add(idx as u32), row_map));
        }
        if self.total_xy_array_cells().saturating_add(added_cells) > MAX_XY_ARRAY_CELLS {
            return Err(WorldError::DatabaseLimit(format!(
                "XY array cell budget exceeded ({MAX_XY_ARRAY_CELLS} cells)"
            )));
        }
        let target = match key_str_opt {
            Some(k) => self.xy_arrays_str.entry(k).or_default(),
            None => self.xy_arrays_num.entry(key_num).or_default(),
        };
        for (x, row_map) in parsed_rows {
            target.insert(x, row_map);
        }
        Ok(DbCommandOutcome::default())
    }

    /// Executes WOLF 3.5+ opcode `257` (XY Array Row/Column Insert, Delete, Copy, Sort;
    /// IDA `kalwud_372` `loc_A0F5A0` / `jpt_A0FBB1`, #42).
    ///
    /// Wire args: `[key_sel, primary_idx, secondary_idx_or_sort_col, flags, count_or_src]`.
    /// - `flags & 0x10000`: string key from `strings[1]` (expanded; trailing `"<S>"` rejected).
    /// - `mode = (flags >> 12) & 0xF`: `0` Insert, `1` Delete, `2` Copy (`src` -> `dst`),
    ///   `3` Sort (`descending = ((flags >> 20) & 0xF) != 0`).
    /// - `axis = (flags >> 24) & 0xF`: `0` = X-axis (whole rows), non-zero = Y-axis (cells within row X).
    pub fn execute_xy_array_row_op_257(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<DbCommandOutcome, WorldError> {
        if cmd.opcode != 257 || cmd.args.len() < 4 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("257 requires at least 4 args, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[3] as u32;
        let mode = (flags >> 12) & 0xF;
        if mode > 3 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("unsupported 257 mode {mode}"),
            });
        }
        let y_axis = (flags & 0x0F00_0000) != 0;
        let descending = ((flags >> 20) & 0xF) != 0;

        let key_str_opt = if (flags & 0x10000) != 0 {
            let raw_name = cmd.strings.get(1).map_or("", WolfString::as_str);
            Some(self.expand_text(raw_name, ctx)?)
        } else if decode_string_address(cmd.args[0], ctx.common_event).is_ok()
            || DatabaseAddress::decode(cmd.args[0]).is_some_and(|db| {
                matches!(self.databases.read_value(db), Ok(DatabaseValue::Text(_)))
            })
        {
            Some(self.read_encoded_as_text(cmd.args[0], ctx)?)
        } else {
            None
        };
        if key_str_opt.as_deref().is_some_and(|k| k.ends_with("<S>")) {
            return Ok(DbCommandOutcome::default());
        }
        let key_num = if key_str_opt.is_none() {
            self.resolve_operand(cmd.args[0], ctx)?
        } else {
            0
        };

        let arg1 = self.resolve_operand(cmd.args[1], ctx)?;
        let arg2 = self.resolve_operand(cmd.args[2], ctx)?;
        let arg4 = cmd
            .args
            .get(4)
            .map(|&a| self.resolve_operand(a, ctx))
            .transpose()?
            .unwrap_or(0);

        if arg1 < 0 || (y_axis && arg2 < 0) {
            return Ok(DbCommandOutcome::default());
        }

        let table = match key_str_opt {
            Some(k) => self.xy_arrays_str.entry(k).or_default(),
            None => self.xy_arrays_num.entry(key_num).or_default(),
        };
        if y_axis {
            apply_xy_257_y_axis(table, arg1 as u32, arg2 as u32, mode, descending, arg4);
        } else {
            apply_xy_257_x_axis(table, arg1 as u32, arg2, mode, descending, arg4);
        }
        Ok(DbCommandOutcome::default())
    }
}

fn apply_xy_257_y_axis(
    table: &mut BTreeMap<u32, BTreeMap<u32, i32>>,
    x: u32,
    y_idx: u32,
    mode: u32,
    descending: bool,
    arg4: i32,
) {
    let Some(row) = table.get_mut(&x) else {
        return;
    };
    match mode {
        // Insert `count` zeroed cells at `y_idx`, shifting `y >= y_idx` up by `count`.
        0 => {
            if arg4 <= 0 {
                return;
            }
            let count = (arg4 as u32).min(100_000);
            let old = std::mem::take(row);
            for (k, v) in old {
                let new_k = if k >= y_idx {
                    k.saturating_add(count)
                } else {
                    k
                };
                row.insert(new_k, v);
            }
        }
        // Delete `count` cells starting at `y_idx`, shifting `y >= y_idx + count` down.
        1 => {
            if arg4 <= 0 {
                return;
            }
            let count = arg4 as u32;
            let cut_end = y_idx.saturating_add(count);
            let old = std::mem::take(row);
            for (k, v) in old {
                if k < y_idx {
                    row.insert(k, v);
                } else if k >= cut_end {
                    row.insert(k - count, v);
                }
            }
        }
        // Copy cell `src = arg4` to `dst = y_idx`.
        2 => {
            if arg4 >= 0 {
                let src_val = row.get(&(arg4 as u32)).copied().unwrap_or(0);
                row.insert(y_idx, src_val);
            }
        }
        // Sort cells `[y_idx .. y_idx + count]` numerically.
        3 => {
            if arg4 <= 1 {
                return;
            }
            let count = (arg4 as u32).min(100_000);
            let mut vals: Vec<i32> = (0..count)
                .map(|o| row.get(&(y_idx.saturating_add(o))).copied().unwrap_or(0))
                .collect();
            vals.sort_by(|a, b| if descending { b.cmp(a) } else { a.cmp(b) });
            for (o, val) in vals.into_iter().enumerate() {
                row.insert(y_idx.saturating_add(o as u32), val);
            }
        }
        _ => unreachable!(),
    }
}

fn apply_xy_257_x_axis(
    table: &mut BTreeMap<u32, BTreeMap<u32, i32>>,
    x_idx: u32,
    arg2: i32,
    mode: u32,
    descending: bool,
    arg4: i32,
) {
    match mode {
        // Insert `count` empty rows at `x_idx`, shifting `x >= x_idx` up by `count`.
        0 => {
            if arg4 <= 0 {
                return;
            }
            let count = (arg4 as u32).min(100_000);
            let old = std::mem::take(table);
            for (k, v) in old {
                let new_k = if k >= x_idx {
                    k.saturating_add(count)
                } else {
                    k
                };
                table.insert(new_k, v);
            }
        }
        // Delete `count` rows starting at `x_idx`, shifting `x >= x_idx + count` down.
        1 => {
            if arg4 <= 0 {
                return;
            }
            let count = arg4 as u32;
            let cut_end = x_idx.saturating_add(count);
            let old = std::mem::take(table);
            for (k, v) in old {
                if k < x_idx {
                    table.insert(k, v);
                } else if k >= cut_end {
                    table.insert(k - count, v);
                }
            }
        }
        // Copy row `src = arg4` to `dst = x_idx`.
        2 => {
            if arg4 >= 0 {
                let src_row = table.get(&(arg4 as u32)).cloned().unwrap_or_default();
                if src_row.is_empty() {
                    table.remove(&x_idx);
                } else {
                    table.insert(x_idx, src_row);
                }
            }
        }
        // Sort rows `[x_idx .. x_idx + count]` by Y column `sort_col = arg2`.
        3 => {
            if arg4 <= 1 || arg2 < 0 {
                return;
            }
            let count = (arg4 as u32).min(100_000);
            let sort_y = arg2 as u32;
            let mut slice: Vec<(i32, BTreeMap<u32, i32>)> = (0..count)
                .map(|o| {
                    let r = table.remove(&(x_idx.saturating_add(o))).unwrap_or_default();
                    let key_val = r.get(&sort_y).copied().unwrap_or(0);
                    (key_val, r)
                })
                .collect();
            slice.sort_by(|a, b| {
                if descending {
                    b.0.cmp(&a.0)
                } else {
                    a.0.cmp(&b.0)
                }
            });
            for (o, (_, r)) in slice.into_iter().enumerate() {
                if !r.is_empty() {
                    table.insert(x_idx.saturating_add(o as u32), r);
                }
            }
        }
        _ => unreachable!(),
    }
}

fn xy_256_warn(code: &'static str, msg: String) -> DbCommandOutcome {
    DbCommandOutcome {
        warning: Some((code, msg)),
        ..DbCommandOutcome::default()
    }
}
