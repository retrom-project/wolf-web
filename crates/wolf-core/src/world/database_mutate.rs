use super::database::DatabaseBank;
use super::database_table::{FieldDescriptor, TableRow};
use super::vars::check_string_limit;
use super::{DatabaseValue, MAX_MUTABLE_CELLS, MAX_MUTABLE_ROWS, MAX_STRING_BYTES, WorldError};
use crate::arithmetic::{ArithmeticError, DatabaseAddress, DatabaseKind, WolfInteger};

impl DatabaseBank {
    /// Writes a cell inside Mutable, User, or System databases in memory (`GamePro.exe 3.735`
    /// `0x9eee1f` / `0x9f01d4` / `0xa350cf`), auto-growing missing rows initialized with project
    /// defaults and marking non-Mutable tables dirty in `dirty_static_tables`.
    pub fn write_mutable(
        &mut self,
        addr: DatabaseAddress,
        value: DatabaseValue,
    ) -> Result<(), WorldError> {
        self.write_cell_unchecked_bank(addr, value)
    }

    pub(super) fn write_cell_unchecked_bank(
        &mut self,
        addr: DatabaseAddress,
        value: DatabaseValue,
    ) -> Result<(), WorldError> {
        if let DatabaseValue::Text(ref s) = value {
            check_string_limit(s)?;
        }
        let table = self.table_mut(addr.kind, addr.type_id)?;
        let desc = *table
            .fields
            .get(addr.field)
            .ok_or(WorldError::InvalidField {
                kind: addr.kind,
                type_id: addr.type_id,
                field: addr.field,
            })?;
        if addr.row >= MAX_MUTABLE_ROWS
            || (addr.row + 1)
                .checked_mul(table.fields.len().max(1))
                .is_none_or(|cells| cells > MAX_MUTABLE_CELLS)
        {
            return Err(WorldError::DatabaseLimit(format!(
                "mutable database row {} exceeds allocation budget",
                addr.row
            )));
        }
        if addr.row >= table.rows.len() {
            let old_len = table.rows.len();
            let default_row = table.default_row();
            table.rows.resize(addr.row + 1, default_row);
            table.on_rows_appended(old_len);
        }
        let mut first_str_update: Option<(usize, String, String)> = None;
        {
            let row = &mut table.rows[addr.row];
            match (desc, value) {
                (FieldDescriptor::Integer(slot), DatabaseValue::Number(n)) => {
                    if slot >= row.integers.len() {
                        row.integers.resize(slot + 1, 0);
                    }
                    row.integers[slot] = n;
                }
                (FieldDescriptor::String(slot), DatabaseValue::Text(s)) => {
                    let track = table.first_str_slot == Some(slot);
                    if slot >= row.strings.len() {
                        row.strings.resize(slot + 1, String::new());
                    }
                    if track {
                        let old_val = std::mem::replace(&mut row.strings[slot], s);
                        let new_val = row.strings[slot].clone();
                        first_str_update = Some((slot, old_val, new_val));
                    } else {
                        row.strings[slot] = s;
                    }
                }
                (FieldDescriptor::Unused, _) => {
                    return Err(WorldError::InvalidField {
                        kind: addr.kind,
                        type_id: addr.type_id,
                        field: addr.field,
                    });
                }
                _ => return Err(WorldError::DatabaseTypeMismatch(addr)),
            }
        }
        if let Some((slot, old_val, new_val)) = first_str_update {
            table.update_first_str_cell(addr.row, slot, &old_val, &new_val);
        }
        if addr.kind != DatabaseKind::Mutable {
            self.dirty_static_tables.insert((addr.kind, addr.type_id));
        }
        Ok(())
    }

    pub(crate) fn value_before_mutable_write(
        &self,
        addr: DatabaseAddress,
    ) -> Result<DatabaseValue, WorldError> {
        self.value_before_write_any_bank(addr)
    }

    pub(super) fn value_before_write_any_bank(
        &self,
        addr: DatabaseAddress,
    ) -> Result<DatabaseValue, WorldError> {
        let table = self.table(addr.kind, addr.type_id)?;
        let desc = *table
            .fields
            .get(addr.field)
            .ok_or(WorldError::InvalidField {
                kind: addr.kind,
                type_id: addr.type_id,
                field: addr.field,
            })?;
        if addr.row < table.rows.len() {
            return table.get_cell(addr.kind, addr.type_id, addr.row, addr.field);
        }
        match desc {
            FieldDescriptor::Integer(_) => Ok(DatabaseValue::Number(
                table.field_defaults.get(addr.field).copied().unwrap_or(0),
            )),
            FieldDescriptor::String(_) => Ok(DatabaseValue::Text(String::new())),
            FieldDescriptor::Unused => Err(WorldError::InvalidField {
                kind: addr.kind,
                type_id: addr.type_id,
                field: addr.field,
            }),
        }
    }

