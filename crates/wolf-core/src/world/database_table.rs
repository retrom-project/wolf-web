use super::{DatabaseValue, WorldError, is_default_val};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use wolf_data::DatabaseType;

/// Logical column descriptor mapping a database field index to its row storage slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum FieldDescriptor {
    Integer(usize),
    String(usize),
    Unused,
}

fn trimmed_row_integers(ints: &[i32]) -> &[i32] {
    let mut end = ints.len();
    while end > 0 && ints[end - 1] == 0 {
        end -= 1;
    }
    &ints[..end]
}

fn trimmed_row_strings(strings: &[String]) -> &[String] {
    let mut end = strings.len();
    while end > 0 && strings[end - 1].is_empty() {
        end -= 1;
    }
    &strings[..end]
}

fn is_trimmed_integers_empty(ints: &[i32]) -> bool {
    trimmed_row_integers(ints).is_empty()
}

fn is_trimmed_strings_empty(strings: &[String]) -> bool {
    trimmed_row_strings(strings).is_empty()
}

fn serialize_trimmed_integers<S: Serializer>(
    ints: &[i32],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    trimmed_row_integers(ints).serialize(serializer)
}

fn serialize_trimmed_strings<S: Serializer>(
    strings: &[String],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    trimmed_row_strings(strings).serialize(serializer)
}

#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
pub(super) struct TableRow {
    #[serde(
        default,
        skip_serializing_if = "is_trimmed_integers_empty",
        serialize_with = "serialize_trimmed_integers"
    )]
    pub(super) integers: Vec<i32>,
    #[serde(
        default,
        skip_serializing_if = "is_trimmed_strings_empty",
        serialize_with = "serialize_trimmed_strings"
    )]
    pub(super) strings: Vec<String>,
}

impl PartialEq for TableRow {
    fn eq(&self, other: &Self) -> bool {
        trimmed_row_integers(&self.integers) == trimmed_row_integers(&other.integers)
            && trimmed_row_strings(&self.strings) == trimmed_row_strings(&other.strings)
    }
}

#[derive(Debug, Clone, Eq)]
pub(super) struct DatabaseTable {
    pub(super) tag: u32,
    pub(super) extra: Option<String>,
    pub(super) name: String,
    pub(super) fields: Vec<FieldDescriptor>,
    pub(super) field_names: Vec<String>,
    pub(super) field_defaults: Vec<i32>,
    pub(super) row_names: Vec<String>,
    pub(super) int_slots: usize,
    pub(super) str_slots: usize,
    pub(super) rows: Vec<TableRow>,
    /// Snapshot of initial row count (used when resetting without a `.project` companion).
    pub(super) initial_rows: Vec<TableRow>,
    pub(super) has_project: bool,
    /// Derived O(1) first-match lookup indexes (non-serialized, rebuilt on load/mutation).
    field_name_index: HashMap<String, usize>,
    row_name_index: HashMap<String, usize>,
    pub(super) first_str_slot: Option<usize>,
    first_str_row_index: HashMap<String, usize>,
}

impl PartialEq for DatabaseTable {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag
            && self.extra == other.extra
            && self.name == other.name
            && self.fields == other.fields
            && self.field_names == other.field_names
            && self.field_defaults == other.field_defaults
            && self.row_names == other.row_names
            && self.int_slots == other.int_slots
            && self.str_slots == other.str_slots
            && self.rows == other.rows
            && self.initial_rows == other.initial_rows
            && self.has_project == other.has_project
    }
}

#[derive(Serialize)]
struct DatabaseTableWireRef<'a> {
    #[serde(skip_serializing_if = "is_default_val")]
    pub(super) tag: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra: Option<&'a str>,
    #[serde(skip_serializing_if = "str::is_empty")]
    name: &'a str,
    #[serde(skip_serializing_if = "<[FieldDescriptor]>::is_empty")]
    fields: &'a [FieldDescriptor],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    field_names: &'a [String],
    #[serde(skip_serializing_if = "<[i32]>::is_empty")]
    field_defaults: &'a [i32],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    row_names: &'a [String],
    #[serde(skip_serializing_if = "is_default_val")]
    pub(super) int_slots: usize,
    #[serde(skip_serializing_if = "is_default_val")]
    pub(super) str_slots: usize,
    #[serde(skip_serializing_if = "<[TableRow]>::is_empty")]
    rows: &'a [TableRow],
    /// Omitted on the wire when equal to `rows` (reconstructed via `rows.clone()` on decode).
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_rows: Option<&'a [TableRow]>,
    #[serde(skip_serializing_if = "is_default_val")]
    pub(super) has_project: bool,
}

