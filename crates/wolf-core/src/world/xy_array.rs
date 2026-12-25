use super::database_mutate::{apply_db_operator, apply_numeric_db_operator};
use super::text_utils::{
    normalize_virtual_save_path, reject_protected_write_path, resolve_vfs_candidate,
};
use super::{
    DatabaseValue, DbCommandOutcome, MAX_STRING_BYTES, MAX_XY_ARRAY_CELLS, VarContext, WorldError,
    WorldState,
};
use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, DatabaseKind, VarAddress, WolfInteger,
    decode_numeric_address, decode_string_address,
};
use crate::host::{AssetHost, ExecutionMode, SaveStore};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use wolf_data::{RawCommand, WolfString};

/// Native WOLF `op=256` CSV column cap (`0x2710` in `GamePro.exe` `0xaa6897` / `0xa9dc8e`).
const MAX_XY_CSV_COLS: u32 = 10_000;
/// Maximum rows processed by a single `op=256` CSV export or `op=257` shift/sort.
const MAX_XY_CSV_ROWS: u32 = 100_000;
/// Native WOLF `op=256` CSV export header (UTF-8 BOM + `"Array Data,\r\n"`).
const XY_CSV_HEADER: &str = "\u{feff}Array Data,\r\n";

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
        if let Some(warn) = reject_reserved_s_key(255, &key) {
            return Ok(warn);
        }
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
                    Ok(DbCommandOutcome {
                        actor_write: None,
                        warning: Some((
                            "XY_255_INVALID_DST",
                            format!(
                                "255 XY read destination {dst_raw} has no active common-event context; ignored in compat mode"
                            ),
                        )),
                    })
                }
                Err(_) => {
                    let dst = match decode_numeric_address(dst_raw, ctx.common_event) {
                        Ok(addr) => addr,
                        Err(
                            err @ (ArithmeticError::MissingCommonContext(_)
                            | ArithmeticError::InvalidAddress(_)),
                        ) if self.execution_mode == ExecutionMode::Compat => {
                            return Ok(DbCommandOutcome {
                                actor_write: None,
                                warning: Some((
                                    "XY_255_INVALID_DST",
                                    format!(
                                        "255 XY read destination {dst_raw} invalid ({err}); ignored in compat mode"
                                    ),
                                )),
                            });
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

    /// Executes WOLF 3.5+ opcode `256` (XY Array CSV Import / Export; IDA `Game.exe 3.712`
    /// `0xa0ecc0` / `0xa9dbe0` / `0xaa66a0`, `GamePro.exe 3.735` `0xa3a450` / `0xafde30` / `0xb06480`).
    ///
    /// Wire args: `[key_sel, start_x, unused, flags, max_rows]`, `strings[0]` = CSV path,
    /// optional `strings[1]` = string XY key when `flags & 0x10000 != 0`.
    /// - `mode = (flags >> 12) & 0xF`: `0` = Import CSV (SaveStore -> VFS fallback), `1` = Export CSV
    ///   to SaveStore (`\xEF\xBB\xBFArray Data,\r\n` header + rectangular `max_y` grid with trailing `,`).
    /// - Native WOLF through v3.735 rejects XY array names ending with `"<S>"` across opcodes
    ///   `255`/`256`/`257` (string-typed XY arrays are reserved/disallowed).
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
        let mode = (flags >> 12) & 0xF;
        if mode > 1 {
            return Err(WorldError::InvalidCommand {
                opcode: 256,
                reason: format!("unsupported 256 mode {mode}"),
            });
        }
        let start_x = self.resolve_operand(cmd.args[1], ctx)?;
        if start_x < 0 {
            return Ok(xy_warn(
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
            return Ok(xy_warn(
                "XY_256_SKIPPED",
                format!("256 skipped non-positive max_rows={max_rows}"),
            ));
        }
        let key = self.resolve_xy_key(cmd, flags, ctx)?;
        if let Some(warn) = reject_reserved_s_key(256, &key) {
            return Ok(warn);
        }
        let raw_path = cmd.strings.first().map_or("", WolfString::as_str);
        let path = self.expand_text(raw_path, ctx)?;
        if path.trim().is_empty() {
            return Ok(xy_warn(
                "XY_256_SKIPPED",
                "256 skipped empty CSV path".into(),
            ));
        }
        let normalized = normalize_virtual_save_path(&path)?;

        if mode == 1 {
            return self.execute_xy_256_export(
                &key,
                start_x as u32,
                max_rows as u32,
                &normalized,
                save_store.as_deref_mut(),
            );
        }
        self.execute_xy_256_import(
            key,
            start_x as u32,
            max_rows as u32,
            &normalized,
            save_store.as_deref(),
            assets,
        )
    }

    fn execute_xy_256_export(
        &self,
        key: &XyKey,
        start_x: u32,
        max_rows: u32,
        normalized: &str,
        save_store: Option<&mut (dyn SaveStore + '_)>,
    ) -> Result<DbCommandOutcome, WorldError> {
        reject_protected_write_path(normalized)?;
        let Some(store) = save_store else {
            return Ok(xy_warn(
                "XY_256_NO_SAVE_STORE",
                format!("256 export to {normalized:?} skipped without SaveStore"),
            ));
        };
        let rows_opt = match key {
            XyKey::Str(k) => self.xy_arrays_str.get(k),
            XyKey::Num(k) => self.xy_arrays_num.get(k),
        };
        let x_len = rows_opt
            .and_then(|rows| {
                rows.iter()
                    .rev()
                    .find(|(_, row)| !row.is_empty())
                    .map(|(&x, _)| x.saturating_add(1))
            })
            .unwrap_or(0);
        let max_y = rows_opt
            .and_then(|rows| {
                rows.values()
                    .filter_map(|row| row.keys().next_back().map(|&y| y.saturating_add(1)))
                    .max()
            })
            .unwrap_or(0)
            .min(MAX_XY_CSV_COLS);
        let export_rows = max_rows
            .min(x_len.saturating_sub(start_x))
            .min(MAX_XY_CSV_ROWS);
        let cell_count = (export_rows as usize).saturating_mul(max_y as usize);
        if cell_count > MAX_XY_ARRAY_CELLS {
            return Err(WorldError::DatabaseLimit(format!(
                "XY array CSV export budget exceeded ({MAX_XY_ARRAY_CELLS} cells)"
            )));
        }

        let mut payload = String::with_capacity(
            XY_CSV_HEADER
                .len()
                .saturating_add(cell_count.saturating_mul(4).min(MAX_STRING_BYTES)),
        );
        payload.push_str(XY_CSV_HEADER);
        if let Some(rows) = rows_opt {
            for offset in 0..export_rows {
                let x = start_x.saturating_add(offset);
                let cols = rows.get(&x);
                for y in 0..max_y {
                    let val = cols.and_then(|c| c.get(&y)).copied().unwrap_or(0);
                    let _ = write!(payload, "{val},");
                    if payload.len() > MAX_STRING_BYTES {
                        return Err(WorldError::StringLimit {
                            limit: MAX_STRING_BYTES,
                        });
                    }
                }
                payload.push_str("\r\n");
                if payload.len() > MAX_STRING_BYTES {
                    return Err(WorldError::StringLimit {
                        limit: MAX_STRING_BYTES,
                    });
                }
            }
        }
        store.write_named(normalized, payload.as_bytes())?;
        Ok(DbCommandOutcome::default())
    }

    fn execute_xy_256_import(
        &mut self,
        key: XyKey,
        start_x: u32,
        max_rows: u32,
        normalized: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<DbCommandOutcome, WorldError> {
        let bytes = if let Some(store) = save_store
            && let Some(b) = store.read_named(normalized)?
        {
            Some(b)
        } else if let Some(host) = assets
            && let Some(cand) = resolve_vfs_candidate(host, normalized)
        {
            Some(host.read_bytes(&cand)?)
        } else {
            None
        };
        let Some(raw_bytes) = bytes else {
            return Ok(xy_warn(
                "XY_256_MISSING_CSV",
                format!("256 CSV import target {normalized:?} not found; skipped"),
            ));
        };
        let decode_enc = match self.text_encoding {
            wolf_data::TextEncoding::Auto | wolf_data::TextEncoding::Utf8 => {
                wolf_data::TextEncoding::Auto
            }
            explicit => explicit,
        };
        let (decoded, _) = wolf_data::decode_text_document(&raw_bytes, decode_enc);
        let text = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);

        let existing_total = self.total_xy_array_cells();
        let existing_rows = match &key {
            XyKey::Str(k) => self.xy_arrays_str.get(k),
            XyKey::Num(k) => self.xy_arrays_num.get(k),
        };
        let parsed_cells = parse_xy_csv_cells(
            text,
            start_x,
            max_rows,
            existing_rows,
            existing_total,
            MAX_XY_ARRAY_CELLS,
        )?;
        if parsed_cells.is_empty() {
            return Ok(DbCommandOutcome::default());
        }
        let target = match key {
            XyKey::Str(k) => self.xy_arrays_str.entry(k).or_default(),
            XyKey::Num(k) => self.xy_arrays_num.entry(k).or_default(),
        };
        for (x, y, val) in parsed_cells {
            target.entry(x).or_default().insert(y, val);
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

        let key = self.resolve_xy_key(cmd, flags, ctx)?;
        if let Some(warn) = reject_reserved_s_key(257, &key) {
            return Ok(warn);
        }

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

        let total_cells = self.total_xy_array_cells();
        let table = match key {
            XyKey::Str(k) => self.xy_arrays_str.entry(k).or_default(),
            XyKey::Num(k) => self.xy_arrays_num.entry(k).or_default(),
        };
        if y_axis {
            apply_xy_257_y_axis(
                table,
                arg1 as u32,
                arg2 as u32,
                mode,
                descending,
                arg4,
                total_cells,
            )?;
        } else {
            apply_xy_257_x_axis(
                table,
                arg1 as u32,
                arg2,
                mode,
                descending,
                arg4,
                total_cells,
            )?;
        }
        Ok(DbCommandOutcome::default())
    }
}

fn reject_reserved_s_key(opcode: u32, key: &XyKey) -> Option<DbCommandOutcome> {
    if let XyKey::Str(name) = key
        && name.ends_with("<S>")
    {
        return Some(xy_warn(
            "XY_RESERVED_SUFFIX_S",
            format!("opcode {opcode} rejected reserved XY array suffix \"<S>\" on {name:?}"),
        ));
    }
    None
}

/// Parses native WOLF `op=256` CSV text into `(x, y, value)` cell updates (`Game.exe 3.712`
/// `0xaa66a0`, `GamePro.exe 3.735` `0xb06480`):
/// - Unconditionally skips header line 0 (up to and including the first `'\n'`).
/// - Supports `,` and `\t` field delimiters, RFC4180 `"` quoting with `""` escape and embedded
///   delimiters/newlines, ignores `\r`, suppresses phantom column after trailing delimiter before
///   `\n`, caps columns at `MAX_XY_CSV_COLS` (`10_000`), and enforces `max_cells` incrementally.
fn parse_xy_csv_cells(
    text: &str,
    start_x: u32,
    max_rows: u32,
    existing_rows: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>,
    existing_total: usize,
    max_cells: usize,
) -> Result<Vec<(u32, u32, i32)>, WorldError> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CsvState {
        FieldStart,
        InQuotes,
        Unquoted,
        AfterQuote,
    }

    let Some(header_nl) = text.find('\n') else {
        return Ok(Vec::new());
    };
    let body = &text[header_nl + 1..];
    if body.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let mut new_cells = 0usize;
    let mut row_idx = 0u32;
    let mut cur_x = start_x;
    let mut col = 0u32;
    let mut state = CsvState::FieldStart;
    let mut buf = String::new();

    let existing_cell = |x: u32, y: u32| {
        existing_rows
            .and_then(|rows| rows.get(&x))
            .is_some_and(|row| row.contains_key(&y))
    };
    let mut commit_cell = |x: u32, y: u32, raw: &str| -> Result<(), WorldError> {
        if y >= MAX_XY_CSV_COLS {
            return Ok(());
        }
        if !existing_cell(x, y) {
            new_cells = new_cells.saturating_add(1);
            if existing_total.saturating_add(new_cells) > max_cells {
                return Err(WorldError::DatabaseLimit(format!(
                    "XY array cell budget exceeded ({max_cells} cells)"
                )));
            }
        }
        out.push((
            x,
            y,
            WolfInteger::parse_native_integer(raw.trim()).unwrap_or(0),
        ));
        Ok(())
    };

    let mut chars = body.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {}
            '"' => match state {
                CsvState::FieldStart => state = CsvState::InQuotes,
                CsvState::InQuotes => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        buf.push('"');
                    } else {
                        commit_cell(cur_x, col, &buf)?;
                        buf.clear();
                        state = CsvState::AfterQuote;
                    }
                }
                CsvState::Unquoted | CsvState::AfterQuote => {}
            },
            ',' | '\t' => match state {
                CsvState::FieldStart => {
                    commit_cell(cur_x, col, "")?;
                    col = col.saturating_add(1);
                }
                CsvState::InQuotes => buf.push(ch),
                CsvState::Unquoted => {
                    commit_cell(cur_x, col, &buf)?;
                    buf.clear();
                    col = col.saturating_add(1);
                    state = CsvState::FieldStart;
                }
                CsvState::AfterQuote => {
                    col = col.saturating_add(1);
                    state = CsvState::FieldStart;
                }
            },
            '\n' => match state {
                CsvState::InQuotes => buf.push_str("\r\n"),
                CsvState::FieldStart | CsvState::Unquoted | CsvState::AfterQuote => {
                    if state == CsvState::Unquoted {
                        commit_cell(cur_x, col, &buf)?;
                        buf.clear();
                    }
                    row_idx = row_idx.saturating_add(1);
                    if row_idx >= max_rows {
                        break;
                    }
                    let Some(next_x) = cur_x.checked_add(1) else {
                        break;
                    };
                    cur_x = next_x;
                    col = 0;
                    state = CsvState::FieldStart;
                }
            },
            other => match state {
                CsvState::FieldStart => {
                    buf.push(other);
                    state = CsvState::Unquoted;
                }
                CsvState::InQuotes | CsvState::Unquoted => buf.push(other),
                CsvState::AfterQuote => {}
            },
        }
    }

    if state == CsvState::Unquoted && row_idx < max_rows {
        commit_cell(cur_x, col, &buf)?;
    }
    Ok(out)
}