    /// Resets a Changeable/Mutable database type (when `row` is `None`) or single row (`Some(row)`)
    /// to project defaults (or initial snapshot when no `.project` is loaded).
    pub fn reset_mutable(&mut self, type_id: usize, row: Option<usize>) -> Result<(), WorldError> {
        self.reset_table(DatabaseKind::Mutable, type_id, row)
    }

    /// Resets a Mutable, User, or System database type/row to project defaults (Mutable) or
    /// initial `.dat` snapshot (User/System; `GamePro.exe` `0xa350cf`).
    pub fn reset_table(
        &mut self,
        kind: DatabaseKind,
        type_id: usize,
        row: Option<usize>,
    ) -> Result<(), WorldError> {
        let table = self.table_mut(kind, type_id)?;
        let default_row = table.default_row();
        if let Some(row_idx) = row {
            let Some(slot) = table.rows.get_mut(row_idx) else {
                if kind == DatabaseKind::Mutable {
                    return Ok(());
                }
                return Err(WorldError::MissingCell(DatabaseAddress {
                    kind,
                    type_id,
                    row: row_idx,
                    field: 0,
                }));
            };
            // Native WOLF CDB/UDB reset asymmetry (#93):
            // - UDB (`DatabaseKind::User`) restores `.dat` row initial values (`initial_rows`).
            // - CDB (`DatabaseKind::Mutable`) resets to `.project` field initial values when present.
            if kind == DatabaseKind::Mutable && table.has_project {
                *slot = default_row;
            } else if let Some(orig) = table.initial_rows.get(row_idx) {
                *slot = orig.clone();
            } else {
                *slot = default_row;
            }
        } else if kind == DatabaseKind::Mutable && table.has_project {
            // Use initial `.dat` row count so stale `.project` row_names cannot truncate the table (#93).
            let count = table.initial_rows.len();
            if count > MAX_MUTABLE_ROWS
                || count
                    .checked_mul(table.fields.len().max(1))
                    .is_none_or(|c| c > MAX_MUTABLE_CELLS)
            {
                return Err(WorldError::DatabaseLimit(
                    "database reset allocation limit".into(),
                ));
            }
            table.rows = vec![default_row; count];
        } else {
            table.rows = table.initial_rows.clone();
        }
        table.rebuild_row_indexes();
        if kind != DatabaseKind::Mutable {
            self.dirty_static_tables.insert((kind, type_id));
        }
        Ok(())
    }

    /// Imports CSV records into `kind`/`type_id` starting at `start_row` (WOLF opcode `251`).
    ///
    /// Supports User, Mutable, and System databases for localized dialogue/table CSV imports,
    /// enforcing row & cell budgets.
    pub fn import_csv_rows(
        &mut self,
        kind: DatabaseKind,
        type_id: usize,
        start_row: usize,
        records: &[Vec<String>],
    ) -> Result<usize, WorldError> {
        let table = self.table_mut(kind, type_id)?;
        let field_count = table.fields.len();
        let mut written = 0usize;
        for (offset, cols) in records.iter().enumerate() {
            let row_idx = start_row.saturating_add(offset);
            if row_idx >= MAX_MUTABLE_ROWS
                || (row_idx + 1)
                    .checked_mul(field_count.max(1))
                    .is_none_or(|cells| cells > MAX_MUTABLE_CELLS)
            {
                break;
            }
            if row_idx >= table.rows.len() {
                let default_row = table.default_row();
                table.rows.resize(row_idx + 1, default_row);
            }
            // WOLF CSV rows always start field 0 at column 0; an extra trailing column at
            // `cols[field_count]` holds the optional row name (or `<<!--DATANAME--!>>` sentinel).
            let row = &mut table.rows[row_idx];
            if let Some(trailing) = cols.get(field_count)
                && !trailing.is_empty()
                && trailing != "<<!--DATANAME--!>>"
                && row_idx < table.row_names.len()
            {
                table.row_names[row_idx].clone_from(trailing);
            }
            for (field_idx, desc) in table.fields.iter().copied().enumerate() {
                let Some(cell_text) = cols.get(field_idx) else {
                    break;
                };
                match desc {
                    FieldDescriptor::Integer(slot) => {
                        if let Ok(n) = WolfInteger::parse_native_integer(cell_text) {
                            if slot >= row.integers.len() {
                                row.integers.resize(slot + 1, 0);
                            }
                            row.integers[slot] = n;
                        }
                    }
                    FieldDescriptor::String(slot) => {
                        if cell_text.len() <= MAX_STRING_BYTES {
                            if slot >= row.strings.len() {
                                row.strings.resize(slot + 1, String::new());
                            }
                            row.strings[slot].clone_from(cell_text);
                        }
                    }
                    FieldDescriptor::Unused => {}
                }
            }
            written += 1;
        }
        if written > 0 {
            table.rebuild_row_indexes();
        }
        if written > 0 && kind != DatabaseKind::Mutable {
            self.dirty_static_tables.insert((kind, type_id));
        }
        Ok(written)
    }