#[derive(Deserialize)]
struct DatabaseTableWire {
    #[serde(default)]
    pub(super) tag: u32,
    #[serde(default)]
    pub(super) extra: Option<String>,
    #[serde(default)]
    pub(super) name: String,
    #[serde(default)]
    pub(super) fields: Vec<FieldDescriptor>,
    #[serde(default)]
    pub(super) field_names: Vec<String>,
    #[serde(default)]
    pub(super) field_defaults: Vec<i32>,
    #[serde(default)]
    pub(super) row_names: Vec<String>,
    #[serde(default)]
    pub(super) int_slots: usize,
    #[serde(default)]
    pub(super) str_slots: usize,
    #[serde(default)]
    pub(super) rows: Vec<TableRow>,
    #[serde(default)]
    initial_rows: Option<Vec<TableRow>>,
    #[serde(default)]
    pub(super) has_project: bool,
}

impl Serialize for DatabaseTable {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let initial_rows = if self.initial_rows == self.rows {
            None
        } else {
            Some(self.initial_rows.as_slice())
        };
        DatabaseTableWireRef {
            tag: self.tag,
            extra: self.extra.as_deref(),
            name: &self.name,
            fields: &self.fields,
            field_names: &self.field_names,
            field_defaults: &self.field_defaults,
            row_names: &self.row_names,
            int_slots: self.int_slots,
            str_slots: self.str_slots,
            rows: &self.rows,
            initial_rows,
            has_project: self.has_project,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DatabaseTable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = DatabaseTableWire::deserialize(deserializer)?;
        let initial_rows = match wire.initial_rows {
            Some(rows) => rows,
            None => wire.rows.clone(),
        };
        let mut table = Self {
            tag: wire.tag,
            extra: wire.extra,
            name: wire.name,
            fields: wire.fields,
            field_names: wire.field_names,
            field_defaults: wire.field_defaults,
            row_names: wire.row_names,
            int_slots: wire.int_slots,
            str_slots: wire.str_slots,
            rows: wire.rows,
            initial_rows,
            has_project: wire.has_project,
            field_name_index: HashMap::new(),
            row_name_index: HashMap::new(),
            first_str_slot: None,
            first_str_row_index: HashMap::new(),
        };
        table.rebuild_all_name_indexes();
        Ok(table)
    }
}

impl DatabaseTable {
    pub(super) fn from_data(
        raw: &DatabaseType,
        project: Option<&wolf_data::DatabaseProjectType>,
    ) -> Self {
        let mut int_slots = 0usize;
        let mut str_slots = 0usize;
        let fields: Vec<FieldDescriptor> = raw
            .fields
            .iter()
            .map(|&code| {
                if (1000..2000).contains(&code) {
                    let slot = (code - 1000) as usize;
                    int_slots = int_slots.max(slot + 1);
                    FieldDescriptor::Integer(slot)
                } else if code >= 2000 {
                    let slot = (code - 2000) as usize;
                    str_slots = str_slots.max(slot + 1);
                    FieldDescriptor::String(slot)
                } else {
                    FieldDescriptor::Unused
                }
            })
            .collect();

        let rows: Vec<TableRow> = raw
            .rows
            .iter()
            .map(|r| {
                int_slots = int_slots.max(r.integers.len());
                str_slots = str_slots.max(r.strings.len());
                TableRow {
                    integers: r.integers.clone(),
                    strings: r.strings.iter().map(|s| s.as_str().to_owned()).collect(),
                }
            })
            .collect();

        let (name, field_names, field_defaults, row_names, has_project) = match project {
            Some(p) => (
                p.name.as_str().to_owned(),
                p.fields
                    .iter()
                    .map(|f| f.name.as_str().to_owned())
                    .collect(),
                p.fields.iter().map(|f| f.default_value).collect(),
                p.row_names.iter().map(|r| r.as_str().to_owned()).collect(),
                true,
            ),
            None => (
                String::new(),
                Vec::new(),
                vec![0; fields.len()],
                Vec::new(),
                false,
            ),
        };

        let initial_rows = rows.clone();
        let mut table = Self {
            tag: raw.tag,
            extra: raw.extra.as_ref().map(|s| s.as_str().to_owned()),
            name,
            fields,
            field_names,
            field_defaults,
            row_names,
            int_slots,
            str_slots,
            rows,
            initial_rows,
            has_project,
            field_name_index: HashMap::new(),
            row_name_index: HashMap::new(),
            first_str_slot: None,
            first_str_row_index: HashMap::new(),
        };
        table.rebuild_all_name_indexes();
        table
    }

    /// Rebuilds all derived O(1) first-match lookup indexes for field names, `.project` row names,
    /// and first-string-field row values.
    pub(super) fn rebuild_all_name_indexes(&mut self) {
        self.field_name_index.clear();
        self.field_name_index.reserve(self.field_names.len());
        for (idx, name) in self.field_names.iter().enumerate() {
            self.field_name_index.entry(name.clone()).or_insert(idx);
        }
        self.first_str_slot =
            self.first_string_field()
                .and_then(|idx| match self.fields.get(idx).copied() {
                    Some(FieldDescriptor::String(slot)) => Some(slot),
                    _ => None,
                });
        self.rebuild_row_indexes();
    }