fn xy_cell_budget_err() -> WorldError {
    WorldError::DatabaseLimit(format!(
        "XY array cell budget exceeded ({MAX_XY_ARRAY_CELLS} cells)"
    ))
}

fn shift_indices_up<V>(map: &mut BTreeMap<u32, V>, start: u32, count: u32) {
    let old = std::mem::take(map);
    for (k, v) in old {
        map.insert(
            if k >= start {
                k.saturating_add(count)
            } else {
                k
            },
            v,
        );
    }
}

fn delete_indices_range<V>(map: &mut BTreeMap<u32, V>, start: u32, count: u32) {
    let cut_end = start.saturating_add(count);
    let old = std::mem::take(map);
    for (k, v) in old {
        if k < start {
            map.insert(k, v);
        } else if k >= cut_end {
            map.insert(k - count, v);
        }
    }
}

fn apply_xy_257_y_axis(
    table: &mut BTreeMap<u32, BTreeMap<u32, i32>>,
    x: u32,
    y_idx: u32,
    mode: u32,
    descending: bool,
    arg4: i32,
    total_cells: usize,
) -> Result<(), WorldError> {
    let Some(row) = table.get_mut(&x) else {
        return Ok(());
    };
    match mode {
        0 if arg4 > 0 => shift_indices_up(row, y_idx, (arg4 as u32).min(MAX_XY_CSV_ROWS)),
        1 if arg4 > 0 => {
            delete_indices_range(row, y_idx, arg4 as u32);
            if row.is_empty() {
                table.remove(&x);
            }
        }
        2 if arg4 >= 0 => {
            let src_val = row.get(&(arg4 as u32)).copied().unwrap_or(0);
            if !row.contains_key(&y_idx) && total_cells >= MAX_XY_ARRAY_CELLS {
                return Err(xy_cell_budget_err());
            }
            row.insert(y_idx, src_val);
        }
        3 if arg4 > 1 => {
            let count = (arg4 as u32).min(MAX_XY_CSV_ROWS);
            let existing = (0..count)
                .filter(|&o| row.contains_key(&y_idx.saturating_add(o)))
                .count();
            if total_cells.saturating_add((count as usize).saturating_sub(existing))
                > MAX_XY_ARRAY_CELLS
            {
                return Err(xy_cell_budget_err());
            }
            let mut vals: Vec<i32> = (0..count)
                .map(|o| row.get(&(y_idx.saturating_add(o))).copied().unwrap_or(0))
                .collect();
            vals.sort_by(|a, b| if descending { b.cmp(a) } else { a.cmp(b) });
            for (o, val) in vals.into_iter().enumerate() {
                row.insert(y_idx.saturating_add(o as u32), val);
            }
        }
        _ => {}
    }
    Ok(())
}

