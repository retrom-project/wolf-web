//! Pure WOLF world state: database banks, variable/string banks, native `250` & `122`
//! operations, and full variable text expansion (`\v[]`, `\s[]`, `\cself[]`, `\self[]`,
//! `\sys[]`, `\sysS[]`, `\udb[]`, `\cdb[]`, `\sdb[]`).
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_values.rs`, `native_commands.rs`, `runtime.rs`:
//! `945830`, `946A54`, `946C00`, `947C80`, `94FC50`, `9E2260`, `9E8230`, `A058D0`, `A0C450`).
//! Contains zero OS filesystem calls; virtual file operations (`122` modes `0x500`/`0x600`/`0x40200`)
//! route exclusively through [`crate::host::SaveStore`].

use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, DatabaseKind, StringVarAddress, VarAddress, WolfInteger,
    WolfRng, decode_address, decode_numeric_address, decode_string_address,
    is_unmapped_numeric_address,
};
use crate::host::{
    AssetHost, Diagnostic, DiagnosticSeverity, ExecutionMode, HostError, SaveStore,
    push_diagnostic_dedup,
};
use crate::render_scene::DynamicRgbaImage;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use thiserror::Error;
use wolf_data::{Database, DatabaseProject, DatabaseType, RawCommand};

/// Maximum single string byte length (`16 MiB`, matching `wolf-rs` budget).
pub const MAX_STRING_BYTES: usize = 16 * 1024 * 1024;
/// Maximum text-expansion passes matching GamePro `94FC50`.
const MAX_EXPANSION_PASSES: usize = 100;
/// Maximum mutable database rows allocated on write/reset.
const MAX_MUTABLE_ROWS: usize = 10_000;
/// Maximum total cells (`rows * fields`) allocated in a single mutable database type.
const MAX_MUTABLE_CELLS: usize = 1_000_000;
/// Maximum total cells allocated across all dynamic 2D XY arrays (`op=255`).
const MAX_XY_ARRAY_CELLS: usize = 4_194_304;

/// Errors returned by [`WorldState`] and [`DatabaseBank`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WorldError {
    #[error("address or arithmetic error: {0}")]
    Arithmetic(#[from] ArithmeticError),
    #[error("database bank {0:?} is not loaded")]
    MissingBank(DatabaseKind),
    #[error("database type {type_id} out of bounds in {kind:?}")]
    MissingType { kind: DatabaseKind, type_id: usize },
    #[error("database cell out of bounds: {0:?}")]
    MissingCell(DatabaseAddress),
    #[error("database field {field} is unused or out of bounds in {kind:?} type {type_id}")]
    InvalidField {
        kind: DatabaseKind,
        type_id: usize,
        field: usize,
    },
    #[error("database write rejected on read-only bank {0:?}")]
    ReadOnlyBank(DatabaseKind),
    #[error("database assignment type mismatch at {0:?}")]
    DatabaseTypeMismatch(DatabaseAddress),
    #[error("database name lookup failed: {0}")]
    DatabaseNameLookup(String),
    #[error("database allocation limit exceeded: {0}")]
    DatabaseLimit(String),
    #[error("unsupported or invalid opcode {opcode} parameters: {reason}")]
    InvalidCommand { opcode: u32, reason: String },
    #[error("string byte limit exceeded ({limit} bytes)")]
    StringLimit { limit: usize },
    #[error("variable expansion error: {0}")]
    Expansion(String),
    #[error("missing active map event context for self variable slot {0}")]
    MissingEventContext(i32),
    #[error("system variable {0} write is restricted in strict mode")]
    RestrictedSystemWrite(i32),
    #[error("protected game file write rejected: {0}")]
    ProtectedPath(String),
    #[error("save store unavailable for virtual file operation: {0}")]
    MissingSaveStore(String),
    #[error("host error: {0}")]
    Host(#[from] HostError),
}

/// Typed value stored in a WOLF database cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DatabaseValue {
    Number(i32),
    Text(String),
}

impl DatabaseValue {
    /// Formats a database value as text for string operations and `\udb`/`\cdb`/`\sdb` expansion.
    pub fn into_text(self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::Text(s) => s,
        }
    }
}

/// Sparse numeric and string variable storage bank.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slots {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub numbers: BTreeMap<i32, i32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub strings: BTreeMap<i32, String>,
}

impl Slots {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.numbers.is_empty() && self.strings.is_empty()
    }

    pub fn number(&self, key: i32) -> i32 {
        self.numbers.get(&key).copied().unwrap_or(0)
    }

    pub fn set_number(&mut self, key: i32, value: i32) {
        self.numbers.insert(key, value);
    }

    pub fn string(&self, key: i32) -> &str {
        self.strings.get(&key).map(String::as_str).unwrap_or("")
    }

    pub fn set_string(&mut self, key: i32, value: String) -> Result<(), WorldError> {
        check_string_limit(&value)?;
        self.strings.insert(key, value);
        Ok(())
    }
}

/// Execution context for resolving relative variable addresses (`Self[n]`, `cself[n]`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VarContext {
    /// Current map ID (used to persist/scope map-event variables).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map_id: Option<u32>,
    /// Current map event ID (resolves `1,100,000..=1,199,999` `Self[0..=9]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<u32>,
    /// Active common event ID (resolves `1,600,000..=1,699,999` `cself[0..=99]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common_event: Option<u32>,
}

/// Logical column descriptor mapping a database field index to its row storage slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum FieldDescriptor {
    Integer(usize),
    String(usize),
    Unused,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_false_world(v: &bool) -> bool {
    !*v
}

fn is_true_world(v: &bool) -> bool {
    *v
}

fn is_default_text_spacing_scale(v: &i32) -> bool {
    *v == default_text_spacing_scale()
}

fn is_default_game_language_id(v: &i32) -> bool {
    *v == default_game_language_id()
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
struct TableRow {
    #[serde(
        default,
        skip_serializing_if = "is_trimmed_integers_empty",
        serialize_with = "serialize_trimmed_integers"
    )]
    integers: Vec<i32>,
    #[serde(
        default,
        skip_serializing_if = "is_trimmed_strings_empty",
        serialize_with = "serialize_trimmed_strings"
    )]
    strings: Vec<String>,
}

impl PartialEq for TableRow {
    fn eq(&self, other: &Self) -> bool {
        trimmed_row_integers(&self.integers) == trimmed_row_integers(&other.integers)
            && trimmed_row_strings(&self.strings) == trimmed_row_strings(&other.strings)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DatabaseTable {
    tag: u32,
    extra: Option<String>,
    name: String,
    fields: Vec<FieldDescriptor>,
    field_names: Vec<String>,
    field_defaults: Vec<i32>,
    row_names: Vec<String>,
    int_slots: usize,
    str_slots: usize,
    rows: Vec<TableRow>,
    /// Snapshot of initial row count (used when resetting without a `.project` companion).
    initial_rows: Vec<TableRow>,
    has_project: bool,
}

#[derive(Serialize)]
struct DatabaseTableWireRef<'a> {
    #[serde(skip_serializing_if = "is_zero_u32")]
    tag: u32,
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
    #[serde(skip_serializing_if = "is_zero_usize")]
    int_slots: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    str_slots: usize,
    #[serde(skip_serializing_if = "<[TableRow]>::is_empty")]
    rows: &'a [TableRow],
    /// Omitted on the wire when equal to `rows` (reconstructed via `rows.clone()` on decode).
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_rows: Option<&'a [TableRow]>,
    #[serde(skip_serializing_if = "is_false_world")]
    has_project: bool,
}

#[derive(Deserialize)]
struct DatabaseTableWire {
    #[serde(default)]
    tag: u32,
    #[serde(default)]
    extra: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    fields: Vec<FieldDescriptor>,
    #[serde(default)]
    field_names: Vec<String>,
    #[serde(default)]
    field_defaults: Vec<i32>,
    #[serde(default)]
    row_names: Vec<String>,
    #[serde(default)]
    int_slots: usize,
    #[serde(default)]
    str_slots: usize,
    #[serde(default)]
    rows: Vec<TableRow>,
    #[serde(default)]
    initial_rows: Option<Vec<TableRow>>,
    #[serde(default)]
    has_project: bool,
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
        Ok(Self {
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
        })
    }
}

impl DatabaseTable {
    fn from_data(raw: &DatabaseType, project: Option<&wolf_data::DatabaseProjectType>) -> Self {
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
        Self {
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
        }
    }

    fn default_row(&self) -> TableRow {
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

    fn first_string_field(&self) -> Option<usize> {
        self.fields
            .iter()
            .position(|d| matches!(d, FieldDescriptor::String(0)))
            .or_else(|| {
                self.fields
                    .iter()
                    .position(|d| matches!(d, FieldDescriptor::String(_)))
            })
    }

    fn get_cell(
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

/// Wire representation of [`DatabaseBank`] inside serialized save snapshots:
/// - `mutable` (`CDataBase`) is stored in full.
/// - `static_overlays` stores ONLY `System`/`User` tables modified after `load()`, omitting
///   unmodified static tables (recovered from the immutable boot baseline on restore / `221`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct DatabaseBankWire {
    #[serde(default)]
    mutable: Option<Vec<DatabaseTable>>,
    #[serde(default)]
    static_overlays: Vec<((DatabaseKind, usize), DatabaseTable)>,
}

/// Borrowed serialization wire view avoiding deep-cloning every mutable table on snapshot encode.
#[derive(Serialize)]
struct DatabaseBankWireRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    mutable: Option<&'a [DatabaseTable]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    static_overlays: Vec<((DatabaseKind, usize), &'a DatabaseTable)>,
}

/// Collection of WOLF's three runtime database banks (`User`, `Mutable`/Changeable, `System`).
#[derive(Debug, Default, Clone)]
pub struct DatabaseBank {
    tables: BTreeMap<DatabaseKind, Vec<DatabaseTable>>,
    /// `(kind, type_id)` tables in `System` / `User` banks modified after `load()`.
    dirty_static_tables: BTreeSet<(DatabaseKind, usize)>,
    /// Sparse modified `System` / `User` tables carried by a save snapshot prior to hydration.
    static_overlays: BTreeMap<(DatabaseKind, usize), DatabaseTable>,
    /// Shared immutable boot snapshot of `System` + `User` banks (never serialized).
    boot_static: Option<Arc<BTreeMap<DatabaseKind, Vec<DatabaseTable>>>>,
}

impl PartialEq for DatabaseBank {
    fn eq(&self, other: &Self) -> bool {
        self.tables == other.tables
            && self.dirty_static_tables == other.dirty_static_tables
            && self.static_overlays == other.static_overlays
    }
}

impl Eq for DatabaseBank {}

impl Serialize for DatabaseBank {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut overlays: BTreeMap<(DatabaseKind, usize), &DatabaseTable> = self
            .static_overlays
            .iter()
            .filter(|((k, _), _)| *k != DatabaseKind::Mutable)
            .map(|(&key, table)| (key, table))
            .collect();
        for &(kind, type_id) in &self.dirty_static_tables {
            if kind != DatabaseKind::Mutable
                && let Some(table) = self.tables.get(&kind).and_then(|list| list.get(type_id))
            {
                overlays.insert((kind, type_id), table);
            }
        }
        let wire = DatabaseBankWireRef {
            mutable: self.tables.get(&DatabaseKind::Mutable).map(Vec::as_slice),
            static_overlays: overlays.into_iter().collect(),
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DatabaseBank {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = DatabaseBankWire::deserialize(deserializer)?;
        let mut tables = BTreeMap::new();
        if let Some(mutable) = wire.mutable {
            tables.insert(DatabaseKind::Mutable, mutable);
        }
        let mut dirty_static_tables = BTreeSet::new();
        let mut static_overlays = BTreeMap::new();
        for ((kind, type_id), table) in wire.static_overlays {
            if kind != DatabaseKind::Mutable {
                dirty_static_tables.insert((kind, type_id));
                static_overlays.insert((kind, type_id), table);
            }
        }
        Ok(Self {
            tables,
            dirty_static_tables,
            static_overlays,
            boot_static: None,
        })
    }
}

impl DatabaseBank {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads a parsed `wolf_data::Database` and optional `.project` schema into `kind`.
    pub fn load(
        &mut self,
        kind: DatabaseKind,
        db: &Database,
        project: Option<&DatabaseProject>,
    ) -> Result<(), WorldError> {
        let mut out = Vec::with_capacity(db.types.len());
        for (idx, ty) in db.types.iter().enumerate() {
            let proj = project.and_then(|p| p.types.get(idx));
            out.push(DatabaseTable::from_data(ty, proj));
        }
        self.tables.insert(kind, out);
        self.dirty_static_tables.retain(|(k, _)| *k != kind);
        self.static_overlays.retain(|(k, _), _| *k != kind);
        Ok(())
    }

    /// Captures the currently loaded `System` and `User` banks as the immutable clean boot
    /// baseline and resets dirty tracking so unmodified static tables are omitted from saves.
    pub fn freeze_boot_static_baseline(&mut self) {
        let mut static_banks = BTreeMap::new();
        for kind in [DatabaseKind::System, DatabaseKind::User] {
            if let Some(list) = self.tables.get(&kind) {
                static_banks.insert(kind, list.clone());
            }
        }
        self.dirty_static_tables.clear();
        self.static_overlays.clear();
        self.boot_static = if static_banks.is_empty() {
            None
        } else {
            Some(Arc::new(static_banks))
        };
    }

    /// Returns a lightweight handle holding only the shared immutable boot `System`/`User` banks.
    pub fn boot_static_baseline(&self) -> Self {
        Self {
            tables: BTreeMap::new(),
            dirty_static_tables: BTreeSet::new(),
            static_overlays: BTreeMap::new(),
            boot_static: self.boot_static.as_ref().map(Arc::clone),
        }
    }

    /// Attaches the shared immutable boot `System`/`User` baseline from `source` (`O(1)` when
    /// `source` has frozen boot banks) so sparse snapshot reads (`221`) and patches (`222`)
    /// resolve unmodified static cells without re-hydrating the entire database.
    pub fn attach_boot_static_from(&mut self, source: &Self) {
        if let Some(boot) = &source.boot_static {
            self.boot_static = Some(Arc::clone(boot));
            return;
        }
        let mut fallback = BTreeMap::new();
        for kind in [DatabaseKind::System, DatabaseKind::User] {
            if let Some(list) = source.tables.get(&kind) {
                fallback.insert(kind, list.clone());
            }
        }
        if !fallback.is_empty() {
            self.boot_static = Some(Arc::new(fallback));
        }
    }

    /// Initializes this bank's `Mutable` (`CDataBase`) tables from `source`'s clean boot
    /// `initial_rows` so auto-created `222` save files support mutable DB writes without
    /// copying live runtime edits.
    pub fn init_default_mutable_from(&mut self, source: &Self) {
        if let Some(src_tables) = source.tables.get(&DatabaseKind::Mutable) {
            let fresh: Vec<DatabaseTable> = src_tables
                .iter()
                .map(|t| {
                    let mut cloned = t.clone();
                    cloned.rows = cloned.initial_rows.clone();
                    cloned
                })
                .collect();
            self.tables.insert(DatabaseKind::Mutable, fresh);
        }
    }

    /// Loads `Mutable` (`CDataBase`) rows decoded from a native WOLF `.sav` Section 7 payload
    /// while preserving `.project` type/field/row metadata from `template` where indices align.
    pub fn load_mutable_overlay_from_native_sav(
        &mut self,
        db: &Database,
        template: &Self,
    ) -> Result<(), WorldError> {
        let template_tables = template.tables.get(&DatabaseKind::Mutable);
        let mut out = Vec::with_capacity(db.types.len());
        for (idx, ty) in db.types.iter().enumerate() {
            let mut table = DatabaseTable::from_data(ty, None);
            if let Some(tpl) = template_tables.and_then(|list| list.get(idx)) {
                table.name = tpl.name.clone();
                table.has_project = tpl.has_project;
                table.field_names = tpl.field_names.clone();
                table.row_names = tpl.row_names.clone();
                table.initial_rows = tpl.initial_rows.clone();
            }
            out.push(table);
        }
        self.tables.insert(DatabaseKind::Mutable, out);
        self.dirty_static_tables
            .retain(|(k, _)| *k != DatabaseKind::Mutable);
        self.static_overlays
            .retain(|(k, _), _| *k != DatabaseKind::Mutable);
        Ok(())
    }

    /// Builds a compact save-snapshot clone containing full `Mutable` tables plus ONLY modified
    /// `System`/`User` tables (zero cloning of unmodified static DB banks).
    pub fn to_snapshot_bank(&self) -> Self {
        let mut tables = BTreeMap::new();
        if let Some(mutable) = self.tables.get(&DatabaseKind::Mutable) {
            tables.insert(DatabaseKind::Mutable, mutable.clone());
        }
        let mut static_overlays = self.static_overlays.clone();
        let mut dirty_static_tables = BTreeSet::new();
        for &(kind, type_id) in static_overlays.keys() {
            if kind != DatabaseKind::Mutable {
                dirty_static_tables.insert((kind, type_id));
            }
        }
        for &(kind, type_id) in &self.dirty_static_tables {
            if kind != DatabaseKind::Mutable
                && let Some(table) = self.tables.get(&kind).and_then(|list| list.get(type_id))
            {
                static_overlays.insert((kind, type_id), table.clone());
                dirty_static_tables.insert((kind, type_id));
            }
        }
        Self {
            tables,
            dirty_static_tables,
            static_overlays,
            boot_static: None,
        }
    }

    /// Re-hydrates a snapshot's sparse `System`/`User` overlays onto a clean copy of the boot
    /// baseline, reverting any later static-DB mutations while keeping restored overlays marked
    /// dirty so subsequent saves preserve them.
    pub fn hydrate_from_boot_static(&mut self, boot_baseline: &Self) {
        let boot_arc = boot_baseline.boot_static.as_ref().map(Arc::clone);
        if let Some(boot) = &boot_arc {
            for (&kind, list) in boot.iter() {
                if kind != DatabaseKind::Mutable {
                    self.tables.insert(kind, list.clone());
                }
            }
        }
        let overlays = std::mem::take(&mut self.static_overlays);
        self.dirty_static_tables.clear();
        for ((kind, type_id), table) in overlays {
            if kind == DatabaseKind::Mutable {
                continue;
            }
            if let Some(list) = self.tables.get_mut(&kind)
                && type_id < list.len()
            {
                list[type_id] = table;
                self.dirty_static_tables.insert((kind, type_id));
            }
        }
        self.boot_static = boot_arc;
    }

    /// Returns `true` if `(kind, type_id)` is currently marked dirty for snapshot persistence.
    pub fn is_static_table_dirty(&self, kind: DatabaseKind, type_id: usize) -> bool {
        self.dirty_static_tables.contains(&(kind, type_id))
    }

    /// Returns `true` if the given database bank has been loaded (or has a boot static baseline).
    pub fn is_loaded(&self, kind: DatabaseKind) -> bool {
        self.tables.contains_key(&kind)
            || (kind != DatabaseKind::Mutable
                && (self
                    .boot_static
                    .as_ref()
                    .is_some_and(|b| b.contains_key(&kind))
                    || self.static_overlays.keys().any(|(k, _)| *k == kind)))
    }

    fn table(&self, kind: DatabaseKind, type_id: usize) -> Result<&DatabaseTable, WorldError> {
        if kind != DatabaseKind::Mutable {
            if let Some(overlay) = self.static_overlays.get(&(kind, type_id)) {
                return Ok(overlay);
            }
            if let Some(list) = self.tables.get(&kind) {
                return list
                    .get(type_id)
                    .ok_or(WorldError::MissingType { kind, type_id });
            }
            if let Some(boot) = &self.boot_static
                && let Some(list) = boot.get(&kind)
            {
                return list
                    .get(type_id)
                    .ok_or(WorldError::MissingType { kind, type_id });
            }
            return Err(WorldError::MissingBank(kind));
        }
        let list = self
            .tables
            .get(&kind)
            .ok_or(WorldError::MissingBank(kind))?;
        list.get(type_id)
            .ok_or(WorldError::MissingType { kind, type_id })
    }

    fn table_mut(
        &mut self,
        kind: DatabaseKind,
        type_id: usize,
    ) -> Result<&mut DatabaseTable, WorldError> {
        if kind != DatabaseKind::Mutable {
            if self.static_overlays.contains_key(&(kind, type_id)) {
                return Ok(self
                    .static_overlays
                    .get_mut(&(kind, type_id))
                    .expect("checked contains_key"));
            }
            if let Some(list) = self.tables.get_mut(&kind) {
                return list
                    .get_mut(type_id)
                    .ok_or(WorldError::MissingType { kind, type_id });
            }
            if let Some(boot) = &self.boot_static
                && let Some(list) = boot.get(&kind)
            {
                let cloned = list
                    .get(type_id)
                    .ok_or(WorldError::MissingType { kind, type_id })?
                    .clone();
                self.dirty_static_tables.insert((kind, type_id));
                return Ok(self
                    .static_overlays
                    .entry((kind, type_id))
                    .or_insert(cloned));
            }
            return Err(WorldError::MissingBank(kind));
        }
        let list = self
            .tables
            .get_mut(&kind)
            .ok_or(WorldError::MissingBank(kind))?;
        list.get_mut(type_id)
            .ok_or(WorldError::MissingType { kind, type_id })
    }

    /// Reads an exact cell value without mutable out-of-bounds synthesis.
    pub fn get(&self, addr: DatabaseAddress) -> Result<DatabaseValue, WorldError> {
        let table = self.table(addr.kind, addr.type_id)?;
        table.get_cell(addr.kind, addr.type_id, addr.row, addr.field)
    }

    /// Reads a database cell using GamePro `946A54 -> 946ABF -> 946BEB` semantics:
    /// Mutable reads beyond the current row vector synthesize project defaults (`0`/default
    /// integer or empty string); invalid fields remain strict.
    pub fn read_value(&self, addr: DatabaseAddress) -> Result<DatabaseValue, WorldError> {
        let table = self.table(addr.kind, addr.type_id)?;
        if addr.row < table.rows.len() || addr.kind != DatabaseKind::Mutable {
            return table.get_cell(addr.kind, addr.type_id, addr.row, addr.field);
        }
        match table.fields.get(addr.field).copied() {
            Some(FieldDescriptor::Integer(_)) => Ok(DatabaseValue::Number(
                table.field_defaults.get(addr.field).copied().unwrap_or(0),
            )),
            Some(FieldDescriptor::String(_)) => Ok(DatabaseValue::Text(String::new())),
            Some(FieldDescriptor::Unused) | None => Err(WorldError::InvalidField {
                kind: addr.kind,
                type_id: addr.type_id,
                field: addr.field,
            }),
        }
    }

    /// Reads a database cell as a number (`946A62`: present string cells evaluate to `0`).
    pub fn read_number(&self, addr: DatabaseAddress) -> Result<i32, WorldError> {
        match self.read_value(addr)? {
            DatabaseValue::Number(n) => Ok(n),
            DatabaseValue::Text(_) => Ok(0),
        }
    }

    /// Reads a database cell as text (converting numeric cells to decimal text).
    pub fn read_text(&self, addr: DatabaseAddress) -> Result<String, WorldError> {
        Ok(self.read_value(addr)?.into_text())
    }

    /// Returns the number of rows in `(kind, type_id)` matching `946C00`:
    /// System database types `1..=3` reserve 10 trailing internal slots.
    pub fn row_count(&self, kind: DatabaseKind, type_id: usize) -> Result<i32, WorldError> {
        let table = self.table(kind, type_id)?;
        let raw = table.rows.len();
        let adjusted = if kind == DatabaseKind::System && matches!(type_id, 1..=3) {
            raw.saturating_sub(10)
        } else {
            raw
        };
        i32::try_from(adjusted)
            .map_err(|_| WorldError::DatabaseLimit("row count exceeds i32".into()))
    }

    /// Returns the number of fields in `(kind, type_id)`.
    pub fn field_count(&self, kind: DatabaseKind, type_id: usize) -> Result<i32, WorldError> {
        let table = self.table(kind, type_id)?;
        i32::try_from(table.fields.len())
            .map_err(|_| WorldError::DatabaseLimit("field count exceeds i32".into()))
    }

    /// Returns the `.project` display name of `(kind, type_id)` (empty if no project names exist).
    pub fn type_name(&self, kind: DatabaseKind, type_id: usize) -> Result<String, WorldError> {
        let table = self.table(kind, type_id)?;
        Ok(table.name.clone())
    }

    /// Returns the `.project` field name of `(kind, type_id, field)` (empty if unnamed).
    pub fn field_name(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        field: usize,
    ) -> Result<String, WorldError> {
        let table = self.table(kind, type_id)?;
        if field >= table.fields.len() {
            return Err(WorldError::InvalidField {
                kind,
                type_id,
                field,
            });
        }
        Ok(table.field_names.get(field).cloned().unwrap_or_default())
    }

    /// Resolves a dynamic row display name following IDA-verified GamePro `947C80`:
    /// - `tag == 0` (or legacy manual `100_000` with no cross-bank group): `.project` `row_names[row]`;
    /// - `tag == 1`: row's first string field (`FieldDescriptor::String(0)`);
    /// - `tag == 2`: inherit from the nearest preceding type in the same bank whose `tag != 2`;
    /// - `tag` in `10_000..40_000`: numeric cross-bank reference (`group = tag / 10_000` with
    ///   `1=System, 2=User, 3=Mutable`; `id = tag % 10_000`);
    /// - `tag` in `110_000..140_000`: name-based cross-bank reference (`group = (tag % 100_000) / 10_000`,
    ///   target type name in `extra`).
    pub fn row_name(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        row: usize,
    ) -> Result<String, WorldError> {
        self.row_name_at_depth(kind, type_id, row, 0)
    }

    fn row_name_at_depth(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        row: usize,
        depth: u32,
    ) -> Result<String, WorldError> {
        if depth > 50 {
            return Err(WorldError::DatabaseLimit(
                "database row-name recursion limit".into(),
            ));
        }
        let table = self.table(kind, type_id)?;
        if row >= table.rows.len() {
            if depth > 0 || kind == DatabaseKind::Mutable {
                return Ok(table.row_names.get(row).cloned().unwrap_or_default());
            }
            return Err(WorldError::MissingCell(DatabaseAddress {
                kind,
                type_id,
                row,
                field: 0,
            }));
        }
        match table.tag {
            0 | 100_000 => {
                if let Some(proj_name) = table.row_names.get(row) {
                    if !proj_name.is_empty() || table.has_project {
                        return Ok(proj_name.clone());
                    }
                } else if table.has_project {
                    return Ok(String::new());
                }
                if let Some(str_field) = table.first_string_field()
                    && let Ok(DatabaseValue::Text(s)) =
                        table.get_cell(kind, type_id, row, str_field)
                {
                    return Ok(s);
                }
                Ok(String::new())
            }
            1 => {
                if let Some(str_field) = table.first_string_field()
                    && let Ok(DatabaseValue::Text(s)) =
                        table.get_cell(kind, type_id, row, str_field)
                {
                    return Ok(s);
                }
                Ok(String::new())
            }
            2 => {
                let bank_tables = self.tables_in_bank(kind)?;
                let Some(previous) = (0..type_id).rev().find(|&id| bank_tables[id].tag != 2) else {
                    return Ok(String::new());
                };
                self.row_name_at_depth(kind, previous, row, depth + 1)
            }
            tag if (10_000..40_000).contains(&tag) || (110_000..140_000).contains(&tag) => {
                let (group, id, by_name) = if (100_000..200_000).contains(&tag) {
                    ((tag % 100_000) / 10_000, 0usize, true)
                } else {
                    (tag / 10_000, (tag % 10_000) as usize, false)
                };
                let referenced = match group {
                    1 => DatabaseKind::System,
                    2 => DatabaseKind::User,
                    3 => DatabaseKind::Mutable,
                    _ => return Ok(table.row_names.get(row).cloned().unwrap_or_default()),
                };
                let target_id = if by_name {
                    let Some(ref_name) = table.extra.as_deref() else {
                        return Ok(table.row_names.get(row).cloned().unwrap_or_default());
                    };
                    match self.resolve_type_name(referenced, ref_name) {
                        Ok(idx) => idx,
                        Err(_) => return Ok(table.row_names.get(row).cloned().unwrap_or_default()),
                    }
                } else {
                    id
                };
                if referenced == kind && target_id == type_id {
                    return Err(WorldError::DatabaseLimit(
                        "self-referencing database row-name mode".into(),
                    ));
                }
                if self.table(referenced, target_id).is_err() {
                    return Ok(table.row_names.get(row).cloned().unwrap_or_default());
                }
                self.row_name_at_depth(referenced, target_id, row, depth + 1)
            }
            _ => {
                if let Some(proj_name) = table.row_names.get(row)
                    && !proj_name.is_empty()
                {
                    return Ok(proj_name.clone());
                }
                if let Some(str_field) = table.first_string_field()
                    && let Ok(DatabaseValue::Text(s)) =
                        table.get_cell(kind, type_id, row, str_field)
                {
                    return Ok(s);
                }
                Ok(String::new())
            }
        }
    }

    fn tables_in_bank(&self, kind: DatabaseKind) -> Result<&[DatabaseTable], WorldError> {
        self.tables
            .get(&kind)
            .or_else(|| {
                (kind != DatabaseKind::Mutable)
                    .then(|| self.boot_static.as_ref().and_then(|b| b.get(&kind)))
                    .flatten()
            })
            .map(Vec::as_slice)
            .ok_or(WorldError::MissingBank(kind))
    }

    /// Looks up the first matching type index by `.project` type name (native linear `strcmp` scan).
    pub fn resolve_type_name(&self, kind: DatabaseKind, name: &str) -> Result<usize, WorldError> {
        let list = self.tables_in_bank(kind)?;
        first_matching_name(list.iter().map(|t| t.name.as_str()), name)
    }

    /// Looks up the first matching row index by dynamic row name (`947C80`: manual `.project`
    /// names, first-string-field names, `tag == 2` inherited names, or cross-bank references).
    pub fn resolve_row_name(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        name: &str,
    ) -> Result<usize, WorldError> {
        let table = self.table(kind, type_id)?;
        if matches!(table.tag, 0 | 100_000) {
            if !table.row_names.is_empty()
                && let Ok(idx) =
                    first_matching_name(table.row_names.iter().map(String::as_str), name)
            {
                return Ok(idx);
            }
            if !table.has_project
                && let Some(FieldDescriptor::String(slot)) =
                    table.first_string_field().map(|f| table.fields[f])
            {
                return first_matching_name(
                    table
                        .rows
                        .iter()
                        .map(|r| r.strings.get(slot).map(String::as_str).unwrap_or("")),
                    name,
                );
            }
            return Err(WorldError::DatabaseNameLookup(format!(
                "row name {name:?} not found in {kind:?} type {type_id}"
            )));
        }
        let row_count = table.rows.len();
        for row_idx in 0..row_count {
            if self.row_name(kind, type_id, row_idx)? == name {
                return Ok(row_idx);
            }
        }
        if !table.row_names.is_empty()
            && let Ok(idx) = first_matching_name(table.row_names.iter().map(String::as_str), name)
        {
            return Ok(idx);
        }
        Err(WorldError::DatabaseNameLookup(format!(
            "row name {name:?} not found in {kind:?} type {type_id}"
        )))
    }

    /// Looks up the first matching field index by `.project` field name.
    pub fn resolve_field_name(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        name: &str,
    ) -> Result<usize, WorldError> {
        let table = self.table(kind, type_id)?;
        first_matching_name(table.field_names.iter().map(String::as_str), name)
    }

    /// Writes a cell inside the Changeable/Mutable or User database (`9E2FFA`/`9E4149`),
    /// auto-growing missing rows initialized with project defaults. System DB remains read-only.
    pub fn write_mutable(
        &mut self,
        addr: DatabaseAddress,
        value: DatabaseValue,
    ) -> Result<(), WorldError> {
        if addr.kind == DatabaseKind::System {
            return Err(WorldError::ReadOnlyBank(addr.kind));
        }
        self.write_cell_unchecked_bank(addr, value)
    }

    fn write_cell_unchecked_bank(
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
            let default_row = table.default_row();
            table.rows.resize(addr.row + 1, default_row);
        }
        let row = &mut table.rows[addr.row];
        match (desc, value) {
            (FieldDescriptor::Integer(slot), DatabaseValue::Number(n)) => {
                if slot >= row.integers.len() {
                    row.integers.resize(slot + 1, 0);
                }
                row.integers[slot] = n;
            }
            (FieldDescriptor::String(slot), DatabaseValue::Text(s)) => {
                if slot >= row.strings.len() {
                    row.strings.resize(slot + 1, String::new());
                }
                row.strings[slot] = s;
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
        if addr.kind != DatabaseKind::Mutable {
            self.dirty_static_tables.insert((addr.kind, addr.type_id));
        }
        Ok(())
    }

    pub(crate) fn value_before_mutable_write(
        &self,
        addr: DatabaseAddress,
    ) -> Result<DatabaseValue, WorldError> {
        if addr.kind == DatabaseKind::System {
            return Err(WorldError::ReadOnlyBank(addr.kind));
        }
        self.value_before_write_any_bank(addr)
    }

    fn value_before_write_any_bank(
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

    /// Resets a Mutable or User database type/row to project defaults (or initial snapshot).
    pub fn reset_table(
        &mut self,
        kind: DatabaseKind,
        type_id: usize,
        row: Option<usize>,
    ) -> Result<(), WorldError> {
        if kind == DatabaseKind::System {
            return Err(WorldError::ReadOnlyBank(kind));
        }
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
            if table.has_project {
                *slot = default_row;
            } else if let Some(orig) = table.initial_rows.get(row_idx) {
                *slot = orig.clone();
            } else {
                *slot = default_row;
            }
        } else if table.has_project {
            let count = table.row_names.len();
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
                table.row_names[row_idx] = trailing.clone();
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
                            row.strings[slot] = cell_text.clone();
                        }
                    }
                    FieldDescriptor::Unused => {}
                }
            }
            written += 1;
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
                            let s = row.strings.get(slot).map(String::as_str).unwrap_or("");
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
                    let sa = slice[a].strings.get(slot).map(String::as_str).unwrap_or("");
                    let sb = slice[b].strings.get(slot).map(String::as_str).unwrap_or("");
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

mod map_events_serde {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Slots;

    pub fn serialize<S>(map: &BTreeMap<(u32, u32), Slots>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let entries: Vec<((u32, u32), &Slots)> = map.iter().map(|(&k, v)| (k, v)).collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<BTreeMap<(u32, u32), Slots>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries = Vec::<((u32, u32), Slots)>::deserialize(deserializer)?;
        Ok(entries.into_iter().collect())
    }
}

/// Complete mutable runtime state of a WOLF RPG Editor game session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldState {
    pub databases: DatabaseBank,
    /// Global variables (`V[n]` / `S[n]`).
    #[serde(default, skip_serializing_if = "Slots::is_empty")]
    pub globals: Slots,
    /// Persistent common-event self variables keyed by `common_id * 100 + slot`.
    #[serde(default, skip_serializing_if = "Slots::is_empty")]
    pub commons: Slots,
    /// Active map's event self variables keyed by `event_id` (slots `0..=9`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<u32, Slots>,
    /// Persisted event self variables across visited maps keyed by `(map_id, event_id)`.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "map_events_serde"
    )]
    pub map_events: BTreeMap<(u32, u32), Slots>,
    /// System numeric (`Sys[n]`) and string (`SysS[n]`) variables.
    #[serde(default, skip_serializing_if = "Slots::is_empty")]
    pub systems: Slots,
    /// Deterministic Park–Miller RNG (`942820`).
    pub rng: WolfRng,
    /// Strict vs Compat enforcement policy.
    pub execution_mode: ExecutionMode,
    /// Currently loaded map ID (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_map_id: Option<u32>,
    /// Live character/event numeric properties (`[x, y, x2, y2, height, shadow_graphic, dir, offset_x, offset_y]`,
    /// per GamePro `0x9d034b..0x9d0649`) synced from [`crate::scene::MapScene`] for `9_100_000..=9_199_999`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actor_props: BTreeMap<i32, [i32; 9]>,
    /// Live character/event graphic filenames synced from [`crate::scene::MapScene`] for `9_1xx_xx9` reads.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actor_graphics: BTreeMap<i32, String>,
    /// Live map-event display names synced from [`crate::scene::MapScene`] for `122 <<GET_MAPEVENT_NAME_FROM_ID>>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actor_names: BTreeMap<u32, String>,
    /// Common-event display names populated from `CommonEvent.dat` for `122 <<GET_COMMONEVENT_ID_FROM_NAME>>`
    /// and `<<GET_COMMONEVENT_NAME_FROM_ID>>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub common_event_names: BTreeMap<u32, String>,
    /// Default text line spacing from `Game.dat` `configuration[11]` (signed byte).
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub default_line_spacing: i32,
    /// Line spacing scale from `Game.dat` `configuration[35]` (`32`, `0`, or `tile_px.min(32)`).
    #[serde(
        default = "default_text_spacing_scale",
        skip_serializing_if = "is_default_text_spacing_scale"
    )]
    pub spacing_scale: i32,
    /// Default horizontal character spacing squeeze from `Game.dat` `configuration[10]` (signed byte).
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub default_char_spacing_squeeze: i32,
    /// Boot-loaded inline icon table parsed from `BasicData/EncodedIconList.*` (`\i[id] -> path`).
    #[serde(skip)]
    pub icon_table: BTreeMap<u32, String>,
    /// Dynamic 2D numeric XY arrays keyed by integer ID (`op=255`, GamePro `0x14ed230`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub xy_arrays_num: BTreeMap<i32, BTreeMap<u32, BTreeMap<u32, i32>>>,
    /// Dynamic 2D numeric XY arrays keyed by string name (`op=255`, GamePro `0x14ed250`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub xy_arrays_str: BTreeMap<String, BTreeMap<u32, BTreeMap<u32, i32>>>,
    /// Transient dirty mask set on script writes to `Sys[95..=98]` (bits `0..=3`), consumed by
    /// [`crate::audio::AudioController::sync_master_volumes`] and cleared by `sync_to_world`.
    #[serde(skip)]
    pub(crate) dirty_audio_sys_vars: u8,
    /// Transient dirty mask set on script writes to `Sys[104..=105]` (bit `0` = camera X,
    /// bit `1` = camera Y), consumed immediately by [`crate::scene::MapScene::apply_pending_world_writes`].
    #[serde(skip)]
    pub(crate) dirty_camera_sys_vars: u8,
    /// Transient queue of `9_100_000..=9_199_999` field-9 (`StringVarAddress::ActorGraphic`)
    /// writes `(actor_id, graphic)` awaiting immediate application onto [`crate::scene::MapScene`].
    #[serde(skip)]
    pub(crate) pending_actor_graphic_writes: Vec<(i32, String)>,
    /// Effective WOLF behavior-adjustment version (`動作バージョン調整`, `Game.dat` `word[15]`
    /// when `100..10_000` else `word[18]`; `None` falls back to `Sys[115]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_version: Option<i16>,
    /// Deterministic base clock seconds since `2026-01-01 00:00:00 UTC` (`tick_count / 60`),
    /// combined with `Sys[75]` / `Sys[83]` offset to populate `Sys[77..=82]`.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub clock_base_secs: i64,
    /// Optional local timezone offset in seconds applied to `Sys[77..=82]` when `Sys[75] == 0`
    /// (local time); ignored when `Sys[75] != 0` (UTC/GMT mode). Defaults to `0` (deterministic UTC).
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub local_tz_offset_secs: i32,
    /// Game Language ID derived from `Game.dat configuration[17]` (`op=124 0x3000 sel 24`,
    /// `0x9FDBB9`: `[1, 1, 6, 5, 4, 2, 3]`, default `1` = JP).
    #[serde(
        default = "default_game_language_id",
        skip_serializing_if = "is_default_game_language_id"
    )]
    pub game_language_id: i32,
    /// Whether this title uses UTF-8 (`GameConfig::is_utf8`; `false` for legacy CP932 WOLF 2.x).
    #[serde(default = "default_true_world", skip_serializing_if = "is_true_world")]
    pub is_utf8: bool,
    /// Whether `Game.dat configuration[37] >= 1` enables automatic string↔int coercion in `op=250`.
    #[serde(default, skip_serializing_if = "is_false_world")]
    pub db_250_type_coercion: bool,
    /// Whether `Game.dat configuration[40] == 1` maps Numpad diagonal keys (`1/3/7/9`) to 2-axis input.
    #[serde(default, skip_serializing_if = "is_false_world")]
    pub numpad_diagonal_enabled: bool,
    /// String variables written while `Sys[150] == 1` (escape expansion disabled) that must be
    /// retroactively expanded on next read/write after `Sys[150]` returns to `0` (`sub_42BDA0`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dirty_unexpanded_strings: BTreeSet<StringVarAddress>,
    /// Transient script-written mouse coordinates (`Sys[71]`/`Sys[72]`), cleared whenever the host
    /// reports a changed pointer coordinate.
    #[serde(skip)]
    pub(crate) script_mouse_override: Option<[Option<i32>; 2]>,
    /// Transient deduplicated compat diagnostics emitted during world reads/writes and drained by `Vm::tick`.
    #[serde(skip)]
    pub(crate) pending_compat_diagnostics: Vec<Diagnostic>,
    /// Transient bounded LRU cache of decoded RGBA images for 60Hz `op=122` `GET_IMAGE_ARGB` /
    /// `LOAD_IMAGE_TO_XY` queries; invalidated when `SAVE_PNG_FROM_XY` writes a file.
    #[serde(skip)]
    image_rgba_cache: std::collections::VecDeque<(String, std::sync::Arc<DecodedRgbaImage>)>,
}

const fn default_text_spacing_scale() -> i32 {
    32
}

const fn default_game_language_id() -> i32 {
    1
}

const fn default_true_world() -> bool {
    true
}

impl Default for WorldState {
    fn default() -> Self {
        let mut systems = Slots::new();
        // Default download status idle (`Sys[48] = 1`; `0` = in progress, `-1` = failed),
        // OS mouse pointer visible (`Sys[74] = 1`), WOLF audio master volumes (`100%`),
        // and WOLF 3.72 native boot telemetry/control defaults (`sub_948750` / `sub_949380`).
        systems.set_number(48, 1);
        systems.set_number(74, 1);
        systems.set_number(85, 0);
        systems.set_number(100, 100);
        systems.set_number(101, 100);
        systems.set_number(102, 100);
        systems.set_number(113, 0);
        systems.set_number(134, 1);
        systems.set_number(135, 1);
        systems.set_number(136, 1000);
        systems.set_number(140, 0);
        systems.set_number(143, 0);
        systems.set_number(150, 0);
        systems.set_number(163, 1);
        Self {
            databases: DatabaseBank::new(),
            globals: Slots::new(),
            commons: Slots::new(),
            events: BTreeMap::new(),
            map_events: BTreeMap::new(),
            systems,
            rng: WolfRng::new(1),
            execution_mode: ExecutionMode::Strict,
            active_map_id: None,
            actor_props: BTreeMap::new(),
            actor_graphics: BTreeMap::new(),
            actor_names: BTreeMap::new(),
            common_event_names: BTreeMap::new(),
            default_line_spacing: 0,
            spacing_scale: 32,
            default_char_spacing_squeeze: 0,
            icon_table: BTreeMap::new(),
            xy_arrays_num: BTreeMap::new(),
            xy_arrays_str: BTreeMap::new(),
            dirty_audio_sys_vars: 0,
            dirty_camera_sys_vars: 0,
            pending_actor_graphic_writes: Vec::new(),
            behavior_version: None,
            clock_base_secs: 0,
            local_tz_offset_secs: 0,
            game_language_id: 1,
            is_utf8: true,
            db_250_type_coercion: false,
            numpad_diagonal_enabled: false,
            dirty_unexpanded_strings: BTreeSet::new(),
            script_mouse_override: None,
            pending_compat_diagnostics: Vec::new(),
            image_rgba_cache: std::collections::VecDeque::new(),
        }
    }
}

/// Outcome returned by [`WorldState::execute_database_command_with_outcome`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbCommandOutcome {
    /// Set when a Read-mode `250` command targets a `9_100_000..=9_199_999`
    /// (`VarAddress::ActorProp`) destination so the VM can apply the mutation to the live `MapScene`.
    pub actor_write: Option<(i32, u8, i32)>,
    /// Optional `(diagnostic_code, message)` emitted in [`ExecutionMode::Compat`] when a `250`
    /// command targets an out-of-bounds database bank/type/row/field (Read degrades to `0`/`""`;
    /// Mutable/User Write degrades to a bounds-checked no-op).
    pub warning: Option<(&'static str, String)>,
}

fn is_db_oob_error(err: &WorldError) -> bool {
    matches!(
        err,
        WorldError::InvalidField { .. }
            | WorldError::MissingCell(_)
            | WorldError::MissingType { .. }
            | WorldError::MissingBank(_)
            | WorldError::DatabaseNameLookup(_)
    )
}

fn is_250_oob_error(err: &WorldError) -> bool {
    is_db_oob_error(err) || matches!(err, WorldError::InvalidCommand { opcode: 250, .. })
}

/// Decoded RGBA image tuple `(width, height, rgba_bytes)` returned by `AssetHost::decode_image_rgba`.
type DecodedRgbaImage = (u32, u32, Vec<u8>);

/// Optional live runtime subsystem references passed into `op=122` (`0x40200` / `0x500`)
/// special queries that inspect pictures, map tiles/events, or save caches.
#[derive(Default)]
pub struct SpecialQueryContext<'a> {
    pub pictures: Option<&'a crate::picture::PictureManager>,
    pub scene: Option<&'a mut crate::scene::MapScene>,
    pub save_read_cache: Option<&'a mut crate::save::SaveReadCache>,
}

/// Native WOLF `Sys[84]` (`画面サイズ`, IDA `sub_9D08D0 case 84`) screen-size class:
/// `0` = `320×240`, `1` = `640×480`, `2` = `800×600`, `-1` = any other custom/HD resolution
/// (so HD games like `1024×576` fall back to `Sys[116]×Sys[117]` instead of clipping to `800px`).
pub const fn wolf_screen_size_class(viewport: [u32; 2]) -> i32 {
    match viewport {
        [320, 240] => 0,
        [640, 480] => 1,
        [800, 600] => 2,
        _ => -1,
    }
}

/// Native WOLF DirectInput keycode (`Sys[52..=54] - 100`) to display name (`SysS[1..=3]`,
/// IDA `Game.exe 3.72` `sub_93FBD0`).
pub const fn wolf_dik_key_label(dik: u8) -> &'static str {
    match dik {
        1 => "ESC",
        2 => "1",
        3 => "2",
        4 => "3",
        5 => "4",
        6 => "5",
        7 => "6",
        8 => "7",
        9 => "8",
        10 => "9",
        11 => "0",
        12 => "-",
        13 => "^",
        14 => "BS",
        15 => "TAB",
        16 => "Q",
        17 => "W",
        18 => "E",
        19 => "R",
        20 => "T",
        21 => "Y",
        22 => "U",
        23 => "I",
        24 => "O",
        25 => "P",
        26 => "@",
        27 => "[",
        28 => "Enter",
        29 => "L-Ctrl",
        30 => "A",
        31 => "S",
        32 => "D",
        33 => "F",
        34 => "G",
        35 => "H",
        36 => "J",
        37 => "K",
        38 => "L",
        39 => ";",
        40 => ":",
        42 => "L-Shift",
        43 => "]",
        44 => "Z",
        45 => "X",
        46 => "C",
        47 => "V",
        48 => "B",
        49 => "N",
        50 => "M",
        51 => ",",
        52 => ".",
        53 => "/",
        54 => "R-Shift",
        55 => "Num *",
        56 => "L-Alt",
        57 => "SPACE",
        58 => "Caps",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        69 => "NumLock",
        70 => "Scroll",
        71 => "Num 7",
        72 => "Num 8",
        73 => "Num 9",
        74 => "Num -",
        75 => "Num 4",
        76 => "Num 5",
        77 => "Num 6",
        78 => "Num +",
        79 => "Num 1",
        80 => "Num 2",
        81 => "Num 3",
        82 => "Num 0",
        83 => "Num .",
        87 => "F11",
        88 => "F12",
        125 => "\\",
        144 => "^",
        145 => "@",
        146 => ":",
        156 => "Num Enter",
        157 => "R-Ctrl",
        181 => "Num /",
        184 => "R-Alt",
        197 => "Pause",
        199 => "HOME",
        200 => "↑",
        201 => "PageUp",
        203 => "←",
        205 => "→",
        207 => "END",
        208 => "↓",
        209 => "PageDown",
        210 => "INS",
        211 => "DEL",
        _ => "???",
    }
}

/// Native WOLF gamepad button code (`Sys[55..=57]` in `301..=320`) to display name (`SysS[4..=6]`,
/// IDA `Game.exe 3.72` `sub_9A57D0` / `0xC4DF60`).
pub const fn wolf_pad_button_label(code: i32) -> &'static str {
    match code {
        301 => "ボタン1",
        302 => "ボタン2",
        303 => "ボタン3",
        304 => "ボタン4",
        305 => "ボタン5",
        306 => "ボタン6",
        307 => "ボタン7",
        308 => "ボタン8",
        309 => "ボタン9",
        310 => "ボタン10",
        311 => "ボタン11",
        312 => "ボタン12",
        313 => "ボタン13",
        314 => "ボタン14",
        315 => "ボタン15",
        316 => "ボタン16",
        317 => "ボタン17",
        318 => "ボタン18",
        319 => "ボタン19",
        320 => "ボタン20",
        _ => "",
    }
}

impl WorldState {
    /// Creates a new `WorldState` with deterministic default seed (`1`) and `100%` audio master volumes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a compact save-snapshot clone omitting unmodified `System`/`User` database tables.
    pub fn clone_for_snapshot(&self) -> Self {
        Self {
            databases: self.databases.to_snapshot_bank(),
            globals: self.globals.clone(),
            commons: self.commons.clone(),
            events: self.events.clone(),
            map_events: self.map_events.clone(),
            systems: self.systems.clone(),
            rng: self.rng,
            execution_mode: self.execution_mode,
            active_map_id: self.active_map_id,
            actor_props: self.actor_props.clone(),
            actor_graphics: self.actor_graphics.clone(),
            actor_names: self.actor_names.clone(),
            common_event_names: self.common_event_names.clone(),
            default_line_spacing: self.default_line_spacing,
            spacing_scale: self.spacing_scale,
            default_char_spacing_squeeze: self.default_char_spacing_squeeze,
            icon_table: BTreeMap::new(),
            xy_arrays_num: self.xy_arrays_num.clone(),
            xy_arrays_str: self.xy_arrays_str.clone(),
            dirty_audio_sys_vars: 0,
            dirty_camera_sys_vars: 0,
            pending_actor_graphic_writes: Vec::new(),
            behavior_version: self.behavior_version,
            clock_base_secs: self.clock_base_secs,
            local_tz_offset_secs: self.local_tz_offset_secs,
            game_language_id: self.game_language_id,
            is_utf8: self.is_utf8,
            db_250_type_coercion: self.db_250_type_coercion,
            numpad_diagonal_enabled: self.numpad_diagonal_enabled,
            dirty_unexpanded_strings: self.dirty_unexpanded_strings.clone(),
            script_mouse_override: None,
            pending_compat_diagnostics: Vec::new(),
            image_rgba_cache: std::collections::VecDeque::new(),
        }
    }

    /// Reads WOLF's rich-text color palette from `SysDatabase` type 12 (rows `0..N`, RGB fields
    /// `0..=2` clamped to `0..=255`). Falls back to [`crate::rich_text::DEFAULT_TEXT_PALETTE`]
    /// when `SysDatabase` type 12 is absent or empty.
    pub fn text_color_palette(&self) -> Vec<[u8; 3]> {
        let Ok(rows) = self.databases.row_count(DatabaseKind::System, 12) else {
            return crate::rich_text::DEFAULT_TEXT_PALETTE.to_vec();
        };
        if rows <= 0 {
            return crate::rich_text::DEFAULT_TEXT_PALETTE.to_vec();
        }
        let mut colors = Vec::with_capacity(rows as usize);
        for row in 0..(rows as usize) {
            let r = self
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 12,
                    row,
                    field: 0,
                })
                .unwrap_or(255)
                .clamp(0, 255) as u8;
            let g = self
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 12,
                    row,
                    field: 1,
                })
                .unwrap_or(255)
                .clamp(0, 255) as u8;
            let b = self
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 12,
                    row,
                    field: 2,
                })
                .unwrap_or(255)
                .clamp(0, 255) as u8;
            colors.push([r, g, b]);
        }
        if colors.is_empty() {
            crate::rich_text::DEFAULT_TEXT_PALETTE.to_vec()
        } else {
            colors
        }
    }

    /// Switches active map storage, saving the outgoing map's event self-variables into
    /// `map_events` and restoring the incoming map's event self-variables.
    pub fn set_active_map(&mut self, map_id: u32) {
        if self.active_map_id == Some(map_id) {
            return;
        }
        if let Some(prev_map) = self.active_map_id {
            let prev_events = std::mem::take(&mut self.events);
            for (event_id, slots) in prev_events {
                self.map_events.insert((prev_map, event_id), slots);
            }
        }
        let mut next_events = BTreeMap::new();
        let keys: Vec<(u32, u32)> = self
            .map_events
            .keys()
            .copied()
            .filter(|&(m, _)| m == map_id)
            .collect();
        for key in keys {
            if let Some(slots) = self.map_events.remove(&key) {
                next_events.insert(key.1, slots);
            }
        }
        self.events = next_events;
        self.active_map_id = Some(map_id);
    }

    /// Reads an arbitrary map event self variable, checking active map first and persisted maps second.
    pub fn map_event_number(&self, map_id: u32, event_id: u32, slot: i32) -> i32 {
        if self.active_map_id == Some(map_id) {
            self.events.get(&event_id).map_or(0, |s| s.number(slot))
        } else {
            self.map_events
                .get(&(map_id, event_id))
                .map_or(0, |s| s.number(slot))
        }
    }

    /// Writes a map event self variable for an explicit `(map_id, event_id, slot)`.
    pub fn set_map_event_number(&mut self, map_id: u32, event_id: u32, slot: i32, value: i32) {
        if self.active_map_id == Some(map_id) {
            self.events
                .entry(event_id)
                .or_default()
                .set_number(slot, value);
        } else {
            self.map_events
                .entry((map_id, event_id))
                .or_default()
                .set_number(slot, value);
        }
    }

    /// Reads a numeric variable from any WOLF bank.
    pub fn read_number(&self, addr: VarAddress, ctx: VarContext) -> Result<i32, WorldError> {
        match addr {
            VarAddress::Global(idx) => Ok(self.globals.number(idx)),
            VarAddress::Event(slot) => {
                let event_id = ctx.event_id.ok_or(WorldError::MissingEventContext(slot))?;
                if let Some(origin_map) = ctx.map_id
                    && self
                        .active_map_id
                        .is_some_and(|active| active != origin_map)
                {
                    Ok(self
                        .map_events
                        .get(&(origin_map, event_id))
                        .map_or(0, |s| s.number(slot)))
                } else {
                    Ok(self.events.get(&event_id).map_or(0, |s| s.number(slot)))
                }
            }
            VarAddress::MapEvent { event, slot } => {
                Ok(self.events.get(&event).map_or(0, |s| s.number(slot)))
            }
            VarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                Ok(self.commons.number(key))
            }
            VarAddress::System(110) => Ok(self.rng.state() as i32),
            VarAddress::System(idx) => Ok(self.systems.number(idx)),
            VarAddress::RandomMax(max) => {
                let bound = (max.max(0) as u32).saturating_add(1);
                Ok((self.rng.state() % bound) as i32)
            }
            VarAddress::ActorProp { actor_slot, field } => {
                let actor_id = resolve_actor_slot(actor_slot, ctx);
                Ok(actor_id
                    .and_then(|id| self.actor_props.get(&id))
                    .and_then(|props| props.get(usize::from(field)).copied())
                    .unwrap_or(0))
            }
            VarAddress::Database(db) => match self.databases.read_number(db) {
                Ok(n) => Ok(n),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat && is_db_oob_error(&err) =>
                {
                    Ok(0)
                }
                Err(err) => Err(err),
            },
            VarAddress::String(str_addr) => {
                let text = self.read_string_with_ctx(str_addr, ctx)?;
                Ok(WolfInteger::parse_native_integer(&text)?)
            }
        }
    }

    /// Writes a numeric variable, applying GamePro `9E8230` system-variable clamping and
    /// key/pad collision exchange (`Sys[52..=57]`).
    pub fn write_number(
        &mut self,
        addr: VarAddress,
        value: i32,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        match addr {
            VarAddress::Global(idx) => {
                self.globals.set_number(idx, value);
                Ok(())
            }
            VarAddress::Event(slot) => {
                let event_id = ctx.event_id.ok_or(WorldError::MissingEventContext(slot))?;
                if let Some(origin_map) = ctx.map_id
                    && self
                        .active_map_id
                        .is_some_and(|active| active != origin_map)
                {
                    self.map_events
                        .entry((origin_map, event_id))
                        .or_default()
                        .set_number(slot, value);
                } else {
                    self.events
                        .entry(event_id)
                        .or_default()
                        .set_number(slot, value);
                }
                Ok(())
            }
            VarAddress::MapEvent { event, slot } => {
                self.events
                    .entry(event)
                    .or_default()
                    .set_number(slot, value);
                Ok(())
            }
            VarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                self.commons.set_number(key, value);
                Ok(())
            }
            VarAddress::System(idx) => self.write_system_number(idx, value),
            VarAddress::RandomMax(_) | VarAddress::ActorProp { .. } => Ok(()),
            VarAddress::Database(db) => {
                match self
                    .databases
                    .write_mutable(db, DatabaseValue::Number(value))
                {
                    Ok(()) => Ok(()),
                    Err(err)
                        if db.kind != DatabaseKind::System
                            && self.execution_mode == ExecutionMode::Compat
                            && is_db_oob_error(&err) =>
                    {
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            }
            VarAddress::String(str_addr) => Err(WorldError::Arithmetic(
                ArithmeticError::StringAddressNotNumeric(encode_string_addr_hint(str_addr)),
            )),
        }
    }

    /// Computes native WOLF default screen coordinates for `Sys[1..=4]` when initialized at boot
    /// or reset to `-1` (`Circle.exe` `0x43f958`, `A_Long_Stroll.exe` `0x43e0d4`, `Drago Noka` `0x44551f`):
    /// - `Sys[1]` = `tile_size / 2` (`8` @16px, `16` @32px, `20` @40px)
    /// - `Sys[2]` = `floor(tile_size * 9.5)` = `(tile_size * 19) / 2` (`152` @16px, `304` @32px, `380` @40px)
    /// - `Sys[3]` = `tile_size * 10` (`160` @16px, `320` @32px, `400` @40px)
    /// - `Sys[4]` = `170 / screen_divisor` (`85` when viewport is `320×240`, `170` otherwise)
    pub fn default_ui_coord(&self, idx: i32) -> i32 {
        let raw_tile = self.systems.number(118);
        let tile = if raw_tile > 0 { raw_tile } else { 32 };
        let vw = self.systems.number(116).max(1);
        let vh = self.systems.number(117).max(1);
        let custom_res = wolf_screen_size_class([vw as u32, vh as u32]) < 0;
        let small_screen = vw == 320 && vh == 240;
        match idx {
            1 => tile / 2,
            2 => (tile * 19) / 2,
            3 => tile * 10,
            4 => {
                if small_screen {
                    85
                } else {
                    170
                }
            }
            // IDA `sub_949380`: `Sys[5]` pause cursor X & `Sys[6]` pause cursor Y offset.
            5 => {
                if custom_res {
                    vw / 2
                } else {
                    tile * 10
                }
            }
            6 => {
                if custom_res {
                    ((vh as f64) * 4.3 / 15.0) as i32
                } else {
                    ((tile as f64) * 4.3) as i32
                }
            }
            _ => 0,
        }
    }

    /// Native WOLF 2.30+ (`sub_949380`) default `Sys[26]`/`Sys[27]` choice window padding (`-999`
    /// on `< 230`, `min(vw, vh) / 30` on custom resolutions, `14 / base_draw_scale` otherwise).
    pub fn default_choice_margin(&self, base_draw_scale: u32) -> i32 {
        let eff_ver = self.effective_behavior_version();
        if eff_ver > 0 && eff_ver < 230 {
            return -999;
        }
        let vw = self.systems.number(116).max(1);
        let vh = self.systems.number(117).max(1);
        if wolf_screen_size_class([vw as u32, vh as u32]) < 0 {
            vw.min(vh) / 30
        } else {
            14 / base_draw_scale.max(1) as i32
        }
    }

    /// Initializes native WOLF boot defaults on `self.systems` (`Sys[1..=4]`, `Sys[8..=11]`,
    /// `Sys[14..=20]`, `Sys[25]`, `Sys[31..=32]`, `Sys[37]`, `Sys[52..=57]`, `Sys[61]`, `Sys[65]`,
    /// `Sys[74]`, `Sys[84]`, `Sys[87..=91]`, `Sys[100..=102]`, `Sys[111]`, `Sys[116..=118]`,
    /// `Sys[125]`, `Sys[129..=130]`, and `SysS[1..=6]`).
    ///
    /// Used when synthesizing a fresh default `WorldState` (e.g. `op=222` targeting an absent
    /// settings/save file such as `SaveData99.sav`) so subsequent `op=221` reads never return
    /// zeroed key bindings (`Sys[52..=57]`) or muted audio volumes (`Sys[100..=102]`).
    pub fn apply_native_boot_sys_defaults(&mut self, viewport: [u32; 2], tile_size: i32) {
        let vw = viewport[0].max(1);
        let vh = viewport[1].max(1);
        let effective_tile = if tile_size > 0 { tile_size } else { 32 };
        let screen_size_class = wolf_screen_size_class([vw, vh]);
        let default_sys8 = if vw >= 800 {
            28
        } else if vw >= 640 {
            22
        } else {
            12
        };

        self.systems.set_number(116, vw as i32);
        self.systems.set_number(117, vh as i32);
        self.systems.set_number(118, effective_tile);
        for idx in 1..=6 {
            let resolved = self.default_ui_coord(idx);
            self.systems.set_number(idx, resolved);
        }
        let choice_margin = self.default_choice_margin(if vw == 320 && vh == 240 { 2 } else { 1 });
        self.systems.set_number(26, choice_margin);
        self.systems.set_number(27, choice_margin);
        self.systems.set_number(7, 0);
        self.systems.set_number(8, default_sys8);
        self.systems.set_number(9, 120);
        self.systems.set_number(10, 1);
        self.systems.set_number(11, 1_000_000);
        self.systems.set_number(14, 1);
        self.systems.set_number(15, 25);
        self.systems.set_number(16, 15);
        self.systems.set_number(17, -1);
        self.systems.set_number(18, -1);
        self.systems.set_number(19, -1);
        self.systems.set_number(20, -1);
        self.systems.set_number(22, 0);
        self.systems.set_number(25, -1);
        self.systems.set_number(31, 60);
        self.systems.set_number(32, 60);
        self.systems.set_number(37, 1);
        for (slot, code) in [
            (52_i32, 144_i32),
            (53, 145),
            (54, 146),
            (55, 301),
            (56, 302),
            (57, 303),
        ] {
            self.systems.set_number(slot, code);
        }
        self.systems.set_number(61, -1);
        self.systems.set_number(62, 0);
        self.systems.set_number(63, 0);
        self.systems.set_number(64, 0);
        self.systems.set_number(65, 255);
        self.systems.set_number(74, 1);
        self.systems.set_number(84, screen_size_class);
        self.systems.set_number(85, 0);
        for slot in 87..=91 {
            self.systems.set_number(slot, -1);
        }
        for slot in 100..=102 {
            self.systems.set_number(slot, 100);
        }
        self.systems.set_number(111, 1);
        self.systems.set_number(113, 0);
        self.systems.set_number(120, 0);
        self.systems.set_number(125, 5);
        self.systems.set_number(129, 100);
        self.systems.set_number(130, 100);
        self.systems.set_number(131, 0);
        self.systems.set_number(132, 0);
        self.systems.set_number(134, 1);
        self.systems.set_number(135, 1);
        self.systems.set_number(136, 1000);
        self.systems.set_number(140, 0);
        self.systems.set_number(143, 0);
        self.systems.set_number(150, 0);
        self.systems.set_number(163, 1);
        for (slot, label) in [
            (1_i32, "Z"),
            (2, "X"),
            (3, "C"),
            (4, "ボタン1"),
            (5, "ボタン2"),
            (6, "ボタン3"),
        ] {
            if self.systems.string(slot).is_empty() {
                let _ = self.systems.set_string(slot, label.to_owned());
            }
        }
    }

    /// Applies IDA-verified `9E8230` / WOLF 3.72 `sub_9CF060` clamping, read-only guards,
    /// and key/pad collision exchange rules for `Sys[idx]` writes.
    pub fn write_system_number(&mut self, idx: i32, value: i32) -> Result<(), WorldError> {
        // Read-only telemetry & Game.dat config slots (`sub_9CF060` -> `def_9CF087` silent no-op).
        if matches!(
            idx,
            12 | 13
                | 20
                | 24
                | 31
                | 32
                | 35
                | 39
                | 43..=47
                | 51
                | 69
                | 70
                | 76..=82
                | 84
                | 85
                | 108
                | 111..=119
                | 121
                | 143
                | 155..=160
        ) {
            return Ok(());
        }
        if (1..=4).contains(&idx) && value == -1 {
            let resolved = self.default_ui_coord(idx);
            self.systems.set_number(idx, resolved);
            return Ok(());
        }
        if matches!(idx, 26 | 27) {
            let eff_ver = self.effective_behavior_version();
            if eff_ver > 0 && eff_ver < 230 {
                return Ok(());
            }
            self.systems.set_number(idx, value);
            return Ok(());
        }
        if idx == 34 {
            // `Sys[34]` (`ｷｬﾗ表示Y補正`, WOLF 3.72 `sub_9CF060`): clamped to `[1 - tile_px, 0]`.
            let raw_tile = self.systems.number(118);
            let tile = if raw_tile > 0 { raw_tile } else { 32 };
            self.systems.set_number(34, value.clamp(1 - tile, 0));
            return Ok(());
        }
        if idx == 136 {
            // `Sys[136]` (`精密ｳｨﾝﾄﾞｳ拡大率[0.1%]`, `-1` = auto -> `1000`, else `[100, 1_000_000]`).
            let clamped = if value < 0 {
                1000
            } else {
                value.clamp(100, 1_000_000)
            };
            self.systems.set_number(136, clamped);
            return Ok(());
        }
        if idx == 138 {
            if (0..=2).contains(&value) {
                self.systems.set_number(idx, value);
            }
            return Ok(());
        }
        if (52..=57).contains(&idx) {
            // GamePro.exe `0x9b15e0` (`0x9b1632..0x9b163e` pad, `0x9b18fa..0x9b190d` keyboard) &
            // IDA `sub_9A57D0` / `sub_93FBD0`: invalid key/pad codes are ignored; valid writes
            // swap collisions within the group and immediately sync `SysS[1..=6]` display labels.
            let group_base = if idx < 55 { 52 } else { 55 };
            let valid = if group_base == 52 {
                (100..=355).contains(&value)
            } else {
                (301..=320).contains(&value)
            };
            if !valid {
                return Ok(());
            }
            let old = self.systems.number(idx);
            for other in group_base..group_base + 3 {
                if other != idx && self.systems.number(other) == value {
                    self.systems.set_number(other, old);
                    self.sync_binding_label(other, old);
                }
            }
            self.systems.set_number(idx, value);
            self.sync_binding_label(idx, value);
            return Ok(());
        }
        if idx == 110 {
            // Native `942820` / `SetSysVar(110)`: sync Park–Miller RNG seed (`1..=2_147_483_646`).
            let raw = (value as u32) % 2_147_483_647;
            let seed = if raw == 0 { 1 } else { raw };
            self.rng.set_state(seed);
            self.systems.set_number(110, seed as i32);
            return Ok(());
        }
        if idx == 71 || idx == 72 {
            self.systems.set_number(idx, value);
            let slot = self.script_mouse_override.get_or_insert([None, None]);
            slot[(idx - 71) as usize] = Some(value);
            return Ok(());
        }
        if idx == 93 {
            self.dirty_audio_sys_vars |= 0x10;
        } else if idx == 94 {
            self.dirty_audio_sys_vars |= 0x20;
        } else if (95..=98).contains(&idx) {
            self.dirty_audio_sys_vars |= 1u8 << (idx - 95);
        }
        if (104..=105).contains(&idx) {
            self.dirty_camera_sys_vars |= 1u8 << (idx - 104);
        }
        let normalized = match idx {
            5 | 6 | 36 | 40 | 41 => i32::from(value as i16),
            33 => value.clamp(0, 2),
            38 | 42 => value.clamp(0, 3),
            75 | 122 | 127 | 134 | 135 | 140 | 150 | 163 => value.clamp(0, 1),
            93 | 94 => value.clamp(-255, 255),
            100..=102 => value.max(0),
            125 => value.clamp(1, 10),
            _ => value,
        };
        self.systems.set_number(idx, normalized);
        if idx == 75 || idx == 83 {
            // Native `Game.exe` `0x442301..0x442506`: `Sys[75]` (UTC/GMT mode) & `Sys[83]` (signed
            // seconds offset) immediately affect subsequent same-tick reads of `Sys[77..=82]`.
            self.refresh_clock_sys_vars();
        }
        Ok(())
    }

    /// Synchronizes `SysS[1..=6]` (`キー/パッド設定表示名`) from a `Sys[52..=57]` key/pad code.
    pub fn sync_binding_label(&mut self, sys_idx: i32, code: i32) {
        let label = if (52..=54).contains(&sys_idx) && (100..=355).contains(&code) {
            wolf_dik_key_label((code - 100) as u8)
        } else if (55..=57).contains(&sys_idx) && (301..=320).contains(&code) {
            wolf_pad_button_label(code)
        } else {
            return;
        };
        let _ = self.systems.set_string(sys_idx - 51, label.to_owned());
    }

    /// Returns effective behavior version (`動作バージョン調整`, `Game.exe` `dword_A8890C`),
    /// preferring `Game.dat` `behavior_version` and falling back to `Sys[115]`.
    pub fn effective_behavior_version(&self) -> i32 {
        self.behavior_version
            .map(i32::from)
            .unwrap_or_else(|| self.systems.number(115))
    }

    /// Updates the deterministic base clock (`tick_count / 60` seconds since `2026-01-01 00:00:00`)
    /// and refreshes `Sys[77..=82]` (`Year`, `Month`, `Day`, `Hour`, `Minute`, `Second`).
    pub fn sync_deterministic_clock(&mut self, tick_count: u64) {
        self.clock_base_secs = (tick_count / 60) as i64;
        self.refresh_clock_sys_vars();
    }

    /// Recomputes `Sys[77..=82]` from `clock_base_secs + Sys[83]` (honoring `Sys[75]` UTC vs
    /// `local_tz_offset_secs` & `Sys[83]` offset per native `Game.exe` `0x442301..0x442506`
    /// without touching the OS wall clock).
    pub fn refresh_clock_sys_vars(&mut self) {
        // Epoch `2026-01-01 00:00:00` corresponds to civil day `20_454` since `1970-01-01`.
        const EPOCH_2026_DAYS: i64 = 20_454;
        let offset_secs = i64::from(self.systems.number(83));
        let tz_secs = if self.systems.number(75) != 0 {
            0
        } else {
            i64::from(self.local_tz_offset_secs)
        };
        let shifted = self
            .clock_base_secs
            .saturating_add(offset_secs)
            .saturating_add(tz_secs);
        let day_offset = shifted.div_euclid(86_400);
        let secs_in_day = shifted.rem_euclid(86_400);
        let hour = (secs_in_day / 3_600) as i32;
        let min = ((secs_in_day % 3_600) / 60) as i32;
        let sec = (secs_in_day % 60) as i32;
        // Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian for any signed day).
        let z = EPOCH_2026_DAYS.saturating_add(day_offset) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let mut year = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as i32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
        if month <= 2 {
            year += 1;
        }
        self.systems.set_number(77, year as i32);
        self.systems.set_number(78, month);
        self.systems.set_number(79, day);
        self.systems.set_number(80, hour);
        self.systems.set_number(81, min);
        self.systems.set_number(82, sec);
    }

    /// Reads a string variable (`S[n]`, `SysS[n]`, common self `5..=9`, or actor graphic `9_1xx_xx9`).
    pub fn read_string(&self, addr: StringVarAddress) -> Result<String, WorldError> {
        self.read_string_with_ctx(addr, VarContext::default())
    }

    /// Reads a string variable with active event context for `9_190_009` ("this event" graphic),
    /// retroactively expanding any string marked dirty while `Sys[150] == 1` once `Sys[150] == 0`.
    pub fn read_string_with_ctx(
        &self,
        addr: StringVarAddress,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        let raw = match addr {
            StringVarAddress::Global(idx) => self.globals.string(idx).to_owned(),
            StringVarAddress::System(idx) => self.systems.string(idx).to_owned(),
            StringVarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                self.commons.string(key).to_owned()
            }
            StringVarAddress::ActorGraphic(actor_slot) => {
                let actor_id = resolve_actor_slot(actor_slot, ctx);
                actor_id
                    .and_then(|id| self.actor_graphics.get(&id))
                    .cloned()
                    .unwrap_or_default()
            }
        };
        if self.systems.number(150) == 0
            && self.dirty_unexpanded_strings.contains(&addr)
            && raw.contains('\\')
        {
            let cleaned = raw.replace('\r', "");
            let mut visiting = Vec::new();
            if let Some(key) = expansion_key_for_string_addr(addr) {
                visiting.push(key);
            }
            return self.expand_text_with_stack(&cleaned, ctx, &mut visiting, 0);
        }
        Ok(raw)
    }

    /// Materializes any dirty unexpanded string written while `Sys[150] == 1` once `Sys[150] == 0`,
    /// persisting the expanded result back into storage and clearing its dirty flag (`sub_9EB7A0`).
    pub fn flush_dirty_string_if_needed(
        &mut self,
        addr: StringVarAddress,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        if self.systems.number(150) == 0 && self.dirty_unexpanded_strings.contains(&addr) {
            let expanded = self.read_string_with_ctx(addr, ctx)?;
            self.write_string_with_ctx(addr, expanded, ctx)?;
        }
        Ok(())
    }

    /// Writes a string variable (`S[n]`, `SysS[n]`, common self `5..=9`, or actor graphic `9_1xx_xx9`).
    pub fn write_string(
        &mut self,
        addr: StringVarAddress,
        value: String,
    ) -> Result<(), WorldError> {
        self.write_string_with_ctx(addr, value, VarContext::default())
    }

    /// Writes a string variable with active event context so `9_190_009` ("this event" graphic)
    /// resolves against `ctx.event_id` and queues live [`crate::scene::MapScene`] updates
    /// (`Game.exe` `sub_43C920` `0x43d324..0x43d3f0` + `sub_47E790`).
    pub fn write_string_with_ctx(
        &mut self,
        addr: StringVarAddress,
        value: String,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        check_string_limit(&value)?;
        if self.systems.number(150) != 0 {
            self.dirty_unexpanded_strings.insert(addr);
        } else {
            self.dirty_unexpanded_strings.remove(&addr);
        }
        match addr {
            StringVarAddress::Global(idx) => self.globals.set_string(idx, value),
            StringVarAddress::System(idx) => self.systems.set_string(idx, value),
            StringVarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                self.commons.set_string(key, value)
            }
            StringVarAddress::ActorGraphic(actor_slot) => {
                if let Some(actor_id) = resolve_actor_slot(actor_slot, ctx) {
                    self.actor_graphics.insert(actor_id, value.clone());
                    self.pending_actor_graphic_writes.push((actor_id, value));
                }
                Ok(())
            }
        }
    }

    /// Resolves a raw WOLF numeric operand: `< 1_000_000` is a literal integer, `>= 1_000_000`
    /// is resolved as a variable address in `ctx`.
    ///
    /// In [`ExecutionMode::Compat`], reading a relative common-self variable (`1_600_000..=1_699_999`)
    /// outside a common event (`ctx.common_event == None`) or an unmapped numeric address gap
    /// (`[4_000_000..8_000_000)` / `[9_200_000..1_000_000_000)` excl. `9_9xx`/`15_xxx`, IDA `sub_9CB460`)
    /// degrades cleanly to `0`, matching native WOLF.
    pub fn resolve_operand(&self, raw: i32, ctx: VarContext) -> Result<i32, WorldError> {
        if raw < 1_000_000 {
            return Ok(raw);
        }
        match decode_address(raw, ctx.common_event) {
            Ok(addr) => self.read_number(addr, ctx),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                Ok(0)
            }
            Err(ArithmeticError::InvalidAddress(a))
                if self.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(a) =>
            {
                Ok(0)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Mutable variant of [`Self::resolve_operand`] that advances [`Self::rng`] when evaluating
    /// inline random operands (`8_000_000..=8_999_999`) and records aggregated compat diagnostics
    /// when reading unmapped numeric address gaps (`sub_9CB460`).
    pub fn resolve_operand_mut(&mut self, raw: i32, ctx: VarContext) -> Result<i32, WorldError> {
        if raw < 1_000_000 {
            return Ok(raw);
        }
        let addr = match decode_address(raw, ctx.common_event) {
            Ok(addr) => addr,
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                return Ok(0);
            }
            Err(ArithmeticError::InvalidAddress(a))
                if self.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(a) =>
            {
                self.record_unmapped_numeric_diag(a, "read");
                return Ok(0);
            }
            Err(err) => return Err(err.into()),
        };
        if let VarAddress::RandomMax(max) = addr {
            return Ok(self.rng.random_inclusive(0, max.max(0))?);
        }
        self.read_number(addr, ctx)
    }

    pub(crate) fn record_unmapped_numeric_diag(&mut self, addr: i32, op_kind: &str) {
        let bank = addr / 1_000_000;
        push_diagnostic_dedup(
            &mut self.pending_compat_diagnostics,
            Diagnostic::new(
                DiagnosticSeverity::Warning,
                "UNMAPPED_NUMERIC_ADDRESS",
                format!(
                    "unmapped WOLF numeric address bank {bank}M ({op_kind}) ignored in compat mode"
                ),
                None,
            ),
        );
    }

    /// Resolves a raw WOLF encoded address into text (for string operands / expansion).
    ///
    /// In [`ExecutionMode::Compat`], out-of-bounds DB addresses, relative common-self
    /// variables (`1_600_000..=1_699_999`) read outside a common event (`ctx.common_event == None`),
    /// and unmapped numeric address gaps degrade cleanly to `""` / `"0"`, matching native WOLF.
    pub fn read_encoded_as_text(
        &self,
        encoded: i32,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        if let Some(db) = DatabaseAddress::decode(encoded) {
            return match self.databases.read_text(db) {
                Ok(text) => Ok(text),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat && is_db_oob_error(&err) =>
                {
                    Ok(String::new())
                }
                Err(err) => Err(err),
            };
        }
        match decode_string_address(encoded, ctx.common_event) {
            Ok(str_addr) => return self.read_string_with_ctx(str_addr, ctx),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                return Ok(String::new());
            }
            Err(_) => {}
        }
        match decode_address(encoded, ctx.common_event) {
            Ok(addr) => Ok(self.read_number(addr, ctx)?.to_string()),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                Ok("0".to_owned())
            }
            Err(ArithmeticError::InvalidAddress(a))
                if self.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(a) =>
            {
                Ok("0".to_owned())
            }
            Err(ArithmeticError::InvalidAddress(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                // Native Game.exe 3.72 `sub_9CC2F0` (`0x9cc46a`) / `woditor.wasm:f2854`:
                // unmapped or negative string-arg addresses (e.g. `0x8C00B100` / `0x8C005BA4`)
                // silently return literal `"<<ERROR>>"` without faulting.
                Ok("<<ERROR>>".to_owned())
            }
            Err(err) => Err(err.into()),
        }
    }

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

    fn expand_text_with_stack(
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
                let mut parts = payload.splitn(3, ':');
                let (Some(t_raw), Some(r_raw), f_opt) = (parts.next(), parts.next(), parts.next())
                else {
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
                        Err(_) => {
                            self.resolve_type_name_expanded(db_kind, t_raw.trim(), ctx, depth)?
                        }
                    };
                    let row = match r_raw.trim().parse::<usize>() {
                        Ok(n) => n,
                        Err(_) => self.resolve_row_name_expanded(
                            db_kind,
                            type_id,
                            r_raw.trim(),
                            ctx,
                            depth,
                        )?,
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
                    Err(err)
                        if self.execution_mode == ExecutionMode::Compat
                            && is_db_oob_error(&err) =>
                    {
                        Ok((String::new(), None))
                    }
                    Err(err) => Err(err),
                }
            }
            ExpansionKind::XyNum => {
                let parts: Vec<&str> = if payload.contains(':') {
                    payload.split(':').collect()
                } else {
                    payload.split(',').collect()
                };
                if parts.len() < 3 {
                    return Ok(("0".to_owned(), None));
                }
                let id = WolfInteger::parse_native_integer(parts[0].trim()).unwrap_or(0);
                let x = WolfInteger::parse_native_integer(parts[1].trim()).unwrap_or(-1);
                let y = WolfInteger::parse_native_integer(parts[2].trim()).unwrap_or(-1);
                let val = if x >= 0 && y >= 0 {
                    self.xy_arrays_num
                        .get(&id)
                        .and_then(|rows| rows.get(&(x as u32)))
                        .and_then(|row| row.get(&(y as u32)))
                        .copied()
                        .unwrap_or(0)
                } else {
                    0
                };
                Ok((val.to_string(), None))
            }
            ExpansionKind::XyStr => {
                let parts: Vec<&str> = if payload.contains(':') {
                    payload.split(':').collect()
                } else {
                    payload.split(',').collect()
                };
                if parts.len() < 3 {
                    return Ok(("0".to_owned(), None));
                }
                let name = parts[0];
                let x = WolfInteger::parse_native_integer(parts[1].trim()).unwrap_or(-1);
                let y = WolfInteger::parse_native_integer(parts[2].trim()).unwrap_or(-1);
                let val = if x >= 0 && y >= 0 {
                    self.xy_arrays_str
                        .get(name)
                        .and_then(|rows| rows.get(&(x as u32)))
                        .and_then(|row| row.get(&(y as u32)))
                        .copied()
                        .unwrap_or(0)
                } else {
                    0
                };
                Ok((val.to_string(), None))
            }
        }
    }

    /// Reads a direct WOLF `250` operand as its native [`DatabaseValue`] (DB ref, string variable
    /// such as `S[n]`/`\cself[5..=9]`/`SysS[n]`/`ActorGraphic`, or numeric variable/literal).
    fn read_250_operand(&self, raw: i32, ctx: VarContext) -> Result<DatabaseValue, WorldError> {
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

        // Resolve the 3 selectors (numeric operand or name string in `strings[i+1]`).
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
                        opcode: 250,
                        reason: format!("missing 250 name selector string at index {}", i + 1),
                    })?
                    .as_str();
                DatabaseValue::Text(self.expand_text(raw_name, ctx)?)
            } else {
                DatabaseValue::Number(self.resolve_operand(cmd.args[i], ctx)?)
            };
        }

        // Write mode: handle `-2` reset before normal cell resolution.
        // Native WOLF allows runtime in-memory `250` writes to both Mutable and User databases;
        // System database remains strictly read-only. In `Compat` mode, out-of-bounds target
        // writes on Mutable/User degrade to a bounds-checked no-op + Warning diagnostic.
        if mode == 0x0000 {
            if kind == DatabaseKind::System {
                return Err(WorldError::ReadOnlyBank(kind));
            }
            let is_reset_table = matches!(selectors[1], DatabaseValue::Number(-2));
            let is_reset_row = !is_reset_table && matches!(selectors[2], DatabaseValue::Number(-2));
            let incoming = if is_reset_table || is_reset_row {
                None
            } else {
                Some(match source_mode {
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
                })
            };

            let write_res = (|| -> Result<(), WorldError> {
                let type_id = self.resolve_db_type_compat(kind, &selectors[0], cmd.args[0], ctx)?;
                if is_reset_table {
                    return self.databases.reset_table(kind, type_id, None);
                }
                let row =
                    self.resolve_db_row_compat(kind, type_id, &selectors[1], cmd.args[1], ctx)?;
                if is_reset_row {
                    return self.databases.reset_table(kind, type_id, Some(row));
                }
                let field =
                    self.resolve_db_field_compat(kind, type_id, &selectors[2], cmd.args[2], ctx)?;
                let address = DatabaseAddress {
                    kind,
                    type_id,
                    row,
                    field,
                };
                let current = self.databases.value_before_mutable_write(address)?;
                let updated = apply_db_operator(
                    current,
                    incoming.unwrap(),
                    operator,
                    address,
                    self.db_250_type_coercion,
                )?;
                self.databases.write_mutable(address, updated)
            })();

            return match write_res {
                Ok(()) => Ok(DbCommandOutcome::default()),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat && is_250_oob_error(&err) =>
                {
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
            };
        }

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
            .read_250_source(kind, &selectors, cmd, ctx)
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
            self.databases.write_mutable(db_dst, updated)?;
            Ok(DbCommandOutcome {
                actor_write: None,
                warning,
            })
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

    fn resolve_db_type_compat(
        &self,
        kind: DatabaseKind,
        sel: &DatabaseValue,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match sel {
            DatabaseValue::Number(n) => {
                usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                    opcode: 250,
                    reason: format!("negative 250 type selector {n}"),
                })
            }
            DatabaseValue::Text(name) => {
                match self.resolve_type_name_expanded(kind, name, ctx, 0) {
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
        selectors: &[DatabaseValue; 3],
        cmd: &RawCommand,
        ctx: VarContext,
    ) -> Result<(usize, DatabaseValue), WorldError> {
        let type_id = self.resolve_db_type_compat(kind, &selectors[0], cmd.args[0], ctx)?;
        let val = match (&selectors[1], &selectors[2]) {
            (DatabaseValue::Number(-3), DatabaseValue::Number(-3)) => match &selectors[0] {
                DatabaseValue::Number(_) => {
                    let raw_name = self.databases.type_name(kind, type_id)?;
                    DatabaseValue::Text(self.expand_text(&raw_name, ctx)?)
                }
                DatabaseValue::Text(_) => DatabaseValue::Number(
                    i32::try_from(type_id)
                        .map_err(|_| WorldError::DatabaseLimit("type index exceeds i32".into()))?,
                ),
            },
            (row_sel, DatabaseValue::Number(-3)) => {
                let row = self.resolve_db_row_with_ctx(kind, type_id, row_sel, ctx)?;
                match row_sel {
                    DatabaseValue::Number(_) => {
                        // GamePro `A234C3 -> 947C80 -> 94FC50`: expand control/var refs in row name.
                        let raw_name = self.databases.row_name(kind, type_id, row)?;
                        DatabaseValue::Text(self.expand_text(&raw_name, ctx)?)
                    }
                    DatabaseValue::Text(_) => {
                        DatabaseValue::Number(i32::try_from(row).map_err(|_| {
                            WorldError::DatabaseLimit("row index exceeds i32".into())
                        })?)
                    }
                }
            }
            (DatabaseValue::Number(-3), field_sel) => {
                let field = self.resolve_db_field_with_ctx(kind, type_id, field_sel, ctx)?;
                match field_sel {
                    DatabaseValue::Number(_) => {
                        let raw_name = self.databases.field_name(kind, type_id, field)?;
                        DatabaseValue::Text(self.expand_text(&raw_name, ctx)?)
                    }
                    DatabaseValue::Text(_) => {
                        DatabaseValue::Number(i32::try_from(field).map_err(|_| {
                            WorldError::DatabaseLimit("field index exceeds i32".into())
                        })?)
                    }
                }
            }
            (DatabaseValue::Number(-1), _) => {
                DatabaseValue::Number(self.databases.row_count(kind, type_id)?)
            }
            (_, DatabaseValue::Number(-1)) => {
                DatabaseValue::Number(self.databases.field_count(kind, type_id)?)
            }
            (row_sel, field_sel) => {
                let row = self.resolve_db_row_compat(kind, type_id, row_sel, cmd.args[1], ctx)?;
                let field =
                    self.resolve_db_field_compat(kind, type_id, field_sel, cmd.args[2], ctx)?;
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
                    DatabaseValue::Text(s) => DatabaseValue::Text(self.expand_text(&s, ctx)?),
                }
            }
        };
        Ok((type_id, val))
    }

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
            0x200 => DatabaseKind::User,
            _ => DatabaseKind::User,
        };
        let type_id = if (flags & 0x10000) != 0 {
            let raw_name = cmd.strings.get(1).map(|s| s.as_str()).unwrap_or("");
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
        let raw_path = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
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

    fn total_xy_array_cells(&self) -> usize {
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

        enum XyKey {
            Num(i32),
            Str(String),
        }
        let key = if (flags & 0x10000) != 0 {
            let raw_name = cmd.strings.get(1).map(|s| s.as_str()).unwrap_or("");
            XyKey::Str(self.expand_text(raw_name, ctx)?)
        } else if decode_string_address(cmd.args[0], ctx.common_event).is_ok()
            || DatabaseAddress::decode(cmd.args[0]).is_some_and(|db| {
                matches!(self.databases.read_value(db), Ok(DatabaseValue::Text(_)))
            })
        {
            XyKey::Str(self.read_encoded_as_text(cmd.args[0], ctx)?)
        } else {
            XyKey::Num(self.resolve_operand(cmd.args[0], ctx)?)
        };

        let raw_x = self.resolve_operand(cmd.args[1], ctx)?;
        let raw_y = self.resolve_operand(cmd.args[2], ctx)?;

        if mode == 0x0000 {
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
                    let raw_text = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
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
            return Ok(DbCommandOutcome::default());
        }

        // Read / Size mode (`0x1000`)
        let arg4 = *cmd.args.get(4).ok_or_else(|| WorldError::InvalidCommand {
            opcode: 255,
            reason: "255 read mode requires 5 args".into(),
        })?;
        let dst_raw = if source_mode == 1 {
            self.resolve_operand(arg4, ctx)?
        } else {
            arg4
        };
        let rows_opt = match &key {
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
            return Ok(DbCommandOutcome::default());
        }
        let max_rows = cmd
            .args
            .get(4)
            .map(|&a| self.resolve_operand(a, ctx))
            .transpose()?
            .unwrap_or(0);
        if max_rows <= 0 {
            return Ok(DbCommandOutcome::default());
        }
        let key_str_opt = if (flags & 0x10000) != 0 {
            let raw_name = cmd.strings.get(1).map(|s| s.as_str()).unwrap_or("");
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
        let raw_path = cmd.strings.first().map(|s| s.as_str()).unwrap_or("");
        let path = self.expand_text(raw_path, ctx)?;
        if path.trim().is_empty() {
            return Ok(DbCommandOutcome::default());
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
            if let Some(store) = save_store.as_deref_mut() {
                store.write_named(&normalized, payload.as_bytes())?;
            }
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
            return Ok(DbCommandOutcome::default());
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
            let raw_name = cmd.strings.get(1).map(|s| s.as_str()).unwrap_or("");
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

        if y_axis {
            let x = arg1 as u32;
            let y_idx = arg2 as u32;
            let table = match key_str_opt {
                Some(k) => self.xy_arrays_str.entry(k).or_default(),
                None => self.xy_arrays_num.entry(key_num).or_default(),
            };
            let Some(row) = table.get_mut(&x) else {
                return Ok(DbCommandOutcome::default());
            };
            match mode {
                // Insert `count` zeroed cells at `y_idx`, shifting `y >= y_idx` up by `count`.
                0 => {
                    if arg4 <= 0 {
                        return Ok(DbCommandOutcome::default());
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
                        return Ok(DbCommandOutcome::default());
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
                        return Ok(DbCommandOutcome::default());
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
            return Ok(DbCommandOutcome::default());
        }

        // X-axis (whole rows): `x_idx = arg1`, `count_or_src = arg4`, `sort_col = arg2`.
        let x_idx = arg1 as u32;
        let table = match key_str_opt {
            Some(k) => self.xy_arrays_str.entry(k).or_default(),
            None => self.xy_arrays_num.entry(key_num).or_default(),
        };
        match mode {
            // Insert `count` empty rows at `x_idx`, shifting `x >= x_idx` up by `count`.
            0 => {
                if arg4 <= 0 {
                    return Ok(DbCommandOutcome::default());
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
                    return Ok(DbCommandOutcome::default());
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
                    return Ok(DbCommandOutcome::default());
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
        Ok(DbCommandOutcome::default())
    }

    fn resolve_db_row_compat(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match self.resolve_db_row_with_ctx(kind, type_id, sel, ctx) {
            Ok(idx) => Ok(idx),
            Err(err)
                if self.execution_mode == ExecutionMode::Compat
                    && matches!(sel, DatabaseValue::Text(_)) =>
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

    fn resolve_db_field_compat(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match self.resolve_db_field_with_ctx(kind, type_id, sel, ctx) {
            Ok(idx) => Ok(idx),
            Err(err)
                if self.execution_mode == ExecutionMode::Compat
                    && matches!(sel, DatabaseValue::Text(_)) =>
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

    fn resolve_type_name_expanded(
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

    fn resolve_row_name_expanded(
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

    fn resolve_field_name_expanded(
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

    fn resolve_db_row_with_ctx(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match sel {
            DatabaseValue::Number(n) => {
                usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                    opcode: 250,
                    reason: format!("negative 250 row selector {n}"),
                })
            }
            DatabaseValue::Text(name) => {
                self.resolve_row_name_expanded(kind, type_id, name, ctx, 0)
            }
        }
    }

    fn resolve_db_field_with_ctx(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match sel {
            DatabaseValue::Number(n) => {
                usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                    opcode: 250,
                    reason: format!("negative 250 field selector {n}"),
                })
            }
            DatabaseValue::Text(name) => {
                self.resolve_field_name_expanded(kind, type_id, name, ctx, 0)
            }
        }
    }

    /// Executes WOLF native opcode `122` (String Operation & Virtual File Read/Write/Exists).
    ///
    /// Matches GamePro `A0E170` flag layout:
    /// - `args[0]`: destination variable address (string variable or numeric variable for atoi)
    /// - `args[1]`: packed flags:
    ///   - `op = flags & 0x0F00`:
    ///     - `0x000`: set (`=`)
    ///     - `0x100`: append (`+=`)
    ///     - `0x200`: extract first line (non-destructive)
    ///     - `0x300`: consume first line from source string variable
    ///     - `0x400`: consume first UTF-8 character from source string variable
    ///     - `0x500`: read virtual file via [`SaveStore`] with fallback to read-only [`AssetHost`]
    ///       (auto-detecting UTF-8/Shift-JIS/GBK/Big5 and stripping CR; `"<NoFile>"` if missing),
    ///       or `<<GET_FILE_EXIST>>` query against [`SaveStore`] and [`AssetHost`]
    ///     - `0x600`: write virtual file via [`SaveStore`] (rejecting `BasicData/*.dat`/`.project`)
    ///     - `0x700`: list directory entries via [`AssetHost`]
    ///     - `0x800`: remove all occurrences of `pattern` (restarting scan from index 0)
    ///     - `0x900`: replace all occurrences of `pattern` with `replacement`
    ///     - `0xA00`: slice before delimiter (writes `"<<NotFound>>"` if absent)
    ///     - `0xB00`: slice after delimiter (writes `"<<NotFound>>"` if absent)
    ///   - `source_mode = flags & 0x0F`: `0` literal (`strings[0]`), `1` variable (`args[2]`),
    ///     `2` numeric-to-string (`args[2]`)
    ///   - `flags & 0x40200 == 0x40200`: special `<<GET_FILE_EXIST>>` check against [`SaveStore`]
    ///     and [`AssetHost`]
    pub fn execute_string_command(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
    ) -> Result<(), WorldError> {
        self.execute_string_command_with_assets(cmd, ctx, save_store, None)
    }

    /// Executes WOLF native opcode `122` with optional [`AssetHost`] for read-only VFS reads
    /// (`0x500`), `<<GET_FILE_EXIST>>` queries (`0x500`/`0x40200`), and directory listing (`0x700`).
    pub fn execute_string_command_with_assets(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        self.execute_string_command_with_context(
            cmd,
            ctx,
            save_store,
            assets,
            SpecialQueryContext::default(),
        )
    }

    /// Executes WOLF native opcode `122` with full subsystem context (`PictureManager`, `MapScene`,
    /// `SaveReadCache`) for WOLF 3.5+ `0x40200` / `0x500` special queries.
    pub fn execute_string_command_with_context(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        mut save_store: Option<&mut (dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
        mut query_ctx: SpecialQueryContext<'_>,
    ) -> Result<(), WorldError> {
        if cmd.opcode != 122 || cmd.args.len() < 2 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("expected at least 2 args for 122, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[1] as u32;
        let dst_raw = if (flags & 0x10) != 0 {
            self.resolve_operand(cmd.args[0], ctx)?
        } else {
            cmd.args[0]
        };
        let op = flags & 0x0F00;
        let source_mode = flags & 0x0F;

        // Keyboard text input (`source_mode == 3`, IDA `A11379..A071DB`):
        // In non-interactive / headless contexts, preserve prefilled text (`0x2000`) clamped to
        // `args[2]` (`4..=5000`) and set `Sys[39] = 0` (accepted), or write `""` and set
        // `Sys[39] = -1` (cancelable `0x1000`) / `0` (non-cancelable).
        if source_mode == 3 {
            let limit = cmd
                .args
                .get(2)
                .map(|&a| self.resolve_operand(a, ctx))
                .transpose()?
                .unwrap_or(16)
                .clamp(4, 5000) as usize;
            let prefill = (flags & 0x2000) != 0;
            let can_cancel = (flags & 0x1000) != 0;
            if prefill {
                let existing = self.read_122_destination_text(dst_raw, ctx)?;
                let trimmed: String = existing.chars().take(limit).collect();
                self.write_122_destination(dst_raw, trimmed, ctx)?;
                self.systems.set_number(39, 0);
            } else {
                self.write_122_destination(dst_raw, String::new(), ctx)?;
                self.systems.set_number(39, if can_cancel { -1 } else { 0 });
            }
            return Ok(());
        }

        // WOLF 3.x extended string-op bank (`flags & 0x40000 != 0`, GamePro `0x9fe159..0x9ffa20`
        // & WOLF 3.72 `sub_9F6850`):
        // Must dispatch BEFORE standard `0x500` (file read) / `0x600` (file write) so `0x40500`
        // (regex find-all) and `0x40600` (regex capture group 1) are never misrouted to file I/O.
        if (flags & 0x40000) != 0 {
            match op {
                0x000 => {
                    // Strip special WOLF rich-text control codes (`0x40000`/`0x40001`/`0x40002`,
                    // WOLF 3.72 `sub_9F6850` -> `sub_424440` + `sub_93F4B0` on `ver >= 356`, #45).
                    let src_text = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                    let escape_backslashes = self.effective_behavior_version() >= 356;
                    let stripped = strip_wolf_special_codes(&src_text, escape_backslashes);
                    check_string_limit(&stripped)?;
                    return self.write_122_destination(dst_raw, stripped, ctx);
                }
                0x100 => {
                    // Consume last 1 UTF-8 character (`0x40100`/`0x40101`/`0x40102`,
                    // GamePro `0x9fe61f..0x9fe806`: `に↓から最後1文字切り出し(+↓文ｶｯﾄ)`):
                    // writes the trailing character into `dst_raw`, and when the source is a
                    // consumable string variable (`source_mode == 1`), writes the remaining
                    // prefix back into `src_var`.
                    let (src_text, src_var) =
                        self.read_122_consumable_source(cmd, source_mode, ctx)?;
                    let (prefix, last) = split_last_char(&src_text);
                    let prefix = prefix.to_owned();
                    let last = last.to_owned();
                    if let Some(var) = src_var {
                        self.write_string_with_ctx(var, prefix, ctx)?;
                    }
                    return self.write_122_destination(dst_raw, last, ctx);
                }
                0x200 => {
                    // WOLF 2.x/3.5+ Special Query (`0x40200`, IDA `kalwud_372` `sub_A14BB0`).
                    let query = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                    if self.eval_122_special_query(
                        dst_raw,
                        &query,
                        ctx,
                        save_store.as_deref_mut(),
                        assets.as_deref_mut(),
                        &mut query_ctx,
                    )? {
                        return Ok(());
                    }
                    if query.starts_with("<<") {
                        return Err(WorldError::InvalidCommand {
                            opcode: 122,
                            reason: format!("unsupported 122 special text query {query:?}"),
                        });
                    }
                    return self.eval_122_file_exists(
                        dst_raw,
                        &query,
                        ctx,
                        save_store,
                        assets.as_deref(),
                    );
                }
                0x300 => {
                    // Custom-delimiter split-cut (`0x40300`/`0x40301`/`0x40302`, IDA `kalwud_exe/Game.exe`
                    // `sub_9F6850` `0x9f9870..0x9f99f8` & `LABEL_587` `0x9fab75..0x9fabe5`):
                    // Splits source at first occurrence of delimiter (`strings[1]` / `args[3]`):
                    // writes head to `dst_raw` and (when `source_mode == 1`) writes tail back into
                    // the source string variable. When delimiter is absent or empty, leaves `src_var`
                    // untouched and writes `"<<NotFound>>"` to `dst_raw` (fixes `Itsuka Mita Yume`
                    // `CE#941` & `RIMWING` `CE#92` infinite loops!).
                    let (src_text, src_var) =
                        self.read_122_consumable_source(cmd, source_mode, ctx)?;
                    let delim_mode = (flags >> 4) & 0x0F;
                    let delim = self.resolve_122_source(cmd, delim_mode, 1, 3, ctx)?;
                    if !delim.is_empty()
                        && let Some(pos) = src_text.find(&delim)
                    {
                        let head = src_text[..pos].to_owned();
                        let tail = src_text[pos + delim.len()..].to_owned();
                        if let Some(var) = src_var {
                            self.write_string_with_ctx(var, tail, ctx)?;
                        }
                        return self.write_122_destination(dst_raw, head, ctx);
                    }
                    return self.write_122_destination(dst_raw, "<<NotFound>>".to_owned(), ctx);
                }
                0x400 => {
                    // Regex replace (`0x40400`, GamePro `0x9ff6eb..0x9ff870`):
                    // Replaces all regex matches of `pattern` with `replacement` (`$&`/`$0`/`$1..$9`/`$$`)
                    // on destination text, then expands variable tokens (`0x9ff845`).
                    let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                    let rep_mode = (flags >> 4) & 0x0F;
                    let replacement = self.resolve_122_source(cmd, rep_mode, 1, 3, ctx)?;
                    let current = self.read_122_destination_text(dst_raw, ctx)?;
                    let replaced = wolf_regex_replace(&current, &pattern, &replacement)?;
                    let expanded = self.expand_text(&replaced, ctx)?;
                    return self.write_122_destination(dst_raw, expanded, ctx);
                }
                0x500 => {
                    // Regex extract all capture groups (`0x40500`, IDA `kalwud_372` `sub_9F6850`
                    // `0x9f9e39..0x9fa3f8`): runs up to 1000 non-overlapping searches, collects
                    // capture groups `1..smatch.size()` (up to 100 total entries), joins with
                    // `"\n"`, then expands variable tokens (`sub_937D70`).
                    let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                    let current = self.read_122_destination_text(dst_raw, ctx)?;
                    let captures = wolf_regex_find_all_captures(&current, &pattern, 1000, 100);
                    let joined = captures.join("\n");
                    check_string_limit(&joined)?;
                    let expanded = self.expand_text(&joined, ctx)?;
                    return self.write_122_destination(dst_raw, expanded, ctx);
                }
                0x600 => {
                    // Regex search capture group 1 (`0x40600`, IDA `kalwud_372` `sub_9F6850`
                    // `0x9f9add..0x9f9cda`): extracts capture group 1 from first match (or `""`),
                    // then expands variable tokens (`sub_937D70`).
                    let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                    let current = self.read_122_destination_text(dst_raw, ctx)?;
                    let captured = wolf_regex_search(&current, &pattern)
                        .and_then(|m| m.group(&current, 1).map(str::to_owned))
                        .unwrap_or_default();
                    let expanded = self.expand_text(&captured, ctx)?;
                    return self.write_122_destination(dst_raw, expanded, ctx);
                }
                other => {
                    return Err(WorldError::InvalidCommand {
                        opcode: 122,
                        reason: format!("unsupported extended 122 string operation 0x4{other:04x}"),
                    });
                }
            }
        }

        // Virtual file read (`0x500`) & write (`0x600`):
        // - `0x500` handles `<<GET_FILE_EXIST>>` / `<<GET_DIRECTORY_EXIST>>` / `<<GET_MAPEV_FILENAME>>`
        //   queries (WOLF 2.x/3.x `flags = 0x500/0x501`) as well as text reads from `SaveStore` first,
        //   falling back to read-only `AssetHost` (VFS, stripping an optional leading `Data/` prefix)
        //   with legacy CJK auto-decoding and CR stripping (`94FE82..94FEC3`).
        if op == 0x500 {
            let path = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
            if path.starts_with("<<") {
                if self.eval_122_special_query(
                    dst_raw,
                    &path,
                    ctx,
                    save_store.as_deref_mut(),
                    assets.as_deref_mut(),
                    &mut query_ctx,
                )? {
                    return Ok(());
                }
                return Err(WorldError::InvalidCommand {
                    opcode: 122,
                    reason: format!("unsupported 122 special text query {path:?}"),
                });
            }
            // Native `Game.exe` (`sub_459540`, `0x45a794..0x45a96a`): only rejects paths with `:`
            // or `..`; an empty filename fails `FileOpen("")` cleanly and yields `"<NoFile>"`.
            if path.trim().is_empty() {
                return self.write_122_destination(dst_raw, "<NoFile>".to_owned(), ctx);
            }
            let normalized = normalize_virtual_save_path(&path)?;
            if save_store.is_none() && assets.is_none() {
                return Err(WorldError::MissingSaveStore(format!("read {normalized}")));
            }
            let bytes = if let Some(store) = save_store
                && let Some(saved_bytes) = store.read_named(&normalized)?
            {
                Some(saved_bytes)
            } else if let Some(host) = assets
                && let Some(candidate) = resolve_vfs_candidate(host, &normalized)
            {
                Some(host.read_bytes(&candidate)?)
            } else {
                None
            };
            let encoding = match cmd
                .args
                .get(3)
                .map(|&a| self.resolve_operand(a, ctx))
                .transpose()?
                .unwrap_or(0)
            {
                1 => wolf_data::TextEncoding::Utf8,
                2 => wolf_data::TextEncoding::Cp932,
                _ => wolf_data::TextEncoding::Auto,
            };
            let content = match bytes {
                Some(raw) => {
                    let decoded = wolf_data::decode_text_document(&raw, encoding).0;
                    decoded
                        .strip_prefix('\u{feff}')
                        .unwrap_or(&decoded)
                        .replace('\r', "")
                }
                None => "<NoFile>".to_owned(),
            };
            check_string_limit(&content)?;
            return self.write_122_destination(dst_raw, content, ctx);
        }
        if op == 0x600 {
            let path = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
            if path.trim().is_empty() {
                return Ok(());
            }
            let normalized = normalize_virtual_save_path(&path)?;
            reject_protected_write_path(&normalized)?;
            let payload = if let Ok(str_addr) = decode_string_address(dst_raw, ctx.common_event) {
                self.read_string_with_ctx(str_addr, ctx)?
            } else {
                self.resolve_operand(dst_raw, ctx)?.to_string()
            };
            // GamePro.exe `0x9fd6c8..0x9fd7bd`: optional 4th arg `args[3]` selects output text
            // encoding (`0` = UTF-8 without BOM, `1` = UTF-8 with BOM `EF BB BF`, `2` = legacy/UTF-8).
            let encoding_code = cmd
                .args
                .get(3)
                .map(|&a| self.resolve_operand(a, ctx))
                .transpose()?
                .unwrap_or(0);
            let store = save_store
                .ok_or_else(|| WorldError::MissingSaveStore(format!("write {normalized}")))?;
            if encoding_code == 1 && !payload.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]) {
                let mut with_bom = Vec::with_capacity(3 + payload.len());
                with_bom.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
                with_bom.extend_from_slice(payload.as_bytes());
                store.write_named(&normalized, &with_bom)?;
            } else {
                store.write_named(&normalized, payload.as_bytes())?;
            }
            return Ok(());
        }
        // Directory file listing (`0x700`): collects matching entries from `AssetHost::list_paths`.
        if op == 0x700 {
            let folder = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
            let norm_folder = folder
                .trim()
                .replace('\\', "/")
                .trim_start_matches('/')
                .trim_end_matches('/')
                .to_ascii_lowercase();
            let stripped_data = norm_folder
                .strip_prefix("data/")
                .or_else(|| (norm_folder == "data").then_some(""))
                .unwrap_or(&norm_folder);
            let mut matched: Vec<String> = Vec::new();
            if let Some(host) = assets {
                for raw_path in host.list_paths() {
                    let norm_path = raw_path.replace('\\', "/");
                    let lower = norm_path.to_ascii_lowercase();
                    let rel = if stripped_data.is_empty() {
                        Some(norm_path.as_str())
                    } else if let Some(rest) = lower.strip_prefix(&format!("{stripped_data}/")) {
                        Some(&norm_path[norm_path.len() - rest.len()..])
                    } else {
                        lower
                            .strip_prefix(&format!("{norm_folder}/"))
                            .map(|rest| &norm_path[norm_path.len() - rest.len()..])
                    };
                    if let Some(name) = rel
                        && !name.is_empty()
                        && !name.contains('/')
                    {
                        matched.push(name.to_owned());
                    }
                }
            }
            matched.sort();
            matched.dedup();
            let joined = matched.join("\n");
            check_string_limit(&joined)?;
            return self.write_122_destination(dst_raw, joined, ctx);
        }

        match op {
            0x000 => {
                // Set
                let val = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                self.write_122_destination(dst_raw, val, ctx)
            }
            0x100 => {
                // Append
                let rhs = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let mut current = self.read_122_destination_text(dst_raw, ctx)?;
                if current.len().saturating_add(rhs.len()) > MAX_STRING_BYTES {
                    return Err(WorldError::StringLimit {
                        limit: MAX_STRING_BYTES,
                    });
                }
                current.push_str(&rhs);
                self.write_122_destination(dst_raw, current, ctx)
            }
            0x200 => {
                // First line (non-destructive)
                let src = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let (line, _) = split_first_line(&src);
                self.write_122_destination(dst_raw, line.to_owned(), ctx)
            }
            0x300 => {
                // Consume first line from source string variable
                let (src_text, src_var) = self.read_122_consumable_source(cmd, source_mode, ctx)?;
                let (line, rest) = split_first_line(&src_text);
                let line = line.to_owned();
                let rest = rest.to_owned();
                if let Some(var) = src_var {
                    self.write_string_with_ctx(var, rest, ctx)?;
                }
                self.write_122_destination(dst_raw, line, ctx)
            }
            0x400 => {
                // Consume first UTF-8 character from source string variable
                let (src_text, src_var) = self.read_122_consumable_source(cmd, source_mode, ctx)?;
                let (head, rest) = split_first_char(&src_text);
                let head = head.to_owned();
                let rest = rest.to_owned();
                if let Some(var) = src_var {
                    self.write_string_with_ctx(var, rest, ctx)?;
                }
                self.write_122_destination(dst_raw, head, ctx)
            }
            0x800 => {
                // Remove all occurrences (restarting from 0 so newly formed matches also collapse)
                let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let mut current = self.read_122_destination_text(dst_raw, ctx)?;
                if !pattern.is_empty() {
                    while let Some(pos) = current.find(&pattern) {
                        current.replace_range(pos..pos + pattern.len(), "");
                    }
                }
                self.write_122_destination(dst_raw, current, ctx)
            }
            0x900 => {
                // Replace all occurrences of pattern (`strings[0]`/`args[2]`) with replacement (`strings[1]`/`args[3]`)
                let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let rep_mode = (flags >> 4) & 0x0F;
                let replacement = self.resolve_122_source(cmd, rep_mode, 1, 3, ctx)?;
                let current = self.read_122_destination_text(dst_raw, ctx)?;
                let replaced = if pattern.is_empty() {
                    current
                } else {
                    replace_bounded(&current, &pattern, &replacement)?
                };
                self.write_122_destination(dst_raw, replaced, ctx)
            }
            0xA00 | 0xB00 => {
                // Slice before (`0xA00`) or after (`0xB00`) delimiter; `<<NotFound>>` if absent.
                let delim = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let current = self.read_122_destination_text(dst_raw, ctx)?;
                let sliced = if delim.is_empty() {
                    "<<NotFound>>".to_owned()
                } else if let Some(pos) = current.find(&delim) {
                    if op == 0xA00 {
                        current[..pos].to_owned()
                    } else {
                        current[pos + delim.len()..].to_owned()
                    }
                } else {
                    "<<NotFound>>".to_owned()
                };
                self.write_122_destination(dst_raw, sliced, ctx)
            }
            other => Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("unsupported 122 string operation {other:#x}"),
            }),
        }
    }

    /// Writes a fallback string into a `122` destination variable during Compat-mode recovery.
    pub fn write_122_destination_compat(
        &mut self,
        dst_raw: i32,
        value: String,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        self.write_122_destination(dst_raw, value, ctx)
    }

    /// Helper for `op=122` interactive text input (`Vm` reads prefill/backup before entering wait).
    pub fn read_122_destination_text_public(
        &self,
        dst_raw: i32,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        self.read_122_destination_text(dst_raw, ctx)
    }

    fn eval_122_special_query(
        &mut self,
        dst_raw: i32,
        query: &str,
        ctx: VarContext,
        mut save_store: Option<&mut (dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
        query_ctx: &mut SpecialQueryContext<'_>,
    ) -> Result<bool, WorldError> {
        if let Some(stripped) = query.strip_prefix("<<GET_FILE_EXIST>>") {
            self.eval_122_file_exists(dst_raw, stripped, ctx, save_store, assets.as_deref())?;
            return Ok(true);
        }
        if let Some(stripped) = query.strip_prefix("<<GET_DIRECTORY_EXIST>>") {
            self.eval_122_dir_exists(
                dst_raw,
                stripped,
                ctx,
                save_store.is_some(),
                assets.as_deref(),
            )?;
            return Ok(true);
        }
        if let Some((with_layer, rest)) = query
            .strip_prefix("<<GET_MAPEV_FILENAME_WITH_LAYER>>")
            .map(|r| (true, r))
            .or_else(|| {
                query
                    .strip_prefix("<<GET_MAPEV_FILENAME>>")
                    .map(|r| (false, r))
            })
        {
            // WOLF 3.72 `sub_A14BB0` (`0xA16122` / `0xA163AA`): `id <= -2` looks up Player (`-2`) /
            // Party (`-3..=-7`), `id >= 0` looks up MapEvent `id`, `-1` or missing actors yield
            // `<<NotFound>>`. Tile events emit `"<TILE><tile_id+32>"`, multi-layer actors join
            // with `"\n"`, and `_WITH_LAYER` prefixes each line with `"<layer>:"`.
            let id = WolfInteger::parse_native_integer(rest.trim()).unwrap_or(-1);
            let result = if id <= -2 || id >= 0 {
                if let Some(sc) = query_ctx.scene.as_deref() {
                    match sc.actor_overlay_layers(id) {
                        Some(layers) if !layers.is_empty() => {
                            if with_layer {
                                layers
                                    .into_iter()
                                    .map(|(layer, gfx)| format!("{layer}:{gfx}"))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            } else {
                                layers
                                    .into_iter()
                                    .map(|(_, gfx)| gfx)
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            }
                        }
                        Some(_) => String::new(),
                        None => "<<NotFound>>".to_owned(),
                    }
                } else {
                    match self.actor_graphics.get(&id) {
                        Some(gfx) if with_layer => format!("0:{gfx}"),
                        Some(gfx) => gfx.clone(),
                        None => "<<NotFound>>".to_owned(),
                    }
                }
            } else {
                "<<NotFound>>".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_MAPEVENT_NAME_FROM_ID>>") {
            // GamePro.exe `0xa1b228..0xa1b2af` & `0xa1b99f`: looks up MapEvent `id`'s name,
            // returning `<<NotFound>>` when absent or negative.
            let trimmed = rest.trim();
            let result = if trimmed.is_empty() {
                "<<NotFound>>".to_owned()
            } else {
                WolfInteger::parse_native_integer(trimmed)
                    .ok()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(|id| self.actor_names.get(&id))
                    .cloned()
                    .unwrap_or_else(|| "<<NotFound>>".to_owned())
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_MAPEVENT_ID_FROM_NAME>>") {
            // WOLF 3.72 `sub_A14BB0`: exact match over active map event names, returns decimal ID or "-1".
            let result = self
                .actor_names
                .iter()
                .find(|(_, name)| name.as_str() == rest)
                .map_or_else(|| "-1".to_owned(), |(&id, _)| id.to_string());
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<SET_EVENT_NAME_ID=") {
            let result = if let Some((id_str, new_name)) = rest.split_once(">>") {
                if let Ok(id_i32) = WolfInteger::parse_native_integer(id_str.trim())
                    && let Ok(id) = u32::try_from(id_i32)
                {
                    let updated = query_ctx
                        .scene
                        .as_deref_mut()
                        .map_or(self.actor_names.contains_key(&id), |sc| {
                            sc.set_event_name(id, new_name.to_owned())
                        });
                    if updated {
                        self.actor_names.insert(id, new_name.to_owned());
                        "1 <<OK>>".to_owned()
                    } else {
                        "<<NotFound>>".to_owned()
                    }
                } else {
                    "<<NotFound>>".to_owned()
                }
            } else {
                "<<ERROR>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_COMMONEVENT_ID_FROM_NAME>>") {
            // Game.exe 3.691 `0xa0cbb4..0xa0cc7b`: searches common events by exact display name,
            // returning decimal ID when found or `"-1"` (`0xc2f0ec`) when absent.
            let result = self
                .common_event_names
                .iter()
                .find(|(_, name)| name.as_str() == rest)
                .map_or_else(|| "-1".to_owned(), |(&id, _)| id.to_string());
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_COMMONEVENT_NAME_FROM_ID>>") {
            let trimmed = rest.trim();
            let result = if trimmed.is_empty() {
                "<<NotFound>>".to_owned()
            } else {
                WolfInteger::parse_native_integer(trimmed)
                    .ok()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(|id| self.common_event_names.get(&id))
                    .cloned()
                    .unwrap_or_else(|| "<<NotFound>>".to_owned())
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if query == "<<GET_TITLE>>" {
            let title = self.systems.string(60).to_owned();
            self.write_122_destination(dst_raw, title, ctx)?;
            return Ok(true);
        }
        if query == "<<GET_TITLE_PLUS>>" {
            let title_plus = self.systems.string(80).to_owned();
            self.write_122_destination(dst_raw, title_plus, ctx)?;
            return Ok(true);
        }
        if query == "<<GET_MS_VOICE_PLAYING>>" {
            self.write_122_destination(dst_raw, "0".to_owned(), ctx)?;
            return Ok(true);
        }
        if query == "<<GET_MS_VOICE_LIST>>" {
            self.write_122_destination(dst_raw, String::new(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<MS_VOICE_PLAY") {
            // WOLF 3.72 `sub_A14BB0` (`0xA1A6F0..0xA1AB3B`): SAPI 5 TTS synthesis & playback.
            // Parses optional `/VOL=`, `/SPEED=`, `/VOICE=`, `/ABS` + `>>text`; recognized
            // browser/headless no-op returning `"1"` with zero warning/error.
            let result = if let Some((opts, _utterance)) = rest.split_once(">>") {
                let opts_slashed = if opts.starts_with('/') {
                    opts.to_owned()
                } else {
                    format!("/{opts}")
                };
                let _vol = extract_slash_tag(&opts_slashed, "/VOL=")
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(100);
                let _speed = extract_slash_tag(&opts_slashed, "/SPEED=")
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                let _voice = extract_slash_tag(&opts_slashed, "/VOICE=");
                let _abs = opts_slashed.contains("/ABS");
                "1".to_owned()
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Picture / Tileset introspection (#36, #39) ---
        if let Some(rest) = query.strip_prefix("<<GET_FILENAME_FROM_PICTURE>>") {
            let pic_id = WolfInteger::parse_native_integer(rest.trim()).unwrap_or(-1);
            let result = query_ctx
                .pictures
                .and_then(|p| p.picture_filename_for_query(pic_id))
                .unwrap_or("<<NotFound>>")
                .to_owned();
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_TILE_FILENAME>>") {
            let slot = WolfInteger::parse_native_integer(rest.trim())
                .ok()
                .and_then(|v| usize::try_from(v).ok());
            let result = slot
                .and_then(|s| {
                    query_ctx
                        .scene
                        .as_deref()
                        .and_then(|sc| sc.tileset_slot_filename(s))
                })
                .unwrap_or("<<NotFound>>")
                .to_owned();
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ String measurement & slicing (`kalwud_372` `sub_A14BB0`, #36) ---
        if let Some(rest) = query.strip_prefix("<<GET_STRING_WIDTH_COUNT>>") {
            self.write_122_destination(dst_raw, wolf_string_width_count(rest).to_string(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_STRING_BYTE_COUNT>>") {
            let byte_len = if self.is_utf8 {
                rest.len()
            } else {
                wolf_cp932_byte_len(rest)
            };
            self.write_122_destination(dst_raw, byte_len.to_string(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<CUT_STRING_WIDTH_COUNT=") {
            let result = if let Some((w_str, text)) = rest.split_once(">>") {
                let max_w = WolfInteger::parse_native_integer(w_str.trim())
                    .unwrap_or(0)
                    .max(0) as usize;
                wolf_cut_string_width_count(text, max_w)
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<CUT_STRING_") {
            let result = if let Some((bounds, text)) = rest.split_once(">>") {
                if let Some((s_str, e_str)) = bounds.split_once('_') {
                    let s = WolfInteger::parse_native_integer(s_str.trim()).unwrap_or(0);
                    let e = WolfInteger::parse_native_integer(e_str.trim()).unwrap_or(0);
                    wolf_cut_string_bytes(text, s, e)
                } else {
                    "<<Error>> Missing \"_\"".to_owned()
                }
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<CUT_LINE_STRING_") {
            let result = if let Some((bounds, text)) = rest.split_once(">>") {
                if let Some((s_str, e_str)) = bounds.split_once('_') {
                    let s = WolfInteger::parse_native_integer(s_str.trim()).unwrap_or(0);
                    let e = WolfInteger::parse_native_integer(e_str.trim()).unwrap_or(0);
                    wolf_cut_line_string(text, s, e)
                } else {
                    "<<Error>> Missing \"_\"".to_owned()
                }
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<AUTO_RETURN_STRING_WIDTH_COUNT=") {
            let result = if let Some((w_str, text)) = rest.split_once(">>") {
                let max_w = WolfInteger::parse_native_integer(w_str.trim())
                    .unwrap_or(0)
                    .max(0) as usize;
                wolf_auto_return_string_width_count(text, max_w)
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<AUTO_RETURN_STRING_WIDTH_PX=") {
            let result = if let Some((px_str, text)) = rest.split_once(">>") {
                let max_px = WolfInteger::parse_native_integer(px_str.trim())
                    .unwrap_or(0)
                    .max(0) as u32;
                let font_px = self.systems.number(36).clamp(8, 256) as u32;
                wolf_auto_return_string_width_px(text, max_px, font_px, assets.as_deref_mut())
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Database schema introspection (`kalwud_372` `sub_A14BB0`) ---
        if let Some(rest) = query.strip_prefix("<<GET_ISNUMBER_") {
            let result = self.eval_122_get_isnumber(rest);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_TYPENUM_") {
            let result = self.eval_122_get_typenum(rest);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Image size, ARGB pixel & XY array load/save (#36, #39, #48) ---
        if let Some(raw_path) = query.strip_prefix("<<GET_IMAGE_SIZE>>") {
            let result = self.eval_122_get_image_size(
                raw_path,
                save_store.as_deref(),
                assets.as_deref_mut(),
            )?;
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_IMAGE_ARGB_X=") {
            let result =
                self.eval_122_get_image_argb(rest, save_store.as_deref(), assets.as_deref_mut())?;
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<LOAD_IMAGE_TO_XY") {
            let result =
                self.eval_122_load_image_to_xy(rest, save_store.as_deref(), assets.as_deref_mut())?;
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<SAVE_PNG_FROM_XY") {
            let result =
                self.eval_122_save_png_from_xy(rest, save_store.as_deref_mut(), assets.as_deref())?;
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Dynamic MapEvent creation / deletion (#36, #48) ---
        if let Some(rest) = query.strip_prefix("<<MAKE_EVENT_X=") {
            let result = self.eval_122_make_event(rest, ctx, query_ctx.scene.as_deref_mut());
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<DELETE_EVENT_ID>>") {
            let ev_id = WolfInteger::parse_native_integer(rest.trim()).unwrap_or(-1);
            let result = if let Some(sc) = query_ctx.scene.as_deref_mut() {
                match sc.delete_dynamic_event(ev_id) {
                    Ok(deleted_id) => {
                        self.actor_names.remove(&deleted_id);
                        self.actor_graphics.remove(&(deleted_id as i32));
                        "1 <<OK>>".to_owned()
                    }
                    Err(msg) => msg.to_owned(),
                }
            } else {
                "<<NotFound>>".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ XY Array lists & bulk DATA_TO_XY ---
        if query == "<<GET_XY_LIST>>" {
            let list: Vec<String> = self.xy_arrays_num.keys().map(|k| k.to_string()).collect();
            self.write_122_destination(dst_raw, list.join("\n"), ctx)?;
            return Ok(true);
        }
        if query == "<<GET_XYN_LIST>>" {
            let list: Vec<&str> = self.xy_arrays_str.keys().map(String::as_str).collect();
            self.write_122_destination(dst_raw, list.join("\n"), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<DATA_TO_XY/") {
            let result = self.eval_122_data_to_xy(rest, query_ctx.scene.as_deref());
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Save cache, audio duration & wolfx existence ---
        if query == "<<DELETE_SAVE_CACHE>>" {
            let evicted = if let Some(cache) = query_ctx.save_read_cache.as_deref_mut() {
                let before = cache.len();
                cache.clear();
                before.saturating_sub(cache.len())
            } else {
                0
            };
            self.write_122_destination(dst_raw, evicted.to_string(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<LOAD_CHECK_WOLFX_FILE>>") {
            self.eval_122_file_exists(dst_raw, rest, ctx, save_store, assets.as_deref())?;
            return Ok(true);
        }
        if let Some(raw_path) = query.strip_prefix("<<GET_SOUNDTIME>>") {
            let result = self.eval_122_get_soundtime(raw_path, assets);
            if result == "-1" {
                self.record_122_degraded_diag(query, &result);
            }
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Bounded pathfinding & costmap (`<<FIND_PATH_DIR>>`, `<<XY_FIND_PATH_DIR>>`, `<<XY_MAKE_COSTMAP_DIR>>`) ---
        if let Some(rest) = query.strip_prefix("<<FIND_PATH_DIR") {
            // Only claim structured `<<FIND_PATH_DIR.../SX=...>>` queries; malformed probes without
            // `SX=` fall through so unsupported-query diagnostics still fire cleanly when expected.
            if rest.contains("SX=") {
                let result = self.eval_122_find_path_dir(rest, ctx, query_ctx.scene.as_deref());
                self.maybe_record_122_degraded_diag(query, &result, false);
                self.write_122_destination(dst_raw, result, ctx)?;
                return Ok(true);
            }
        }
        if let Some(rest) = query.strip_prefix("<<XY_FIND_PATH_DIR") {
            let result = self.eval_122_xy_find_path_dir(rest);
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<XY_MAKE_COSTMAP_DIR") {
            let result = self.eval_122_xy_make_costmap_dir(rest);
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn eval_122_get_isnumber(&self, rest: &str) -> String {
        let (bank_kind, after_bank) = if let Some(r) = rest.strip_prefix("CDB") {
            (DatabaseKind::Mutable, r)
        } else if let Some(r) = rest.strip_prefix("SDB") {
            (DatabaseKind::System, r)
        } else if let Some(r) = rest.strip_prefix("UDB") {
            (DatabaseKind::User, r)
        } else {
            return "-1 <<Error>> Invalid DB".to_owned();
        };
        let header = after_bank.split(">>").next().unwrap_or(after_bank);
        let Some(t_idx) = header.find("/TYPE=") else {
            return "-1 <<Error>> Not found \"/TYPE=\"".to_owned();
        };
        let Some(i_idx) = header.find("/ITEM=") else {
            return "<<Error>> Not found \"/ITEM=\"".to_owned();
        };
        let type_id = parse_tag_int(&header[t_idx + "/TYPE=".len()..]).unwrap_or(-1);
        let item_id = parse_tag_int(&header[i_idx + "/ITEM=".len()..]).unwrap_or(-1);
        let Ok(t_u) = usize::try_from(type_id) else {
            return "-1 <<Error>> Type OOB".to_owned();
        };
        let Ok(i_u) = usize::try_from(item_id) else {
            return "-1 <<Error>> Item OOB".to_owned();
        };
        let Some(ty) = self
            .databases
            .tables
            .get(&bank_kind)
            .and_then(|list| list.get(t_u))
        else {
            return "-1 <<Error>> Type OOB".to_owned();
        };
        if i_u < ty.int_slots {
            "1".to_owned()
        } else if i_u < ty.int_slots + ty.str_slots {
            "0".to_owned()
        } else {
            "-1 <<Error>> Item OOB".to_owned()
        }
    }

    fn eval_122_get_typenum(&self, rest: &str) -> String {
        let bank_kind = if rest.starts_with("CDB") {
            DatabaseKind::Mutable
        } else if rest.starts_with("SDB") {
            DatabaseKind::System
        } else if rest.starts_with("UDB") {
            DatabaseKind::User
        } else {
            return "-1".to_owned();
        };
        self.databases
            .tables
            .get(&bank_kind)
            .map_or(0, Vec::len)
            .to_string()
    }

    fn record_122_degraded_diag(&mut self, query: &str, result: &str) {
        let preview = if query.chars().count() > 80 {
            let mut s: String = query.chars().take(77).collect();
            s.push_str("...");
            s
        } else {
            query.to_owned()
        };
        push_diagnostic_dedup(
            &mut self.pending_compat_diagnostics,
            Diagnostic::new(
                DiagnosticSeverity::Warning,
                "OP122_QUERY_DEGRADED",
                format!("op=122 0x40200 query {preview:?} degraded with result {result:?}"),
                Some("world/op122".to_owned()),
            ),
        );
    }

    fn maybe_record_122_degraded_diag(&mut self, query: &str, result: &str, flag_not_found: bool) {
        let degraded = result.starts_with("<<Error>>")
            || result.starts_with("<<ERROR>>")
            || result.starts_with("<<InvalidFileName>>")
            || result.starts_with("<InvalidFileName>")
            || result.starts_with("<<X_Y_Over>>")
            || result.starts_with("<<NoMap>>")
            || result.starts_with("<<NoXYarray>>")
            || result.starts_with("0 <<")
            || (flag_not_found && (result == "<<NotFound>>" || result == "<NotFound>"));
        if degraded {
            self.record_122_degraded_diag(query, result);
        }
    }

    fn eval_122_get_image_size(
        &self,
        raw_path: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return Ok("<InvalidFileName>".to_owned());
        };
        if let Some(store) = save_store
            && let Some(bytes) = read_save_store_media(store, &norm)?
            && let Some(host) = assets.as_deref_mut()
            && let Ok(Some((w, h, _))) = host.decode_image_rgba(&bytes)
        {
            return Ok(format!("{w}\n{h}"));
        }
        if let Some(host) = assets
            && let Some(cand) = resolve_vfs_candidate(host, &norm)
            && let Ok([w, h]) = host.image_dimensions(&cand)
        {
            return Ok(format!("{w}\n{h}"));
        }
        Ok("<NotFound>".to_owned())
    }

    fn load_122_image_rgba(
        &mut self,
        raw_path: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<Result<std::sync::Arc<DecodedRgbaImage>, &'static str>, WorldError> {
        const MAX_IMAGE_RGBA_CACHE_ENTRIES: usize = 16;
        const MAX_IMAGE_RGBA_CACHE_BYTES: usize = 16 * 1024 * 1024;
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return Ok(Err("<<InvalidFileName>>"));
        };
        let Some(host) = assets else {
            return Ok(Err("<<NotFound>>"));
        };
        let cache_key = norm.to_ascii_lowercase();
        if let Some(pos) = self
            .image_rgba_cache
            .iter()
            .position(|(k, _)| k == &cache_key)
            && let Some(entry) = self.image_rgba_cache.remove(pos)
        {
            let img = entry.1.clone();
            self.image_rgba_cache.push_back(entry);
            return Ok(Ok(img));
        }
        let bytes = if let Some(store) = save_store
            && let Some(b) = read_save_store_media(store, &norm)?
        {
            Some(b)
        } else if let Some(cand) = resolve_vfs_candidate(host, &norm) {
            host.read_bytes(&cand).ok()
        } else {
            None
        };
        let Some(raw) = bytes else {
            return Ok(Err("<<NotFound>>"));
        };
        match host.decode_image_rgba(&raw) {
            Ok(Some(decoded)) => {
                let arc = std::sync::Arc::new(decoded);
                let item_bytes = arc.2.len();
                if item_bytes <= MAX_IMAGE_RGBA_CACHE_BYTES {
                    let mut total_bytes: usize =
                        self.image_rgba_cache.iter().map(|(_, v)| v.2.len()).sum();
                    while self.image_rgba_cache.len() >= MAX_IMAGE_RGBA_CACHE_ENTRIES
                        || total_bytes.saturating_add(item_bytes) > MAX_IMAGE_RGBA_CACHE_BYTES
                    {
                        let Some((_, evicted)) = self.image_rgba_cache.pop_front() else {
                            break;
                        };
                        total_bytes = total_bytes.saturating_sub(evicted.2.len());
                    }
                    self.image_rgba_cache.push_back((cache_key, arc.clone()));
                }
                Ok(Ok(arc))
            }
            _ => Ok(Err("<<NotFound>>")),
        }
    }

    fn eval_122_get_image_argb(
        &mut self,
        rest: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let Some(y_pos) = rest.find("/Y=") else {
            return Ok("<<ERROR>> Missing \"/Y=\"".to_owned());
        };
        let x = WolfInteger::parse_native_integer(rest[..y_pos].trim()).unwrap_or(-1);
        let after_y = &rest[y_pos + "/Y=".len()..];
        let Some((y_str, raw_path)) = after_y.split_once(">>") else {
            return Ok("<<ERROR>> Missing \">>\"".to_owned());
        };
        let y = WolfInteger::parse_native_integer(y_str.trim()).unwrap_or(-1);
        let decoded = match self.load_122_image_rgba(raw_path, save_store, assets)? {
            Ok(decoded) => decoded,
            Err(err_str) => return Ok(err_str.to_owned()),
        };
        let (w, h, ref rgba) = *decoded;
        if x < 0 || y < 0 || (x as u32) >= w || (y as u32) >= h {
            return Ok(format!("<<X_Y_Over>> maxX={w}/maxY={h}"));
        }
        let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
        if idx + 4 > rgba.len() {
            return Ok(format!("<<X_Y_Over>> maxX={w}/maxY={h}"));
        }
        let r = rgba[idx];
        let g = rgba[idx + 1];
        let b = rgba[idx + 2];
        let a = rgba[idx + 3];
        // Verified WOLF 3.72 `sub_94C9A0`: returns A, R, G, B on 4 lines!
        Ok(format!("{a}\n{r}\n{g}\n{b}"))
    }

    fn eval_122_load_image_to_xy(
        &mut self,
        rest: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let (is_named, after_prefix) = if let Some(r) = rest.strip_prefix("N/") {
            (true, r)
        } else if let Some(r) = rest.strip_prefix('/') {
            (false, r)
        } else {
            return Ok("<<Error>> Invalid Code <<LOAD_IMAGE_TO_XY?".to_owned());
        };
        let Some((header, raw_path)) = after_prefix.split_once(">>") else {
            return Ok("<<Error>> Missing \">>\"".to_owned());
        };
        let decoded = match self.load_122_image_rgba(raw_path, save_store, assets)? {
            Ok(decoded) => decoded,
            Err(err_str) => return Ok(err_str.to_owned()),
        };
        let (w, h, ref rgba) = *decoded;
        let header_slashed = format!("/{header}");
        let chan_specs = [
            (extract_slash_tag(&header_slashed, "/A="), 3usize),
            (extract_slash_tag(&header_slashed, "/R="), 0usize),
            (extract_slash_tag(&header_slashed, "/G="), 1usize),
            (extract_slash_tag(&header_slashed, "/B="), 2usize),
        ];
        let active_chans = chan_specs.iter().filter(|(s, _)| s.is_some()).count();
        let needed_cells = (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(active_chans);
        if needed_cells > MAX_XY_ARRAY_CELLS {
            return Ok("<<Error>> Image Too Large".to_owned());
        }
        for (spec_opt, rgba_off) in chan_specs {
            let Some(spec) = spec_opt else {
                continue;
            };
            let mut rows: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
            for x in 0..w {
                let mut col: BTreeMap<u32, i32> = BTreeMap::new();
                for y in 0..h {
                    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4 + rgba_off;
                    let val = rgba.get(idx).copied().unwrap_or(0) as i32;
                    col.insert(y, val);
                }
                rows.insert(x, col);
            }
            if is_named {
                self.xy_arrays_str.insert(spec.to_owned(), rows);
            } else if let Ok(key) = WolfInteger::parse_native_integer(spec) {
                self.xy_arrays_num.insert(key, rows);
            }
        }
        Ok("1".to_owned())
    }

    fn eval_122_save_png_from_xy(
        &mut self,
        rest: &str,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&(dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let (is_named, after_prefix) = if let Some(r) = rest.strip_prefix("N/") {
            (true, r)
        } else if let Some(r) = rest.strip_prefix('/') {
            (false, r)
        } else {
            return Ok("0 <<Error>> Invalid Code <<SAVE_PNG_FROM_XY?>>  ?=N or / ".to_owned());
        };
        let Some((header, raw_path)) = after_prefix.split_once(">>") else {
            return Ok("0 <<Error>> Missing \">>\"".to_owned());
        };
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return Ok("0 <<InvalidFileName>>".to_owned());
        };
        if reject_protected_write_path(&norm).is_err() {
            return Ok("0 <<InvalidFileName>>".to_owned());
        }
        let header_slashed = format!("/{header}");
        let lookup_xy = |spec_opt: Option<&str>| -> Option<&BTreeMap<u32, BTreeMap<u32, i32>>> {
            let spec = spec_opt?;
            if is_named {
                self.xy_arrays_str.get(spec)
            } else {
                WolfInteger::parse_native_integer(spec)
                    .ok()
                    .and_then(|k| self.xy_arrays_num.get(&k))
            }
        };
        let a_xy = lookup_xy(extract_slash_tag(&header_slashed, "/A="));
        let r_xy = lookup_xy(extract_slash_tag(&header_slashed, "/R="));
        let g_xy = lookup_xy(extract_slash_tag(&header_slashed, "/G="));
        let b_xy = lookup_xy(extract_slash_tag(&header_slashed, "/B="));

        let mut auto_w = 0u32;
        let mut auto_h = 0u32;
        for grid in [a_xy, r_xy, g_xy, b_xy].into_iter().flatten() {
            if let Some(&mx) = grid.keys().next_back() {
                auto_w = auto_w.max(mx.saturating_add(1));
            }
            for col in grid.values() {
                if let Some(&my) = col.keys().next_back() {
                    auto_h = auto_h.max(my.saturating_add(1));
                }
            }
        }
        let w = extract_slash_tag(&header_slashed, "/XSIZE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map_or(auto_w, |v| v as u32);
        let h = extract_slash_tag(&header_slashed, "/YSIZE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map_or(auto_h, |v| v as u32);
        if w == 0 || h == 0 || (w as usize).saturating_mul(h as usize) > MAX_XY_ARRAY_CELLS {
            return Ok("0 <<SizeError>>".to_owned());
        }
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        let sample =
            |grid: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>, x: u32, y: u32, default: u8| -> u8 {
                grid.and_then(|g| g.get(&x))
                    .and_then(|col| col.get(&y))
                    .map_or(default, |&v| v.clamp(0, 255) as u8)
            };
        for y in 0..h {
            for x in 0..w {
                let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
                rgba[idx] = sample(r_xy, x, y, 0);
                rgba[idx + 1] = sample(g_xy, x, y, 0);
                rgba[idx + 2] = sample(b_xy, x, y, 0);
                rgba[idx + 3] = sample(a_xy, x, y, 255);
            }
        }
        let Some(png_bytes) =
            assets.and_then(|host| host.encode_png_rgba(w, h, &rgba).ok().flatten())
        else {
            return Ok("0 <<SaveFailed>>".to_owned());
        };
        let Some(store) = save_store else {
            return Ok("0 <<SaveFailed>>".to_owned());
        };
        store.write_named(&norm, &png_bytes)?;
        self.image_rgba_cache.clear();
        Ok("1".to_owned())
    }

    fn eval_122_make_event(
        &mut self,
        rest: &str,
        ctx: VarContext,
        scene: Option<&mut crate::scene::MapScene>,
    ) -> String {
        let Some((header, graphic)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let Some(y_pos) = header.find("/Y=") else {
            return "<<Error>> Missing \"/Y=\"".to_owned();
        };
        let x = parse_tag_int(&header[..y_pos]).unwrap_or(0);
        let tail = &header[y_pos..];
        let y = parse_tag_int(&tail["/Y=".len()..]).unwrap_or(0);
        let half = header.contains("/HALF");
        let one_by_one = header.contains("/1X1SIZE");
        let explicit_id =
            extract_slash_tag(tail, "/ID=").and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let trigger = extract_slash_tag(tail, "/TR=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .and_then(|v| u8::try_from(v).ok());
        let extend = extract_slash_tag(tail, "/EXTEND=").and_then(|s| {
            let (ew, eh) = s.split_once(',')?;
            let w = WolfInteger::parse_native_integer(ew.trim())
                .ok()?
                .clamp(0, 255) as u8;
            let h = WolfInteger::parse_native_integer(eh.trim())
                .ok()?
                .clamp(0, 255) as u8;
            Some((w, h))
        });
        // IDA `0xa16ae3`: `/COPY=-1` clones the currently executing map event (`ThisEvent`).
        let copy_from = extract_slash_tag(tail, "/COPY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .map(|id| {
                if id == -1 {
                    ctx.event_id.map_or(-1, |ev| ev as i32)
                } else {
                    id
                }
            });
        let shade = if let Some(s_str) = extract_slash_tag(tail, "/SHADE=") {
            let v = WolfInteger::parse_native_integer(s_str).unwrap_or(-1);
            if !(0..=255).contains(&v) {
                return "<<Error>> SHADE Limit 0-255".to_owned();
            }
            Some(v as u8)
        } else {
            None
        };
        let Some(sc) = scene else {
            return "<<NoMap>> Map Size = 0".to_owned();
        };
        let params = crate::scene::MakeEventParams {
            x,
            y,
            half,
            explicit_id,
            trigger,
            extend,
            copy_from,
            shade,
            one_by_one,
            graphic: graphic.to_owned(),
        };
        match sc.make_dynamic_event(params, self) {
            Ok((new_id, name, gfx)) => {
                self.actor_names.insert(new_id, name);
                self.actor_graphics.insert(new_id as i32, gfx);
                new_id.to_string()
            }
            Err(err) => err,
        }
    }

    /// Synthesizes a straight-alpha RGBA8 bitmap for WOLF 3.5+ `op=150` `<XY_IMAGE/...>` or
    /// `<XYN_IMAGE/...>` (including after an optional leading `<CUT/X...>` prefix, IDA `sub_96DFB0`).
    ///
    /// Missing/empty `/A=` defaults to `255`; missing/empty `/R=`, `/G=`, `/B=` default to `0`.
    /// Omitted or non-positive `/XSIZE=` / `/YSIZE=` auto-size to the maximum extent across provided arrays.
    pub fn build_xy_image_rgba(&self, spec: &str) -> Option<DynamicRgbaImage> {
        let mut s = spec.trim();
        if s.starts_with("<CUT/") {
            let close = s.find('>')?;
            s = s[close + 1..].trim_start();
        }
        let (is_named, after_prefix) = if let Some(rest) = s.strip_prefix("<XYN_IMAGE/") {
            (true, rest)
        } else {
            let rest = s.strip_prefix("<XY_IMAGE/")?;
            (false, rest)
        };
        let (header, _) = after_prefix.split_once('>')?;
        let header_slashed = format!("/{header}");
        let lookup_xy = |spec_opt: Option<&str>| -> Option<&BTreeMap<u32, BTreeMap<u32, i32>>> {
            let spec = spec_opt?;
            if is_named {
                self.xy_arrays_str.get(spec)
            } else {
                WolfInteger::parse_native_integer(spec)
                    .ok()
                    .and_then(|k| self.xy_arrays_num.get(&k))
            }
        };
        let a_xy = lookup_xy(extract_slash_tag(&header_slashed, "/A="));
        let r_xy = lookup_xy(extract_slash_tag(&header_slashed, "/R="));
        let g_xy = lookup_xy(extract_slash_tag(&header_slashed, "/G="));
        let b_xy = lookup_xy(extract_slash_tag(&header_slashed, "/B="));

        let mut auto_w = 0u32;
        let mut auto_h = 0u32;
        for grid in [a_xy, r_xy, g_xy, b_xy].into_iter().flatten() {
            let (gw, gh) = xy_grid_dims(grid);
            auto_w = auto_w.max(gw as u32);
            auto_h = auto_h.max(gh as u32);
        }
        let width = extract_slash_tag(&header_slashed, "/XSIZE=")
            .and_then(|v| WolfInteger::parse_native_integer(v).ok())
            .filter(|&v| v > 0)
            .map_or(auto_w, |v| v as u32);
        let height = extract_slash_tag(&header_slashed, "/YSIZE=")
            .and_then(|v| WolfInteger::parse_native_integer(v).ok())
            .filter(|&v| v > 0)
            .map_or(auto_h, |v| v as u32);
        if width == 0
            || height == 0
            || width > 4096
            || height > 4096
            || (width as usize).saturating_mul(height as usize) > MAX_XY_ARRAY_CELLS
        {
            return None;
        }
        let sample =
            |grid: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>, x: u32, y: u32, default: u8| -> u8 {
                grid.and_then(|g| g.get(&x))
                    .and_then(|col| col.get(&y))
                    .map_or(default, |&v| v.clamp(0, 255) as u8)
            };
        let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
        for y in 0..height {
            for x in 0..width {
                let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
                rgba[idx] = sample(r_xy, x, y, 0);
                rgba[idx + 1] = sample(g_xy, x, y, 0);
                rgba[idx + 2] = sample(b_xy, x, y, 0);
                rgba[idx + 3] = sample(a_xy, x, y, 255);
            }
        }
        Some(DynamicRgbaImage {
            width,
            height,
            rgba,
        })
    }

    fn eval_122_data_to_xy(
        &mut self,
        rest: &str,
        scene: Option<&crate::scene::MapScene>,
    ) -> String {
        let Some((header, _tail)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let header_slashed = format!("/{header}");
        let (op_mode, before_to, after_to) = if let Some(p) = header_slashed.find("/TO+=") {
            (
                1,
                &header_slashed[1..p],
                header_slashed[p + "/TO+=".len()..].trim_start_matches('/'),
            )
        } else if let Some(p) = header_slashed.find("/TO-=") {
            (
                2,
                &header_slashed[1..p],
                header_slashed[p + "/TO-=".len()..].trim_start_matches('/'),
            )
        } else if let Some(p) = header_slashed.find("/TO*=") {
            (
                3,
                &header_slashed[1..p],
                header_slashed[p + "/TO*=".len()..].trim_start_matches('/'),
            )
        } else if let Some(p) = header_slashed.find("/TO/=") {
            (
                4,
                &header_slashed[1..p],
                header_slashed[p + "/TO/=".len()..].trim_start_matches('/'),
            )
        } else if let Some(p) = header_slashed.find("/TO=") {
            (
                0,
                &header_slashed[1..p],
                header_slashed[p + "/TO=".len()..].trim_start_matches('/'),
            )
        } else if let Some(p) = header_slashed.find("/TO/") {
            (
                0,
                &header_slashed[1..p],
                &header_slashed[p + "/TO/".len()..],
            )
        } else {
            return "<<Error>> Missing \"TO(TO=) or TO+= or TO-= or TO*= or TO/=\"".to_owned();
        };

        let (src_tok, src_rest) = before_to.split_once('/').unwrap_or((before_to, ""));
        let src_opts = format!("/{src_rest}");
        let sx_opt = extract_slash_tag(&src_opts, "/SX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let sy_opt = extract_slash_tag(&src_opts, "/SY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let ex_opt = extract_slash_tag(&src_opts, "/EX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let ey_opt = extract_slash_tag(&src_opts, "/EY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let half = src_opts.contains("/HALF");
        let layer_opt = extract_slash_tag(&src_opts, "/LAYER=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());

        enum DataToXySource<'a> {
            Grid(BTreeMap<u32, BTreeMap<u32, i32>>),
            Scalar(i32),
            Db(DatabaseKind, usize),
            MapChip {
                scene: &'a crate::scene::MapScene,
                layer: i32,
                half: bool,
            },
            MapOx {
                scene: &'a crate::scene::MapScene,
                half: bool,
            },
            MapDir {
                scene: &'a crate::scene::MapScene,
                half: bool,
            },
            MapTag {
                scene: &'a crate::scene::MapScene,
                layer: Option<i32>,
                half: bool,
            },
        }

        let (source, default_ex, default_ey) = if let Some(id_s) = src_tok.strip_prefix("XY=") {
            let Ok(k) = WolfInteger::parse_native_integer(id_s.trim()) else {
                return "<<Error>> DATA_NAME => not found".to_owned();
            };
            let Some(grid) = self.xy_arrays_num.get(&k) else {
                return "<<Error>> DATA_NAME => not found".to_owned();
            };
            let (gw, gh) = xy_grid_dims(grid);
            (
                DataToXySource::Grid(grid.clone()),
                (gw as i32 - 1).max(0),
                (gh as i32 - 1).max(0),
            )
        } else if let Some(name) = src_tok.strip_prefix("XYN=") {
            let Some(grid) = self.xy_arrays_str.get(name) else {
                return "<<Error>> DATA_NAME => not found".to_owned();
            };
            let (gw, gh) = xy_grid_dims(grid);
            (
                DataToXySource::Grid(grid.clone()),
                (gw as i32 - 1).max(0),
                (gh as i32 - 1).max(0),
            )
        } else if let Some(num_s) = src_tok.strip_prefix("NUM=") {
            let val = WolfInteger::parse_native_integer(num_s.trim()).unwrap_or(0);
            (
                DataToXySource::Scalar(val),
                sx_opt.unwrap_or(0),
                sy_opt.unwrap_or(0),
            )
        } else if let Some((kind, t_raw)) = src_tok
            .strip_prefix("CDB=")
            .map(|t| (DatabaseKind::Mutable, t))
            .or_else(|| {
                src_tok
                    .strip_prefix("SDB=")
                    .map(|t| (DatabaseKind::System, t))
            })
            .or_else(|| {
                src_tok
                    .strip_prefix("UDB=")
                    .map(|t| (DatabaseKind::User, t))
            })
        {
            let trimmed = t_raw.trim();
            let type_id = match trimmed.parse::<usize>() {
                Ok(n) => n,
                Err(_) => {
                    match self.resolve_type_name_expanded(kind, trimmed, VarContext::default(), 0) {
                        Ok(n) => n,
                        Err(_) => return "<<Error>> DATA_NAME => not found".to_owned(),
                    }
                }
            };
            let rows = self.databases.row_count(kind, type_id).unwrap_or(0);
            let fields = self.databases.field_count(kind, type_id).unwrap_or(0);
            (
                DataToXySource::Db(kind, type_id),
                (rows - 1).max(0),
                (fields - 1).max(0),
            )
        } else if src_tok == "MAP_CHIP" || src_tok.starts_with("MAP_CHIP=") {
            let Some(sc) = scene else {
                return "<<NoMap>> Map Size = 0".to_owned();
            };
            let layer = src_tok
                .strip_prefix("MAP_CHIP=")
                .and_then(|s| WolfInteger::parse_native_integer(s.trim()).ok())
                .or(layer_opt)
                .unwrap_or(0);
            let scale = if half { 2 } else { 1 };
            (
                DataToXySource::MapChip {
                    scene: sc,
                    layer,
                    half,
                },
                (sc.width as i32 * scale - 1).max(0),
                (sc.height as i32 * scale - 1).max(0),
            )
        } else if src_tok == "MAP_OX" {
            let Some(sc) = scene else {
                return "<<NoMap>> Map Size = 0".to_owned();
            };
            let scale = if half { 2 } else { 1 };
            (
                DataToXySource::MapOx { scene: sc, half },
                (sc.width as i32 * scale - 1).max(0),
                (sc.height as i32 * scale - 1).max(0),
            )
        } else if src_tok == "MAP_DIR" {
            let Some(sc) = scene else {
                return "<<NoMap>> Map Size = 0".to_owned();
            };
            let scale = if half { 2 } else { 1 };
            (
                DataToXySource::MapDir { scene: sc, half },
                (sc.width as i32 * scale - 1).max(0),
                (sc.height as i32 * scale - 1).max(0),
            )
        } else if src_tok == "MAP_TAG" || src_tok.starts_with("MAP_TAG=") {
            let Some(sc) = scene else {
                return "<<NoMap>> Map Size = 0".to_owned();
            };
            let layer = src_tok
                .strip_prefix("MAP_TAG=")
                .and_then(|s| WolfInteger::parse_native_integer(s.trim()).ok())
                .or(layer_opt);
            let scale = if half { 2 } else { 1 };
            (
                DataToXySource::MapTag {
                    scene: sc,
                    layer,
                    half,
                },
                (sc.width as i32 * scale - 1).max(0),
                (sc.height as i32 * scale - 1).max(0),
            )
        } else if let Some(grid) = self.xy_arrays_str.get(src_tok) {
            let (gw, gh) = xy_grid_dims(grid);
            (
                DataToXySource::Grid(grid.clone()),
                (gw as i32 - 1).max(0),
                (gh as i32 - 1).max(0),
            )
        } else if let Ok(k) = WolfInteger::parse_native_integer(src_tok)
            && let Some(grid) = self.xy_arrays_num.get(&k)
        {
            let (gw, gh) = xy_grid_dims(grid);
            (
                DataToXySource::Grid(grid.clone()),
                (gw as i32 - 1).max(0),
                (gh as i32 - 1).max(0),
            )
        } else {
            return "<<Error>> DATA_NAME => not found".to_owned();
        };

        let sx = sx_opt.unwrap_or(0);
        let sy = sy_opt.unwrap_or(0);

        let to_slashed = format!("/{after_to}");
        let target = if let Some(id_s) = extract_slash_tag(&to_slashed, "/TARGET_XY=")
            .or_else(|| extract_slash_tag(&to_slashed, "/XY="))
        {
            let Ok(k) = WolfInteger::parse_native_integer(id_s) else {
                return "<<Error>> TARGET_XY invalid".to_owned();
            };
            XyGridTarget::Num(k)
        } else if let Some(name) = extract_slash_tag(&to_slashed, "/TARGET_XYN=")
            .or_else(|| extract_slash_tag(&to_slashed, "/XYN="))
        {
            XyGridTarget::Str(name.to_owned())
        } else {
            let dst_name = after_to.split('/').next().unwrap_or("");
            if dst_name.is_empty() {
                return "<<Error>> Missing TARGET_XY".to_owned();
            }
            if !self.xy_arrays_str.contains_key(dst_name)
                && let Ok(k) = WolfInteger::parse_native_integer(dst_name)
            {
                XyGridTarget::Num(k)
            } else {
                XyGridTarget::Str(dst_name.to_owned())
            }
        };

        let (eff_default_ex, eff_default_ey) = if matches!(source, DataToXySource::Scalar(_)) {
            let target_grid = match &target {
                XyGridTarget::Num(k) => self.xy_arrays_num.get(k),
                XyGridTarget::Str(name) => self.xy_arrays_str.get(name),
            };
            if let Some(grid) = target_grid {
                let (tw, th) = xy_grid_dims(grid);
                if tw > 0 && th > 0 {
                    ((tw as i32 - 1).max(sx), (th as i32 - 1).max(sy))
                } else {
                    (default_ex, default_ey)
                }
            } else {
                (default_ex, default_ey)
            }
        } else {
            (default_ex, default_ey)
        };
        let ex = ex_opt.unwrap_or(eff_default_ex);
        let ey = ey_opt.unwrap_or(eff_default_ey);
        if sx < 0 || sy < 0 || ex < sx {
            return "<<Error>> SX > EX".to_owned();
        }
        if ey < sy {
            return "<<Error>> SY > EY".to_owned();
        }

        let tx = extract_slash_tag(&to_slashed, "/TX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .unwrap_or(0);
        let ty = extract_slash_tag(&to_slashed, "/TY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .unwrap_or(0);
        if tx < 0 {
            return "<<Error>> \"TARGET_X\" < 0 ".to_owned();
        }
        if ty < 0 {
            return "<<Error>> \"TARGET_Y\" < 0 ".to_owned();
        }
        let w = (ex - sx + 1) as u32;
        let h = (ey - sy + 1) as u32;
        if (w as usize).saturating_mul(h as usize) > MAX_XY_ARRAY_CELLS {
            return "<<Error>> Size Over".to_owned();
        }

        // Snapshot source rectangle into a flat buffer before mutating target (overlap-safe).
        let mut values = Vec::with_capacity((w as usize) * (h as usize));
        for dx in 0..w {
            let x = sx + dx as i32;
            for dy in 0..h {
                let y = sy + dy as i32;
                let sv = match &source {
                    DataToXySource::Grid(grid) => grid
                        .get(&(x as u32))
                        .and_then(|c| c.get(&(y as u32)))
                        .copied()
                        .unwrap_or(0),
                    DataToXySource::Scalar(val) => *val,
                    DataToXySource::Db(kind, type_id) => {
                        match self.databases.read_value(DatabaseAddress {
                            kind: *kind,
                            type_id: *type_id,
                            row: x as usize,
                            field: y as usize,
                        }) {
                            Ok(DatabaseValue::Number(n)) => n,
                            Ok(DatabaseValue::Text(s)) => {
                                WolfInteger::parse_native_integer(&s).unwrap_or(0)
                            }
                            Err(_) => 0,
                        }
                    }
                    DataToXySource::MapChip { scene, layer, half } => {
                        let sel: u32 = match *layer {
                            0 => 5,
                            1 => 6,
                            2 => 7,
                            3 => 24,
                            4 => 25,
                            _ => 5,
                        };
                        let flags = 0x2000 | (sel << 16) | if *half { 0x20 } else { 0 };
                        scene.query_tile_124_ext(flags, x, y, None)
                    }
                    DataToXySource::MapOx { scene, half } => {
                        let flags = 0x2000 | (3 << 16) | if *half { 0x20 } else { 0 };
                        scene.query_tile_124_ext(flags, x, y, None)
                    }
                    DataToXySource::MapDir { scene, half } => {
                        let flags = 0x2000 | (20 << 16) | if *half { 0x20 } else { 0 };
                        scene.query_tile_124_ext(flags, x, y, None)
                    }
                    DataToXySource::MapTag { scene, layer, half } => {
                        let sel: u32 = match *layer {
                            Some(0) => 8,
                            Some(1) => 9,
                            Some(2) => 10,
                            Some(3) => 26,
                            Some(4) => 27,
                            _ => 4,
                        };
                        let flags = 0x2000 | (sel << 16) | if *half { 0x20 } else { 0 };
                        scene.query_tile_124_ext(flags, x, y, None)
                    }
                };
                values.push(sv);
            }
        }

        let dst_grid = match target {
            XyGridTarget::Num(k) => self.xy_arrays_num.entry(k).or_default(),
            XyGridTarget::Str(name) => self.xy_arrays_str.entry(name).or_default(),
        };
        let mut idx = 0usize;
        for dx in 0..w {
            let tx_u = (tx as u32) + dx;
            let dst_col = dst_grid.entry(tx_u).or_default();
            for dy in 0..h {
                let ty_u = (ty as u32) + dy;
                let sv = values[idx];
                idx += 1;
                let cur = dst_col.get(&ty_u).copied().unwrap_or(0);
                let next = match op_mode {
                    1 => WolfInteger::clamp_2b(i64::from(cur) + i64::from(sv)),
                    2 => WolfInteger::clamp_2b(i64::from(cur) - i64::from(sv)),
                    3 => WolfInteger::clamp_2b(i64::from(cur) * i64::from(sv)),
                    4 => {
                        if sv == 0 {
                            cur
                        } else {
                            cur / sv
                        }
                    }
                    _ => sv,
                };
                dst_col.insert(ty_u, next);
            }
        }
        format!("1 <<OK>>\n({sx},{sy})-({ex},{ey}) -> ({tx},{ty}) [{w}x{h}]")
    }

    fn eval_122_get_soundtime(
        &self,
        raw_path: &str,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> String {
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return "-1".to_owned();
        };
        if let Some(host) = assets
            && let Some(cand) = resolve_vfs_candidate(host, &norm)
            && let Ok(Some(ms)) = host.audio_duration_ms(&cand)
        {
            return ms.to_string();
        }
        "-1".to_owned()
    }

    fn parse_optional_xy_input(
        &self,
        header_slashed: &str,
        num_tag: &str,
        str_tag: &str,
    ) -> Option<&BTreeMap<u32, BTreeMap<u32, i32>>> {
        if let Some(id_s) = extract_slash_tag(header_slashed, num_tag) {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .and_then(|k| self.xy_arrays_num.get(&k))
        } else if let Some(name) = extract_slash_tag(header_slashed, str_tag) {
            self.xy_arrays_str.get(name)
        } else {
            None
        }
    }

    fn eval_122_find_path_dir(
        &mut self,
        rest: &str,
        ctx: VarContext,
        scene: Option<&crate::scene::MapScene>,
    ) -> String {
        let Some((header, _)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let allow_diag = header.starts_with('8');
        let h_slashed = format!("/{header}");
        let Some(sx) = extract_slash_tag(&h_slashed, "/SX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SX=".to_owned();
        };
        let Some(sy) = extract_slash_tag(&h_slashed, "/SY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SY=".to_owned();
        };
        let Some(ex) = extract_slash_tag(&h_slashed, "/EX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EX=".to_owned();
        };
        let Some(ey) = extract_slash_tag(&h_slashed, "/EY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EY=".to_owned();
        };
        let Some(sc) = scene else {
            return "<<NoMap>> Map Size = 0".to_owned();
        };
        let move_ev_raw = extract_slash_tag(&h_slashed, "/MOVE_EV=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .unwrap_or(-2);
        let actor_id = if move_ev_raw == -1 {
            ctx.event_id.map_or(-2, |id| id as i32)
        } else {
            move_ev_raw
        };
        let output_pos = h_slashed.contains("/POS");
        let output_step = h_slashed.contains("/STEP");
        let has_time = h_slashed.contains("/TIME");
        let max_len = extract_slash_tag(&h_slashed, "/LEN=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map(|v| v as usize);
        let out_target = if let Some(id_s) = extract_slash_tag(&h_slashed, "/OUTPUT_XY=")
            .or_else(|| extract_slash_tag(&h_slashed, "/XY="))
        {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .map(XyGridTarget::Num)
        } else {
            extract_slash_tag(&h_slashed, "/OUTPUT_XYN=")
                .or_else(|| extract_slash_tag(&h_slashed, "/XYN="))
                .map(|name| XyGridTarget::Str(name.to_owned()))
        };
        let mut out =
            sc.find_path_dir_query(actor_id, sx, sy, ex, ey, allow_diag, output_pos, max_len);
        if !out.starts_with("<<") {
            if let Some(target) = out_target {
                let mut out_grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
                if output_pos {
                    for (i, line) in out.lines().enumerate() {
                        if let Some((px, py)) = line.split_once(',')
                            && let (Ok(x), Ok(y)) = (px.parse::<i32>(), py.parse::<i32>())
                        {
                            let mut col = BTreeMap::new();
                            col.insert(0, x);
                            col.insert(1, y);
                            out_grid.insert(i as u32, col);
                        }
                    }
                } else {
                    for (i, ch) in out.chars().enumerate() {
                        if ch.is_ascii_digit() {
                            let mut col = BTreeMap::new();
                            col.insert(0, i32::from(ch as u8 - b'0'));
                            out_grid.insert(i as u32, col);
                        }
                    }
                }
                match target {
                    XyGridTarget::Num(id) => {
                        self.xy_arrays_num.insert(id, out_grid);
                    }
                    XyGridTarget::Str(name) => {
                        self.xy_arrays_str.insert(name, out_grid);
                    }
                }
            }
            if output_step {
                let steps = if out.is_empty() {
                    0
                } else if output_pos {
                    out.lines().count()
                } else {
                    out.chars().count()
                };
                out = steps.to_string();
            }
            if has_time {
                out.push_str("\nTIME=0ms/EXE=0");
            }
        }
        out
    }

    fn eval_122_xy_find_path_dir(&mut self, rest: &str) -> String {
        let Some((header, _)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let (dir_tok, _) = header.split_once('/').unwrap_or((header, ""));
        let Some(dir_mode) = parse_xy_dir_mode(dir_tok) else {
            return "<<Error>> DIR => not 4, 8, 8+, 8++".to_owned();
        };
        let h_slashed = format!("/{header}");
        let Some(sx) = extract_slash_tag(&h_slashed, "/SX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SX=".to_owned();
        };
        let Some(sy) = extract_slash_tag(&h_slashed, "/SY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SY=".to_owned();
        };
        let Some(ex) = extract_slash_tag(&h_slashed, "/EX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EX=".to_owned();
        };
        let Some(ey) = extract_slash_tag(&h_slashed, "/EY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EY=".to_owned();
        };
        let output_pos = h_slashed.contains("/POS");
        let has_time = h_slashed.contains("/TIME");
        let output_step = h_slashed.contains("/STEP");
        let max_len = extract_slash_tag(&h_slashed, "/LEN=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map(|v| v as usize);
        let max_expansions = extract_slash_tag(&h_slashed, "/EXE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .map_or(10_000usize, |v| v.clamp(1, 1_000_000) as usize);
        let out_target = if let Some(id_s) = extract_slash_tag(&h_slashed, "/OUTPUT_XY=") {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .map(XyGridTarget::Num)
        } else {
            extract_slash_tag(&h_slashed, "/OUTPUT_XYN=")
                .map(|name| XyGridTarget::Str(name.to_owned()))
        };

        let has_native_grid = h_slashed.contains("/OX_XY=")
            || h_slashed.contains("/OX_XYN=")
            || h_slashed.contains("/DIR_XY=")
            || h_slashed.contains("/DIR_XYN=")
            || h_slashed.contains("/COST_XY=")
            || h_slashed.contains("/COST_XYN=");

        if has_native_grid {
            let ox = self.parse_optional_xy_input(&h_slashed, "/OX_XY=", "/OX_XYN=");
            let dir = self.parse_optional_xy_input(&h_slashed, "/DIR_XY=", "/DIR_XYN=");
            let cost = self.parse_optional_xy_input(&h_slashed, "/COST_XY=", "/COST_XYN=");
            let (width, height, pass, costs) =
                match build_xy_passability_and_cost(ox, dir, cost, dir_mode) {
                    Ok(built) => built,
                    Err(msg) => return msg,
                };
            let (mut result, path_pts, path_dirs, exe_count) = xy_weighted_astar(
                width,
                height,
                &pass,
                &costs,
                [sx, sy],
                [ex, ey],
                dir_mode != 0,
                output_pos,
                output_step,
                max_len,
                max_expansions,
            );
            if let Some(target) = out_target
                && let Some(pts) = path_pts
            {
                let mut out_grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
                if output_pos {
                    for (i, pt) in pts.into_iter().enumerate() {
                        let mut col = BTreeMap::new();
                        col.insert(0, pt[0]);
                        col.insert(1, pt[1]);
                        out_grid.insert(i as u32, col);
                    }
                } else if let Some(dirs_vec) = path_dirs {
                    for (i, ch) in dirs_vec.into_iter().enumerate() {
                        let mut col = BTreeMap::new();
                        col.insert(0, i32::from(ch as u8 - b'0'));
                        out_grid.insert(i as u32, col);
                    }
                }
                match target {
                    XyGridTarget::Num(id) => {
                        self.xy_arrays_num.insert(id, out_grid);
                    }
                    XyGridTarget::Str(name) => {
                        self.xy_arrays_str.insert(name, out_grid);
                    }
                }
            }
            if has_time {
                result.push_str(&format!("\nTIME=0ms/EXE={exe_count}"));
            }
            return result;
        }

        // Legacy compat `/XY=` / `/XYN=` grid (`-1` blocked, `>= 0` passable).
        let grid = if let Some(name) = extract_slash_tag(&h_slashed, "/XYN=") {
            self.xy_arrays_str.get(name)
        } else if let Some(id_s) = extract_slash_tag(&h_slashed, "/XY=") {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .and_then(|k| self.xy_arrays_num.get(&k))
        } else {
            None
        };
        let Some(grid) = grid else {
            return "<<NoXYarray>>\n".to_owned();
        };
        xy_grid_astar(
            grid,
            [sx, sy],
            [ex, ey],
            dir_mode != 0,
            output_pos,
            max_len,
            max_expansions,
        )
    }

    /// WOLF 3.5+ Pro `<<XY_MAKE_COSTMAP_DIR...>>` pure XY/XYN Dijkstra costmap generator
    /// (IDA `kalwud_exe/Game.exe` `0xA1C73E..0xA1DEB6` + WOLF 3.739 `sub_4290B0` fixed `jz`
    /// unreachable `-1` semantics).
    fn eval_122_xy_make_costmap_dir(&mut self, rest: &str) -> String {
        let Some((header, _)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let (dir_tok, _) = header.split_once('/').unwrap_or((header, ""));
        let Some(dir_mode) = parse_xy_dir_mode(dir_tok) else {
            return "<<Error>> DIR => not 4, 8, 8+, 8++".to_owned();
        };
        let h_slashed = format!("/{header}");
        let Some(pos_max_cost) = h_slashed.find("/MAX_COST=") else {
            return "<<Error>> Missing /MAX_COST=\"".to_owned();
        };
        let max_cost = parse_tag_int(&h_slashed[pos_max_cost + "/MAX_COST=".len()..]).unwrap_or(0);
        let Some(rel_sx) = h_slashed[pos_max_cost..].find("SX=") else {
            return "<<Error>> Missing /SX=\"".to_owned();
        };
        let pos_sx = pos_max_cost + rel_sx;
        let sx = parse_tag_int(&h_slashed[pos_sx + "SX=".len()..]).unwrap_or(-1);
        let Some(rel_sy) = h_slashed[pos_sx..].find("/SY=") else {
            return "<<Error>> Missing /SY=\"".to_owned();
        };
        let pos_sy = pos_sx + rel_sy;
        let sy = parse_tag_int(&h_slashed[pos_sy + "/SY=".len()..]).unwrap_or(-1);
        let has_time = h_slashed.contains("/TIME");
        let exe_limit = extract_slash_tag(&h_slashed, "/EXE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .map_or(2500usize, |v| v.clamp(0, 1_000_000) as usize);
        let out_target = if let Some(id_s) = extract_slash_tag(&h_slashed, "/OUTPUT_XY=") {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .map(XyGridTarget::Num)
        } else {
            extract_slash_tag(&h_slashed, "/OUTPUT_XYN=")
                .map(|name| XyGridTarget::Str(name.to_owned()))
        };

        let ox = self.parse_optional_xy_input(&h_slashed, "/OX_XY=", "/OX_XYN=");
        let dir = self.parse_optional_xy_input(&h_slashed, "/DIR_XY=", "/DIR_XYN=");
        let cost = self.parse_optional_xy_input(&h_slashed, "/COST_XY=", "/COST_XYN=");

        let (width, height, pass, costs) =
            match build_xy_passability_and_cost(ox, dir, cost, dir_mode) {
                Ok(built) => built,
                Err(msg) => return msg,
            };

        if sx == -1 && sy == -1 {
            let mut res = "<<NoStartXY>>".to_owned();
            if has_time {
                res.push_str("\nTIME=0ms/EXE=0");
            }
            return res;
        }

        let (out_costs, exe_count) = xy_dijkstra_costmap(
            width,
            height,
            &pass,
            &costs,
            [sx, sy],
            i64::from(max_cost.max(0)),
            dir_mode != 0,
            exe_limit,
        );

        if let Some(target) = out_target {
            let mut out_grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
            for x in 0..width {
                let mut col = BTreeMap::new();
                for y in 0..height {
                    col.insert(y as u32, out_costs[y + height * x]);
                }
                out_grid.insert(x as u32, col);
            }
            match target {
                XyGridTarget::Num(id) => {
                    self.xy_arrays_num.insert(id, out_grid);
                }
                XyGridTarget::Str(name) => {
                    self.xy_arrays_str.insert(name, out_grid);
                }
            }
        }

        // Row-major trailing-comma CSV (`0xA1DBD3..0xA1DE57`): `<out[0][y]>,...,<out[W-1][y]>,\n`.
        let mut out = String::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                use std::fmt::Write;
                let _ = write!(out, "{},", out_costs[y + height * x]);
            }
            out.push('\n');
        }
        if has_time {
            out.push_str(&format!("\nTIME=0ms/EXE={exe_count}"));
        }
        out
    }

    fn eval_122_dir_exists(
        &mut self,
        dst_raw: i32,
        stripped: &str,
        ctx: VarContext,
        has_save_store: bool,
        assets: Option<&(dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        if stripped.starts_with("<<") || stripped.contains(['*', '?', '\u{1}']) {
            return Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("invalid directory-existence query path {stripped:?}"),
            });
        }
        let exists = if stripped.trim().is_empty() {
            false
        } else {
            let normalized = normalize_virtual_save_path(stripped)?;
            let lower = normalized.to_ascii_lowercase();
            let stripped_data = lower.strip_prefix("data/");
            let is_save_dir = has_save_store && lower == "save";
            let prefix_a = format!("{lower}/");
            let prefix_b = stripped_data.map(|s| format!("{s}/"));
            is_save_dir
                || assets.is_some_and(|host| {
                    host.list_paths().iter().any(|raw| {
                        let norm = raw
                            .replace('\\', "/")
                            .trim_start_matches('/')
                            .to_ascii_lowercase();
                        norm.starts_with(&prefix_a)
                            || prefix_b.as_deref().is_some_and(|pb| norm.starts_with(pb))
                    })
                })
        };
        self.write_122_destination(
            dst_raw,
            if exists {
                "1".to_owned()
            } else {
                "0".to_owned()
            },
            ctx,
        )
    }

    fn eval_122_file_exists(
        &mut self,
        dst_raw: i32,
        stripped: &str,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&(dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        if stripped.starts_with("<<") || stripped.contains(['*', '?', '\u{1}']) {
            return Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("invalid file-existence query path {stripped:?}"),
            });
        }
        let exists = if stripped.trim().is_empty() {
            false
        } else {
            let normalized = normalize_virtual_save_path(stripped)?;
            let in_save = match save_store {
                Some(store) => read_save_store_media(store, &normalized)?.is_some(),
                None => false,
            };
            in_save
                || assets
                    .and_then(|host| resolve_vfs_candidate(host, &normalized))
                    .is_some()
        };
        self.write_122_destination(
            dst_raw,
            if exists {
                "1".to_owned()
            } else {
                "0".to_owned()
            },
            ctx,
        )
    }

    fn resolve_122_source(
        &self,
        cmd: &RawCommand,
        mode: u32,
        str_idx: usize,
        arg_idx: usize,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        match mode {
            0 => {
                let raw = cmd.strings.get(str_idx).map(|s| s.as_str()).unwrap_or("");
                self.expand_text(raw, ctx)
            }
            1 => {
                // IDA-verified `Drago Noka/Game.exe` `0x4602a2..0x4602c7` & `GamePro.exe`
                // `0xa2fe0c..0xa2fff9`: `op=122` source mode `1` (variable reference) copies
                // raw variable text WITHOUT running `94FC50` `expand_text` (only mode `0`
                // string literals expand).
                let raw_addr =
                    *cmd.args
                        .get(arg_idx)
                        .ok_or_else(|| WorldError::InvalidCommand {
                            opcode: 122,
                            reason: format!("missing 122 source address at args[{arg_idx}]"),
                        })?;
                self.read_encoded_as_text(raw_addr, ctx)
            }
            2 => {
                // IDA-verified `Thicc Rogue.exe` `0x45632e..0x47060b`: `op=122` source mode `2`
                // ("read string variable by variable-ID expression", WITHOUT `\v`/`\s` expansion).
                // 1) Resolve the operand `raw_val` to the target variable ID `ptr`.
                let raw_val = *cmd
                    .args
                    .get(arg_idx)
                    .ok_or_else(|| WorldError::InvalidCommand {
                        opcode: 122,
                        reason: format!("missing 122 indirect/numeric source at args[{arg_idx}]"),
                    })?;
                let ptr = if let Some(db_addr) = DatabaseAddress::decode(raw_val) {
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
                };
                // 2) Dereference `ptr` strictly as a STRING variable without expansion.
                // Native WOLF yields `"<<ERROR>>"` for `< 1_000_000`, INT DB fields, OOB DB
                // cells, or any non-string variable address (used by scripts like `CE#219`
                // bubble sort to distinguish INT vs STR database columns).
                if ptr < 1_000_000 {
                    Ok("<<ERROR>>".to_owned())
                } else if let Some(db_addr) = DatabaseAddress::decode(ptr) {
                    match self.databases.read_value(db_addr) {
                        Ok(DatabaseValue::Text(text)) => Ok(text),
                        _ => Ok("<<ERROR>>".to_owned()),
                    }
                } else if let Ok(str_addr) = decode_string_address(ptr, ctx.common_event) {
                    match self.read_string_with_ctx(str_addr, ctx) {
                        Ok(text) => Ok(text),
                        Err(_) => Ok("<<ERROR>>".to_owned()),
                    }
                } else {
                    Ok("<<ERROR>>".to_owned())
                }
            }
            other => Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("unsupported 122 source mode {other}"),
            }),
        }
    }

    fn read_122_consumable_source(
        &self,
        cmd: &RawCommand,
        mode: u32,
        ctx: VarContext,
    ) -> Result<(String, Option<StringVarAddress>), WorldError> {
        if mode == 1 {
            let raw_addr = *cmd.args.get(2).ok_or_else(|| WorldError::InvalidCommand {
                opcode: 122,
                reason: "missing 122 consumable source address at args[2]".into(),
            })?;
            if let Ok(str_addr) = decode_string_address(raw_addr, ctx.common_event) {
                return Ok((self.read_string(str_addr)?, Some(str_addr)));
            }
        }
        Ok((self.resolve_122_source(cmd, mode, 0, 2, ctx)?, None))
    }

    fn read_122_destination_text(
        &self,
        dst_raw: i32,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        if let Some(db_addr) = DatabaseAddress::decode(dst_raw) {
            Ok(self.databases.read_value(db_addr)?.into_text())
        } else {
            match decode_string_address(dst_raw, ctx.common_event) {
                Ok(str_addr) => self.read_string_with_ctx(str_addr, ctx),
                Err(ArithmeticError::MissingCommonContext(_))
                    if self.execution_mode == ExecutionMode::Compat =>
                {
                    Ok(String::new())
                }
                Err(_) => match decode_numeric_address(dst_raw, ctx.common_event) {
                    Ok(addr) => Ok(self.read_number(addr, ctx)?.to_string()),
                    Err(
                        ArithmeticError::MissingCommonContext(_)
                        | ArithmeticError::InvalidAddress(_),
                    ) if self.execution_mode == ExecutionMode::Compat => Ok("0".to_owned()),
                    Err(err) => Err(err.into()),
                },
            }
        }
    }

    fn write_122_destination(
        &mut self,
        dst_raw: i32,
        value: String,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        if let Some(db_addr) = DatabaseAddress::decode(dst_raw) {
            let target_val = match self.databases.value_before_write_any_bank(db_addr)? {
                DatabaseValue::Text(_) => DatabaseValue::Text(value),
                DatabaseValue::Number(_) => {
                    DatabaseValue::Number(WolfInteger::parse_native_integer(&value)?)
                }
            };
            self.databases
                .write_cell_unchecked_bank(db_addr, target_val)
        } else {
            match decode_string_address(dst_raw, ctx.common_event) {
                Ok(str_addr) => self.write_string_with_ctx(str_addr, value, ctx),
                Err(ArithmeticError::MissingCommonContext(_))
                    if self.execution_mode == ExecutionMode::Compat =>
                {
                    Ok(())
                }
                Err(_) => match decode_numeric_address(dst_raw, ctx.common_event) {
                    Ok(addr) => {
                        let parsed = WolfInteger::parse_native_integer(&value)?;
                        self.write_number(addr, parsed, ctx)
                    }
                    Err(
                        ArithmeticError::MissingCommonContext(_)
                        | ArithmeticError::InvalidAddress(_),
                    ) if self.execution_mode == ExecutionMode::Compat => Ok(()),
                    Err(err) => Err(err.into()),
                },
            }
        }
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
enum ExpansionSourceKey {
    GlobalStr(i32),
    CommonStr { common_id: u32, slot: u8 },
    SystemStr(i32),
    Database(DatabaseAddress),
}

/// Finds the closing `]` matching the opening `[` of an expansion token, respecting nested
/// `[`/`]` pairs (such as `\udb[\v[0]:\cself[\v[1]]:0]`) and falling back to the first `]` if
/// literal unbalanced `[` text appears inside a database name.
fn find_matching_closing_bracket(rest: &str) -> Option<usize> {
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

fn parse_nonneg_index(payload: &str, max: i32) -> Result<i32, WorldError> {
    let trimmed = payload.trim();
    // Native C++ WOLF parses `\v[...]` / `\cself[...]` / `\self[...]` / `\sys[...]` indices
    // via `atoi`/`strtol` (consumes leading ASCII digits and ignores trailing punctuation typos
    // such as `\cself[10:]` while still rejecting empty, negative, or non-numeric prefixes).
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return Err(WorldError::Expansion(format!(
            "invalid non-negative variable index {payload:?}"
        )));
    }
    let idx = trimmed[..digits_len]
        .parse::<i32>()
        .map_err(|_| WorldError::Expansion(format!("variable index overflow: {payload:?}")))?;
    if idx > max {
        return Err(WorldError::Expansion(format!(
            "variable index {idx} exceeds limit {max}"
        )));
    }
    Ok(idx)
}

fn common_flat_key(common_id: u32, slot: u8) -> Result<i32, WorldError> {
    let flat = common_id
        .checked_mul(100)
        .and_then(|base| base.checked_add(u32::from(slot)))
        .filter(|&v| v < 1_000_000)
        .ok_or(WorldError::Arithmetic(
            ArithmeticError::CommonAddressOverflow,
        ))?;
    Ok(flat as i32)
}

pub(crate) fn resolve_actor_slot(actor_slot: i32, ctx: VarContext) -> Option<i32> {
    match actor_slot {
        8000 => Some(-2),
        8001..=8005 => Some(-(actor_slot - 8000 + 2)),
        9000 => ctx.event_id.map(|id| id as i32),
        0..8000 => Some(actor_slot),
        _ => None,
    }
}

fn encode_string_addr_hint(addr: StringVarAddress) -> i32 {
    match addr {
        StringVarAddress::Global(idx) => 3_000_000 + idx,
        StringVarAddress::System(idx) => 9_900_000 + idx,
        StringVarAddress::Common { common_id, slot } => {
            15_000_000 + (common_id as i32) * 100 + i32::from(slot)
        }
        StringVarAddress::ActorGraphic(actor_slot) => 9_100_000 + actor_slot * 10 + 9,
    }
}

fn check_string_limit(s: &str) -> Result<(), WorldError> {
    if s.len() > MAX_STRING_BYTES {
        return Err(WorldError::StringLimit {
            limit: MAX_STRING_BYTES,
        });
    }
    Ok(())
}

fn parse_csv_records(input: &str) -> Vec<Vec<String>> {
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

fn first_matching_name<'a>(
    mut names: impl Iterator<Item = &'a str>,
    target: &str,
) -> Result<usize, WorldError> {
    names
        .position(|candidate| candidate == target)
        .ok_or_else(|| {
            WorldError::DatabaseNameLookup(format!("database name not found: {target:?}"))
        })
}

fn apply_numeric_db_operator(old: i32, rhs: i32, op: u8) -> Result<i32, WorldError> {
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

fn apply_db_operator(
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

fn expansion_key_for_string_addr(addr: StringVarAddress) -> Option<ExpansionSourceKey> {
    match addr {
        StringVarAddress::Global(idx) => Some(ExpansionSourceKey::GlobalStr(idx)),
        StringVarAddress::System(idx) => Some(ExpansionSourceKey::SystemStr(idx)),
        StringVarAddress::Common { common_id, slot } => {
            Some(ExpansionSourceKey::CommonStr { common_id, slot })
        }
        StringVarAddress::ActorGraphic(_) => None,
    }
}

/// Computes Shift-JIS / CP932 byte length for legacy non-UTF-8 WOLF games (`<<GET_STRING_BYTE_COUNT>>`).
fn wolf_cp932_byte_len(s: &str) -> usize {
    s.chars()
        .map(|ch| {
            if ch.is_ascii() || ('\u{FF61}'..='\u{FF9F}').contains(&ch) {
                1
            } else {
                2
            }
        })
        .sum()
}

enum XyGridTarget {
    Num(i32),
    Str(String),
}

fn xy_grid_dims(grid: &BTreeMap<u32, BTreeMap<u32, i32>>) -> (usize, usize) {
    if grid.is_empty() {
        return (0, 0);
    }
    let w = grid.keys().next_back().map_or(0, |&k| k as usize + 1);
    let h = grid
        .values()
        .filter_map(|col| col.keys().next_back().copied())
        .max()
        .map_or(0, |k| k as usize + 1);
    (w, h)
}

fn parse_xy_dir_mode(tok: &str) -> Option<u8> {
    match tok {
        "4" => Some(0),
        "8" => Some(1),
        "8+" => Some(2),
        "8++" => Some(3),
        _ => None,
    }
}

/// Remaps external `DIR_XY` passability bits into WOLF internal clockwise-from-Up passability byte
/// (IDA `kalwud_exe/Game.exe` `sub_A9F440`):
/// - bit0(0x01) Up -> 0x01, bit1(0x02) Left -> 0x40, bit2(0x04) Right -> 0x04, bit3(0x08) Down -> 0x10
/// - bit4(0x10) UL -> 0x80, bit5(0x20) UR -> 0x02, bit6(0x40) DL -> 0x20, bit7(0x80) DR -> 0x08
fn remap_dir_xy_bits(raw: i32, allow_diag: bool) -> u8 {
    let v = raw.clamp(0, 255) as u8;
    let mut m = 0u8;
    if (v & 0x01) != 0 {
        m |= 0x01; // Up
    }
    if (v & 0x02) != 0 {
        m |= 0x40; // Left
    }
    if (v & 0x04) != 0 {
        m |= 0x04; // Right
    }
    if (v & 0x08) != 0 {
        m |= 0x10; // Down
    }
    if allow_diag {
        if (v & 0x10) != 0 {
            m |= 0x80; // Up-Left
        }
        if (v & 0x20) != 0 {
            m |= 0x02; // Up-Right
        }
        if (v & 0x40) != 0 {
            m |= 0x20; // Down-Left
        }
        if (v & 0x80) != 0 {
            m |= 0x08; // Down-Right
        }
    }
    m
}

/// Builds WOLF internal `(width, height, pass_mask, cost)` flat arrays (indexed by `y + height * x`)
/// from optional `/OX_XY(N)=`, `/DIR_XY(N)=`, `/COST_XY(N)=` 2D arrays per §4.2.2 (`sub_4296F0`,
/// `sub_A9F3D0`, `sub_A9F440`, `sub_A9F500`, `sub_A9F640`).
fn build_xy_passability_and_cost(
    ox: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>,
    dir: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>,
    cost: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>,
    dir_mode: u8,
) -> Result<(usize, usize, Vec<u8>, Vec<i32>), String> {
    let (ox_w, ox_h) = ox.map_or((0, 0), xy_grid_dims);
    let (dir_w, dir_h) = dir.map_or((0, 0), xy_grid_dims);
    let (cost_w, cost_h) = cost.map_or((0, 0), xy_grid_dims);
    let width = ox_w.max(dir_w).max(cost_w);
    let height = ox_h.max(dir_h).max(cost_h);
    if width == 0 || height == 0 {
        return Err("<<NoMap>> Map Size = 0".to_owned());
    }
    let total = width.saturating_mul(height);
    if total > MAX_XY_ARRAY_CELLS {
        return Err("<<Error>> Size Over".to_owned());
    }

    let mut pass = vec![0xFFu8; total];
    let allow_diag = dir_mode != 0;

    if let Some(ox_grid) = ox
        && ox_w > 0
        && ox_h > 0
    {
        let ox_at = |x: i32, y: i32| -> i32 {
            ox_grid
                .get(&(x as u32))
                .and_then(|c| c.get(&(y as u32)))
                .copied()
                .unwrap_or(0)
        };
        for x in 0..width {
            for y in 0..height {
                let idx = y + height * x;
                if ox_at(x as i32, y as i32) != 0 {
                    pass[idx] = 0x00;
                    continue;
                }
                let mut m = 0u8;
                let xi = x as i32;
                let yi = y as i32;
                let in_b = |nx: i32, ny: i32| {
                    nx >= 0 && ny >= 0 && (nx as usize) < width && (ny as usize) < height
                };
                // Orthogonal neighbors
                for (dx, dy, bit) in [
                    (0i32, -1i32, 0x01u8),
                    (1, 0, 0x04),
                    (0, 1, 0x10),
                    (-1, 0, 0x40),
                ] {
                    let (nx, ny) = (xi + dx, yi + dy);
                    if in_b(nx, ny) && ox_at(nx, ny) == 0 {
                        m |= bit;
                    }
                }
                // Diagonal neighbors with corner rules: 8 (both flanks), 8+ (either flank), 8++ (unrestricted)
                if allow_diag {
                    for (dx, dy, bit) in [
                        (1i32, -1i32, 0x02u8),
                        (1, 1, 0x08),
                        (-1, 1, 0x20),
                        (-1, -1, 0x80),
                    ] {
                        let (nx, ny) = (xi + dx, yi + dy);
                        if in_b(nx, ny) && ox_at(nx, ny) == 0 {
                            let f1 = ox_at(xi + dx, yi) == 0;
                            let f2 = ox_at(xi, yi + dy) == 0;
                            let ok = match dir_mode {
                                1 => f1 && f2,
                                2 => f1 || f2,
                                3 => true,
                                _ => false,
                            };
                            if ok {
                                m |= bit;
                            }
                        }
                    }
                }
                pass[idx] = m;
            }
        }
    }

    if let Some(dir_grid) = dir
        && dir_w > 0
        && dir_h > 0
    {
        let has_ox = ox.is_some() && ox_w > 0 && ox_h > 0;
        for x in 0..width {
            for y in 0..height {
                let raw = dir_grid
                    .get(&(x as u32))
                    .and_then(|c| c.get(&(y as u32)))
                    .copied()
                    .unwrap_or(0);
                let remapped = remap_dir_xy_bits(raw, allow_diag);
                let idx = y + height * x;
                if has_ox {
                    pass[idx] &= remapped;
                } else {
                    pass[idx] = remapped;
                }
            }
        }
    }

    let mut costs = vec![1i32; total];
    if let Some(cost_grid) = cost
        && cost_w > 0
        && cost_h > 0
    {
        for x in 0..width {
            let col = cost_grid.get(&(x as u32));
            let col_max_y = col.and_then(|c| c.keys().next_back().copied());
            for y in 0..height {
                let idx = y + height * x;
                if let Some(v) = col.and_then(|c| c.get(&(y as u32))).copied() {
                    costs[idx] = v;
                } else if col_max_y.is_some_and(|my| (y as u32) < my) {
                    costs[idx] = 0;
                } else {
                    costs[idx] = 1;
                }
            }
        }
    }

    Ok((width, height, pass, costs))
}

#[allow(clippy::too_many_arguments)]
fn xy_dijkstra_costmap(
    width: usize,
    height: usize,
    pass: &[u8],
    costs: &[i32],
    start: [i32; 2],
    max_cost: i64,
    allow_diag: bool,
    budget: usize,
) -> (Vec<i32>, usize) {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let total = width * height;
    let mut g_score = vec![i64::MAX; total];
    let mut out = vec![-1i32; total];
    if start[0] < 0 || start[1] < 0 || (start[0] as usize) >= width || (start[1] as usize) >= height
    {
        return (out, 0);
    }

    let dirs: &[(i32, i32, u8)] = if allow_diag {
        &[
            (0, -1, 0x01),
            (1, -1, 0x02),
            (1, 0, 0x04),
            (1, 1, 0x08),
            (0, 1, 0x10),
            (-1, 1, 0x20),
            (-1, 0, 0x40),
            (-1, -1, 0x80),
        ]
    } else {
        &[(0, -1, 0x01), (1, 0, 0x04), (0, 1, 0x10), (-1, 0, 0x40)]
    };

    let start_idx = (start[1] as usize) + height * (start[0] as usize);
    g_score[start_idx] = 0;
    let mut open: BinaryHeap<Reverse<(i64, usize, i32, i32)>> = BinaryHeap::new();
    open.push(Reverse((0, 0, start[0], start[1])));
    let mut seq = 1usize;
    let mut exe_count = 0usize;

    while exe_count < budget {
        let Some(Reverse((prio, _, cx, cy))) = open.pop() else {
            break;
        };
        exe_count += 1;
        let cur_idx = (cy as usize) + height * (cx as usize);
        let cur_g = g_score[cur_idx];
        if prio > cur_g {
            continue;
        }
        let mask = pass[cur_idx];
        for &(dx, dy, bit) in dirs {
            if (mask & bit) == 0 {
                continue;
            }
            let nx = cx + dx;
            let ny = cy + dy;
            if nx < 0 || ny < 0 || (nx as usize) >= width || (ny as usize) >= height {
                continue;
            }
            let next_idx = (ny as usize) + height * (nx as usize);
            let tentative_g = cur_g.saturating_add(i64::from(costs[next_idx]));
            if tentative_g < g_score[next_idx] && tentative_g <= max_cost {
                g_score[next_idx] = tentative_g;
                open.push(Reverse((tentative_g, seq, nx, ny)));
                seq += 1;
            }
        }
    }

    // WOLF 3.739 fixed `jz` extraction (`sub_4290B0`): unreachable cells -> `-1`.
    for (slot, &g) in out.iter_mut().zip(g_score.iter()) {
        *slot = if g == i64::MAX { -1 } else { g as i32 };
    }
    (out, exe_count)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn xy_weighted_astar(
    width: usize,
    height: usize,
    pass: &[u8],
    costs: &[i32],
    start: [i32; 2],
    goal: [i32; 2],
    allow_diag: bool,
    output_pos: bool,
    output_step: bool,
    max_len: Option<usize>,
    budget: usize,
) -> (String, Option<Vec<[i32; 2]>>, Option<Vec<char>>, usize) {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    if start == goal {
        let s = if output_step {
            "0".to_owned()
        } else {
            String::new()
        };
        return (s, Some(Vec::new()), Some(Vec::new()), 0);
    }
    let in_b =
        |p: [i32; 2]| p[0] >= 0 && p[1] >= 0 && (p[0] as usize) < width && (p[1] as usize) < height;
    if !in_b(start) || !in_b(goal) {
        return ("<<NoPath>>".to_owned(), None, None, 0);
    }

    let dirs: &[(i32, i32, u8, char)] = if allow_diag {
        &[
            (0, -1, 0x01, '8'),
            (1, -1, 0x02, '9'),
            (1, 0, 0x04, '6'),
            (1, 1, 0x08, '3'),
            (0, 1, 0x10, '2'),
            (-1, 1, 0x20, '1'),
            (-1, 0, 0x40, '4'),
            (-1, -1, 0x80, '7'),
        ]
    } else {
        &[
            (0, -1, 0x01, '8'),
            (1, 0, 0x04, '6'),
            (0, 1, 0x10, '2'),
            (-1, 0, 0x40, '4'),
        ]
    };

    let min_cost = costs.iter().copied().min().unwrap_or(1).max(0) as i64;
    let h_est = |p: [i32; 2]| -> i64 {
        if min_cost == 0 {
            return 0;
        }
        let dx = i64::from((goal[0] - p[0]).abs());
        let dy = i64::from((goal[1] - p[1]).abs());
        let steps = if allow_diag { dx.max(dy) } else { dx + dy };
        steps.saturating_mul(min_cost)
    };

    let total = width * height;
    let mut g_score = vec![i64::MAX; total];
    let mut came_from: Vec<Option<([i32; 2], char)>> = vec![None; total];
    let start_idx = (start[1] as usize) + height * (start[0] as usize);
    let goal_idx = (goal[1] as usize) + height * (goal[0] as usize);
    g_score[start_idx] = 0;

    let mut open: BinaryHeap<Reverse<(i64, usize, [i32; 2])>> = BinaryHeap::new();
    open.push(Reverse((h_est(start), 0, start)));
    let mut seq = 1usize;
    let mut exe_count = 0usize;

    while exe_count < budget {
        let Some(Reverse((_, _, cur))) = open.pop() else {
            break;
        };
        exe_count += 1;
        let cur_idx = (cur[1] as usize) + height * (cur[0] as usize);
        if cur_idx == goal_idx {
            let mut path_dirs = Vec::new();
            let mut path_pts = Vec::new();
            let mut node = goal;
            while let Some((prev, ch)) = came_from[(node[1] as usize) + height * (node[0] as usize)]
            {
                path_dirs.push(ch);
                path_pts.push(node);
                node = prev;
            }
            path_dirs.reverse();
            path_pts.reverse();
            if let Some(limit) = max_len
                && limit > 0
                && path_dirs.len() > limit
            {
                return ("<<NoPath/TooFar>>".to_owned(), None, None, exe_count);
            }
            let text = if output_step {
                path_dirs.len().to_string()
            } else if output_pos {
                path_pts
                    .iter()
                    .map(|p| format!("{},{}", p[0], p[1]))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                path_dirs.iter().collect()
            };
            return (text, Some(path_pts), Some(path_dirs), exe_count);
        }
        let cur_g = g_score[cur_idx];
        let mask = pass[cur_idx];
        for &(dx, dy, bit, ch) in dirs {
            if (mask & bit) == 0 {
                continue;
            }
            let next = [cur[0] + dx, cur[1] + dy];
            if !in_b(next) {
                continue;
            }
            let next_idx = (next[1] as usize) + height * (next[0] as usize);
            let cand_g = cur_g.saturating_add(i64::from(costs[next_idx]));
            if cand_g < g_score[next_idx] {
                g_score[next_idx] = cand_g;
                came_from[next_idx] = Some((cur, ch));
                open.push(Reverse((cand_g.saturating_add(h_est(next)), seq, next)));
                seq += 1;
            }
        }
    }

    if exe_count >= budget && !open.is_empty() {
        ("<<NoPath/TooFar>>".to_owned(), None, None, exe_count)
    } else {
        ("<<NoPath>>".to_owned(), None, None, exe_count)
    }
}

fn split_first_line(s: &str) -> (&str, &str) {
    if let Some(pos) = s.find('\n') {
        let line = s[..pos].strip_suffix('\r').unwrap_or(&s[..pos]);
        (line, &s[pos + 1..])
    } else {
        (s.strip_suffix('\r').unwrap_or(s), "")
    }
}

fn split_first_char(s: &str) -> (&str, &str) {
    match s.chars().next() {
        Some(ch) => s.split_at(ch.len_utf8()),
        None => ("", ""),
    }
}

fn split_last_char(s: &str) -> (&str, &str) {
    match s.char_indices().next_back() {
        Some((idx, _)) => s.split_at(idx),
        None => ("", ""),
    }
}

/// Strips WOLF RPG Editor rich-text control codes (`op=122 flags=0x40000`, IDA `kalwud_372`
/// `sub_424440` + `sub_93F4B0` on `ver >= 356`, #45).
///
/// - Preserves ruby base text before `,` in `\r[base,furigana]`.
/// - Converts `\\` to literal `\` (and when `escape_backslashes` is true on `ver >= 356`,
///   re-escapes every literal `\` as `\\`).
/// - Strips bracketed tags (`\c[...]`, `\f[...]`, `\font[...]`, `\i[...]`, `\m[...]`, `\w[...]`,
///   `\ax[...]`, `\ay[...]`, `\mx[...]`, `\my[...]`, `\space[...]`, `\at[...]`, `\s[...]`, `\v[...]`,
///   `\udb[...]`, `\cdb[...]`, `\sdb[...]`, `\cself[...]`, `\self[...]`, `\sys[...]`, `\sysS[...]`,
///   `\xy[...]`, `\xyN[...]`) and short control sequences (`\A+`, `\A-`, `\A0`, `\E`, `\!`, `\.`,
///   `\|`, `\^`, `\<`, `\>`, `\-`, `\+`, `\_`, `\/`, `\@`, `\x`, `\y`).
pub(crate) fn strip_wolf_special_codes(src: &str, escape_backslashes: bool) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let ch = src[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if i + 1 >= bytes.len() {
            if escape_backslashes {
                out.push_str("\\\\");
            } else {
                out.push('\\');
            }
            break;
        }
        let next = bytes[i + 1];
        if next == b'\\' {
            if escape_backslashes {
                out.push_str("\\\\");
            } else {
                out.push('\\');
            }
            i += 2;
            continue;
        }
        // Ruby `\r[base,furigana]`: keep `base`, drop `,furigana]`.
        if (next == b'r' || next == b'R')
            && bytes.get(i + 2) == Some(&b'[')
            && let Some(rel_end) = find_matching_closing_bracket(&src[i + 3..])
        {
            let inner = &src[i + 3..i + 3 + rel_end];
            let base = inner.split(',').next().unwrap_or(inner);
            if escape_backslashes {
                out.push_str(&base.replace('\\', "\\\\"));
            } else {
                out.push_str(base);
            }
            i = i + 3 + rel_end + 1;
            continue;
        }
        // Known bracketed tag `\name[...]` (ASCII letters/digits followed by `[`).
        let mut tag_end = i + 1;
        while tag_end < bytes.len() && bytes[tag_end].is_ascii_alphanumeric() {
            tag_end += 1;
        }
        if tag_end > i + 1 && bytes.get(tag_end) == Some(&b'[') {
            let tag = &src[i + 1..tag_end];
            let is_known_bracket = matches!(
                tag.to_ascii_lowercase().as_str(),
                "c" | "cs"
                    | "cr"
                    | "f"
                    | "font"
                    | "i"
                    | "m"
                    | "w"
                    | "s"
                    | "sp"
                    | "v"
                    | "u"
                    | "ax"
                    | "ay"
                    | "mx"
                    | "my"
                    | "space"
                    | "at"
                    | "udb"
                    | "cdb"
                    | "sdb"
                    | "cself"
                    | "self"
                    | "sys"
                    | "syss"
                    | "xy"
                    | "xyn"
            ) || (tag.len() == 2
                && matches!(tag.as_bytes()[0], b'v' | b's')
                && (b'1'..=b'9').contains(&tag.as_bytes()[1]));
            if is_known_bracket
                && let Some(rel_end) = find_matching_closing_bracket(&src[tag_end + 1..])
            {
                i = tag_end + 1 + rel_end + 1;
                continue;
            }
        }
        // `\A+`, `\A-`, `\A0` and `\sh+`, `\sh-` toggles (`kalwud_372` / OWH)
        if next == b'A' && matches!(bytes.get(i + 2), Some(b'+' | b'-' | b'0')) {
            i += 3;
            continue;
        }
        if (next == b's' || next == b'S')
            && matches!(bytes.get(i + 2), Some(b'h' | b'H'))
            && matches!(bytes.get(i + 3), Some(b'+' | b'-'))
        {
            i += 4;
            continue;
        }
        // Single-char control codes (`\!`, `\.`, `\|`, `\^`, `\<`, `\>`, `\-`, `\+`, `\_`, `\/`, `\E`, `\@`)
        if matches!(
            next,
            b'!' | b'.' | b'|' | b'^' | b'<' | b'>' | b'-' | b'+' | b'_' | b'/' | b'E' | b'@'
        ) {
            i += 2;
            continue;
        }
        // Unrecognized literal backslash
        if escape_backslashes {
            out.push_str("\\\\");
        } else {
            out.push('\\');
        }
        i += 1;
    }
    out
}

/// Computes WOLF RPG Editor halfwidth-unit string width (`<<GET_STRING_WIDTH_COUNT>>`,
/// IDA `kalwud_372` `sub_4274E0`): ASCII and UTF-8 halfwidth katakana (`U+FF61..=U+FF9F`)
/// count as `1`; all other multi-byte characters count as `2`.
pub(crate) fn wolf_char_width_units(ch: char) -> usize {
    if ch.len_utf8() <= 1 || ('\u{FF61}'..='\u{FF9F}').contains(&ch) {
        1
    } else {
        2
    }
}

pub(crate) fn wolf_string_width_count(s: &str) -> usize {
    let stripped = strip_wolf_special_codes(s, false);
    stripped.chars().map(wolf_char_width_units).sum()
}

/// Truncates `s` to at most `max_width` halfwidth units, stopping at `\n`
/// (`<<CUT_STRING_WIDTH_COUNT=...>>`, IDA `kalwud_372` `sub_4275E0`).
pub(crate) fn wolf_cut_string_width_count(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for ch in s.chars() {
        if ch == '\n' {
            break;
        }
        let w = wolf_char_width_units(ch);
        if width + w > max_width {
            break;
        }
        width += w;
        out.push(ch);
    }
    out
}

/// UTF-8-safe byte-range substring (`<<CUT_STRING_{start}_{end}>>`, IDA `kalwud_372` `sub_427AC0`).
pub(crate) fn wolf_cut_string_bytes(s: &str, start: i32, end: i32) -> String {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut lo = start.max(0) as usize;
    let mut hi = end.max(lo as i32) as usize;
    if hi > len {
        hi = len;
    }
    if lo > hi {
        return String::new();
    }
    while lo > 0 && lo < hi && (bytes[lo] & 0xC0) == 0x80 {
        lo += 1;
    }
    while hi < len && (bytes[hi] & 0xC0) == 0x80 {
        hi += 1;
    }
    if lo >= hi || hi > len {
        return String::new();
    }
    String::from_utf8_lossy(&bytes[lo..hi]).into_owned()
}

/// 0-based inclusive line-range slice joined by `"\n"` (`<<CUT_LINE_STRING_{start}_{end}>>`,
/// IDA `kalwud_372` `sub_427BA0`).
pub(crate) fn wolf_cut_line_string(s: &str, start: i32, end: i32) -> String {
    let lo = start.max(0) as usize;
    let hi = end.max(lo as i32) as usize;
    let lines: Vec<&str> = s.split('\n').collect();
    if lo >= lines.len() {
        return String::new();
    }
    let clamped_hi = hi.min(lines.len() - 1);
    lines[lo..=clamped_hi].join("\n")
}

/// Inserts `\n` line breaks so each line has at most `max_width` halfwidth units
/// (`<<AUTO_RETURN_STRING_WIDTH_COUNT=...>>`).
pub(crate) fn wolf_auto_return_string_width_count(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 16);
    for (line_idx, line) in s.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let mut width = 0usize;
        for ch in line.chars() {
            let w = wolf_char_width_units(ch);
            if width > 0 && width + w > max_width {
                out.push('\n');
                width = 0;
            }
            out.push(ch);
            width += w;
        }
    }
    out
}

fn wolf_auto_return_string_width_px(
    s: &str,
    max_px: u32,
    font_px: u32,
    mut assets: Option<&mut (dyn AssetHost + '_)>,
) -> String {
    if max_px == 0 {
        return s.to_owned();
    }
    let style = crate::host::TextMeasureStyle {
        font_face: 0,
        font_size: font_px,
        outline_width: 0,
        ..Default::default()
    };
    let mut out = String::with_capacity(s.len() + 16);
    for (line_idx, line) in s.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let mut width_px = 0u32;
        let mut buf = [0u8; 4];
        for ch in line.chars() {
            let ch_str = ch.encode_utf8(&mut buf);
            let ch_px = assets
                .as_deref_mut()
                .and_then(|h| h.measure_text(ch_str, &style).ok().flatten())
                .map(|m| m.advance.max(1) as u32)
                .unwrap_or_else(|| {
                    (wolf_char_width_units(ch) as u32 * font_px)
                        .div_ceil(2)
                        .max(1)
                });
            if width_px > 0 && width_px.saturating_add(ch_px) > max_px {
                out.push('\n');
                width_px = 0;
            }
            out.push(ch);
            width_px = width_px.saturating_add(ch_px);
        }
    }
    out
}

fn extract_slash_tag<'a>(header: &'a str, tag: &str) -> Option<&'a str> {
    let pos = header.find(tag)?;
    let rest = &header[pos + tag.len()..];
    let end = rest
        .find('/')
        .or_else(|| rest.find(">>"))
        .unwrap_or(rest.len());
    let val = rest[..end].trim();
    (!val.is_empty()).then_some(val)
}

fn parse_tag_int(s: &str) -> Option<i32> {
    let token = s.split(['/', '>']).next().unwrap_or(s).trim();
    WolfInteger::parse_native_integer(token).ok()
}

fn normalize_122_media_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.contains(['\0', '*', '?', '<', '>']) {
        return None;
    }
    // Native WOLF treats `../` relative to `Data/` (meaning game root); normalize cleanly.
    let stripped = trimmed
        .strip_prefix("../")
        .or_else(|| trimmed.strip_prefix("./"))
        .unwrap_or(&trimmed);
    normalize_virtual_save_path(stripped).ok()
}

/// Looks up a virtual media path in `SaveStore`, trying both the normalized path and its
/// `Data/`-stripped or `Data/`-prefixed counterpart (`#48` SaveStore prefix symmetry).
fn read_save_store_media(
    store: &dyn SaveStore,
    norm: &str,
) -> Result<Option<Vec<u8>>, crate::host::HostError> {
    if let Some(bytes) = store.read_named(norm)? {
        return Ok(Some(bytes));
    }
    let lower = norm.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_prefix("data/") {
        if let Some(bytes) = store.read_named(stripped)? {
            return Ok(Some(bytes));
        }
    } else {
        let prefixed = format!("Data/{norm}");
        if let Some(bytes) = store.read_named(&prefixed)? {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

fn xy_grid_astar(
    grid: &BTreeMap<u32, BTreeMap<u32, i32>>,
    start: [i32; 2],
    goal: [i32; 2],
    allow_diag: bool,
    output_pos: bool,
    max_len: Option<usize>,
    max_expansions: usize,
) -> String {
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashMap};
    if start == goal {
        return String::new();
    }
    if start[0] < 0 || start[1] < 0 || goal[0] < 0 || goal[1] < 0 {
        return "<<NoPath>>".to_owned();
    }
    let max_x = grid.keys().next_back().copied().unwrap_or(0) as i32;
    let max_y = grid
        .values()
        .filter_map(|c| c.keys().next_back().copied())
        .max()
        .unwrap_or(0) as i32;
    let bound_x = max_x.max(start[0]).max(goal[0]);
    let bound_y = max_y.max(start[1]).max(goal[1]);
    let cell_cost = |x: i32, y: i32| -> Option<i64> {
        if x < 0 || y < 0 || x > bound_x || y > bound_y {
            return None;
        }
        let val = grid
            .get(&(x as u32))
            .and_then(|c| c.get(&(y as u32)))
            .copied()
            .unwrap_or(0);
        if val < 0 {
            None
        } else {
            Some(i64::from(val.max(1)))
        }
    };
    if cell_cost(goal[0], goal[1]).is_none() {
        return "<<NoPath>>".to_owned();
    }
    let dirs: &[(i32, i32, char)] = if allow_diag {
        &[
            (0, -1, '8'),
            (1, -1, '9'),
            (1, 0, '6'),
            (1, 1, '3'),
            (0, 1, '2'),
            (-1, 1, '1'),
            (-1, 0, '4'),
            (-1, -1, '7'),
        ]
    } else {
        &[(0, -1, '8'), (1, 0, '6'), (0, 1, '2'), (-1, 0, '4')]
    };
    let h_est = |p: [i32; 2]| -> i64 {
        let dx = i64::from((goal[0] - p[0]).abs());
        let dy = i64::from((goal[1] - p[1]).abs());
        if allow_diag { dx.max(dy) } else { dx + dy }
    };
    let mut open: BinaryHeap<Reverse<(i64, usize, [i32; 2])>> = BinaryHeap::new();
    let mut g_score: HashMap<[i32; 2], i64> = HashMap::new();
    let mut came_from: HashMap<[i32; 2], ([i32; 2], char)> = HashMap::new();
    g_score.insert(start, 0);
    open.push(Reverse((h_est(start), 0, start)));
    let mut seq = 1usize;
    let mut expanded = 0usize;
    while let Some(Reverse((_, _, cur))) = open.pop() {
        if cur == goal {
            let mut path_dirs = Vec::new();
            let mut path_pts = Vec::new();
            let mut node = goal;
            while let Some(&(prev, ch)) = came_from.get(&node) {
                path_dirs.push(ch);
                path_pts.push(node);
                node = prev;
            }
            path_dirs.reverse();
            path_pts.reverse();
            if let Some(limit) = max_len
                && limit > 0
                && path_dirs.len() > limit
            {
                return "<<NoPath/TooFar>>".to_owned();
            }
            return if output_pos {
                path_pts
                    .into_iter()
                    .map(|p| format!("{},{}", p[0], p[1]))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                path_dirs.into_iter().collect()
            };
        }
        expanded += 1;
        if expanded >= max_expansions {
            return "<<NoPath/TooFar>>".to_owned();
        }
        let cur_g = g_score[&cur];
        for &(dx, dy, ch) in dirs {
            let next = [cur[0] + dx, cur[1] + dy];
            let Some(step_cost) = cell_cost(next[0], next[1]) else {
                continue;
            };
            let cand_g = cur_g.saturating_add(step_cost);
            if g_score.get(&next).is_none_or(|&old| cand_g < old) {
                g_score.insert(next, cand_g);
                came_from.insert(next, (cur, ch));
                open.push(Reverse((cand_g + h_est(next), seq, next)));
                seq += 1;
            }
        }
    }
    "<<NoPath>>".to_owned()
}

fn replace_bounded(source: &str, pattern: &str, replacement: &str) -> Result<String, WorldError> {
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    while let Some(offset) = source[cursor..].find(pattern) {
        let match_pos = cursor + offset;
        let next_len = out
            .len()
            .saturating_add(match_pos - cursor)
            .saturating_add(replacement.len());
        if next_len > MAX_STRING_BYTES {
            return Err(WorldError::StringLimit {
                limit: MAX_STRING_BYTES,
            });
        }
        out.push_str(&source[cursor..match_pos]);
        out.push_str(replacement);
        cursor = match_pos + pattern.len();
    }
    if out.len().saturating_add(source.len() - cursor) > MAX_STRING_BYTES {
        return Err(WorldError::StringLimit {
            limit: MAX_STRING_BYTES,
        });
    }
    out.push_str(&source[cursor..]);
    Ok(out)
}

fn resolve_vfs_candidate(host: &(dyn AssetHost + '_), normalized: &str) -> Option<String> {
    if host.exists(normalized) {
        return Some(normalized.to_owned());
    }
    if normalized
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data/"))
    {
        let stripped = &normalized[5..];
        if !stripped.is_empty() && host.exists(stripped) {
            return Some(stripped.to_owned());
        }
    }
    None
}

fn normalize_virtual_save_path(raw: &str) -> Result<String, WorldError> {
    let cleaned = raw.trim().replace('\\', "/");
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains(':')
        || cleaned.contains('\0')
    {
        return Err(WorldError::ProtectedPath(raw.to_owned()));
    }
    let mut parts = Vec::new();
    for segment in cleaned.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return Err(WorldError::ProtectedPath(raw.to_owned())),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(WorldError::ProtectedPath(raw.to_owned()));
    }
    Ok(parts.join("/"))
}

fn reject_protected_write_path(normalized: &str) -> Result<(), WorldError> {
    // Native WOLF (`Game.exe` `sub_45FF70`): only block writes targeting core `BasicData/*.dat`
    // or `.project` files; custom runtime data files under `Data/BasicData/` (such as
    // `Data/BasicData/DestinyDrive.program`) or `Save/*.dat` virtualize cleanly in `SaveStore`.
    let lower = normalized.to_ascii_lowercase();
    let in_basic_data = lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.contains("/basicdata/");
    if (in_basic_data && lower.ends_with(".dat")) || lower.ends_with(".project") {
        return Err(WorldError::ProtectedPath(normalized.to_owned()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Pure-Rust, zero-dependency, bounded-step ECMAScript-subset regex engine
// for WOLF 3.x `op=122` (`0x40400`/`0x40500`/`0x40600`) & `op=112` (`op==6`).
// ---------------------------------------------------------------------------

const MAX_REGEX_STEPS: usize = 100_000;
const MAX_REGEX_INSTS: usize = 4_096;
const MAX_REGEX_STACK: usize = 4_096;
const MAX_REGEX_GROUPS: usize = 64;
const MAX_REGEX_DEPTH: usize = 64;
const MAX_REGEX_REPEAT: usize = 256;

/// Result of a bounded-step WOLF regex match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WolfRegexMatch {
    pub(crate) start_char: usize,
    pub(crate) end_char: usize,
    pub(crate) start_byte: usize,
    pub(crate) end_byte: usize,
    /// Byte spans `(start, end)` for group 0 (whole match) and capture groups `1..=N`.
    groups: Vec<Option<(usize, usize)>>,
}

impl WolfRegexMatch {
    pub(crate) fn group<'a>(&self, haystack: &'a str, idx: usize) -> Option<&'a str> {
        self.groups
            .get(idx)
            .copied()
            .flatten()
            .and_then(|(s, e)| haystack.get(s..e))
    }
}

#[derive(Debug, Clone)]
enum RegexClassItem {
    Char(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

impl RegexClassItem {
    fn matches(&self, ch: char) -> bool {
        match *self {
            Self::Char(c) => ch == c,
            Self::Range(lo, hi) => (lo..=hi).contains(&ch),
            Self::Digit(pos) => ch.is_ascii_digit() == pos,
            Self::Word(pos) => is_regex_word_char(ch) == pos,
            Self::Space(pos) => is_regex_space_char(ch) == pos,
        }
    }
}

fn is_regex_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_regex_space_char(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') || ch.is_whitespace()
}

#[derive(Debug, Clone)]
enum RegexAst {
    Empty,
    Char(char),
    Any,
    Class {
        negated: bool,
        items: Vec<RegexClassItem>,
    },
    AnchorStart,
    AnchorEnd,
    WordBoundary {
        negated: bool,
    },
    Seq(Vec<RegexAst>),
    Alt(Vec<RegexAst>),
    Repeat {
        inner: Box<RegexAst>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    },
    Group {
        index: Option<usize>,
        inner: Box<RegexAst>,
    },
}

struct RegexParser<'a> {
    chars: &'a [char],
    pos: usize,
    num_groups: usize,
}

impl<'a> RegexParser<'a> {
    fn parse(pattern: &str) -> Option<(RegexAst, usize)> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut parser = RegexParser {
            chars: &chars,
            pos: 0,
            num_groups: 0,
        };
        let ast = parser.parse_alt(0)?;
        if parser.pos != parser.chars.len() {
            return None;
        }
        Some((ast, parser.num_groups))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn parse_alt(&mut self, depth: usize) -> Option<RegexAst> {
        if depth > MAX_REGEX_DEPTH {
            return None;
        }
        let mut branches = vec![self.parse_seq(depth + 1)?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.parse_seq(depth + 1)?);
        }
        if branches.len() == 1 {
            Some(branches.pop().unwrap())
        } else {
            Some(RegexAst::Alt(branches))
        }
    }

    fn parse_seq(&mut self, depth: usize) -> Option<RegexAst> {
        if depth > MAX_REGEX_DEPTH {
            return None;
        }
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if matches!(ch, '|' | ')') {
                break;
            }
            let atom = self.parse_atom(depth + 1)?;
            let node = self.parse_quantifier(atom)?;
            items.push(node);
        }
        match items.len() {
            0 => Some(RegexAst::Empty),
            1 => Some(items.pop().unwrap()),
            _ => Some(RegexAst::Seq(items)),
        }
    }

    fn parse_atom(&mut self, depth: usize) -> Option<RegexAst> {
        let ch = self.peek()?;
        match ch {
            '*' | '+' | '?' => None,
            '^' => {
                self.pos += 1;
                Some(RegexAst::AnchorStart)
            }
            '$' => {
                self.pos += 1;
                Some(RegexAst::AnchorEnd)
            }
            '.' => {
                self.pos += 1;
                Some(RegexAst::Any)
            }
            '(' => {
                self.pos += 1;
                let group_index = if self.chars.get(self.pos) == Some(&'?')
                    && self.chars.get(self.pos + 1) == Some(&':')
                {
                    self.pos += 2;
                    None
                } else {
                    if self.num_groups >= MAX_REGEX_GROUPS {
                        return None;
                    }
                    self.num_groups += 1;
                    Some(self.num_groups)
                };
                let inner = self.parse_alt(depth + 1)?;
                if self.peek() != Some(')') {
                    return None;
                }
                self.pos += 1;
                Some(RegexAst::Group {
                    index: group_index,
                    inner: Box::new(inner),
                })
            }
            '[' => self.parse_class(),
            '\\' => self.parse_escape_atom(),
            other => {
                self.pos += 1;
                Some(RegexAst::Char(other))
            }
        }
    }

    fn parse_escape_atom(&mut self) -> Option<RegexAst> {
        self.pos += 1; // consume '\\'
        let esc = self.peek()?;
        self.pos += 1;
        match esc {
            'd' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Digit(true)],
            }),
            'D' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Digit(false)],
            }),
            'w' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Word(true)],
            }),
            'W' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Word(false)],
            }),
            's' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Space(true)],
            }),
            'S' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Space(false)],
            }),
            'b' => Some(RegexAst::WordBoundary { negated: false }),
            'B' => Some(RegexAst::WordBoundary { negated: true }),
            _ => Some(RegexAst::Char(self.decode_escaped_char(esc))),
        }
    }

    fn decode_escaped_char(&mut self, esc: char) -> char {
        match esc {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'f' => '\x0c',
            'v' => '\x0b',
            '0' => '\0',
            'x' => self.parse_hex_char(2).unwrap_or('x'),
            'u' => self.parse_hex_char(4).unwrap_or('u'),
            other => other,
        }
    }

    fn parse_hex_char(&mut self, digits: usize) -> Option<char> {
        let slice = self.chars.get(self.pos..self.pos + digits)?;
        let mut val = 0u32;
        for &c in slice {
            val = (val << 4) | c.to_digit(16)?;
        }
        let ch = char::from_u32(val)?;
        self.pos += digits;
        Some(ch)
    }

    fn parse_class(&mut self) -> Option<RegexAst> {
        self.pos += 1; // consume '['
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        // ECMAScript / C++ `std::regex` grammar: an immediate `]` closes the class, so
        // `[]` matches nothing and `[^]` matches any character including `\n` (used by
        // real WOLF 3.5+ games such as `Aya no Homepage` `img=([^].*) `, #49).
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ']' {
                self.pos += 1;
                return Some(RegexAst::Class { negated, items });
            }
            let start = self.parse_class_atom()?;
            if let ClassAtom::Single(start_ch) = start
                && self.peek() == Some('-')
                && self
                    .chars
                    .get(self.pos + 1)
                    .is_some_and(|&next| next != ']')
            {
                self.pos += 1; // consume '-'
                let end = self.parse_class_atom()?;
                match end {
                    ClassAtom::Single(end_ch) => {
                        if start_ch > end_ch {
                            return None;
                        }
                        items.push(RegexClassItem::Range(start_ch, end_ch));
                    }
                    ClassAtom::Predefined(p) => {
                        items.push(RegexClassItem::Char(start_ch));
                        items.push(RegexClassItem::Char('-'));
                        items.push(p);
                    }
                }
            } else {
                items.push(match start {
                    ClassAtom::Single(c) => RegexClassItem::Char(c),
                    ClassAtom::Predefined(p) => p,
                });
            }
        }
        None
    }

    fn parse_class_atom(&mut self) -> Option<ClassAtom> {
        let ch = self.peek()?;
        self.pos += 1;
        if ch != '\\' {
            return Some(ClassAtom::Single(ch));
        }
        let esc = self.peek()?;
        self.pos += 1;
        match esc {
            'd' => Some(ClassAtom::Predefined(RegexClassItem::Digit(true))),
            'D' => Some(ClassAtom::Predefined(RegexClassItem::Digit(false))),
            'w' => Some(ClassAtom::Predefined(RegexClassItem::Word(true))),
            'W' => Some(ClassAtom::Predefined(RegexClassItem::Word(false))),
            's' => Some(ClassAtom::Predefined(RegexClassItem::Space(true))),
            'S' => Some(ClassAtom::Predefined(RegexClassItem::Space(false))),
            other => Some(ClassAtom::Single(self.decode_escaped_char(other))),
        }
    }

    fn parse_quantifier(&mut self, atom: RegexAst) -> Option<RegexAst> {
        let Some(ch) = self.peek() else {
            return Some(atom);
        };
        let (min, max) = match ch {
            '*' => {
                self.pos += 1;
                (0, None)
            }
            '+' => {
                self.pos += 1;
                (1, None)
            }
            '?' => {
                self.pos += 1;
                (0, Some(1))
            }
            '{' => {
                let Some(bounds) = self.try_parse_brace_quantifier() else {
                    return Some(atom);
                };
                bounds
            }
            _ => return Some(atom),
        };
        if min > MAX_REGEX_REPEAT || max.is_some_and(|m| m > MAX_REGEX_REPEAT || m < min) {
            return None;
        }
        let greedy = if self.peek() == Some('?') {
            self.pos += 1;
            false
        } else {
            true
        };
        Some(RegexAst::Repeat {
            inner: Box::new(atom),
            min,
            max,
            greedy,
        })
    }

    fn try_parse_brace_quantifier(&mut self) -> Option<(usize, Option<usize>)> {
        let saved = self.pos;
        self.pos += 1; // consume '{'
        let min_start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == min_start {
            self.pos = saved;
            return None;
        }
        let min_str: String = self.chars[min_start..self.pos].iter().collect();
        let Ok(min) = min_str.parse::<usize>() else {
            self.pos = saved;
            return None;
        };
        match self.peek() {
            Some('}') => {
                self.pos += 1;
                Some((min, Some(min)))
            }
            Some(',') => {
                self.pos += 1;
                if self.peek() == Some('}') {
                    self.pos += 1;
                    return Some((min, None));
                }
                let max_start = self.pos;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
                if self.pos == max_start || self.peek() != Some('}') {
                    self.pos = saved;
                    return None;
                }
                let max_str: String = self.chars[max_start..self.pos].iter().collect();
                let Ok(max) = max_str.parse::<usize>() else {
                    self.pos = saved;
                    return None;
                };
                self.pos += 1; // consume '}'
                Some((min, Some(max)))
            }
            _ => {
                self.pos = saved;
                None
            }
        }
    }
}

enum ClassAtom {
    Single(char),
    Predefined(RegexClassItem),
}

#[derive(Debug, Clone)]
enum RegexInst {
    Char(char),
    Any,
    Class {
        negated: bool,
        items: Vec<RegexClassItem>,
    },
    AnchorStart,
    AnchorEnd,
    WordBoundary {
        negated: bool,
    },
    Split(usize, usize),
    Jump(usize),
    SaveStart(usize),
    SaveEnd(usize),
    MarkLoop(usize),
    CheckProgress(usize),
    Match,
}

struct CompiledRegex {
    insts: Vec<RegexInst>,
    num_groups: usize,
    num_loops: usize,
}

struct RegexCompiler {
    insts: Vec<RegexInst>,
    num_loops: usize,
}

impl RegexCompiler {
    fn compile(pattern: &str) -> Option<CompiledRegex> {
        let (ast, num_groups) = RegexParser::parse(pattern)?;
        let mut compiler = Self {
            insts: Vec::new(),
            num_loops: 0,
        };
        compiler.emit(RegexInst::SaveStart(0))?;
        compiler.compile_node(&ast)?;
        compiler.emit(RegexInst::SaveEnd(0))?;
        compiler.emit(RegexInst::Match)?;
        Some(CompiledRegex {
            insts: compiler.insts,
            num_groups,
            num_loops: compiler.num_loops,
        })
    }

    fn emit(&mut self, inst: RegexInst) -> Option<usize> {
        if self.insts.len() >= MAX_REGEX_INSTS {
            return None;
        }
        let pc = self.insts.len();
        self.insts.push(inst);
        Some(pc)
    }

    fn compile_node(&mut self, node: &RegexAst) -> Option<()> {
        match node {
            RegexAst::Empty => Some(()),
            RegexAst::Char(c) => {
                self.emit(RegexInst::Char(*c))?;
                Some(())
            }
            RegexAst::Any => {
                self.emit(RegexInst::Any)?;
                Some(())
            }
            RegexAst::Class { negated, items } => {
                self.emit(RegexInst::Class {
                    negated: *negated,
                    items: items.clone(),
                })?;
                Some(())
            }
            RegexAst::AnchorStart => {
                self.emit(RegexInst::AnchorStart)?;
                Some(())
            }
            RegexAst::AnchorEnd => {
                self.emit(RegexInst::AnchorEnd)?;
                Some(())
            }
            RegexAst::WordBoundary { negated } => {
                self.emit(RegexInst::WordBoundary { negated: *negated })?;
                Some(())
            }
            RegexAst::Seq(items) => {
                for item in items {
                    self.compile_node(item)?;
                }
                Some(())
            }
            RegexAst::Alt(branches) => {
                if branches.is_empty() {
                    return Some(());
                }
                let mut jump_patches = Vec::with_capacity(branches.len().saturating_sub(1));
                for (i, branch) in branches.iter().enumerate() {
                    let is_last = i + 1 == branches.len();
                    if is_last {
                        self.compile_node(branch)?;
                    } else {
                        let split_pc = self.emit(RegexInst::Split(0, 0))?;
                        let first_pc = self.insts.len();
                        self.compile_node(branch)?;
                        let jump_pc = self.emit(RegexInst::Jump(0))?;
                        let next_branch_pc = self.insts.len();
                        self.insts[split_pc] = RegexInst::Split(first_pc, next_branch_pc);
                        jump_patches.push(jump_pc);
                    }
                }
                let end_pc = self.insts.len();
                for jpc in jump_patches {
                    self.insts[jpc] = RegexInst::Jump(end_pc);
                }
                Some(())
            }
            RegexAst::Group { index, inner } => {
                if let Some(idx) = *index {
                    self.emit(RegexInst::SaveStart(idx))?;
                    self.compile_node(inner)?;
                    self.emit(RegexInst::SaveEnd(idx))?;
                } else {
                    self.compile_node(inner)?;
                }
                Some(())
            }
            RegexAst::Repeat {
                inner,
                min,
                max,
                greedy,
            } => {
                // Fast single-copy `e+` (`min == 1, max == None`) without duplicating `inner`.
                if *min == 1 && max.is_none() {
                    let slot = self.num_loops;
                    self.num_loops += 1;
                    let body_pc = self.emit(RegexInst::MarkLoop(slot))?;
                    self.compile_node(inner)?;
                    let split_pc = self.emit(RegexInst::Split(0, 0))?;
                    let rep_pc = self.emit(RegexInst::CheckProgress(slot))?;
                    self.emit(RegexInst::Jump(body_pc))?;
                    let after_pc = self.insts.len();
                    self.insts[split_pc] = if *greedy {
                        RegexInst::Split(rep_pc, after_pc)
                    } else {
                        RegexInst::Split(after_pc, rep_pc)
                    };
                    return Some(());
                }
                for _ in 0..*min {
                    self.compile_node(inner)?;
                }
                match *max {
                    Some(m) => {
                        for _ in *min..m {
                            let split_pc = self.emit(RegexInst::Split(0, 0))?;
                            let body_pc = self.insts.len();
                            self.compile_node(inner)?;
                            let after_pc = self.insts.len();
                            self.insts[split_pc] = if *greedy {
                                RegexInst::Split(body_pc, after_pc)
                            } else {
                                RegexInst::Split(after_pc, body_pc)
                            };
                        }
                    }
                    None => {
                        let slot = self.num_loops;
                        self.num_loops += 1;
                        let loop_pc = self.emit(RegexInst::Split(0, 0))?;
                        let body_pc = self.emit(RegexInst::MarkLoop(slot))?;
                        self.compile_node(inner)?;
                        self.emit(RegexInst::CheckProgress(slot))?;
                        self.emit(RegexInst::Jump(loop_pc))?;
                        let after_pc = self.insts.len();
                        self.insts[loop_pc] = if *greedy {
                            RegexInst::Split(body_pc, after_pc)
                        } else {
                            RegexInst::Split(after_pc, body_pc)
                        };
                    }
                }
                Some(())
            }
        }
    }
}

fn exec_regex_at(
    compiled: &CompiledRegex,
    chars: &[char],
    char_bytes: &[usize],
    start_pos: usize,
    steps: &mut usize,
) -> Option<WolfRegexMatch> {
    struct Frame {
        pc: usize,
        pos: usize,
        slots: Vec<Option<usize>>,
        loop_marks: Vec<Option<usize>>,
    }

    let mut stack: Vec<Frame> = Vec::with_capacity(16);
    let mut pc = 0usize;
    let mut pos = start_pos;
    let mut slots = vec![None; (compiled.num_groups + 1) * 2];
    let mut loop_marks = vec![None; compiled.num_loops];

    loop {
        *steps = steps.saturating_add(1);
        if *steps > MAX_REGEX_STEPS {
            return None;
        }
        let matched_step = match &compiled.insts[pc] {
            RegexInst::Char(expected) => {
                if chars.get(pos) == Some(expected) {
                    pos += 1;
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::Any => {
                if let Some(&ch) = chars.get(pos)
                    && ch != '\n'
                    && ch != '\r'
                {
                    pos += 1;
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::Class { negated, items } => {
                if let Some(&ch) = chars.get(pos) {
                    let hit = items.iter().any(|item| item.matches(ch));
                    if hit != *negated {
                        pos += 1;
                        pc += 1;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            RegexInst::AnchorStart => {
                if pos == 0 {
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::AnchorEnd => {
                if pos == chars.len() {
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::WordBoundary { negated } => {
                let left_word = pos > 0 && is_regex_word_char(chars[pos - 1]);
                let right_word = pos < chars.len() && is_regex_word_char(chars[pos]);
                let is_boundary = left_word != right_word;
                if is_boundary != *negated {
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::Split(first, second) => {
                if stack.len() < MAX_REGEX_STACK {
                    stack.push(Frame {
                        pc: *second,
                        pos,
                        slots: slots.clone(),
                        loop_marks: loop_marks.clone(),
                    });
                }
                pc = *first;
                true
            }
            RegexInst::Jump(target) => {
                pc = *target;
                true
            }
            RegexInst::SaveStart(g) => {
                slots[g * 2] = Some(pos);
                pc += 1;
                true
            }
            RegexInst::SaveEnd(g) => {
                slots[g * 2 + 1] = Some(pos);
                pc += 1;
                true
            }
            RegexInst::MarkLoop(slot) => {
                loop_marks[*slot] = Some(pos);
                pc += 1;
                true
            }
            RegexInst::CheckProgress(slot) => {
                if loop_marks[*slot] == Some(pos) {
                    false
                } else {
                    pc += 1;
                    true
                }
            }
            RegexInst::Match => {
                let start_char = slots[0].unwrap_or(start_pos);
                let end_char = slots[1].unwrap_or(pos);
                let mut groups = Vec::with_capacity(compiled.num_groups + 1);
                for g in 0..=compiled.num_groups {
                    let span = match (slots[g * 2], slots[g * 2 + 1]) {
                        (Some(s), Some(e)) if s <= e => Some((char_bytes[s], char_bytes[e])),
                        _ => None,
                    };
                    groups.push(span);
                }
                return Some(WolfRegexMatch {
                    start_char,
                    end_char,
                    start_byte: char_bytes[start_char],
                    end_byte: char_bytes[end_char],
                    groups,
                });
            }
        };
        if !matched_step {
            let frame = stack.pop()?;
            pc = frame.pc;
            pos = frame.pos;
            slots = frame.slots;
            loop_marks = frame.loop_marks;
        }
    }
}

fn prepare_haystack_chars(haystack: &str) -> (Vec<char>, Vec<usize>) {
    let mut chars = Vec::with_capacity(haystack.len());
    let mut bytes = Vec::with_capacity(haystack.len() + 1);
    for (byte_idx, ch) in haystack.char_indices() {
        chars.push(ch);
        bytes.push(byte_idx);
    }
    bytes.push(haystack.len());
    (chars, bytes)
}

fn search_compiled_from(
    compiled: &CompiledRegex,
    chars: &[char],
    char_bytes: &[usize],
    from_char: usize,
    steps: &mut usize,
) -> Option<WolfRegexMatch> {
    for start in from_char..=chars.len() {
        if *steps > MAX_REGEX_STEPS {
            return None;
        }
        if let Some(m) = exec_regex_at(compiled, chars, char_bytes, start, steps) {
            return Some(m);
        }
    }
    None
}

/// Searches for the leftmost match of ECMAScript-subset `pattern` inside `haystack`
/// with a strict 100,000-step execution cap (zero-dependency, safe against ReDoS).
pub(crate) fn wolf_regex_search(haystack: &str, pattern: &str) -> Option<WolfRegexMatch> {
    let compiled = RegexCompiler::compile(pattern)?;
    let (chars, char_bytes) = prepare_haystack_chars(haystack);
    let mut steps = 0usize;
    search_compiled_from(&compiled, &chars, &char_bytes, 0, &mut steps)
}

/// Runs up to `max_searches` non-overlapping ECMAScript regex searches inside `haystack` and
/// collects capture groups `1..N` (up to `max_captures` total entries), matching WOLF 3.72
/// `op=122 flags=0x40500` (`sub_9F6850` `0x9fa036..0x9fa25d`).
pub(crate) fn wolf_regex_find_all_captures(
    haystack: &str,
    pattern: &str,
    max_searches: usize,
    max_captures: usize,
) -> Vec<String> {
    let Some(compiled) = RegexCompiler::compile(pattern) else {
        return Vec::new();
    };
    let (chars, char_bytes) = prepare_haystack_chars(haystack);
    let mut results = Vec::new();
    let mut search_pos = 0usize;
    let mut searches = 0usize;
    let mut steps = 0usize;
    while results.len() < max_captures
        && searches < max_searches
        && search_pos <= chars.len()
        && steps <= MAX_REGEX_STEPS
    {
        let Some(m) = search_compiled_from(&compiled, &chars, &char_bytes, search_pos, &mut steps)
        else {
            break;
        };
        searches += 1;
        if m.groups.len() > 1 {
            for g in 1..m.groups.len() {
                results.push(m.group(haystack, g).unwrap_or("").to_owned());
                if results.len() >= max_captures {
                    break;
                }
            }
        }
        if m.end_char > m.start_char {
            search_pos = m.end_char;
        } else if m.end_char < chars.len() {
            search_pos = m.end_char + 1;
        } else {
            break;
        }
    }
    results
}

fn expand_regex_replacement(
    replacement: &str,
    haystack: &str,
    m: &WolfRegexMatch,
    num_groups: usize,
) -> String {
    let mut out = String::with_capacity(replacement.len());
    let bytes = replacement.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'$' => {
                    out.push('$');
                    i += 2;
                    continue;
                }
                b'&' => {
                    out.push_str(&haystack[m.start_byte..m.end_byte]);
                    i += 2;
                    continue;
                }
                b'`' => {
                    out.push_str(&haystack[..m.start_byte]);
                    i += 2;
                    continue;
                }
                b'\'' => {
                    out.push_str(&haystack[m.end_byte..]);
                    i += 2;
                    continue;
                }
                b'0' => {
                    out.push_str(&haystack[m.start_byte..m.end_byte]);
                    i += 2;
                    continue;
                }
                b'1'..=b'9' => {
                    let d1 = (bytes[i + 1] - b'0') as usize;
                    if i + 2 < bytes.len() && bytes[i + 2].is_ascii_digit() {
                        let d2 = d1 * 10 + (bytes[i + 2] - b'0') as usize;
                        if d2 <= num_groups {
                            if let Some(captured) = m.group(haystack, d2) {
                                out.push_str(captured);
                            }
                            i += 3;
                            continue;
                        }
                    }
                    if let Some(captured) = m.group(haystack, d1) {
                        out.push_str(captured);
                    }
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = replacement[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Replaces all non-overlapping matches of `pattern` in `haystack` with `replacement`
/// (supporting `$$`, `$&`, `$0`, `$1..$9`, `` $` ``, `$'`), bounded by [`MAX_REGEX_STEPS`]
/// and [`MAX_STRING_BYTES`]. Invalid regex patterns leave `haystack` unchanged.
pub(crate) fn wolf_regex_replace(
    haystack: &str,
    pattern: &str,
    replacement: &str,
) -> Result<String, WorldError> {
    let Some(compiled) = RegexCompiler::compile(pattern) else {
        return Ok(haystack.to_owned());
    };
    let (chars, char_bytes) = prepare_haystack_chars(haystack);
    let mut out = String::with_capacity(haystack.len());
    let mut last_emitted = 0usize;
    let mut search_pos = 0usize;
    let mut steps = 0usize;

    while search_pos <= chars.len() && steps <= MAX_REGEX_STEPS {
        let Some(m) = search_compiled_from(&compiled, &chars, &char_bytes, search_pos, &mut steps)
        else {
            break;
        };
        let prefix = &haystack[char_bytes[last_emitted]..m.start_byte];
        let rep = expand_regex_replacement(replacement, haystack, &m, compiled.num_groups);
        if out
            .len()
            .saturating_add(prefix.len())
            .saturating_add(rep.len())
            > MAX_STRING_BYTES
        {
            return Err(WorldError::StringLimit {
                limit: MAX_STRING_BYTES,
            });
        }
        out.push_str(prefix);
        out.push_str(&rep);
        last_emitted = m.end_char;
        if m.end_char > m.start_char {
            search_pos = m.end_char;
        } else if m.end_char < chars.len() {
            let ch = chars[m.end_char];
            if out.len().saturating_add(ch.len_utf8()) > MAX_STRING_BYTES {
                return Err(WorldError::StringLimit {
                    limit: MAX_STRING_BYTES,
                });
            }
            out.push(ch);
            last_emitted = m.end_char + 1;
            search_pos = m.end_char + 1;
        } else {
            break;
        }
    }
    let tail = &haystack[char_bytes[last_emitted]..];
    if out.len().saturating_add(tail.len()) > MAX_STRING_BYTES {
        return Err(WorldError::StringLimit {
            limit: MAX_STRING_BYTES,
        });
    }
    out.push_str(tail);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::InMemorySaveStore;
    use wolf_data::{
        DatabaseProjectField, DatabaseProjectType, DatabaseRow, Span, TextEncoding, WolfString,
    };

    fn ws(s: &str) -> WolfString {
        WolfString {
            span: Span::new(0, 0),
            raw: s.as_bytes().to_vec(),
            text: s.to_owned(),
            encoding: TextEncoding::Utf8,
        }
    }

    fn raw_cmd(opcode: u32, args: Vec<i32>, strings: Vec<&str>) -> RawCommand {
        RawCommand {
            span: Span::new(0, 0),
            opcode,
            args,
            indent: 0,
            strings: strings.into_iter().map(ws).collect(),
            terminator: 0,
            movement: None,
            extension: None,
        }
    }

    fn sample_world_with_databases() -> WorldState {
        let mut world = WorldState::new();
        let make_db = |rows: Vec<DatabaseRow>| Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![1000, 2000, 1001],
                rows,
            }],
            terminator: 0xC4,
        };
        let proj = DatabaseProject {
            types: vec![DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("Items"),
                description: ws(""),
                fields: vec![
                    DatabaseProjectField {
                        name: ws("Price"),
                        field_type: 0,
                        memo: ws(""),
                        string_args: vec![],
                        int_args: vec![],
                        default_value: 77,
                    },
                    DatabaseProjectField {
                        name: ws("Label"),
                        field_type: 1,
                        memo: ws(""),
                        string_args: vec![],
                        int_args: vec![],
                        default_value: 0,
                    },
                    DatabaseProjectField {
                        name: ws("Power"),
                        field_type: 0,
                        memo: ws(""),
                        string_args: vec![],
                        int_args: vec![],
                        default_value: 5,
                    },
                ],
                row_names: vec![ws("Potion"), ws("Ether")],
                raw_field_type_list_size: 3,
            }],
        };

        let user_db = make_db(vec![
            DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![100, 25],
                strings: vec![ws("Red Potion")],
            },
            DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![250, 60],
                strings: vec![ws("Blue Ether")],
            },
        ]);
        let mut_db = make_db(vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![10, 2],
            strings: vec![ws("Start")],
        }]);

        // System DB with 2 types: type 0 (normal), type 1 (has 10 reserved rows per 946C00)
        let mut sys_db = make_db(vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![50, 1],
            strings: vec![ws("SysRow0")],
        }]);
        sys_db.types.push(DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000],
            rows: (0..14)
                .map(|i| DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![i],
                    strings: vec![],
                })
                .collect(),
        });

        world
            .databases
            .load(DatabaseKind::User, &user_db, Some(&proj))
            .unwrap();
        world
            .databases
            .load(DatabaseKind::Mutable, &mut_db, Some(&proj))
            .unwrap();
        world
            .databases
            .load(DatabaseKind::System, &sys_db, None)
            .unwrap();
        world
    }

    #[test]
    fn database_250_read_write_reset_names_and_counts() {
        let mut world = sample_world_with_databases();
        let ctx = VarContext::default();

        // Read UserDB cell by name: Items / Ether / Price -> V[1]
        let read_cmd = raw_cmd(
            250,
            vec![
                0,
                0,
                0,
                0x1000 | 0x200 | 0x10000 | 0x20000 | 0x40000,
                2_000_001,
            ],
            vec!["", "Items", "Ether", "Price"],
        );
        world.execute_database_command(&read_cmd, ctx).unwrap();
        assert_eq!(world.globals.number(1), 250);

        // Read SystemDB type 1 row count (-1): 14 - 10 reserved = 4
        let count_cmd = raw_cmd(250, vec![1, -1, 0, 0x1000 | 0x100, 2_000_002], vec![]);
        world.execute_database_command(&count_cmd, ctx).unwrap();
        assert_eq!(world.globals.number(2), 4);

        // Read UserDB row name (-3): row 1 -> S[1] = "Ether"
        let name_cmd = raw_cmd(250, vec![0, 1, -3, 0x1000 | 0x200, 3_000_001], vec![]);
        world.execute_database_command(&name_cmd, ctx).unwrap();
        assert_eq!(world.globals.string(1), "Ether");

        // Mutable DB read beyond row vector returns project default (77)
        let oob_read = DatabaseAddress {
            kind: DatabaseKind::Mutable,
            type_id: 0,
            row: 3,
            field: 0,
        };
        assert_eq!(world.databases.read_number(oob_read).unwrap(), 77);

        // Mutable DB write beyond row vector auto-resizes and applies operator `+=` (op=1)
        let write_add = raw_cmd(250, vec![0, 3, 0, 0x0010, 23], vec![]);
        world.execute_database_command(&write_add, ctx).unwrap();
        assert_eq!(world.databases.read_number(oob_read).unwrap(), 100);
        // Other column on auto-created row got its project default (5)
        assert_eq!(
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 3,
                    field: 2,
                })
                .unwrap(),
            5
        );

        // Single row reset (field == -2) restores project default 77
        let reset_row = raw_cmd(250, vec![0, 3, -2, 0, 0], vec![]);
        world.execute_database_command(&reset_row, ctx).unwrap();
        assert_eq!(world.databases.read_number(oob_read).unwrap(), 77);

        // Whole type reset (row == -2) resizes to project row count (2)
        let reset_type = raw_cmd(250, vec![0, -2, 0, 0, 0], vec![]);
        world.execute_database_command(&reset_type, ctx).unwrap();
        assert_eq!(
            world.databases.row_count(DatabaseKind::Mutable, 0).unwrap(),
            2
        );

        // Writing to UserDB succeeds in-memory; SystemDB remains strictly read-only.
        let user_write = raw_cmd(250, vec![0, 0, 0, 0x200, 123], vec![]);
        world.execute_database_command(&user_write, ctx).unwrap();
        assert_eq!(
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            123
        );
        let ro_write = raw_cmd(250, vec![0, 0, 0, 0x100, 1], vec![]);
        assert!(matches!(
            world.execute_database_command(&ro_write, ctx),
            Err(WorldError::ReadOnlyBank(DatabaseKind::System))
        ));
    }

    #[test]
    fn string_122_all_operations_and_virtual_save_store() {
        let mut world = WorldState::new();
        let ctx = VarContext::default();
        let mut store = InMemorySaveStore::new();

        // Set & Append
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x000], vec!["alpha\nbeta"]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(0), "alpha\nbeta");
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x100], vec!["\ngamma"]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(0), "alpha\nbeta\ngamma");

        // Consume first line from S[0] -> S[1]
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_001, 0x301, 3_000_000], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(1), "alpha");
        assert_eq!(world.globals.string(0), "beta\ngamma");

        // Consume first UTF-8 char (multi-byte Japanese)
        world.globals.set_string(2, "あいう".into()).unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_003, 0x401, 3_000_002], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(3), "あ");
        assert_eq!(world.globals.string(2), "いう");

        // Remove all (restarting at 0: "aabb" removing "ab" collapses completely to "")
        world.globals.set_string(4, "aabb".into()).unwrap();
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_004, 0x800], vec!["ab"]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(4), "");

        // Replace all
        world.globals.set_string(4, "foo-bar-foo".into()).unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_004, 0x900], vec!["foo", "baz"]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(4), "baz-bar-baz");

        // Slice before & after + <<NotFound>>
        world.globals.set_string(5, "key=value".into()).unwrap();
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_005, 0xA00], vec!["="]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(5), "key");

        world.globals.set_string(5, "key=value".into()).unwrap();
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_005, 0xB00], vec!["="]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(5), "value");

        world
            .execute_string_command(&raw_cmd(122, vec![3_000_005, 0xB00], vec![":"]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(5), "<<NotFound>>");

        // Numeric destination parses via atoi
        world
            .execute_string_command(
                &raw_cmd(122, vec![2_000_010, 0x000], vec!["  -42px"]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.number(10), -42);

        // Virtual file read missing -> <NoFile>, write -> exists=1 -> read back
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_006, 0x500], vec!["Save/note.txt"]),
                ctx,
                Some(&mut store),
            )
            .unwrap();
        assert_eq!(world.globals.string(6), "<NoFile>");

        world.globals.set_string(7, "hello save".into()).unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_007, 0x600], vec!["Save/note.txt"]),
                ctx,
                Some(&mut store),
            )
            .unwrap();
        world
            .execute_string_command(
                &raw_cmd(
                    122,
                    vec![2_000_011, 0x40200],
                    vec!["<<GET_FILE_EXIST>>Save/note.txt"],
                ),
                ctx,
                Some(&mut store),
            )
            .unwrap();
        assert_eq!(world.globals.number(11), 1);
        world
            .execute_string_command(
                &raw_cmd(
                    122,
                    vec![3_000_008, 0x40200],
                    vec!["<<GET_FILE_EXIST>>Save/absent.txt"],
                ),
                ctx,
                Some(&mut store),
            )
            .unwrap();
        assert_eq!(world.globals.string(8), "0");
        assert!(matches!(
            world.execute_string_command(
                &raw_cmd(
                    122,
                    vec![3_000_008, 0x40200],
                    vec!["<<UNKNOWN>>Save/note.txt"]
                ),
                ctx,
                Some(&mut store),
            ),
            Err(WorldError::InvalidCommand { opcode: 122, .. })
        ));
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_006, 0x500], vec!["Save/note.txt"]),
                ctx,
                Some(&mut store),
            )
            .unwrap();
        assert_eq!(world.globals.string(6), "hello save");

        // Protected BasicData/*.dat write rejected
        assert!(matches!(
            world.execute_string_command(
                &raw_cmd(122, vec![3_000_007, 0x600], vec!["BasicData/Game.dat"]),
                ctx,
                Some(&mut store),
            ),
            Err(WorldError::ProtectedPath(_))
        ));
    }

    #[test]
    fn variable_expansion_covers_all_token_families_and_nested_db() {
        let mut world = sample_world_with_databases();
        world.globals.set_number(0, 1);
        world.globals.set_string(2, "Hero".into()).unwrap();
        world.commons.set_number(300, 99);
        world.commons.set_string(305, "Blade".into()).unwrap();
        world.systems.set_number(11, 60);
        world.systems.set_string(60, "MyGame".into()).unwrap();
        world.set_active_map(5);
        world.set_map_event_number(5, 7, 2, 123);

        let ctx = VarContext {
            map_id: Some(5),
            event_id: Some(7),
            common_event: Some(3),
        };
        let expanded = world
            .expand_text(
                "\\f[20]\\s[2] (#\\v[0]) \\cself[0] \\cself[5] self=\\self[2] sys=\\sys[11]/\\sysS[60] udb=\\udb[0:\\v[0]:1] cdb=\\cdb[Items:Potion:Label] sdb=\\sdb[0:0:1]",
                ctx,
            )
            .unwrap();
        assert_eq!(
            expanded,
            "\\f[20]Hero (#1) 99 Blade self=123 sys=60/MyGame udb=Blue Ether cdb=Start sdb=SysRow0"
        );
    }

    #[test]
    fn system_variable_clamping_collision_exchange_and_map_scoping() {
        let mut world = WorldState::new();
        let ctx = VarContext::default();
        world.write_number(VarAddress::System(33), 99, ctx).unwrap();
        assert_eq!(world.systems.number(33), 2);
        world
            .write_number(VarAddress::System(100), -10, ctx)
            .unwrap();
        assert_eq!(world.systems.number(100), 0);
        world.write_number(VarAddress::System(138), 1, ctx).unwrap();
        world.write_number(VarAddress::System(138), 9, ctx).unwrap();
        assert_eq!(world.systems.number(138), 1);

        // Collision swap & GamePro.exe `0x9b15e0` (`9BD760`) invalid-code guard in `Sys[52..=57]`
        world.systems.set_number(52, 144);
        world.systems.set_number(53, 145);
        world.systems.set_number(54, 146);
        world.systems.set_number(55, 301);
        world.systems.set_number(56, 302);
        world.systems.set_number(57, 303);
        world
            .write_number(VarAddress::System(52), 145, ctx)
            .unwrap();
        assert_eq!(world.systems.number(52), 145);
        assert_eq!(world.systems.number(53), 144);
        // Invalid keyboard (`0`, `-1`, `99`, `356`) and pad (`0`, `300`, `321`) codes are ignored!
        for bad_kb in [0, -1, 99, 356] {
            world
                .write_number(VarAddress::System(52), bad_kb, ctx)
                .unwrap();
        }
        assert_eq!(world.systems.number(52), 145);
        assert_eq!(world.systems.number(53), 144);
        for bad_pad in [0, -1, 300, 321] {
            world
                .write_number(VarAddress::System(55), bad_pad, ctx)
                .unwrap();
        }
        assert_eq!(world.systems.number(55), 301);
        // Valid pad swap (`302` -> `Sys[55]`) exchanges with `Sys[56]`.
        world
            .write_number(VarAddress::System(55), 302, ctx)
            .unwrap();
        assert_eq!(world.systems.number(55), 302);
        assert_eq!(world.systems.number(56), 301);

        // Map-scoped event self variables persist across map switches
        world.set_active_map(1);
        world
            .write_number(
                VarAddress::Event(3),
                42,
                VarContext {
                    map_id: Some(1),
                    event_id: Some(4),
                    common_event: None,
                },
            )
            .unwrap();
        world.set_active_map(2);
        assert_eq!(
            world
                .read_number(
                    VarAddress::Event(3),
                    VarContext {
                        map_id: Some(2),
                        event_id: Some(4),
                        common_event: None,
                    },
                )
                .unwrap(),
            0
        );
        world.set_active_map(1);
        assert_eq!(
            world
                .read_number(
                    VarAddress::Event(3),
                    VarContext {
                        map_id: Some(1),
                        event_id: Some(4),
                        common_event: None,
                    },
                )
                .unwrap(),
            42
        );
    }

    #[test]
    fn milestone2_db250_4arg_name_lookup_csv251_dirlist122_and_inline_vars() {
        struct MockAssets {
            files: BTreeMap<String, Vec<u8>>,
        }
        impl AssetHost for MockAssets {
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                self.files
                    .get(path)
                    .cloned()
                    .ok_or_else(|| HostError::NotFound(path.to_owned()))
            }
            fn exists(&self, path: &str) -> bool {
                self.files.contains_key(path)
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
                Err(HostError::NotFound(path.to_owned()))
            }
            fn list_paths(&self) -> Vec<String> {
                self.files.keys().cloned().collect()
            }
        }

        let mut world = sample_world_with_databases();
        let ctx = VarContext::default();

        // 1. 250 4-arg literal string write into Mutable DB row 0, field 1 (Label)
        world
            .execute_database_command(
                &raw_cmd(250, vec![0, 0, 1, 0x0002], vec!["UpdatedLabel"]),
                ctx,
            )
            .unwrap();
        assert_eq!(
            world
                .databases
                .read_text(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            "UpdatedLabel"
        );

        // 2. 250 Read -3 metadata queries: type name & index, row index by name, field name & index
        // (-3, -3) with numeric type 0 -> type name ("Items") into S[10]
        world
            .execute_database_command(
                &raw_cmd(250, vec![0, -3, -3, 0x1200, 3_000_010], vec![]),
                ctx,
            )
            .unwrap();
        assert_eq!(world.globals.string(10), "Items");

        // (-3, -3) with named type ("Items", flag 0x10000) -> type index 0 into V[10]
        world
            .execute_database_command(
                &raw_cmd(250, vec![99, -3, -3, 0x11200, 2_000_010], vec!["", "Items"]),
                ctx,
            )
            .unwrap();
        assert_eq!(world.globals.number(10), 0);

        // (named row "Ether", -3) -> row index 1 into V[11]
        world
            .execute_database_command(
                &raw_cmd(
                    250,
                    vec![0, 0, -3, 0x21200, 2_000_011],
                    vec!["", "", "Ether"],
                ),
                ctx,
            )
            .unwrap();
        assert_eq!(world.globals.number(11), 1);

        // (-3, numeric field 2) -> field name ("Power") into S[11]
        world
            .execute_database_command(
                &raw_cmd(250, vec![0, -3, 2, 0x1200, 3_000_011], vec![]),
                ctx,
            )
            .unwrap();
        assert_eq!(world.globals.string(11), "Power");

        // (-3, named field "Label") -> field index 1 into V[12] via indirect destination (source_mode=1)
        world.globals.set_number(20, 2_000_012);
        world
            .execute_database_command(
                &raw_cmd(
                    250,
                    vec![0, -3, 0, 0x41201, 2_000_020],
                    vec!["", "", "", "Label"],
                ),
                ctx,
            )
            .unwrap();
        assert_eq!(world.globals.number(12), 1);

        // 3. 251 CSV import (UTF-8 BOM + column header skip + quoted comma field + row limit + Data/ prefix stripping)
        let mut assets = MockAssets {
            files: BTreeMap::from([
                (
                    "Other texts_EN.csv".into(),
                    b"\xEF\xBB\xBFID,For Title Menu,Cost\n500,\"Hi, Elixir\",99\n750,Mega,120\n"
                        .to_vec(),
                ),
                (
                    // Shift-JIS (CP932) with WOLF header line: `888,アイテム,44` ("アイテム" = 0x83 0x41 0x83 0x43 0x83 0x65 0x83 0x80)
                    "Other texts_JP.csv".into(),
                    b"ID,Name,Cost\n888,\x83\x41\x83\x43\x83\x65\x83\x80,44\n".to_vec(),
                ),
                ("BGM/battle.ogg".into(), vec![]),
                ("BGM/title.ogg".into(), vec![]),
                ("SE/click.ogg".into(), vec![]),
            ]),
        };
        // Import with row limit = 1: skips line 0 header ("For Title Menu") and writes ONLY row 0 (not row 1 = 750)
        assert!(
            world
                .execute_import_database_251(
                    &raw_cmd(
                        251,
                        vec![0, 0, 0, 0x200, 1],
                        vec!["Data/Other texts_EN.csv"]
                    ),
                    ctx,
                    Some(&mut assets),
                )
                .unwrap()
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            DatabaseValue::Number(500)
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            DatabaseValue::Text("Hi, Elixir".into())
        );
        // Row 1 must NOT have been overwritten by the second CSV row (`750`) because args[4] == 1
        assert_ne!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 1,
                    field: 0,
                })
                .unwrap(),
            DatabaseValue::Number(750)
        );
        // Shift-JIS (CP932) CSV import via 251 decodes Japanese text without U+FFFD corruption
        assert!(
            world
                .execute_import_database_251(
                    &raw_cmd(
                        251,
                        vec![0, 1, 0, 0x200, 1],
                        vec!["Data/Other texts_JP.csv"]
                    ),
                    ctx,
                    Some(&mut assets),
                )
                .unwrap()
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 1,
                    field: 0,
                })
                .unwrap(),
            DatabaseValue::Number(888)
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 1,
                    field: 1,
                })
                .unwrap(),
            DatabaseValue::Text("アイテム".into())
        );
        // 251 Export (`flags & 0x1000`) -> SaveStore -> 251 Import (`flags & 0x0000`) round-trip
        let mut csv_store = InMemorySaveStore::new();
        assert!(
            world
                .execute_database_csv_251(
                    &raw_cmd(251, vec![0, 0, 0, 0x1200, 2], vec!["Save/UDB0.csv"]),
                    ctx,
                    Some(&mut assets),
                    Some(&mut csv_store),
                )
                .unwrap()
        );
        // Overwrite row 0 in memory via 250, then re-import from SaveStore and confirm restoration
        world
            .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x200, 1], vec![]), ctx)
            .unwrap();
        assert!(
            world
                .execute_database_csv_251(
                    &raw_cmd(251, vec![0, 0, 0, 0x200, 2], vec!["Save/UDB0.csv"]),
                    ctx,
                    Some(&mut assets),
                    Some(&mut csv_store),
                )
                .unwrap()
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            DatabaseValue::Number(500)
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            DatabaseValue::Text("Hi, Elixir".into())
        );
        // Missing CSV degrades cleanly to Ok(false)
        assert!(
            !world
                .execute_import_database_251(
                    &raw_cmd(251, vec![0, 0, 0, 0x200, 1], vec!["Data/Absent.csv"]),
                    ctx,
                    Some(&mut assets),
                )
                .unwrap()
        );

        // 4. 122 op 0x700 directory listing via AssetHost::list_paths
        world
            .execute_string_command_with_assets(
                &raw_cmd(122, vec![3_000_012, 0x700], vec!["Data/BGM/"]),
                ctx,
                None,
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(12), "battle.ogg\ntitle.ogg");

        // 5. Inline RandomMax (8_000_000..=8_999_999) & ActorProp / ActorGraphic (9_100_000..=9_199_999)
        for _ in 0..16 {
            let v = world.resolve_operand_mut(8_000_010, ctx).unwrap();
            assert!((0..=10).contains(&v));
        }
        // Player actor_slot 8000 (`9_180_000..=9_180_009`) resolves to actor_id `-2` (`PLAYER_ACTOR_ID`).
        world
            .actor_props
            .insert(-2, [5, 7, 160, 224, 0, 8, 1, 2, 0]);
        world.actor_graphics.insert(-2, "CharaChip/hero.png".into());
        assert_eq!(world.resolve_operand(9_180_000, ctx).unwrap(), 5);
        assert_eq!(world.resolve_operand(9_180_005, ctx).unwrap(), 8);
        let graphic_addr = decode_string_address(9_180_009, None).unwrap();
        assert_eq!(
            world.read_string_with_ctx(graphic_addr, ctx).unwrap(),
            "CharaChip/hero.png"
        );
    }

    #[test]
    fn milestone3_122_mode3_text_input_and_user_db_reset_and_palette() {
        let mut world = sample_world_with_databases();
        let ctx = VarContext::default();

        // 122 source mode 3 with prefill (`0x2003`): preserves existing string truncated to limit & sets Sys[39] = 0
        world.globals.set_string(1, "ABCDEFGH".into()).unwrap();
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_001, 0x2003, 5], vec![]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(1), "ABCDE");
        assert_eq!(world.systems.number(39), 0);

        // 122 source mode 3 cancelable without prefill (`0x1003`): clears & sets Sys[39] = -1
        world.globals.set_string(2, "OLD".into()).unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_002, 0x1003, 16], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(2), "");
        assert_eq!(world.systems.number(39), -1);

        // 250 write & -2 reset on User DB work in-memory
        world
            .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x200, 999], vec![]), ctx)
            .unwrap();
        assert_eq!(
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            999
        );
        world
            .execute_database_command(&raw_cmd(250, vec![0, 0, -2, 0x200, 0], vec![]), ctx)
            .unwrap();
        assert_eq!(
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            77
        );

        // Palette fallback returns standard 10-entry WOLF table when SysDB type 12 is absent
        let pal = world.text_color_palette();
        assert_eq!(pal[0], [255, 255, 255]);
        assert!(pal.len() >= 10);

        // 250 direct write (source_mode=0) from common-event string var (`\cself[5]`) and
        // indirect write (source_mode=1) into a Mutable string field
        let ce_ctx = VarContext {
            map_id: None,
            event_id: None,
            common_event: Some(145),
        };
        world
            .write_string(
                StringVarAddress::Common {
                    common_id: 145,
                    slot: 5,
                },
                "CharaChip/HeroF.png".to_owned(),
            )
            .unwrap();
        world
            .execute_database_command(
                &raw_cmd(250, vec![0, 0, 1, 0x0000, 1_600_005], vec![]),
                ce_ctx,
            )
            .unwrap();
        assert_eq!(
            world
                .databases
                .read_text(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            "CharaChip/HeroF.png"
        );
        world.globals.set_number(9, 3_000_007);
        world
            .globals
            .set_string(7, "CharaChip/Indirect.png".to_owned())
            .unwrap();
        world
            .execute_database_command(&raw_cmd(250, vec![0, 0, 1, 0x0001, 2_000_009], vec![]), ctx)
            .unwrap();
        assert_eq!(
            world
                .databases
                .read_text(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            "CharaChip/Indirect.png"
        );

        // 122 indirect write (`flags = 0x11`) into a UserDB string cell (`1_000_000_001` = User(0, 0, 1)),
        // plus 122 append (`0x110`) and indirect source read (`source_mode = 2`) from that DB string cell
        let user_str_encoded = DatabaseAddress {
            kind: DatabaseKind::User,
            type_id: 0,
            row: 0,
            field: 1,
        }
        .encode()
        .unwrap();
        world
            .write_number(
                VarAddress::Common {
                    common_id: 145,
                    slot: 10,
                },
                user_str_encoded,
                ce_ctx,
            )
            .unwrap();
        world
            .write_string(
                StringVarAddress::Common {
                    common_id: 145,
                    slot: 5,
                },
                "Grass".to_owned(),
            )
            .unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_010, 0x11, 1_600_005], vec![]),
                ce_ctx,
                None,
            )
            .unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_010, 0x110], vec!["+Seed"]),
                ce_ctx,
                None,
            )
            .unwrap();
        assert_eq!(
            world
                .databases
                .read_text(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            "Grass+Seed"
        );
        // Indirect source mode `2` reading from DB string address stored in `\cself[10]`
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_008, 0x002, 1_600_010], vec![]),
                ce_ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(8), "Grass+Seed");

        // Spare variable banks `\v1[20]` / `\s2[3]` expand cleanly to `bank * 100_000 + idx`
        world.globals.set_number(100_020, 42);
        world
            .globals
            .set_string(200_003, "Clear!".to_owned())
            .unwrap();
        assert_eq!(
            world.expand_text(r"\v1[20]/\s2[3]", ctx).unwrap(),
            "42/Clear!"
        );
    }

    #[test]
    fn database_250_name_lookup_uses_first_match_for_duplicate_dividers_and_compat_fallback() {
        let mut world = WorldState::new();
        world.execution_mode = ExecutionMode::Compat;
        let db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![1000, 2000],
                rows: vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![10],
                        strings: vec![ws("row0")],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![31],
                        strings: vec![ws("row1")],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![99],
                        strings: vec![ws("row2")],
                    },
                ],
            }],
            terminator: 0xC4,
        };
        let proj = DatabaseProject {
            types: vec![DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("基本ｼｽﾃﾑ用変数"),
                description: ws(""),
                fields: vec![
                    DatabaseProjectField {
                        name: ws("Value"),
                        field_type: 0,
                        memo: ws(""),
                        string_args: vec![],
                        int_args: vec![],
                        default_value: 0,
                    },
                    DatabaseProjectField {
                        name: ws("Label"),
                        field_type: 1,
                        memo: ws(""),
                        string_args: vec![],
                        int_args: vec![],
                        default_value: 0,
                    },
                ],
                row_names: vec![
                    ws("Header"),
                    ws("---------------------------"),
                    ws("---------------------------"),
                ],
                raw_field_type_list_size: 2,
            }],
        };
        world
            .databases
            .load(DatabaseKind::Mutable, &db, Some(&proj))
            .unwrap();

        let ctx = VarContext::default();
        // Duplicate divider row name `"---------------------------"` matches first occurrence (row 1 -> value 31)
        world
            .execute_database_command(
                &raw_cmd(
                    250,
                    vec![0, 1, 0, 0x31000, 2_000_001],
                    vec!["", "基本ｼｽﾃﾑ用変数", "---------------------------", ""],
                ),
                ctx,
            )
            .unwrap();
        assert_eq!(world.globals.number(1), 31);

        // Missing `.project` row name falls back to numeric `cmd.args[1]` (`2` -> value 99) in Compat mode
        world
            .execute_database_command(
                &raw_cmd(
                    250,
                    vec![0, 2, 0, 0x31000, 2_000_002],
                    vec!["", "基本ｼｽﾃﾑ用変数", "LocalizedMissingName", ""],
                ),
                ctx,
            )
            .unwrap();
        assert_eq!(world.globals.number(2), 99);

        // Out-of-bounds Mutable string cell read, row_name, and single-row reset degrade cleanly (Drago Noka CDB[6:1:0])
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 10,
                    field: 1,
                })
                .unwrap(),
            DatabaseValue::Text(String::new())
        );
        assert_eq!(
            world
                .databases
                .row_name(DatabaseKind::Mutable, 0, 10)
                .unwrap(),
            ""
        );
        world
            .databases
            .reset_table(DatabaseKind::Mutable, 0, Some(10))
            .unwrap();
    }

    #[test]
    fn expand_text_parses_leading_ascii_digits_like_native_atoi() {
        let mut world = WorldState::new();
        let ctx = VarContext {
            map_id: None,
            event_id: None,
            common_event: Some(146),
        };
        world
            .write_number(
                VarAddress::Common {
                    common_id: 146,
                    slot: 11,
                },
                19,
                ctx,
            )
            .unwrap();
        world
            .write_number(
                VarAddress::Common {
                    common_id: 146,
                    slot: 10,
                },
                45,
                ctx,
            )
            .unwrap();
        world.globals.set_number(3, 7);

        // Trailing punctuation typo (`\cself[10:]`, `\v[3:]`) parses leading digits like `atoi`
        assert_eq!(
            world
                .expand_text(r"\cself[11]:\cself[10:] (\v[3:])", ctx)
                .unwrap(),
            "19:45 (7)"
        );

        // Empty, negative, non-numeric, and out-of-range indices still fail cleanly
        assert!(world.expand_text(r"\cself[]", ctx).is_err());
        assert!(world.expand_text(r"\cself[-1]", ctx).is_err());
        assert!(world.expand_text(r"\cself[abc]", ctx).is_err());
        assert!(world.expand_text(r"\cself[100]", ctx).is_err());
    }

    #[test]
    fn wave8_csv_trailing_dataname_and_122_vfs_gbk_read_and_get_file_exist() {
        use crate::host::{AssetHost, HostError};
        struct VfsMock {
            files: BTreeMap<String, Vec<u8>>,
        }
        impl AssetHost for VfsMock {
            fn exists(&self, path: &str) -> bool {
                self.files.contains_key(path)
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                self.files
                    .get(path)
                    .cloned()
                    .ok_or_else(|| HostError::NotFound(path.into()))
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
                Err(HostError::NotFound(path.into()))
            }
            fn list_paths(&self) -> Vec<String> {
                self.files.keys().cloned().collect()
            }
        }

        // 1. 251 CSV import with trailing `<<!--DATANAME--!>>` sentinel (`cols.len() == field_count + 1`)
        //    must NEVER shift columns left (PEDESTAL Remake Language Setting_CHS.csv bug).
        let mut world = sample_world_with_databases();
        let ctx = VarContext::default();
        // `sample_world_with_databases` User[0] has 3 fields: [Integer(0), String(0), Integer(1)]
        // and row_names: ["Potion", "Ether"].
        let mut assets = VfsMock {
            files: BTreeMap::from([
                (
                    "Lang_CHS.csv".into(),
                    b"Price,Label,Power,RowName\r\n55,\\udb[0:1:1],99,<<!--DATANAME--!>>\r\n88,Elixir,77,RenamedRow\r\n"
                        .to_vec(),
                ),
                // GBK bytes for "开始\r\n龙歼灭" = BFEAAECA + 0D 0A + C1FABCEFC3F0
                (
                    "txt/0001.txt".into(),
                    vec![
                        0xBF, 0xAA, 0xCA, 0xBC, b'\r', b'\n', 0xC1, 0xFA, 0xBC, 0xDF, 0xC3, 0xF0,
                    ],
                ),
            ]),
        };
        assert!(
            world
                .execute_import_database_251(
                    &raw_cmd(251, vec![0, 0, 0, 0x200, 2], vec!["Data/Lang_CHS.csv"]),
                    ctx,
                    Some(&mut assets),
                )
                .unwrap()
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            DatabaseValue::Number(55)
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            DatabaseValue::Text(r"\udb[0:1:1]".into())
        );
        assert_eq!(
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 2,
                })
                .unwrap(),
            DatabaseValue::Number(99)
        );
        // Sentinel `<<!--DATANAME--!>>` keeps existing row name, while real trailing name updates row_names[1]
        assert_eq!(
            world.databases.row_name(DatabaseKind::User, 0, 0).unwrap(),
            "Potion"
        );
        assert_eq!(
            world.databases.row_name(DatabaseKind::User, 0, 1).unwrap(),
            "RenamedRow"
        );

        // 2. 122 op=0x500 reads VFS GBK `.txt` via `Data/txt/0001.txt`, strips CR, decodes GBK cleanly!
        let mut store = InMemorySaveStore::new();
        world
            .execute_string_command_with_assets(
                &raw_cmd(122, vec![3_000_000, 0x500], vec!["Data/txt/0001.txt"]),
                ctx,
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(0), "开始\n龙歼灭");

        // Missing file in both SaveStore and AssetHost returns "<NoFile>"
        world
            .execute_string_command_with_assets(
                &raw_cmd(122, vec![3_000_001, 0x500], vec!["Data/txt/9999.txt"]),
                ctx,
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(1), "<NoFile>");

        // Missing both SaveStore and AssetHost still returns MissingSaveStore
        assert!(matches!(
            world.execute_string_command_with_assets(
                &raw_cmd(122, vec![3_000_001, 0x500], vec!["Data/txt/0001.txt"]),
                ctx,
                None,
                None,
            ),
            Err(WorldError::MissingSaveStore(_))
        ));

        // 3. `<<GET_FILE_EXIST>>` works on BOTH `0x500` (Drago Noka) and `0x40200` against VFS & SaveStore!
        world
            .execute_string_command_with_assets(
                &raw_cmd(
                    122,
                    vec![3_000_002, 0x500],
                    vec!["<<GET_FILE_EXIST>>Data/txt/0001.txt"],
                ),
                ctx,
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(2), "1");
        world
            .execute_string_command_with_assets(
                &raw_cmd(
                    122,
                    vec![3_000_003, 0x500],
                    vec!["<<GET_FILE_EXIST>>Data/txt/absent.txt"],
                ),
                ctx,
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(3), "0");
        world
            .execute_string_command_with_assets(
                &raw_cmd(
                    122,
                    vec![2_000_004, 0x40200],
                    vec!["<<GET_FILE_EXIST>>Data/txt/0001.txt"],
                ),
                ctx,
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.number(4), 1);
    }

    #[test]
    fn wave9_opcode_250_oob_read_compat_vs_strict_across_all_banks() {
        let mut world = sample_world_with_databases();
        world.execution_mode = ExecutionMode::Compat;
        let ctx = VarContext::default();

        // Across Mutable (0x000), System (0x100), and User (0x200), OOB field/row/type/negative
        // reads in Compat degrade to `0` (numeric dst) or `""` (string dst) with a warning!
        for bank_bits in [0x000_i32, 0x100, 0x200] {
            world.globals.set_number(20, 777);
            world.globals.set_string(20, "stale".into()).unwrap();

            // OOB field (e.g. field 73 on a 2-field table) into numeric V[20]
            let oob_num = raw_cmd(250, vec![0, 0, 73, 0x1000 | bank_bits, 2_000_020], vec![]);
            let out_num = world
                .execute_database_command_with_outcome(&oob_num, ctx)
                .unwrap();
            assert!(out_num.warning.is_some());
            assert_eq!(world.globals.number(20), 0);

            // OOB field into string S[20] -> "" (NOT "0"!)
            let oob_str = raw_cmd(250, vec![0, 0, 73, 0x1000 | bank_bits, 3_000_020], vec![]);
            let out_str = world
                .execute_database_command_with_outcome(&oob_str, ctx)
                .unwrap();
            assert!(out_str.warning.is_some());
            assert_eq!(world.globals.string(20), "");

            // OOB type & negative type in Compat -> 0 + warning
            world.globals.set_number(21, 555);
            let oob_type = raw_cmd(250, vec![99, 0, 0, 0x1000 | bank_bits, 2_000_021], vec![]);
            let out_type = world
                .execute_database_command_with_outcome(&oob_type, ctx)
                .unwrap();
            assert!(out_type.warning.is_some());
            assert_eq!(world.globals.number(21), 0);

            world.globals.set_number(22, 444);
            let neg_type = raw_cmd(250, vec![-1, 0, 0, 0x1000 | bank_bits, 2_000_022], vec![]);
            let out_neg = world
                .execute_database_command_with_outcome(&neg_type, ctx)
                .unwrap();
            assert!(out_neg.warning.is_some());
            assert_eq!(world.globals.number(22), 0);
        }

        // Strict mode must fail fast on OOB field, OOB type, and negative type!
        world.execution_mode = ExecutionMode::Strict;
        for bank_bits in [0x000_i32, 0x100, 0x200] {
            let oob_field = raw_cmd(250, vec![0, 0, 73, 0x1000 | bank_bits, 2_000_020], vec![]);
            assert!(matches!(
                world.execute_database_command_with_outcome(&oob_field, ctx),
                Err(WorldError::InvalidField { .. })
            ));
            let oob_type = raw_cmd(250, vec![99, 0, 0, 0x1000 | bank_bits, 2_000_020], vec![]);
            assert!(matches!(
                world.execute_database_command_with_outcome(&oob_type, ctx),
                Err(WorldError::MissingType { .. })
            ));
        }

        // Write mode (`0x0000`) OOB: Strict fails fast, Compat degrades Mutable/User OOB write to
        // no-op + DB_250_OOB_WRITE warning, and System write ALWAYS fails with ReadOnlyBank!
        world.execution_mode = ExecutionMode::Strict;
        let oob_write_mut = raw_cmd(250, vec![0, 0, 73, 0x0000, 1], vec![]);
        assert!(matches!(
            world.execute_database_command_with_outcome(&oob_write_mut, ctx),
            Err(WorldError::InvalidField { .. })
        ));
        world.execution_mode = ExecutionMode::Compat;
        let out_write = world
            .execute_database_command_with_outcome(&oob_write_mut, ctx)
            .unwrap();
        assert_eq!(
            out_write.warning.as_ref().map(|(c, _)| *c),
            Some("DB_250_OOB_WRITE")
        );
        let sys_write = raw_cmd(250, vec![0, 0, 73, 0x0100, 1], vec![]);
        assert!(matches!(
            world.execute_database_command_with_outcome(&sys_write, ctx),
            Err(WorldError::ReadOnlyBank(DatabaseKind::System))
        ));

        // `\udb`/`\cdb`/`\sdb` string expansion OOB: Compat yields "", Strict fails!
        assert_eq!(world.expand_text(r"\udb[0:85:0]", ctx).unwrap(), "");
        assert_eq!(world.expand_text(r"\cdb[0:0:73]", ctx).unwrap(), "");
        world.execution_mode = ExecutionMode::Strict;
        assert!(matches!(
            world.expand_text(r"\udb[0:85:0]", ctx),
            Err(WorldError::MissingCell(_))
        ));
    }

    #[test]
    fn wave10_db_row_name_947c80_cross_bank_tags_and_250_expand() {
        let mk_type =
            |tag: u32, extra: Option<&str>, fields: Vec<u32>, rows: Vec<(Vec<i32>, Vec<&str>)>| {
                DatabaseType {
                    span: Span::new(0, 0),
                    tag,
                    extra: extra.map(ws),
                    fields,
                    rows: rows
                        .into_iter()
                        .map(|(integers, strs)| DatabaseRow {
                            span: Span::new(0, 0),
                            integers,
                            strings: strs.into_iter().map(ws).collect(),
                        })
                        .collect(),
                }
            };
        let mk_proj = |name: &str, row_names: Vec<&str>| DatabaseProjectType {
            span: Span::new(0, 0),
            name: ws(name),
            description: ws(""),
            fields: vec![],
            row_names: row_names.into_iter().map(ws).collect(),
            raw_field_type_list_size: 0,
        };
        let mk_db = |types: Vec<DatabaseType>| Database {
            version: 0xC4,
            is_utf8: true,
            compressed: true,
            had_guidelines_notice: false,
            types,
            terminator: 0xC4,
        };

        // System DB: Type 0 (tag=0 manual project row names)
        let sys_db = mk_db(vec![mk_type(
            0,
            None,
            vec![1000],
            vec![(vec![1], vec![]), (vec![2], vec![])],
        )]);
        let sys_proj = DatabaseProject {
            types: vec![mk_proj("MapList", vec!["Title", "Forest"])],
        };

        // User DB:
        // - Type 0 ("Keys", tag=1 first-string field, with `\v[5]` var expansion in row 1)
        // - Type 1 ("Skills", tag=1 first-string field)
        // - Type 2 ("MapEn", tag=10000 -> System[0])
        // - Type 3 ("CopyOfMapEn", tag=2 -> prev non-2 type = User[2] -> System[0])
        let user_db = mk_db(vec![
            mk_type(
                1,
                None,
                vec![2000, 1000],
                vec![(vec![144], vec!["決定"]), (vec![145], vec!["Key\\v[5]"])],
            ),
            mk_type(
                1,
                None,
                vec![2000],
                vec![(vec![], vec!["Shrink"]), (vec![], vec!["Grow"])],
            ),
            mk_type(
                10_000,
                None,
                vec![2000],
                vec![(vec![], vec!["en0"]), (vec![], vec!["en1"])],
            ),
            mk_type(
                2,
                None,
                vec![1000],
                vec![(vec![10], vec![]), (vec![20], vec![])],
            ),
        ]);
        let user_proj = DatabaseProject {
            types: vec![
                mk_proj("Keys", vec!["", ""]),
                mk_proj("Skills", vec!["", ""]),
                mk_proj("MapEn", vec!["", ""]),
                mk_proj("CopyOfMapEn", vec!["", ""]),
            ],
        };

        // Mutable DB:
        // - Type 0 ("KeyCfg", tag=20000 -> User[0] "Keys"; 3 rows > User[0]'s 2 rows -> row 2 degrades cleanly to "")
        // - Type 1 ("KeyCfgBackup", tag=2 -> prev non-2 = Mutable[0] -> User[0])
        // - Type 2 ("SkillProg", tag=120000 extra="Skills" -> User by-name "Skills")
        // - Type 3 ("SelfLoop", tag=30003 -> self-reference must error cleanly)
        let cdb = mk_db(vec![
            mk_type(
                20_000,
                None,
                vec![1000],
                vec![
                    (vec![144], vec![]),
                    (vec![145], vec![]),
                    (vec![146], vec![]),
                ],
            ),
            mk_type(
                2,
                None,
                vec![1000],
                vec![(vec![144], vec![]), (vec![145], vec![])],
            ),
            mk_type(
                120_000,
                Some("Skills"),
                vec![1000],
                vec![(vec![1], vec![]), (vec![0], vec![])],
            ),
            mk_type(30_003, None, vec![1000], vec![(vec![0], vec![])]),
        ]);
        let cdb_proj = DatabaseProject {
            types: vec![
                mk_proj("KeyCfg", vec!["", "", ""]),
                mk_proj("KeyCfgBackup", vec!["", ""]),
                mk_proj("SkillProg", vec!["", ""]),
                mk_proj("SelfLoop", vec![""]),
            ],
        };

        let mut world = WorldState::new();
        world
            .databases
            .load(DatabaseKind::System, &sys_db, Some(&sys_proj))
            .unwrap();
        world
            .databases
            .load(DatabaseKind::User, &user_db, Some(&user_proj))
            .unwrap();
        world
            .databases
            .load(DatabaseKind::Mutable, &cdb, Some(&cdb_proj))
            .unwrap();
        world.globals.set_number(5, 99);
        let ctx = VarContext::default();

        // 1. Cross-bank numeric ref (`tag=20000`: CDB[0] -> UDB[0] `tag=1`) + OOB row 2 -> ""
        assert_eq!(
            world
                .databases
                .row_name(DatabaseKind::Mutable, 0, 0)
                .unwrap(),
            "決定"
        );
        assert_eq!(
            world
                .databases
                .row_name(DatabaseKind::Mutable, 0, 2)
                .unwrap(),
            ""
        );
        // 2. Chained `tag=2` -> `tag=20000` -> `tag=1`
        assert_eq!(
            world
                .databases
                .row_name(DatabaseKind::Mutable, 1, 0)
                .unwrap(),
            "決定"
        );
        // 3. By-name cross-bank ref (`tag=120000`, `extra="Skills"`)
        assert_eq!(
            world
                .databases
                .row_name(DatabaseKind::Mutable, 2, 1)
                .unwrap(),
            "Grow"
        );
        // 4. System cross-bank (`tag=10000`) + `tag=2` chain (`UDB[3] -> UDB[2] -> SDB[0]`)
        assert_eq!(
            world.databases.row_name(DatabaseKind::User, 3, 1).unwrap(),
            "Forest"
        );
        // 5. `resolve_row_name` + `\cdb[KeyCfg:決定:0]` work across cross-bank row names!
        assert_eq!(
            world
                .databases
                .resolve_row_name(DatabaseKind::Mutable, 0, "決定")
                .unwrap(),
            0
        );
        assert_eq!(
            world
                .databases
                .resolve_row_name(DatabaseKind::Mutable, 2, "Grow")
                .unwrap(),
            1
        );
        assert_eq!(
            world.expand_text(r"\cdb[KeyCfg:決定:0]", ctx).unwrap(),
            "144"
        );
        // 6. `op=250 field=-3` read resolves cross-bank row name AND expands `\v[5]` (`A234C3`)!
        let cmd_read = raw_cmd(
            250,
            vec![0, 1, -3, 0x11000, 3_000_000],
            vec!["", "KeyCfg", "", ""],
        );
        world.execute_database_command(&cmd_read, ctx).unwrap();
        assert_eq!(world.globals.string(0), "Key99");
        // 7. Direct self-reference returns `DatabaseLimit` instead of infinite recursion.
        assert!(matches!(
            world.databases.row_name(DatabaseKind::Mutable, 3, 0),
            Err(WorldError::DatabaseLimit(_))
        ));
    }

    #[test]
    fn wave11_op122_mode2_returns_error_sentinel_for_int_db_oob_and_non_string_without_expanding() {
        let mut world = WorldState::new();
        let cdb = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![1000, 2000], // field 0 = INT, field 1 = STR
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![3_000_005],
                    strings: vec![ws(r"\v[0]Sword")],
                }],
            }],
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::Mutable, &cdb, None)
            .unwrap();
        world.globals.set_number(0, 777);
        world.globals.set_string(5, r"Raw\v[0]".to_owned()).unwrap();
        let ctx = VarContext {
            common_event: Some(219),
            ..VarContext::default()
        };

        // 1. CE#219 bubble-sort probe: cself[19] points to INT CDB[0][0][0] -> "<<ERROR>>"
        world.commons.set_number(219 * 100 + 19, 1_100_000_000);
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.commons.string(219 * 100 + 9), "<<ERROR>>");

        // 2. cself[19] points to STR CDB[0][0][1] -> exact unexpanded string "\v[0]Sword"
        world.commons.set_number(219 * 100 + 19, 1_100_000_001);
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.commons.string(219 * 100 + 9), r"\v[0]Sword");

        // 3. OOB DB address, numeric global V[0], and immediate < 1_000_000 -> "<<ERROR>>"
        for bad_ptr in [1_199_999_999, 2_000_000, 42, 0, -5] {
            world.commons.set_number(219 * 100 + 19, bad_ptr);
            world
                .execute_string_command(
                    &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
                    ctx,
                    None,
                )
                .unwrap();
            assert_eq!(
                world.commons.string(219 * 100 + 9),
                "<<ERROR>>",
                "bad_ptr={bad_ptr} must yield <<ERROR>>"
            );
        }

        // 4. cself[19] points to global string S[5] -> unexpanded "Raw\v[0]"
        world.commons.set_number(219 * 100 + 19, 3_000_005);
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.commons.string(219 * 100 + 9), r"Raw\v[0]");

        // 5. Direct DB INT cell operand storing `3_000_005` dereferences to `S[5]`;
        //    direct string address operand `3_000_005` also reads `S[5]` without expansion.
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_001, 2, 1_100_000_000], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(1), r"Raw\v[0]");
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_002, 2, 3_000_005], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(2), r"Raw\v[0]");
    }

    #[test]
    fn wave11_part2_op122_mode1_raw_and_expand_text_breaks_self_ref_cycles_without_crashing() {
        let mut world = WorldState::new();
        let ce339_ctx = VarContext {
            common_event: Some(339),
            ..VarContext::default()
        };
        let ce208_ctx = VarContext {
            common_event: Some(208),
            ..VarContext::default()
        };

        // 1. Exact `Drago Noka` `CE#339` ("過去ログ") crash pattern:
        //    `cself[5]` holds raw template `"\cself[5]离我们很近了！\n"` from `UDB[32][1]`.
        world
            .commons
            .set_string(339 * 100 + 5, r"\cself[5]离我们很近了！\n".to_owned())
            .unwrap();
        // `CE#339 [6]`: `op=122 source_mode=1` (`cself[6] += cself[5]`) copies RAW without expanding!
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_006, 257, 1_600_005], vec![]),
                ce339_ctx,
                None,
            )
            .unwrap();
        assert_eq!(
            world.commons.string(339 * 100 + 6),
            r"\cself[5]离我们很近了！\n"
        );
        // `CE#339 [14]`: `op=122 source_mode=0` (`cself[6] = "\cself[5]\n"`) expands ONCE and breaks
        // the self-referential cycle cleanly (zero fatal crash, zero 100x text duplication!).
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_006, 0], vec!["\\cself[5]\n"]),
                ce339_ctx,
                None,
            )
            .unwrap();
        assert_eq!(
            world.commons.string(339 * 100 + 6),
            "\\cself[5]离我们很近了！\\n\n"
        );

        // 2. Non-cyclic 2-hop chain (`Drago Noka` `CE#208 [117]`: `\cself[9] -> "\cself[5]离我们很近了！" -> "火龙离我们很近了！"`)
        world
            .commons
            .set_string(208 * 100 + 5, "火龙".to_owned())
            .unwrap();
        world
            .commons
            .set_string(208 * 100 + 9, r"\cself[5]离我们很近了！".to_owned())
            .unwrap();
        assert_eq!(
            world.expand_text(r"\font[0]\cself[9]", ce208_ctx).unwrap(),
            r"\font[0]火龙离我们很近了！"
        );

        // 3. Acyclic diamond DAGs and styled DB names (containing `\` formatting controls or
        //    nested variables) expand 100% completely across EVERY branch (`#635` verifier repros)!
        world.globals.set_number(1, 100);
        world.globals.set_string(1, r"HP:\v[1]".to_owned()).unwrap();
        world
            .globals
            .set_string(2, r"Status: \s[1]".to_owned())
            .unwrap();
        assert_eq!(
            world
                .expand_text(r"\s[1] | \s[2]", VarContext::default())
                .unwrap(),
            "HP:100 | Status: HP:100"
        );
        let udb = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![2000],
                    rows: vec![],
                },
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![2000],
                    rows: vec![DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws(r"\c[2]Alice\c[0]")],
                    }],
                },
            ],
            terminator: 0xC4,
        };
        world
            .databases
            .load(DatabaseKind::User, &udb, None)
            .unwrap();
        world
            .globals
            .set_string(3, r"Hello, \udb[1:0:0]!".to_owned())
            .unwrap();
        assert_eq!(
            world
                .expand_text(r"\udb[1:0:0]: \s[3]", VarContext::default())
                .unwrap(),
            r"\c[2]Alice\c[0]: Hello, \c[2]Alice\c[0]!"
        );

        // 4. Mutual cycle (`S[10] = "\s[11]a"`, `S[11] = "\s[10]b"`) terminates cleanly without error.
        world.globals.set_string(10, r"\s[11]a".to_owned()).unwrap();
        world.globals.set_string(11, r"\s[10]b".to_owned()).unwrap();
        assert_eq!(
            world.expand_text(r"\s[10]", VarContext::default()).unwrap(),
            r"\s[10]ba"
        );
    }

    #[test]
    fn wave13_sys110_rng_seed_sync_and_deterministic_sequence() {
        let mut world_a = WorldState::new();
        let mut world_b = WorldState::new();
        world_a.write_system_number(110, 42_424).unwrap();
        world_b.write_system_number(110, 42_424).unwrap();

        assert_eq!(
            world_a
                .read_number(VarAddress::System(110), VarContext::default())
                .unwrap(),
            42_424
        );
        assert_eq!(
            world_a
                .expand_text(r"seed=\sys[110]", VarContext::default())
                .unwrap(),
            "seed=42424"
        );

        let a1 = world_a.rng.random_inclusive(0, 999).unwrap();
        let b1 = world_b.rng.random_inclusive(0, 999).unwrap();
        assert_eq!(a1, b1);
        // Live Sys[110] read reflects the stepped RNG state.
        let stepped = world_a
            .read_number(VarAddress::System(110), VarContext::default())
            .unwrap();
        assert_ne!(stepped, 42_424);
        assert_eq!(stepped, world_a.rng.state() as i32);

        // Zero seed normalizes safely to 1 (Park–Miller forbids 0).
        world_a.write_system_number(110, 0).unwrap();
        assert_eq!(
            world_a
                .read_number(VarAddress::System(110), VarContext::default())
                .unwrap(),
            1
        );
    }

    #[test]
    fn wave13_op122_special_queries_split_cut_and_regex_ops() {
        struct MockAssets(Vec<String>);
        impl AssetHost for MockAssets {
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, crate::host::HostError> {
                Err(crate::host::HostError::NotFound(path.to_owned()))
            }
            fn exists(&self, path: &str) -> bool {
                self.0.iter().any(|p| p.eq_ignore_ascii_case(path))
            }
            fn image_dimensions(
                &mut self,
                _path: &str,
            ) -> Result<[u32; 2], crate::host::HostError> {
                Ok([32, 32])
            }
            fn list_paths(&self) -> Vec<String> {
                self.0.clone()
            }
        }

        let mut world = WorldState::new();
        let mut assets = MockAssets(vec![
            "CharaChip/Hero.png".into(),
            "Picture/Faces/Alice-happy.png".into(),
        ]);
        let mut store = InMemorySaveStore::new();
        world.actor_graphics.insert(-2, "CharaChip/Hero.png".into());
        world.actor_graphics.insert(7, "CharaChip/Npc07.png".into());

        // 1. `0x40200` and `0x500` `<<GET_MAPEV_FILENAME>>` & `<<GET_DIRECTORY_EXIST>>`
        let cmd_player = raw_cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<GET_MAPEV_FILENAME>>-2"],
        );
        world
            .execute_string_command_with_assets(
                &cmd_player,
                VarContext::default(),
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(0), "CharaChip/Hero.png");

        let cmd_ev7 = raw_cmd(122, vec![3_000_001, 0x500], vec!["<<GET_MAPEV_FILENAME>>7"]);
        world
            .execute_string_command_with_assets(
                &cmd_ev7,
                VarContext::default(),
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(1), "CharaChip/Npc07.png");

        let cmd_missing = raw_cmd(
            122,
            vec![3_000_002, 0x40200],
            vec!["<<GET_MAPEV_FILENAME>>999"],
        );
        world
            .execute_string_command_with_assets(
                &cmd_missing,
                VarContext::default(),
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(2), "<<NotFound>>");

        let cmd_dir_ok = raw_cmd(
            122,
            vec![3_000_003, 0x40200],
            vec!["<<GET_DIRECTORY_EXIST>>Data/Picture/Faces"],
        );
        world
            .execute_string_command_with_assets(
                &cmd_dir_ok,
                VarContext::default(),
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(3), "1");

        let cmd_dir_no = raw_cmd(
            122,
            vec![3_000_004, 0x500],
            vec!["<<GET_DIRECTORY_EXIST>>NoSuchFolder"],
        );
        world
            .execute_string_command_with_assets(
                &cmd_dir_no,
                VarContext::default(),
                Some(&mut store),
                Some(&mut assets),
            )
            .unwrap();
        assert_eq!(world.globals.string(4), "0");

        // 2. `0x40301` custom-delimiter split-cut (`S[10]` -> head to `S[11]`, tail back to `S[10]`)
        world
            .globals
            .set_string(10, "alpha::beta::gamma".into())
            .unwrap();
        let cmd_cut = raw_cmd(122, vec![3_000_011, 0x40301, 3_000_010], vec!["", "::"]);
        world
            .execute_string_command(&cmd_cut, VarContext::default(), None)
            .unwrap();
        assert_eq!(world.globals.string(11), "alpha");
        assert_eq!(world.globals.string(10), "beta::gamma");

        // Missing delimiter writes `"<<NotFound>>"` to dst and leaves source untouched
        // (IDA `kalwud_exe/Game.exe` `sub_9F6850` `0x9fab75..0x9fabe5`, board `#740`).
        let cmd_cut_miss = raw_cmd(122, vec![3_000_011, 0x40301, 3_000_010], vec!["", "###"]);
        world
            .execute_string_command(&cmd_cut_miss, VarContext::default(), None)
            .unwrap();
        assert_eq!(world.globals.string(11), "<<NotFound>>");
        assert_eq!(world.globals.string(10), "beta::gamma");

        // Empty delimiter also writes `"<<NotFound>>"` and leaves source untouched.
        let cmd_cut_empty = raw_cmd(122, vec![3_000_011, 0x40301, 3_000_010], vec!["", ""]);
        world
            .execute_string_command(&cmd_cut_empty, VarContext::default(), None)
            .unwrap();
        assert_eq!(world.globals.string(11), "<<NotFound>>");
        assert_eq!(world.globals.string(10), "beta::gamma");

        // 3. `0x40400` Regex replace — exact `Don't Return to Wonderland Demo CE#25[110]` pattern!
        world
            .globals
            .set_string(20, "Picture/Chara/Alice-happy.png".into())
            .unwrap();
        let cmd_rx_rep = raw_cmd(122, vec![3_000_020, 0x40400], vec!["^.*/([^-]+)-.*$", "$1"]);
        world
            .execute_string_command(&cmd_rx_rep, VarContext::default(), None)
            .unwrap();
        assert_eq!(world.globals.string(20), "Alice");

        // 4. `0x40500` Regex extract all capture groups `1..N` joined by `"\n"` (IDA `sub_9F6850`
        //    `0x9fa036..0x9fa25d`, must NOT hit `0x500` file read!).
        world
            .globals
            .set_string(21, "HP:120 MP:45 ATK:99".into())
            .unwrap();
        let cmd_rx_all = raw_cmd(122, vec![3_000_021, 0x40500], vec![r"(\d+)"]);
        world
            .execute_string_command(&cmd_rx_all, VarContext::default(), None)
            .unwrap();
        assert_eq!(world.globals.string(21), "120\n45\n99");

        // ECMAScript `[^]` matches any character including newlines (#49 Aya no Homepage `CE#4[58]`).
        world
            .globals
            .set_string(23, "<img=Picture/aya_title.png position=center".into())
            .unwrap();
        let cmd_rx_aya = raw_cmd(122, vec![3_000_023, 0x40500], vec![r"img=([^].*) "]);
        world
            .execute_string_command(&cmd_rx_aya, VarContext::default(), None)
            .unwrap();
        assert_eq!(world.globals.string(23), "Picture/aya_title.png");

        // Empty class `[]` never matches; `[^]` matches `\n`.
        assert!(wolf_regex_search("abc", "[]").is_none());
        let m_nl = wolf_regex_search("a\nb", "a([^])b").unwrap();
        assert_eq!(m_nl.group("a\nb", 1), Some("\n"));

        // 5. `0x40600` Regex search capture group 1 (must NOT hit `0x600` file write!)
        world
            .globals
            .set_string(22, "Item[星之剑]:500".into())
            .unwrap();
        let cmd_rx_cap = raw_cmd(122, vec![3_000_022, 0x40600], vec![r"Item\[([^\]]+)\]"]);
        world
            .execute_string_command(&cmd_rx_cap, VarContext::default(), None)
            .unwrap();
        assert_eq!(world.globals.string(22), "星之剑");

        // Adversarial ReDoS pattern terminates cleanly within MAX_REGEX_STEPS without hanging.
        let redos_input = format!("{}!", "a".repeat(28));
        assert!(wolf_regex_search(&redos_input, r"(a+)+$").is_none());
    }

    #[test]
    fn wave13_op252_cdb_insert_delete_copy_and_sort_modes() {
        let mut world = sample_world_with_databases();
        // Seed row 1 ("Elixir", Price=250, Power=90) alongside initial row 0 ("Herb", Price=100, Power=10).
        world
            .databases
            .write_mutable(
                DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 1,
                    field: 0,
                },
                DatabaseValue::Number(250),
            )
            .unwrap();
        world
            .databases
            .write_mutable(
                DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 1,
                    field: 1,
                },
                DatabaseValue::Text("Elixir".into()),
            )
            .unwrap();
        world
            .databases
            .write_mutable(
                DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 1,
                    field: 2,
                },
                DatabaseValue::Number(90),
            )
            .unwrap();
        let ctx = VarContext::default();

        // Mode 0: Insert 2 default rows (Price=77, Label="", Power=0) at row 1.
        let ins = raw_cmd(252, vec![0, 1, 0, 0x0000, 2], vec![]);
        world.execute_database_row_op_252(&ins, ctx).unwrap();
        assert_eq!(
            world.databases.row_count(DatabaseKind::Mutable, 0).unwrap(),
            4
        );
        assert_eq!(
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 1,
                    field: 0,
                })
                .unwrap(),
            77
        );
        assert_eq!(
            world
                .databases
                .read_text(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 3,
                    field: 1,
                })
                .unwrap(),
            "Elixir"
        );

        // Mode 2: Copy `src_row` (`args[4]` = 3 "Elixir") INTO `dst_row` (`args[1]` = 1).
        let copy = raw_cmd(252, vec![0, 1, 0, 0x2000, 3], vec![]);
        world.execute_database_row_op_252(&copy, ctx).unwrap();
        assert_eq!(
            world
                .databases
                .read_text(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 1,
                    field: 1,
                })
                .unwrap(),
            "Elixir"
        );

        // Mode 1: Delete 1 row at index 3 (duplicate Elixir).
        let del = raw_cmd(252, vec![0, 3, 0, 0x1000, 1], vec![]);
        world.execute_database_row_op_252(&del, ctx).unwrap();
        assert_eq!(
            world.databases.row_count(DatabaseKind::Mutable, 0).unwrap(),
            3
        );

        // Rows are now: [0: 10 "Start", 1: 250 "Elixir", 2: 77 ""]
        // Mode 3: Sort ascending by numeric field 0 ("Price") via name selectors `0x50000`!
        let sort_asc = raw_cmd(
            252,
            vec![0, 0, 0, 0x053000, 3],
            vec!["", "Items", "", "Price"],
        );
        world.execute_database_row_op_252(&sort_asc, ctx).unwrap();
        let prices_asc: Vec<i32> = (0..3)
            .map(|r| {
                world
                    .databases
                    .read_number(DatabaseAddress {
                        kind: DatabaseKind::Mutable,
                        type_id: 0,
                        row: r,
                        field: 0,
                    })
                    .unwrap()
            })
            .collect();
        assert_eq!(prices_asc, vec![10, 77, 250]);

        // Mode 3: Sort descending (`0x100000`) by string field 1 ("Label").
        let sort_desc = raw_cmd(252, vec![0, 0, 1, 0x103000, 3], vec![]);
        world.execute_database_row_op_252(&sort_desc, ctx).unwrap();
        let labels_desc: Vec<String> = (0..3)
            .map(|r| {
                world
                    .databases
                    .read_text(DatabaseAddress {
                        kind: DatabaseKind::Mutable,
                        type_id: 0,
                        row: r,
                        field: 1,
                    })
                    .unwrap()
            })
            .collect();
        assert_eq!(labels_desc, vec!["Start", "Elixir", ""]);
    }

    #[test]
    fn wave13_op255_xy_array_read_write_clear_size_and_serde() {
        let mut world = WorldState::new();
        let ctx = VarContext::default();

        // Write numeric-keyed array `0` cells `(2, 1) = 40`, `(2, 1) += 2`, `(0, 4) = 99`.
        let w1 = raw_cmd(255, vec![0, 2, 1, 0x0000, 40], vec![]);
        let w2 = raw_cmd(255, vec![0, 2, 1, 0x0010, 2], vec![]);
        let w3 = raw_cmd(255, vec![0, 0, 4, 0x0000, 99], vec![]);
        world.execute_xy_array_255(&w1, ctx).unwrap();
        world.execute_xy_array_255(&w2, ctx).unwrap();
        world.execute_xy_array_255(&w3, ctx).unwrap();

        // Separate string-keyed namespace `"0"` does NOT collide with integer key `0`.
        let ws_write = raw_cmd(255, vec![0, 2, 1, 0x10000, 777], vec!["", "0"]);
        world.execute_xy_array_255(&ws_write, ctx).unwrap();

        // Read cell (2, 1) from integer array 0 -> V[0] == 42; string array "0" -> V[1] == 777.
        let r_num = raw_cmd(255, vec![0, 2, 1, 0x1000, 2_000_000], vec![]);
        let r_str = raw_cmd(255, vec![0, 2, 1, 0x11000, 2_000_001], vec!["", "0"]);
        world.execute_xy_array_255(&r_num, ctx).unwrap();
        world.execute_xy_array_255(&r_str, ctx).unwrap();
        assert_eq!(world.globals.number(0), 42);
        assert_eq!(world.globals.number(1), 777);

        // Size queries: `x == -1` -> X length (3), `y == -1` -> max Y length across rows (5).
        let r_xlen = raw_cmd(255, vec![0, -1, 0, 0x1000, 2_000_002], vec![]);
        let r_ylen = raw_cmd(255, vec![0, 0, -1, 0x1000, 2_000_003], vec![]);
        world.execute_xy_array_255(&r_xlen, ctx).unwrap();
        world.execute_xy_array_255(&r_ylen, ctx).unwrap();
        assert_eq!(world.globals.number(2), 3);
        assert_eq!(world.globals.number(3), 5);

        // #316 Serde round-trip preserves XY arrays AND legacy JSON missing them deserializes cleanly.
        let json = serde_json::to_string(&world).unwrap();
        let restored: WorldState = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.xy_arrays_num, world.xy_arrays_num);
        assert_eq!(restored.xy_arrays_str, world.xy_arrays_str);

        // Clear row `x = 0` (`y == -2`) -> max Y drops from 5 to 2; clear whole array (`x == -2`) -> 0.
        let clear_row = raw_cmd(255, vec![0, 0, -2, 0x0000, 0], vec![]);
        world.execute_xy_array_255(&clear_row, ctx).unwrap();
        world.execute_xy_array_255(&r_ylen, ctx).unwrap();
        assert_eq!(world.globals.number(3), 2);

        let clear_all = raw_cmd(255, vec![0, -2, 0, 0x0000, 0], vec![]);
        world.execute_xy_array_255(&clear_all, ctx).unwrap();
        world.execute_xy_array_255(&r_xlen, ctx).unwrap();
        assert_eq!(world.globals.number(2), 0);
    }

    #[test]
    fn wave13_map_event_cself_write_compat_noop_vs_strict_error() {
        let map_ctx = VarContext {
            map_id: Some(1),
            event_id: Some(2),
            common_event: None,
        };
        let cmd_122_str = raw_cmd(122, vec![1_600_005, 0x000], vec!["hello"]);
        let cmd_122_num = raw_cmd(122, vec![1_600_000, 0x000], vec!["123"]);
        let cmd_255_read = raw_cmd(255, vec![0, 0, 0, 0x1000, 1_600_000], vec![]);

        let mut strict = WorldState::new();
        strict.execution_mode = ExecutionMode::Strict;
        assert!(
            strict
                .execute_string_command(&cmd_122_str, map_ctx, None)
                .is_err()
        );
        assert!(
            strict
                .execute_string_command(&cmd_122_num, map_ctx, None)
                .is_err()
        );
        assert!(strict.execute_xy_array_255(&cmd_255_read, map_ctx).is_err());

        let mut compat = WorldState::new();
        compat.execution_mode = ExecutionMode::Compat;
        compat
            .execute_string_command(&cmd_122_str, map_ctx, None)
            .unwrap();
        compat
            .execute_string_command(&cmd_122_num, map_ctx, None)
            .unwrap();
        compat.execute_xy_array_255(&cmd_255_read, map_ctx).unwrap();
    }

    #[test]
    fn wave13b_122_get_mapevent_name_from_id_and_4arg_file_encoding() {
        let mut world = WorldState::new();
        world.actor_names.insert(5, "Door_A".into());
        world.actor_names.insert(12, "看板".into());
        let ctx = VarContext {
            map_id: Some(1),
            event_id: None,
            common_event: Some(22),
        };
        world
            .write_number(
                VarAddress::Common {
                    common_id: 22,
                    slot: 11,
                },
                12,
                ctx,
            )
            .unwrap();

        // `0x500` query with variable expansion (`<<GET_MAPEVENT_NAME_FROM_ID>>\cself[11]`).
        let q_500 = raw_cmd(
            122,
            vec![3_000_000, 0x500, 0, 1],
            vec![r"<<GET_MAPEVENT_NAME_FROM_ID>>\cself[11]"],
        );
        world.execute_string_command(&q_500, ctx, None).unwrap();
        assert_eq!(world.globals.string(0), "看板");

        // `0x40200` query for existing event ID 5.
        let q_ext = raw_cmd(
            122,
            vec![3_000_001, 0x40200],
            vec!["<<GET_MAPEVENT_NAME_FROM_ID>>5"],
        );
        world.execute_string_command(&q_ext, ctx, None).unwrap();
        assert_eq!(world.globals.string(1), "Door_A");

        // Missing or negative ID yields `<<NotFound>>`.
        let q_missing = raw_cmd(
            122,
            vec![3_000_002, 0x500],
            vec!["<<GET_MAPEVENT_NAME_FROM_ID>>999"],
        );
        world.execute_string_command(&q_missing, ctx, None).unwrap();
        assert_eq!(world.globals.string(2), "<<NotFound>>");

        let q_neg = raw_cmd(
            122,
            vec![3_000_003, 0x40200],
            vec!["<<GET_MAPEVENT_NAME_FROM_ID>>-2"],
        );
        world.execute_string_command(&q_neg, ctx, None).unwrap();
        assert_eq!(world.globals.string(3), "<<NotFound>>");

        // 4-arg `0x600` write with `args[3] == 1` writes UTF-8 with BOM; `args[3] == 0` writes no BOM.
        let mut store = InMemorySaveStore::new();
        world.globals.set_string(4, "テスト\nLine2".into()).unwrap();
        let w_bom = raw_cmd(122, vec![3_000_004, 0x600, 0, 1], vec!["Save/bom.txt"]);
        world
            .execute_string_command(&w_bom, ctx, Some(&mut store))
            .unwrap();
        let raw_bom = store.read_named("Save/bom.txt").unwrap().unwrap();
        assert!(raw_bom.starts_with(&[0xEF, 0xBB, 0xBF]));

        let w_plain = raw_cmd(122, vec![3_000_004, 0x600, 0, 0], vec!["Save/plain.txt"]);
        world
            .execute_string_command(&w_plain, ctx, Some(&mut store))
            .unwrap();
        let raw_plain = store.read_named("Save/plain.txt").unwrap().unwrap();
        assert!(!raw_plain.starts_with(&[0xEF, 0xBB, 0xBF]));

        // 4-arg `0x500` read with `args[3] == 1` (UTF-8) strips BOM cleanly.
        let r_utf8 = raw_cmd(122, vec![3_000_005, 0x500, 0, 1], vec!["Save/bom.txt"]);
        world
            .execute_string_command(&r_utf8, ctx, Some(&mut store))
            .unwrap();
        assert_eq!(world.globals.string(5), "テスト\nLine2");

        // 4-arg `0x500` read with `args[3] == 2` decodes explicit Shift-JIS (`テスト` = 83 65 83 58 83 67).
        store
            .write_named("Save/sjis.txt", &[0x83, 0x65, 0x83, 0x58, 0x83, 0x67])
            .unwrap();
        let r_sjis = raw_cmd(122, vec![3_000_006, 0x500, 0, 2], vec!["Save/sjis.txt"]);
        world
            .execute_string_command(&r_sjis, ctx, Some(&mut store))
            .unwrap();
        assert_eq!(world.globals.string(6), "テスト");
    }

    #[test]
    fn wave13b_250_read_literal_dst_compat_noop_vs_strict_error() {
        let mut strict = sample_world_with_databases();
        strict.execution_mode = ExecutionMode::Strict;
        let ctx = VarContext::default();
        // Mutable DB (0x0100) Read (0x1000) into literal non-address `530` (matching Wonderland CE#72[23]).
        let bad_read = raw_cmd(250, vec![0, 0, 0, 0x1100, 530], vec![]);
        assert!(
            strict
                .execute_database_command_with_outcome(&bad_read, ctx)
                .is_err()
        );

        let mut compat = sample_world_with_databases();
        compat.execution_mode = ExecutionMode::Compat;
        let outcome = compat
            .execute_database_command_with_outcome(&bad_read, ctx)
            .unwrap();
        assert!(outcome.actor_write.is_none());
        let (code, msg) = outcome
            .warning
            .expect("expected DB_250_LITERAL_DST warning");
        assert_eq!(code, "DB_250_LITERAL_DST");
        assert!(msg.contains("530"), "msg={msg}");
    }

    #[test]
    fn issue16_18_19_basicdata_custom_write_two_seg_db_expand_and_ext_40100() {
        let mut world = sample_world_with_databases();
        let ctx = VarContext::default();
        let mut store = InMemorySaveStore::new();

        // Issue #16: custom non-.dat/.project files under Data/BasicData/ virtualize in SaveStore
        // and round-trip via op=122 0x600 / 0x500, while BasicData/*.dat and *.project stay protected.
        world
            .globals
            .set_string(0, "drive=1\nmode=fast".into())
            .unwrap();
        world
            .execute_string_command(
                &raw_cmd(
                    122,
                    vec![3_000_000, 0x600],
                    vec!["Data/BasicData/DestinyDrive.program"],
                ),
                ctx,
                Some(&mut store),
            )
            .unwrap();
        world
            .execute_string_command(
                &raw_cmd(
                    122,
                    vec![3_000_001, 0x500],
                    vec!["Data/BasicData/DestinyDrive.program"],
                ),
                ctx,
                Some(&mut store),
            )
            .unwrap();
        assert_eq!(world.globals.string(1), "drive=1\nmode=fast");
        assert!(matches!(
            world.execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x600], vec!["Data/BasicData/Game.dat"],),
                ctx,
                Some(&mut store),
            ),
            Err(WorldError::ProtectedPath(_))
        ));
        assert!(matches!(
            world.execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x600], vec!["Save/DataBase.project"],),
                ctx,
                Some(&mut store),
            ),
            Err(WorldError::ProtectedPath(_))
        ));

        // Issue #18: two-segment `\udb[type:row]` resolves native row display name (`row_name`),
        // and OOB/malformed payloads degrade cleanly to "" in Compat mode.
        assert_eq!(world.expand_text(r"\udb[0:0]", ctx).unwrap(), "Potion");
        assert_eq!(world.expand_text(r"\udb[0:1]", ctx).unwrap(), "Ether");
        world.execution_mode = ExecutionMode::Strict;
        assert!(world.expand_text(r"\udb[18:0]", ctx).is_err());
        assert!(world.expand_text(r"\udb[18]", ctx).is_err());
        world.execution_mode = ExecutionMode::Compat;
        assert_eq!(world.expand_text(r"\udb[18:0]", ctx).unwrap(), "");
        assert_eq!(world.expand_text(r"\udb[18]", ctx).unwrap(), "");

        // Issue #19: op=122 extended 0x40100/0x40101 consumes trailing UTF-8 character from source.
        world.globals.set_string(2, "勇者ABCあ".into()).unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_003, 0x40101, 3_000_002], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(3), "あ");
        assert_eq!(world.globals.string(2), "勇者ABC");

        // Literal source (`0x40100`) extracts last char without mutating any variable.
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_004, 0x40100], vec!["hello!"]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(4), "!");

        // Empty source yields empty string cleanly.
        world.globals.set_string(5, String::new()).unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_004, 0x40101, 3_000_005], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(4), "");
        assert_eq!(world.globals.string(5), "");
    }

    #[test]
    fn sys75_and_sys83_clock_mode_and_offset_refresh_clock_vars_immediately() {
        let mut world = WorldState::new();
        world.sync_deterministic_clock(0);
        let base_hour = world.systems.number(80);
        let base_sec = world.systems.number(82);

        // Sys[83] shifts the active clock immediately (+3661s = +1h 1m 1s).
        world
            .write_number(VarAddress::System(83), 3661, VarContext::default())
            .unwrap();
        assert_eq!(world.systems.number(80), (base_hour + 1) % 24);
        assert_eq!(world.systems.number(82), (base_sec + 1) % 60);

        // Sys[75] = 1 switches to GMT mode cleanly without crashing or regressing date fields.
        world
            .write_number(VarAddress::System(75), 1, VarContext::default())
            .unwrap();
        assert!(world.systems.number(77) >= 2026);
        assert!((1..=12).contains(&world.systems.number(78)));
        assert!((1..=31).contains(&world.systems.number(79)));
    }

    #[test]
    fn issue30_event_self_vars_preserve_origin_map_after_transfer() {
        let mut world = WorldState::new();
        world.set_active_map(2);
        let origin_ctx = VarContext {
            map_id: Some(2),
            event_id: Some(0),
            common_event: None,
        };
        world
            .write_number(VarAddress::Event(0), 1, origin_ctx)
            .unwrap();
        // Transfer to Map 3 while Map 2 Ev#0 continues running.
        world.set_active_map(3);
        world
            .write_number(VarAddress::Event(0), 10, origin_ctx)
            .unwrap();
        // Map 3's Ev#0 Self[0] MUST remain untouched (0), while Map 2's Ev#0 Self[0] updated to 10.
        assert_eq!(world.map_event_number(3, 0, 0), 0);
        assert_eq!(world.map_event_number(2, 0, 0), 10);
        assert_eq!(
            world.read_number(VarAddress::Event(0), origin_ctx).unwrap(),
            10
        );
    }

    #[test]
    fn wolf35_op122_0x40000_strip_codes_op256_257_xy_array_and_compat_dst_zero() {
        let mut world = WorldState::new();
        world.behavior_version = Some(372);
        let ctx = VarContext::default();

        // #45: `op=122 flags=0x40001` strips WOLF control codes including 3.56+ `\m[]` & `\A+`
        world
            .globals
            .set_string(1, "\\f[20]\\c[3]Hello\\m[4]\\A+\\- World\\space[2]!".into())
            .unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x40001, 3_000_001], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(0), "Hello World!");

        // #42: `op=256` CSV import/export into XY array + `\xy[]` expansion + `op=257` X-row sort
        let mut store = crate::host::InMemorySaveStore::default();
        store
            .write_named("scores.csv", b"30,3\r\n10,1\r\n20,2\r\n")
            .unwrap();
        // op=256: `[key=5, start_x=0, unused=0, flags=0x0000 (import), max_rows=3]`, path="scores.csv"
        world
            .execute_xy_array_csv_256(
                &raw_cmd(256, vec![5, 0, 0, 0x0000, 3], vec!["scores.csv"]),
                ctx,
                Some(&mut store),
                None,
            )
            .unwrap();
        assert_eq!(
            world.expand_text("\\xy[5:0:0],\\xy[5:2:1]", ctx).unwrap(),
            "30,2"
        );

        // op=257: sort X-rows `0..=2` ascending by column `Y=0` (`mode=3 -> flags=0x3000`)
        world
            .execute_xy_array_row_op_257(&raw_cmd(257, vec![5, 0, 0, 0x3000, 3], vec![]), ctx)
            .unwrap();
        assert_eq!(
            world
                .expand_text("\\xy[5:0:0],\\xy[5:1:0],\\xy[5:2:0]", ctx)
                .unwrap(),
            "10,20,30"
        );
        // Export sorted rows back via `op=256` (`flags=0x1000`)
        world
            .execute_xy_array_csv_256(
                &raw_cmd(256, vec![5, 0, 0, 0x1000, 3], vec!["sorted.csv"]),
                ctx,
                Some(&mut store),
                None,
            )
            .unwrap();
        assert_eq!(
            store.read_named("sorted.csv").unwrap().as_deref(),
            Some(b"10,1\r\n20,2\r\n30,3".as_slice())
        );

        // #32: Compat mode degrades `InvalidAddress(0)` cleanly in `op=122`
        world.execution_mode = ExecutionMode::Compat;
        world
            .execute_string_command(&raw_cmd(122, vec![0, 0x00], vec!["ignored"]), ctx, None)
            .unwrap();
    }

    #[test]
    fn wolf35_op122_0x40200_image_xy_string_db_and_path_queries() {
        struct MockMediaHost {
            files: BTreeMap<String, Vec<u8>>,
        }
        impl AssetHost for MockMediaHost {
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, crate::host::HostError> {
                self.files
                    .get(path)
                    .cloned()
                    .ok_or_else(|| crate::host::HostError::NotFound(path.to_owned()))
            }
            fn exists(&self, path: &str) -> bool {
                self.files.contains_key(path)
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], crate::host::HostError> {
                let b = self.read_bytes(path)?;
                if b.len() >= 8 {
                    let w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    let h = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                    return Ok([w, h]);
                }
                Err(crate::host::HostError::NotFound(path.to_owned()))
            }
            fn decode_image_rgba(
                &mut self,
                bytes: &[u8],
            ) -> Result<Option<(u32, u32, Vec<u8>)>, crate::host::HostError> {
                if bytes.len() < 8 {
                    return Ok(None);
                }
                let w = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let h = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                Ok(Some((w, h, bytes[8..].to_vec())))
            }
            fn encode_png_rgba(
                &self,
                width: u32,
                height: u32,
                rgba: &[u8],
            ) -> Result<Option<Vec<u8>>, crate::host::HostError> {
                let mut out = Vec::with_capacity(8 + rgba.len());
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                out.extend_from_slice(rgba);
                Ok(Some(out))
            }
            fn audio_duration_ms(
                &mut self,
                path: &str,
            ) -> Result<Option<u32>, crate::host::HostError> {
                Ok(self.files.contains_key(path).then_some(2345))
            }
        }

        // Build a synthetic 2x1 RGBA image: pixel(0,0)=(10,20,30,255), pixel(1,0)=(40,50,60,128).
        let mut raw_img = Vec::new();
        raw_img.extend_from_slice(&2u32.to_le_bytes());
        raw_img.extend_from_slice(&1u32.to_le_bytes());
        raw_img.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
        let mut host = MockMediaHost {
            files: BTreeMap::from([
                ("Picture/btn.png".to_owned(), raw_img),
                ("SE/click.ogg".to_owned(), vec![1, 2, 3]),
            ]),
        };
        let mut store = crate::host::InMemorySaveStore::default();
        let mut pics = crate::picture::PictureManager::new(640, 480).unwrap();
        let show = [0x00, 7, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        pics.execute(150, &show, &show, "Picture/btn.png", |_| Ok([2, 1]))
            .unwrap();

        let mut world = WorldState::new();
        world.actor_names.insert(5, "ShopKeeper".into());
        let ctx = VarContext::default();

        // 1. GET_IMAGE_SIZE & GET_IMAGE_ARGB_X=.../Y=...
        let run_q = |w: &mut WorldState,
                     h: &mut MockMediaHost,
                     st: &mut crate::host::InMemorySaveStore,
                     p: &crate::picture::PictureManager,
                     q: &str|
         -> String {
            w.execute_string_command_with_context(
                &raw_cmd(122, vec![3_000_000, 0x40200], vec![q]),
                ctx,
                Some(st),
                Some(h),
                SpecialQueryContext {
                    pictures: Some(p),
                    ..Default::default()
                },
            )
            .unwrap();
            w.globals.string(0).to_owned()
        };

        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_IMAGE_SIZE>>Picture/btn.png"
            ),
            "2\n1"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_IMAGE_ARGB_X=1/Y=0>>Picture/btn.png"
            ),
            "128\n40\n50\n60"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_IMAGE_ARGB_X=5/Y=0>>Picture/btn.png"
            ),
            "<<X_Y_Over>> maxX=2/maxY=1"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_FILENAME_FROM_PICTURE>>7"
            ),
            "Picture/btn.png"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_MAPEVENT_ID_FROM_NAME>>ShopKeeper"
            ),
            "5"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_SOUNDTIME>>SE/click.ogg"
            ),
            "2345"
        );

        // 2. LOAD_IMAGE_TO_XY & SAVE_PNG_FROM_XY roundtrip through SaveStore!
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<LOAD_IMAGE_TO_XY/A=10/R=11/G=12/B=13>>Picture/btn.png"
            ),
            "1"
        );
        assert_eq!(
            world
                .expand_text("\\xy[10:1:0],\\xy[11:0:0],\\xy[13:1:0]", ctx)
                .unwrap(),
            "128,10,60"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<SAVE_PNG_FROM_XY/A=10/R=11/G=12/B=13>>Save/copy.png"
            ),
            "1"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_IMAGE_ARGB_X=0/Y=0>>Save/copy.png"
            ),
            "255\n10\n20\n30"
        );

        // 3. String width, byte count, cut, line cut, auto-return
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<GET_STRING_WIDTH_COUNT>>\\c[2]Aあｱ"
            ),
            "4"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<CUT_STRING_WIDTH_COUNT=3>>AあB"
            ),
            "Aあ"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<CUT_LINE_STRING_1_2>>L0\nL1\nL2\nL3"
            ),
            "L1\nL2"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<AUTO_RETURN_STRING_WIDTH_COUNT=4>>あああ"
            ),
            "ああ\nあ"
        );

        // 4. DATA_TO_XY & XY_FIND_PATH_DIR4
        assert_eq!(
            run_q(&mut world, &mut host, &mut store, &pics, "<<GET_XY_LIST>>"),
            "10\n11\n12\n13"
        );
        world.xy_arrays_str.insert(
            "grid".into(),
            BTreeMap::from([
                (0, BTreeMap::from([(0, 0), (1, 0), (2, 0)])),
                (1, BTreeMap::from([(0, -1), (1, -1), (2, 0)])),
                (2, BTreeMap::from([(0, 0), (1, 0), (2, 0)])),
            ]),
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut host,
                &mut store,
                &pics,
                "<<XY_FIND_PATH_DIR4/XYN=grid/SX=0/SY=0/EX=2/EY=0>>"
            ),
            "226688"
        );
    }

    #[test]
    fn owh_op122_empty_file_read_returns_no_file_and_write_is_noop() {
        let mut world = WorldState::new();
        let ctx = VarContext::default();

        // Empty literal read (`op=0x500`, e.g. OneWayHeroics CE#312 [0282]) yields `"<NoFile>"` cleanly.
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_000, 0x500], vec![""]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(0), "<NoFile>");

        // Empty variable-sourced read (`op=0x501`) also yields `"<NoFile>"`.
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_001, 0x501, 3_000_002], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(1), "<NoFile>");

        // Empty write (`op=0x600`) is a clean no-op without throwing `ProtectedPath`.
        let mut store = crate::host::InMemorySaveStore::default();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x600], vec!["   "]),
                ctx,
                Some(&mut store),
            )
            .unwrap();

        // Traversal and protected BasicData writes remain strictly rejected!
        assert!(matches!(
            world.execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x500], vec!["../secret.txt"]),
                ctx,
                Some(&mut store),
            ),
            Err(WorldError::ProtectedPath(_))
        ));
        assert!(matches!(
            world.execute_string_command(
                &raw_cmd(122, vec![3_000_000, 0x600], vec!["BasicData/Game.dat"]),
                ctx,
                Some(&mut store),
            ),
            Err(WorldError::ProtectedPath(_))
        ));
    }

    #[test]
    fn phase2_op122_directives_ms_voice_costmap_find_path_data_to_xy_mapev_and_parity() {
        use crate::host::{AssetHost, HostError, InMemorySaveStore};
        use crate::picture::PictureManager;
        use crate::save::SaveReadCache;
        use crate::scene::MapScene;
        use wolf_data::{Map, MapEvent, Page, Span, TileSet};

        struct DummyAssets;
        impl AssetHost for DummyAssets {
            fn exists(&self, _path: &str) -> bool {
                false
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                Err(HostError::NotFound(path.to_owned()))
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
                Err(HostError::NotFound(path.to_owned()))
            }
        }

        let mut world = WorldState::new();
        let ctx = VarContext::default();
        let mut assets = DummyAssets;
        let mut saves = InMemorySaveStore::default();
        let mut cache = SaveReadCache::new();
        let pics = PictureManager::new(320, 240).unwrap();

        let make_page = |graphic: &str, tile_id: i32| Page {
            span: Span::new(0, 0),
            graphic: wolf_data::PageGraphic {
                name: ws(graphic),
                tile_id,
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: wolf_data::PageConditions {
                trigger: 0,
                conditions: [wolf_data::PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: wolf_data::PageMovement {
                animation_speed: 3,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0,
            route_flags: 0,
            routes: vec![],
            commands: vec![],
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        };
        let mut map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("M"),
            tileset: 0,
            width: 3,
            height: 2,
            unknown: None,
            layers: 1,
            tiles_span: Span::new(0, 0),
            tiles: Some(vec![0, 1, 0, 1, 0, 0]), // col-major (x*2+y): (0,0)=0,(0,1)=1,(1,0)=0,(1,1)=1,(2,0)=0,(2,1)=0
            events: vec![
                MapEvent {
                    span: Span::new(0, 0),
                    id: 1,
                    name: ws("HeroNPC"),
                    x: 1,
                    y: 0,
                    pages: vec![make_page("CharaChip/npc.png", -1)],
                },
                MapEvent {
                    span: Span::new(0, 0),
                    id: 2,
                    name: ws("TileEv"),
                    x: 2,
                    y: 0,
                    pages: vec![make_page("", 5)],
                },
            ],
        };
        let mut ts = TileSet {
            span: Span::new(0, 0),
            name: ws("TS"),
            images: vec![ws(""); 16],
            tags: vec![0; 64],
            flags_marker: 0xFF,
            flags: vec![0; 64],
        };
        // WOLF 2.x 16-slot tileset: base tile 1 is at index 17 -> solid wall + terrain tag 7.
        ts.flags[17] = 0x0F;
        ts.tags[17] = 7;
        let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
        // Add an extra overlay graphic on event 1 at layer 10.
        scene
            .actor_mut(1)
            .unwrap()
            .overlay_graphics
            .insert(10, "CharaChip/hat.png".into());
        let _ = &mut map;

        let run_q = |world: &mut WorldState,
                     scene: &mut MapScene,
                     assets: &mut DummyAssets,
                     saves: &mut InMemorySaveStore,
                     cache: &mut SaveReadCache,
                     query: &str|
         -> String {
            world
                .execute_string_command_with_context(
                    &raw_cmd(122, vec![3_000_000, 0x40200], vec![query]),
                    ctx,
                    Some(saves),
                    Some(assets),
                    SpecialQueryContext {
                        scene: Some(scene),
                        pictures: Some(&pics),
                        save_read_cache: Some(cache),
                    },
                )
                .unwrap();
            world.globals.string(0).to_owned()
        };

        // 1. <<MS_VOICE_PLAY...>> clean no-op returning "1" in Strict mode.
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<MS_VOICE_PLAY/VOL=80/SPEED=2/VOICE=1/ABS>>こんにちは"
            ),
            "1"
        );

        // 2. <<XY_MAKE_COSTMAP_DIR4>> with OX_XY, DIR_XY bit remap, COST_XY, MAX_COST, -1 unreachable, OUTPUT_XY.
        // Note: XY arrays are indexed `grid[x][y]` (column-major).
        // 3x2 grid: (1,0) blocked by OX=1; (0,1)->(1,1) blocked by DIR_XY (bit 2 = Right cleared);
        // (1,1) and (2,0) and (2,1) unreachable -> -1!
        world.xy_arrays_num.insert(
            1,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 0), (1, 0)])),
                (1, BTreeMap::from([(0, 1), (1, 0)])), // (1,0) blocked
                (2, BTreeMap::from([(0, 0), (1, 0)])),
            ]),
        );
        world.xy_arrays_num.insert(
            2,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 0x0F), (1, 0x0B)])), // (0,1): Up|Left|Down passable, Right (0x04) blocked!
                (1, BTreeMap::from([(0, 0x0F), (1, 0x0F)])),
                (2, BTreeMap::from([(0, 0x0F), (1, 0x0F)])),
            ]),
        );
        world.xy_arrays_num.insert(
            3,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 1), (1, 3)])), // stepping into (0,1) costs 3
                (1, BTreeMap::from([(0, 1), (1, 1)])),
                (2, BTreeMap::from([(0, 1), (1, 1)])),
            ]),
        );
        let csv = run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_MAKE_COSTMAP_DIR4/MAX_COST=10/SX=0/SY=0/OX_XY=1/DIR_XY=2/COST_XY=3/OUTPUT_XY=9>>",
        );
        assert_eq!(csv, "0,-1,-1,\n3,-1,-1,\n");
        assert_eq!(world.xy_arrays_num[&9][&0][&0], 0);
        assert_eq!(world.xy_arrays_num[&9][&0][&1], 3);
        assert_eq!(world.xy_arrays_num[&9][&1][&1], -1);

        // 3. DIR8 (both flanks clear) vs DIR8+ (at least 1 flank clear) vs DIR8++ (neither flank required).
        // 2x2 grid: (1,0) blocked, (0,1) open, (1,1) open. From (0,0) diagonal to (1,1):
        // DIR8 forbids diagonal (cost 2 via (0,1)); DIR8+ allows diagonal (cost 1)!
        world.xy_arrays_num.insert(
            4,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 0), (1, 0)])),
                (1, BTreeMap::from([(0, 1), (1, 0)])), // (1,0) blocked
            ]),
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<XY_MAKE_COSTMAP_DIR8/MAX_COST=10/SX=0/SY=0/OX_XY=4>>"
            ),
            "0,-1,\n1,2,\n"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<XY_MAKE_COSTMAP_DIR8+/MAX_COST=10/SX=0/SY=0/OX_XY=4>>"
            ),
            "0,-1,\n1,1,\n"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<XY_FIND_PATH_DIR8/OX_XY=4/SX=0/SY=0/EX=1/EY=1>>"
            ),
            "26"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<XY_FIND_PATH_DIR8+/OX_XY=4/SX=0/SY=0/EX=1/EY=1>>"
            ),
            "3"
        );
        // Both flanks blocked (`(1,0)=1` and `(0,1)=1`): DIR8+ cannot reach `(1,1)` while DIR8++ can!
        world.xy_arrays_num.insert(
            5,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 0), (1, 1)])), // (0,1) blocked
                (1, BTreeMap::from([(0, 1), (1, 0)])), // (1,0) blocked
            ]),
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<XY_MAKE_COSTMAP_DIR8+/MAX_COST=10/SX=0/SY=0/OX_XY=5>>"
            ),
            "0,-1,\n-1,-1,\n"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<XY_MAKE_COSTMAP_DIR8++/MAX_COST=10/SX=0/SY=0/OX_XY=5>>"
            ),
            "0,-1,\n-1,1,\n"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<XY_FIND_PATH_DIR8++/OX_XY=5/SX=0/SY=0/EX=1/EY=1>>"
            ),
            "3"
        );

        // 4. <<DATA_TO_XY/...>> native grammar: NUM=, MAP_OX, MAP_TAG, TO+=, "1 <<OK>>\n..."
        let res_ox = run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<DATA_TO_XY/MAP_OX/TO/TARGET_XY=20>>",
        );
        assert!(res_ox.starts_with("1 <<OK>>"), "got {res_ox}");
        assert_eq!(world.xy_arrays_num[&20][&0][&0], 0);
        assert_eq!(world.xy_arrays_num[&20][&0][&1], 1); // blocked tile at (x=0, y=1)
        let res_add = run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<DATA_TO_XY/NUM=5/TO+=/TARGET_XY=20>>",
        );
        assert!(res_add.starts_with("1 <<OK>>"), "got {res_add}");
        assert_eq!(world.xy_arrays_num[&20][&0][&0], 5);
        assert_eq!(world.xy_arrays_num[&20][&0][&1], 6);

        // 5. <<GET_MAPEV_FILENAME>> & <<GET_MAPEV_FILENAME_WITH_LAYER>> + <TILE><id+32>
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_MAPEV_FILENAME>>1"
            ),
            "CharaChip/npc.png\nCharaChip/hat.png"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_MAPEV_FILENAME_WITH_LAYER>>1"
            ),
            "0:CharaChip/npc.png\n10:CharaChip/hat.png"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_MAPEV_FILENAME>>2"
            ),
            "<TILE>37"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_MAPEV_FILENAME>>999"
            ),
            "<<NotFound>>"
        );

        // 6. Return parity: GET_FILENAME_FROM_PICTURE, GET_TILE_FILENAME, SET_EVENT_NAME_ID=,
        //    DELETE_SAVE_CACHE evicted count, GET_STRING_BYTE_COUNT UTF-8 vs CP932.
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_FILENAME_FROM_PICTURE>>555"
            ),
            "<<NotFound>>"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_TILE_FILENAME>>999"
            ),
            "<<NotFound>>"
        );
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<SET_EVENT_NAME_ID=1>>RenamedNPC"
            ),
            "1 <<OK>>"
        );
        assert_eq!(scene.events[&1].event.name.as_str(), "RenamedNPC");

        // Cache eviction returns exact count string.
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<DELETE_SAVE_CACHE>>"
            ),
            "0"
        );

        // Byte count: "あA" is 4 bytes in UTF-8, 3 bytes in CP932!
        world.is_utf8 = true;
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_STRING_BYTE_COUNT>>あA"
            ),
            "4"
        );
        world.is_utf8 = false;
        assert_eq!(
            run_q(
                &mut world,
                &mut scene,
                &mut assets,
                &mut saves,
                &mut cache,
                "<<GET_STRING_BYTE_COUNT>>あA"
            ),
            "3"
        );
    }

    #[test]
    fn phase2_sys_vars_ro_guards_clock_utc_sys150_dirty_cfg37_coercion_and_xy_image() {
        let mut world = WorldState::new();
        let ctx = VarContext::default();

        // 1. Read-only system variable writes are silently ignored.
        world.systems.set_number(13, 1);
        world.systems.set_number(114, 372);
        world.write_system_number(13, 0).unwrap();
        world.write_system_number(114, 100).unwrap();
        assert_eq!(world.systems.number(13), 1);
        assert_eq!(world.systems.number(114), 372);

        // 2. Clamped writable slots (`34`, `38`, `71/72`, `122`, `125`, `134..=136`, `140`, `163`).
        world.systems.set_number(118, 32);
        world.write_system_number(34, -99).unwrap();
        assert_eq!(world.systems.number(34), -31);
        world.write_system_number(34, 10).unwrap();
        assert_eq!(world.systems.number(34), 0);
        world.write_system_number(38, 9).unwrap();
        assert_eq!(world.systems.number(38), 3);
        world.write_system_number(71, 140).unwrap();
        world.write_system_number(72, 85).unwrap();
        assert_eq!(world.script_mouse_override, Some([Some(140), Some(85)]));
        world.write_system_number(125, 0).unwrap();
        assert_eq!(world.systems.number(125), 1);
        world.write_system_number(125, 99).unwrap();
        assert_eq!(world.systems.number(125), 10);
        world.write_system_number(136, -5).unwrap();
        assert_eq!(world.systems.number(136), 1000);
        world.write_system_number(136, 50).unwrap();
        assert_eq!(world.systems.number(136), 100);
        world.write_system_number(163, 7).unwrap();
        assert_eq!(world.systems.number(163), 1);

        // 3. `Sys[75]` UTC mode & `Sys[83]` clock offset seconds (never corrupting `Sys[87]`!).
        world.systems.set_number(87, 42);
        world.local_tz_offset_secs = 9 * 3600; // JST (+09:00)
        world.clock_base_secs = 0; // 2000-01-01 00:00:00 UTC -> 09:00 local
        world.refresh_clock_sys_vars();
        assert_eq!(world.systems.number(80), 9); // local hour = 9
        world.write_system_number(75, 1).unwrap(); // UTC mode
        assert_eq!(world.systems.number(80), 0); // UTC hour = 0
        assert_eq!(
            world.systems.number(87),
            42,
            "Sys[75] must not corrupt Sys[87]"
        );
        world.write_system_number(83, 3600).unwrap(); // +1 hour offset
        assert_eq!(world.systems.number(80), 1);
        assert_eq!(
            world.systems.number(87),
            42,
            "Sys[83] must not corrupt Sys[87]"
        );

        // 4. `Sys[150]` escape-disable + retroactive dirty-var expansion + serde roundtrip.
        world.globals.set_number(1, 99);
        world.write_system_number(150, 1).unwrap();
        world
            .execute_string_command(
                &raw_cmd(122, vec![3_000_005, 0x000], vec!["HP=\\v[1]"]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(world.globals.string(5), "HP=\\v[1]");
        assert!(
            world
                .dirty_unexpanded_strings
                .contains(&StringVarAddress::Global(5))
        );
        let serialized = serde_json::to_string(&world).unwrap();
        let mut restored: WorldState = serde_json::from_str(&serialized).unwrap();
        assert!(
            restored
                .dirty_unexpanded_strings
                .contains(&StringVarAddress::Global(5))
        );
        // Re-enable escape expansion (`Sys[150] = 0`): reading S[5] expands retroactively!
        restored.write_system_number(150, 0).unwrap();
        assert_eq!(
            restored
                .read_string_with_ctx(StringVarAddress::Global(5), ctx)
                .unwrap(),
            "HP=99"
        );
        restored
            .flush_dirty_string_if_needed(StringVarAddress::Global(5), ctx)
            .unwrap();
        assert_eq!(restored.globals.string(5), "HP=99");
        assert!(
            !restored
                .dirty_unexpanded_strings
                .contains(&StringVarAddress::Global(5))
        );

        // 5. `op=250` `cfg[37]` string<->int coercion (Mutable type 0 row 0 field 0 = 10).
        let mut db_world = sample_world_with_databases();
        db_world.globals.set_string(0, "32".into()).unwrap();
        // Disabled (`db_250_type_coercion == false`): writing string into numeric DB field fails.
        assert!(
            db_world
                .execute_database_command(
                    &raw_cmd(250, vec![0, 0, 0, 0x0010, 3_000_000], vec![]),
                    ctx
                )
                .is_err()
        );
        // Enabled (`cfg[37] >= 1`): `+=` coerces "32" -> 32 => 10 + 32 = 42!
        db_world.db_250_type_coercion = true;
        db_world
            .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x0010, 3_000_000], vec![]), ctx)
            .unwrap();
        assert_eq!(
            db_world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            42
        );

        // 6. `<XY_IMAGE/...>` & `<CUT/...><XYN_IMAGE/...>` RGBA synthesis (`grid[x][y]` column-major).
        world.xy_arrays_num.insert(
            30,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 200)])),
                (1, BTreeMap::from([(0, 10)])),
            ]),
        );
        world.xy_arrays_num.insert(
            31,
            BTreeMap::from([
                (0, BTreeMap::from([(0, 50)])),
                (1, BTreeMap::from([(0, 128)])),
            ]),
        );
        let img = world
            .build_xy_image_rgba("<CUT/0,0,2,1><XY_IMAGE/XSIZE=2/YSIZE=1/R=30/A=31>")
            .expect("dynamic XY image");
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 1);
        // Pixel (0,0): R=200, G=0, B=0, A=50; Pixel (1,0): R=10, G=0, B=0, A=128 (straight alpha!)
        assert_eq!(img.rgba, vec![200, 0, 0, 50, 10, 0, 0, 128]);
    }

    #[test]
    fn cmp3x_p0_op250_and_text_expansion_resolve_dynamic_db_field_names() {
        use wolf_data::{
            Database, DatabaseProject, DatabaseProjectField, DatabaseProjectType, DatabaseRow,
            DatabaseType,
        };
        let pfield = |name: &str, field_type: u8| DatabaseProjectField {
            name: ws(name),
            field_type,
            memo: ws(""),
            string_args: vec![],
            int_args: vec![],
            default_value: 0,
        };

        // UserDB[0]: term table where row 0 = "HP", row 1 = "攻撃回数"
        // UserDB[1]: character stats where `.project` field names are `"\udb[0:0]"` and `"\udb[0:1]"`!
        let db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 100_000,
                    extra: None,
                    fields: vec![2000],
                    rows: vec![
                        DatabaseRow {
                            span: Span::new(0, 0),
                            integers: vec![],
                            strings: vec![ws("HP")],
                        },
                        DatabaseRow {
                            span: Span::new(0, 0),
                            integers: vec![],
                            strings: vec![ws("攻撃回数")],
                        },
                    ],
                },
                DatabaseType {
                    span: Span::new(0, 0),
                    tag: 100_000,
                    extra: None,
                    fields: vec![2000, 1000, 1001],
                    rows: vec![DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![1200, 3],
                        strings: vec![ws("Hero")],
                    }],
                },
            ],
            terminator: 0xC4,
        };
        let proj = DatabaseProject {
            types: vec![
                DatabaseProjectType {
                    span: Span::new(0, 0),
                    name: ws("用語"),
                    description: ws(""),
                    fields: vec![pfield("名前", 1)],
                    row_names: vec![ws("HP"), ws("攻撃回数")],
                    raw_field_type_list_size: 1,
                },
                DatabaseProjectType {
                    span: Span::new(0, 0),
                    name: ws("キャラ"),
                    description: ws(""),
                    fields: vec![
                        pfield("名前", 1),
                        pfield("\\udb[0:0]", 0),
                        pfield("\\udb[0:1]", 0),
                    ],
                    row_names: vec![ws("主人公")],
                    raw_field_type_list_size: 3,
                },
            ],
        };

        let mut world = WorldState::new();
        world
            .databases
            .load(DatabaseKind::User, &db, Some(&proj))
            .unwrap();

        // op=250 by-name read with `flags = 0x200 (User) | 0x1000 (read) | 0x40000 (field by name)`
        // args = [type=1, row=0, field_fallback=0, flags, dst=V[0]], strings[3] = "\\udb[0:0]" -> "HP"
        let cmd_hp = raw_cmd(
            250,
            vec![1, 0, 0, 0x0004_1200, 2_000_000],
            vec!["", "", "", "\\udb[0:0]"],
        );
        world
            .execute_database_command(&cmd_hp, VarContext::default())
            .unwrap();
        assert_eq!(world.globals.number(0), 1200);

        let cmd_atk = raw_cmd(
            250,
            vec![1, 0, 0, 0x0004_1200, 2_000_001],
            vec!["", "", "", "\\udb[0:1]"],
        );
        world
            .execute_database_command(&cmd_atk, VarContext::default())
            .unwrap();
        assert_eq!(world.globals.number(1), 3);

        // Text expansion `\udb[キャラ:主人公:攻撃回数]` also resolves expanded `.project` field names!
        assert_eq!(
            world
                .expand_text(
                    "\\udb[キャラ:主人公:HP]/\\udb[キャラ:主人公:攻撃回数]",
                    VarContext::default()
                )
                .unwrap(),
            "1200/3"
        );

        // Native Game.exe 3.72 `sub_9CC2F0`: negative / unmapped `op=300` string_arg_addr
        // (`0x8C00B100` / `0x8C005BA4`) silently returns `"<<ERROR>>"` in Compat mode.
        let neg_addr = 0x8C00_B100_u32 as i32;
        world.execution_mode = ExecutionMode::Compat;
        assert_eq!(
            world
                .read_encoded_as_text(neg_addr, VarContext::default())
                .unwrap(),
            "<<ERROR>>"
        );
        world.execution_mode = ExecutionMode::Strict;
        assert!(
            world
                .read_encoded_as_text(neg_addr, VarContext::default())
                .is_err()
        );
    }

    #[test]
    fn cmp3x_commit5a_screen_size_class_and_sys52_57_label_sync() {
        assert_eq!(wolf_screen_size_class([320, 240]), 0);
        assert_eq!(wolf_screen_size_class([640, 480]), 1);
        assert_eq!(wolf_screen_size_class([800, 600]), 2);
        assert_eq!(wolf_screen_size_class([1024, 576]), -1);
        assert_eq!(wolf_screen_size_class([1280, 720]), -1);

        let mut world = WorldState::new();
        world.apply_native_boot_sys_defaults([1280, 720], 32);
        assert_eq!(world.systems.number(84), -1);
        assert_eq!(world.systems.string(4), "ボタン1");

        // Writing Sys[52..=54] updates SysS[1..=3] with DIK key names (e.g. A, Space, W)
        // and swaps labels on collision.
        world.write_system_number(52, 130).unwrap(); // DIK_A (30)
        assert_eq!(world.systems.string(1), "A");
        world.write_system_number(53, 157).unwrap(); // DIK_SPACE (57)
        assert_eq!(world.systems.string(2), "SPACE");
        world.write_system_number(54, 117).unwrap(); // DIK_W (17)
        assert_eq!(world.systems.string(3), "W");
        // Collide Sys[52] with Sys[54] (117): Sys[54] inherits old Sys[52] (130 -> "A").
        world.write_system_number(52, 117).unwrap();
        assert_eq!(world.systems.string(1), "W");
        assert_eq!(world.systems.string(3), "A");

        // Gamepad buttons 301..=320 sync SysS[4..=6].
        world.write_system_number(55, 320).unwrap();
        assert_eq!(world.systems.string(4), "ボタン20");
    }
}