    /// Rebuilds `.project` row-name and first-string-field row indexes after bulk row edits.
    pub(super) fn rebuild_row_indexes(&mut self) {
        self.row_name_index.clear();
        self.row_name_index.reserve(self.row_names.len());
        for (idx, name) in self.row_names.iter().enumerate() {
            self.row_name_index.entry(name.clone()).or_insert(idx);
        }
        self.first_str_row_index.clear();
        if let Some(slot) = self.first_str_slot {
            self.first_str_row_index.reserve(self.rows.len());
            for (idx, row) in self.rows.iter().enumerate() {
                let text = row.strings.get(slot).map_or("", String::as_str);
                self.first_str_row_index
                    .entry(text.to_owned())
                    .or_insert(idx);
            }
        }
    }

    /// Records newly appended default rows (which have empty first-string cells) in O(1).
    pub(super) fn on_rows_appended(&mut self, old_len: usize) {
        if self.first_str_slot.is_some() && self.rows.len() > old_len {
            self.first_str_row_index
                .entry(String::new())
                .or_insert(old_len);
        }
    }

    /// Incrementally updates `first_str_row_index` after a single string cell mutation,
    /// strictly preserving first-matching-row semantics.
    pub(super) fn update_first_str_cell(
        &mut self,
        row_idx: usize,
        slot: usize,
        old_val: &str,
        new_val: &str,
    ) {
        if self.first_str_slot != Some(slot) || old_val == new_val {
            return;
        }
        if self.first_str_row_index.get(old_val).copied() == Some(row_idx) {
            let next_match =
                self.rows
                    .iter()
                    .enumerate()
                    .skip(row_idx + 1)
                    .find_map(|(idx, row)| {
                        let text = row.strings.get(slot).map_or("", String::as_str);
                        (text == old_val).then_some(idx)
                    });
            match next_match {
                Some(next_idx) => {
                    self.first_str_row_index
                        .insert(old_val.to_owned(), next_idx);
                }
                None => {
                    self.first_str_row_index.remove(old_val);
                }
            }
        }
        match self.first_str_row_index.get_mut(new_val) {
            Some(existing) if row_idx < *existing => {
                *existing = row_idx;
            }
            Some(_) => {}
            None => {
                self.first_str_row_index.insert(new_val.to_owned(), row_idx);
            }
        }
    }

    #[inline]
    pub(super) fn lookup_field_name(&self, name: &str) -> Option<usize> {
        self.field_name_index.get(name).copied()
    }

    #[inline]
    pub(super) fn lookup_project_row_name(&self, name: &str) -> Option<usize> {
        self.row_name_index.get(name).copied()
    }

    #[inline]
    pub(super) fn lookup_first_str_row_name(&self, name: &str) -> Option<usize> {
        self.first_str_row_index.get(name).copied()
    }

    pub(super) fn default_row(&self) -> TableRow {
        let mut integers = vec![0; self.int_slots];
        for (field_idx, desc) in self.fields.iter().enumerate() {
            if let FieldDescriptor::Integer(slot) = *desc
                && slot < integers.len()
            {
                integers[slot] = self.field_defaults.get(field_idx).copied().unwrap_or(0);
            }
        }
        let strings = vec![String::new(); self.str_slots];
        TableRow { integers, strings }
    }

    pub(super) fn first_string_field(&self) -> Option<usize> {
        self.fields
            .iter()
            .position(|d| matches!(d, FieldDescriptor::String(0)))
            .or_else(|| {
                self.fields
                    .iter()
                    .position(|d| matches!(d, FieldDescriptor::String(_)))
            })
    }

    pub(super) fn get_cell(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        row: usize,
        field: usize,
    ) -> Result<DatabaseValue, WorldError> {
        let desc = *self.fields.get(field).ok_or(WorldError::InvalidField {
            kind,
            type_id,
            field,
        })?;
        let r = self
            .rows
            .get(row)
            .ok_or(WorldError::MissingCell(DatabaseAddress {
                kind,
                type_id,
                row,
                field,
            }))?;
        match desc {
            FieldDescriptor::Integer(slot) => Ok(DatabaseValue::Number(
                r.integers.get(slot).copied().unwrap_or(0),
            )),
            FieldDescriptor::String(slot) => Ok(DatabaseValue::Text(
                r.strings.get(slot).cloned().unwrap_or_default(),
            )),
            FieldDescriptor::Unused => Err(WorldError::InvalidField {
                kind,
                type_id,
                field,
            }),
        }
    }
}