    /// Exports rows `start_row..` (bounded by optional `row_count`) from `kind`/`type_id` as a
    /// WOLF-compatible RFC-4180 CSV document with a leading column-name header row (`251` `0x1000`).
    pub fn export_csv_rows(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        start_row: usize,
        row_count: Option<usize>,
    ) -> Result<String, WorldError> {
        let table = self.table(kind, type_id)?;
        let mut out = String::new();
        // Line 0: WOLF CSV column header row
        for (idx, desc) in table.fields.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let header = table
                .field_names
                .get(idx)
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(match desc {
                    FieldDescriptor::Integer(_) => "Int",
                    FieldDescriptor::String(_) => "Str",
                    FieldDescriptor::Unused => "",
                });
            csv_push_escaped(&mut out, header);
        }
        out.push('\n');

        let end_row = match row_count {
            Some(limit) if limit > 0 => start_row.saturating_add(limit).min(table.rows.len()),
            _ => table.rows.len(),
        };
        if start_row < end_row {
            for row in &table.rows[start_row..end_row] {
                for (idx, desc) in table.fields.iter().copied().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    match desc {
                        FieldDescriptor::Integer(slot) => {
                            let v = row.integers.get(slot).copied().unwrap_or(0);
                            out.push_str(&v.to_string());
                        }
                        FieldDescriptor::String(slot) => {
                            let s = row.strings.get(slot).map_or("", String::as_str);
                            csv_push_escaped(&mut out, s);
                        }
                        FieldDescriptor::Unused => {}
                    }
                }
                out.push('\n');
            }
        }
        Ok(out)
    }

    /// Inserts `count` default rows into a Mutable (`CDataBase`) table at `insert_at` (`op=252` mode `0`).
    ///
    /// Caps total row count at [`MAX_MUTABLE_ROWS`] and cell count at [`MAX_MUTABLE_CELLS`].
    pub fn insert_mutable_rows(
        &mut self,
        type_id: usize,
        insert_at: usize,
        count: usize,
    ) -> Result<(), WorldError> {
        if count == 0 {
            return Ok(());
        }
        let table = self.table_mut(DatabaseKind::Mutable, type_id)?;
        let field_width = table.fields.len().max(1);
        let max_by_cells = MAX_MUTABLE_CELLS / field_width;
        let cap = MAX_MUTABLE_ROWS.min(max_by_cells);
        let available = cap.saturating_sub(table.rows.len());
        let to_insert = count.min(available);
        if to_insert == 0 {
            return Ok(());
        }
        let pos = insert_at.min(table.rows.len());
        let default_row = table.default_row();
        table
            .rows
            .splice(pos..pos, std::iter::repeat_n(default_row, to_insert));
        if !table.row_names.is_empty() && pos <= table.row_names.len() {
            table
                .row_names
                .splice(pos..pos, std::iter::repeat_n(String::new(), to_insert));
        }
        table.rebuild_row_indexes();
        Ok(())
    }

    /// Deletes up to `count` rows starting at `start_row` from a Mutable (`CDataBase`) table (`op=252` mode `1`).
    pub fn delete_mutable_rows(
        &mut self,
        type_id: usize,
        start_row: usize,
        count: usize,
    ) -> Result<(), WorldError> {
        if count == 0 {
            return Ok(());
        }
        let table = self.table_mut(DatabaseKind::Mutable, type_id)?;
        if start_row >= table.rows.len() {
            return Ok(());
        }
        let end = start_row.saturating_add(count).min(table.rows.len());
        table.rows.drain(start_row..end);
        if start_row < table.row_names.len() {
            let rn_end = end.min(table.row_names.len());
            table.row_names.drain(start_row..rn_end);
        }
        table.rebuild_row_indexes();
        Ok(())
    }

    /// Copies row `src_row` into `dst_row` in a Mutable (`CDataBase`) table (`op=252` mode `2`),
    /// auto-growing up to `dst_row + 1` within [`MAX_MUTABLE_ROWS`]/[`MAX_MUTABLE_CELLS`].
    pub fn copy_mutable_row(
        &mut self,
        type_id: usize,
        dst_row: usize,
        src_row: usize,
    ) -> Result<(), WorldError> {
        let table = self.table_mut(DatabaseKind::Mutable, type_id)?;
        if dst_row >= MAX_MUTABLE_ROWS
            || (dst_row + 1)
                .checked_mul(table.fields.len().max(1))
                .is_none_or(|cells| cells > MAX_MUTABLE_CELLS)
        {
            return Err(WorldError::DatabaseLimit(format!(
                "mutable database row {dst_row} exceeds allocation budget"
            )));
        }
        let copied = table
            .rows
            .get(src_row)
            .cloned()
            .unwrap_or_else(|| table.default_row());
        if dst_row >= table.rows.len() {
            let default_row = table.default_row();
            table.rows.resize(dst_row + 1, default_row);
        }
        table.rows[dst_row] = copied;
        if let Some(src_name) = table.row_names.get(src_row).cloned()
            && dst_row < table.row_names.len()
        {
            table.row_names[dst_row] = src_name;
        }
        table.rebuild_row_indexes();
        Ok(())
    }

    /// Stably sorts `count` rows starting at `start_row` in a Mutable (`CDataBase`) table by
    /// `sort_field` (`op=252` mode `3`, ascending when `!descending`, descending when `descending`).
    pub fn sort_mutable_rows(
        &mut self,
        type_id: usize,
        start_row: usize,
        count: usize,
        sort_field: usize,
        descending: bool,
    ) -> Result<(), WorldError> {
        let table = self.table_mut(DatabaseKind::Mutable, type_id)?;
        let desc = *table
            .fields
            .get(sort_field)
            .ok_or(WorldError::InvalidField {
                kind: DatabaseKind::Mutable,
                type_id,
                field: sort_field,
            })?;
        if matches!(desc, FieldDescriptor::Unused) {
            return Err(WorldError::InvalidField {
                kind: DatabaseKind::Mutable,
                type_id,
                field: sort_field,
            });
        }
        if start_row >= table.rows.len() {
            return Ok(());
        }
        let actual_count = count.min(table.rows.len() - start_row);
        if actual_count <= 1 {
            return Ok(());
        }
        let end = start_row + actual_count;
        let slice = &table.rows[start_row..end];
        let mut order: Vec<usize> = (0..actual_count).collect();
        order.sort_by(|&a, &b| {
            let ord = match desc {
                FieldDescriptor::Integer(slot) => {
                    let va = slice[a].integers.get(slot).copied().unwrap_or(0);
                    let vb = slice[b].integers.get(slot).copied().unwrap_or(0);
                    va.cmp(&vb)
                }
                FieldDescriptor::String(slot) => {
                    let sa = slice[a].strings.get(slot).map_or("", String::as_str);
                    let sb = slice[b].strings.get(slot).map_or("", String::as_str);
                    sa.cmp(sb)
                }
                FieldDescriptor::Unused => std::cmp::Ordering::Equal,
            };
            if descending { ord.reverse() } else { ord }
        });
        let reordered_rows: Vec<TableRow> = order.iter().map(|&i| slice[i].clone()).collect();
        table.rows[start_row..end].clone_from_slice(&reordered_rows);
        if table.row_names.len() >= end {
            let rn_slice = &table.row_names[start_row..end];
            let reordered_names: Vec<String> = order.iter().map(|&i| rn_slice[i].clone()).collect();
            table.row_names[start_row..end].clone_from_slice(&reordered_names);
        }
        table.rebuild_row_indexes();
        Ok(())
    }
}