fn apply_xy_257_x_axis(
    table: &mut BTreeMap<u32, BTreeMap<u32, i32>>,
    x_idx: u32,
    arg2: i32,
    mode: u32,
    descending: bool,
    arg4: i32,
    total_cells: usize,
) -> Result<(), WorldError> {
    match mode {
        0 if arg4 > 0 => shift_indices_up(table, x_idx, (arg4 as u32).min(MAX_XY_CSV_ROWS)),
        1 if arg4 > 0 => delete_indices_range(table, x_idx, arg4 as u32),
        2 if arg4 >= 0 => {
            let src_row = table.get(&(arg4 as u32)).cloned().unwrap_or_default();
            let dst_len = table.get(&x_idx).map_or(0, BTreeMap::len);
            if total_cells.saturating_add(src_row.len().saturating_sub(dst_len))
                > MAX_XY_ARRAY_CELLS
            {
                return Err(xy_cell_budget_err());
            }
            if src_row.is_empty() {
                table.remove(&x_idx);
            } else {
                table.insert(x_idx, src_row);
            }
        }
        3 if arg4 > 1 && arg2 >= 0 => {
            let count = (arg4 as u32).min(MAX_XY_CSV_ROWS);
            let sort_y = arg2 as u32;
            let mut slice: Vec<(i32, BTreeMap<u32, i32>)> = (0..count)
                .map(|o| {
                    let r = table.remove(&(x_idx.saturating_add(o))).unwrap_or_default();
                    (r.get(&sort_y).copied().unwrap_or(0), r)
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
        _ => {}
    }
    Ok(())
}

fn xy_warn(code: &'static str, msg: String) -> DbCommandOutcome {
    DbCommandOutcome {
        warning: Some((code, msg)),
        ..DbCommandOutcome::default()
    }
}