fn csv_push_escaped(out: &mut String, field: &str) {
    if field.contains([',', '"', '\n', '\r']) {
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

/// Returns `true` for DB errors that degrade non-fatally in `ExecutionMode::Compat` (#99),
/// including OOB/missing metadata plus read-only bank, type mismatch, and allocation/row limits.
pub(crate) fn is_db_oob_error(err: &WorldError) -> bool {
    matches!(
        err,
        WorldError::InvalidField { .. }
            | WorldError::MissingCell(_)
            | WorldError::MissingType { .. }
            | WorldError::MissingBank(_)
            | WorldError::DatabaseNameLookup(_)
            | WorldError::ReadOnlyBank(_)
            | WorldError::DatabaseTypeMismatch(_)
            | WorldError::DatabaseLimit(_)
    )
}

pub(super) fn is_250_oob_error(err: &WorldError) -> bool {
    is_db_oob_error(err) || matches!(err, WorldError::InvalidCommand { opcode: 250, .. })
}

pub(super) fn parse_csv_records(input: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut current_row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else {
            match ch {
                '"' if field.is_empty() => in_quotes = true,
                ',' => {
                    current_row.push(std::mem::take(&mut field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    current_row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut current_row));
                }
                '\n' => {
                    current_row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut current_row));
                }
                other => field.push(other),
            }
        }
    }
    if !field.is_empty() || !current_row.is_empty() {
        current_row.push(field);
        rows.push(current_row);
    }
    rows
}

pub(super) fn apply_numeric_db_operator(old: i32, rhs: i32, op: u8) -> Result<i32, WorldError> {
    // 250 uses x86 32-bit wrapping arithmetic for +/-/* and div/rem zero -> 1 (matching wolf-rs).
    match op {
        0 => Ok(rhs),
        1 => Ok(old.wrapping_add(rhs)),
        2 => Ok(old.wrapping_sub(rhs)),
        3 => Ok(old.wrapping_mul(rhs)),
        4 => {
            let d = if rhs == 0 { 1 } else { rhs };
            old.checked_div(d)
                .ok_or(WorldError::Arithmetic(ArithmeticError::DivisionOverflow))
        }
        5 => {
            let d = if rhs == 0 { 1 } else { rhs };
            old.checked_rem(d)
                .ok_or(WorldError::Arithmetic(ArithmeticError::RemainderOverflow))
        }
        6 => Ok(old.max(rhs)),
        7 => Ok(old.min(rhs)),
        other => Err(WorldError::InvalidCommand {
            opcode: 250,
            reason: format!("unsupported 250 operator {other}"),
        }),
    }
}

pub(super) fn apply_db_operator(
    old: DatabaseValue,
    rhs: DatabaseValue,
    op: u8,
    addr: DatabaseAddress,
    allow_coercion: bool,
) -> Result<DatabaseValue, WorldError> {
    match (old, rhs) {
        (DatabaseValue::Number(a), DatabaseValue::Number(b)) => {
            Ok(DatabaseValue::Number(apply_numeric_db_operator(a, b, op)?))
        }
        (DatabaseValue::Number(a), DatabaseValue::Text(s)) if allow_coercion => {
            let b = WolfInteger::parse_native_integer(&s).unwrap_or(0);
            Ok(DatabaseValue::Number(apply_numeric_db_operator(a, b, op)?))
        }
        (DatabaseValue::Text(mut a), DatabaseValue::Text(b)) => match op {
            0 => Ok(DatabaseValue::Text(b)),
            1 => {
                if a.len().saturating_add(b.len()) > MAX_STRING_BYTES {
                    return Err(WorldError::StringLimit {
                        limit: MAX_STRING_BYTES,
                    });
                }
                a.push_str(&b);
                Ok(DatabaseValue::Text(a))
            }
            other => Err(WorldError::InvalidCommand {
                opcode: 250,
                reason: format!("unsupported string database operator {other}"),
            }),
        },
        (DatabaseValue::Text(mut a), DatabaseValue::Number(b)) if allow_coercion => {
            let b_str = b.to_string();
            match op {
                0 => Ok(DatabaseValue::Text(b_str)),
                1 => {
                    if a.len().saturating_add(b_str.len()) > MAX_STRING_BYTES {
                        return Err(WorldError::StringLimit {
                            limit: MAX_STRING_BYTES,
                        });
                    }
                    a.push_str(&b_str);
                    Ok(DatabaseValue::Text(a))
                }
                other => Err(WorldError::InvalidCommand {
                    opcode: 250,
                    reason: format!("unsupported string database operator {other}"),
                }),
            }
        }
        _ => Err(WorldError::DatabaseTypeMismatch(addr)),
    }
}
