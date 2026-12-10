//! Pure WOLF world state: database banks, variable/string banks, native `250` & `122`
//! operations, and full variable text expansion (`\v[]`, `\s[]`, `\cself[]`, `\self[]`,
//! `\sys[]`, `\sysS[]`, `\udb[]`, `\cdb[]`, `\sdb[]`).
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_values.rs`, `native_commands.rs`, `runtime.rs`:
//! `945830`, `946A54`, `946C00`, `947C80`, `94FC50`, `9E2260`, `9E8230`, `A058D0`, `A0C450`).
//! Contains zero OS filesystem calls; virtual file operations (`122` modes `0x500`/`0x600`/`0x40200`)
//! route exclusively through [`crate::host::SaveStore`].

use crate::arithmetic::{
    decode_address, decode_numeric_address, decode_string_address, ArithmeticError,
    DatabaseAddress, DatabaseKind, StringVarAddress, VarAddress, WolfInteger, WolfRng,
};
use crate::host::{AssetHost, ExecutionMode, HostError, SaveStore};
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
    pub numbers: BTreeMap<i32, i32>,
    pub strings: BTreeMap<i32, String>,
}

impl Slots {
    pub fn new() -> Self {
        Self::default()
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
    pub map_id: Option<u32>,
    /// Current map event ID (resolves `1,100,000..=1,199,999` `Self[0..=9]`).
    pub event_id: Option<u32>,
    /// Active common event ID (resolves `1,600,000..=1,699,999` `cself[0..=99]`).
    pub common_event: Option<u32>,
}

/// Logical column descriptor mapping a database field index to its row storage slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum FieldDescriptor {
    Integer(usize),
    String(usize),
    Unused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TableRow {
    integers: Vec<i32>,
    strings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl DatabaseTable {
    fn from_data(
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
                p.fields.iter().map(|f| f.name.as_str().to_owned()).collect(),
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

    fn get_cell(&self, kind: DatabaseKind, type_id: usize, row: usize, field: usize) -> Result<DatabaseValue, WorldError> {
        let desc = *self.fields.get(field).ok_or(WorldError::InvalidField {
            kind,
            type_id,
            field,
        })?;
        let r = self.rows.get(row).ok_or(WorldError::MissingCell(DatabaseAddress {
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DatabaseBankWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mutable: Option<Vec<DatabaseTable>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    static_overlays: Vec<((DatabaseKind, usize), DatabaseTable)>,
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
        let wire = DatabaseBankWire {
            mutable: self.tables.get(&DatabaseKind::Mutable).cloned(),
            static_overlays: overlays
                .into_iter()
                .map(|(key, table)| (key, table.clone()))
                .collect(),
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
        let list = self.tables.get(&kind).ok_or(WorldError::MissingBank(kind))?;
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
                    && let Ok(DatabaseValue::Text(s)) = table.get_cell(kind, type_id, row, str_field)
                {
                    return Ok(s);
                }
                Ok(String::new())
            }
            1 => {
                if let Some(str_field) = table.first_string_field()
                    && let Ok(DatabaseValue::Text(s)) = table.get_cell(kind, type_id, row, str_field)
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
                    && let Ok(DatabaseValue::Text(s)) = table.get_cell(kind, type_id, row, str_field)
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

    fn value_before_write_any_bank(&self, addr: DatabaseAddress) -> Result<DatabaseValue, WorldError> {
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
    pub fn reset_mutable(
        &mut self,
        type_id: usize,
        row: Option<usize>,
    ) -> Result<(), WorldError> {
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

    pub fn serialize<S>(
        map: &BTreeMap<(u32, u32), Slots>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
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
    pub globals: Slots,
    /// Persistent common-event self variables keyed by `common_id * 100 + slot`.
    pub commons: Slots,
    /// Active map's event self variables keyed by `event_id` (slots `0..=9`).
    pub events: BTreeMap<u32, Slots>,
    /// Persisted event self variables across visited maps keyed by `(map_id, event_id)`.
    #[serde(default, with = "map_events_serde")]
    pub map_events: BTreeMap<(u32, u32), Slots>,
    /// System numeric (`Sys[n]`) and string (`SysS[n]`) variables.
    pub systems: Slots,
    /// Deterministic Park–Miller RNG (`942820`).
    pub rng: WolfRng,
    /// Strict vs Compat enforcement policy.
    pub execution_mode: ExecutionMode,
    /// Currently loaded map ID (if any).
    pub active_map_id: Option<u32>,
    /// Live character/event numeric properties (`[x, y, x2, y2, height, shadow_graphic, dir, offset_x, offset_y]`,
    /// per GamePro `0x9d034b..0x9d0649`) synced from [`crate::scene::MapScene`] for `9_100_000..=9_199_999`.
    #[serde(default)]
    pub actor_props: BTreeMap<i32, [i32; 9]>,
    /// Live character/event graphic filenames synced from [`crate::scene::MapScene`] for `9_1xx_xx9` reads.
    #[serde(default)]
    pub actor_graphics: BTreeMap<i32, String>,
    /// Default text line spacing from `Game.dat` `configuration[11]` (signed byte).
    #[serde(default)]
    pub default_line_spacing: i32,
    /// Line spacing scale from `Game.dat` `configuration[35]` (`32`, `0`, or `tile_px.min(32)`).
    #[serde(default = "default_text_spacing_scale")]
    pub spacing_scale: i32,
    /// Boot-loaded inline icon table parsed from `BasicData/EncodedIconList.*` (`\i[id] -> path`).
    #[serde(skip)]
    pub icon_table: BTreeMap<u32, String>,
}

const fn default_text_spacing_scale() -> i32 {
    32
}

impl Default for WorldState {
    fn default() -> Self {
        let mut systems = Slots::new();
        // Default OS mouse pointer visible (`Sys[74] = 1`) and WOLF audio master volumes (100%).
        systems.set_number(74, 1);
        systems.set_number(100, 100);
        systems.set_number(101, 100);
        systems.set_number(102, 100);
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
            default_line_spacing: 0,
            spacing_scale: 32,
            icon_table: BTreeMap::new(),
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
            default_line_spacing: self.default_line_spacing,
            spacing_scale: self.spacing_scale,
            icon_table: BTreeMap::new(),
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
            self.events
                .get(&event_id)
                .map_or(0, |s| s.number(slot))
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
                let event_id = ctx
                    .event_id
                    .ok_or(WorldError::MissingEventContext(slot))?;
                Ok(self.events.get(&event_id).map_or(0, |s| s.number(slot)))
            }
            VarAddress::MapEvent { event, slot } => {
                Ok(self.events.get(&event).map_or(0, |s| s.number(slot)))
            }
            VarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                Ok(self.commons.number(key))
            }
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
                let event_id = ctx
                    .event_id
                    .ok_or(WorldError::MissingEventContext(slot))?;
                self.events
                    .entry(event_id)
                    .or_default()
                    .set_number(slot, value);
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
                match self.databases.write_mutable(db, DatabaseValue::Number(value)) {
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
        let vw = self.systems.number(116);
        let vh = self.systems.number(117);
        let small_screen = vw == 320 && vh == 240;
        match idx {
            1 => tile / 2,
            2 => (tile * 19) / 2,
            3 => tile * 10,
            4 => if small_screen { 85 } else { 170 },
            _ => 0,
        }
    }

    /// Applies IDA-verified `9E8230` clamping & collision exchange rules for `Sys[idx]` writes.
    pub fn write_system_number(&mut self, idx: i32, value: i32) -> Result<(), WorldError> {
        if (1..=4).contains(&idx) && value == -1 {
            let resolved = self.default_ui_coord(idx);
            self.systems.set_number(idx, resolved);
            return Ok(());
        }
        if idx == 138 {
            if (0..=2).contains(&value) {
                self.systems.set_number(idx, value);
            }
            return Ok(());
        }
        if (52..=57).contains(&idx) {
            let old = self.systems.number(idx);
            let group_base = if idx < 55 { 52 } else { 55 };
            for other in group_base..group_base + 3 {
                if other != idx && self.systems.number(other) == value {
                    self.systems.set_number(other, old);
                }
            }
            self.systems.set_number(idx, value);
            return Ok(());
        }
        let normalized = match idx {
            5 | 6 | 36 | 40 | 41 => i32::from(value as i16),
            33 => value.clamp(0, 2),
            42 => value.clamp(0, 3),
            100..=102 => value.max(0),
            _ => value,
        };
        self.systems.set_number(idx, normalized);
        Ok(())
    }

    /// Reads a string variable (`S[n]`, `SysS[n]`, common self `5..=9`, or actor graphic `9_1xx_xx9`).
    pub fn read_string(&self, addr: StringVarAddress) -> Result<String, WorldError> {
        self.read_string_with_ctx(addr, VarContext::default())
    }

    /// Reads a string variable with active event context for `9_190_009` ("this event" graphic).
    pub fn read_string_with_ctx(
        &self,
        addr: StringVarAddress,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        match addr {
            StringVarAddress::Global(idx) => Ok(self.globals.string(idx).to_owned()),
            StringVarAddress::System(idx) => Ok(self.systems.string(idx).to_owned()),
            StringVarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                Ok(self.commons.string(key).to_owned())
            }
            StringVarAddress::ActorGraphic(actor_slot) => {
                let actor_id = resolve_actor_slot(actor_slot, ctx);
                Ok(actor_id
                    .and_then(|id| self.actor_graphics.get(&id))
                    .cloned()
                    .unwrap_or_default())
            }
        }
    }

    /// Writes a string variable (`S[n]`, `SysS[n]`, or common self `5..=9`).
    pub fn write_string(
        &mut self,
        addr: StringVarAddress,
        value: String,
    ) -> Result<(), WorldError> {
        check_string_limit(&value)?;
        match addr {
            StringVarAddress::Global(idx) => self.globals.set_string(idx, value),
            StringVarAddress::System(idx) => self.systems.set_string(idx, value),
            StringVarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                self.commons.set_string(key, value)
            }
            StringVarAddress::ActorGraphic(_) => Ok(()),
        }
    }

    /// Resolves a raw WOLF numeric operand: `< 1_000_000` is a literal integer, `>= 1_000_000`
    /// is resolved as a variable address in `ctx`.
    ///
    /// In [`ExecutionMode::Compat`], reading a relative common-self variable (`1_600_000..=1_699_999`)
    /// outside a common event (`ctx.common_event == None`, e.g., WOLF editor default placeholder
    /// args in map-event `op=210`/`op=300` calls) degrades cleanly to `0`, matching native WOLF.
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
            Err(err) => Err(err.into()),
        }
    }

    /// Mutable variant of [`Self::resolve_operand`] that advances [`Self::rng`] when evaluating
    /// inline random operands (`8_000_000..=8_999_999`).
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
            Err(err) => return Err(err.into()),
        };
        if let VarAddress::RandomMax(max) = addr {
            return Ok(self.rng.random_inclusive(0, max.max(0))?);
        }
        self.read_number(addr, ctx)
    }

    /// Resolves a raw WOLF encoded address into text (for string operands / expansion).
    ///
    /// In [`ExecutionMode::Compat`], out-of-bounds DB addresses and relative common-self
    /// variables (`1_600_000..=1_699_999`) read outside a common event (`ctx.common_event == None`)
    /// degrade cleanly to `""` (string `cself[5..=9]`) or `"0"` (numeric `cself`), matching native WOLF.
    pub fn read_encoded_as_text(&self, encoded: i32, ctx: VarContext) -> Result<String, WorldError> {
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
    /// Nested tokens (e.g., `\udb[\v[0]:\v[1]:0]`) resolve inner-first, and recursive expansion
    /// tracks only the active ancestor stack (`visiting`) so acyclic diamond DAGs and styled DB
    /// names (`\c[2]Alice\c[0]`) expand completely across every branch while direct/mutual cycles
    /// (e.g., `Drago Noka` `CE#208 -> CE#339` where `cself[5]` holds `"\cself[5]..."`) break
    /// cleanly after one expansion and hitting `MAX_EXPANSION_PASSES` exits non-fatally (matching
    /// `Drago Noka/Game.exe` `0x427fd4 -> 0x42e430` and `GamePro.exe` `0x954de1`).
    pub fn expand_text(&self, source: &str, ctx: VarContext) -> Result<String, WorldError> {
        check_string_limit(source)?;
        if source.bytes().any(|b| b == 1) {
            return Err(WorldError::Expansion(
                "source text contains forbidden control byte 0x01".into(),
            ));
        }
        // 94FE82..94FEC3 strips CR bytes; LF remains the line separator.
        let cleaned = source.replace('\r', "");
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
            let (raw_value, source_key) = self.eval_expansion_token(token_kind, payload, ctx)?;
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
                Ok((self.systems.number(idx).to_string(), None))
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
                let (Some(t_raw), Some(r_raw), Some(f_raw)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return Err(WorldError::Expansion(format!(
                        "database expansion expects type:row:field, got {payload:?}"
                    )));
                };
                let lookup = (|| -> Result<(String, DatabaseAddress), WorldError> {
                    let type_id = match t_raw.trim().parse::<usize>() {
                        Ok(n) => n,
                        Err(_) => self.databases.resolve_type_name(db_kind, t_raw.trim())?,
                    };
                    let row = match r_raw.trim().parse::<usize>() {
                        Ok(n) => n,
                        Err(_) => self
                            .databases
                            .resolve_row_name(db_kind, type_id, r_raw.trim())?,
                    };
                    let field = match f_raw.trim().parse::<usize>() {
                        Ok(n) => n,
                        Err(_) => self
                            .databases
                            .resolve_field_name(db_kind, type_id, f_raw.trim())?,
                    };
                    let addr = DatabaseAddress {
                        kind: db_kind,
                        type_id,
                        row,
                        field,
                    };
                    Ok((self.databases.read_text(addr)?, addr))
                })();
                match lookup {
                    Ok((text, addr)) => Ok((text, Some(ExpansionSourceKey::Database(addr)))),
                    Err(err)
                        if self.execution_mode == ExecutionMode::Compat
                            && is_db_oob_error(&err) =>
                    {
                        Ok((String::new(), None))
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    /// Reads a direct WOLF `250` operand as its native [`DatabaseValue`] (DB ref, string variable
    /// such as `S[n]`/`\cself[5..=9]`/`SysS[n]`/`ActorGraphic`, or numeric variable/literal).
    fn read_250_operand(&self, raw: i32, ctx: VarContext) -> Result<DatabaseValue, WorldError> {
        if let Some(db_src) = DatabaseAddress::decode(raw) {
            self.databases.read_value(db_src)
        } else if let Ok(str_addr) = decode_string_address(raw, ctx.common_event) {
            Ok(DatabaseValue::Text(self.read_string_with_ctx(str_addr, ctx)?))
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
                let type_id =
                    self.resolve_db_type_compat(kind, &selectors[0], cmd.args[0], ctx)?;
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
                let updated = apply_db_operator(current, incoming.unwrap(), operator, address)?;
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
        let (resolved_type_id, read_val, warning) =
            match self.read_250_source(kind, &selectors, cmd, ctx) {
                Ok((tid, val)) => (tid, Some(val), None),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat && is_250_oob_error(&err) =>
                {
                    (
                        0,
                        None,
                        Some((
                            "DB_250_OOB_READ",
                            format!(
                                "250 OOB read ({kind:?}, selectors={selectors:?}): {err}; returning default 0/\"\""
                            ),
                        )),
                    )
                }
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
            let updated = apply_db_operator(current, incoming, operator, db_dst)?;
            self.databases.write_mutable(db_dst, updated)?;
            Ok(DbCommandOutcome {
                actor_write: None,
                warning,
            })
        } else if let Ok(str_addr) = decode_string_address(dst_raw, ctx.common_event) {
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
            )?;
            let DatabaseValue::Text(text) = updated else {
                unreachable!()
            };
            self.write_string(str_addr, text)?;
            Ok(DbCommandOutcome {
                actor_write: None,
                warning,
            })
        } else {
            let dst = decode_numeric_address(dst_raw, ctx.common_event)?;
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
            DatabaseValue::Text(name) => match self.databases.resolve_type_name(kind, name) {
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
            },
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
                let row = self.resolve_db_row(kind, type_id, row_sel)?;
                match row_sel {
                    DatabaseValue::Number(_) => {
                        // GamePro `A234C3 -> 947C80 -> 94FC50`: expand control/var refs in row name.
                        let raw_name = self.databases.row_name(kind, type_id, row)?;
                        DatabaseValue::Text(self.expand_text(&raw_name, ctx)?)
                    }
                    DatabaseValue::Text(_) => DatabaseValue::Number(
                        i32::try_from(row)
                            .map_err(|_| WorldError::DatabaseLimit("row index exceeds i32".into()))?,
                    ),
                }
            }
            (DatabaseValue::Number(-3), field_sel) => {
                let field = self.resolve_db_field(kind, type_id, field_sel)?;
                match field_sel {
                    DatabaseValue::Number(_) => {
                        let raw_name = self.databases.field_name(kind, type_id, field)?;
                        DatabaseValue::Text(self.expand_text(&raw_name, ctx)?)
                    }
                    DatabaseValue::Text(_) => DatabaseValue::Number(
                        i32::try_from(field).map_err(|_| {
                            WorldError::DatabaseLimit("field index exceeds i32".into())
                        })?,
                    ),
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
            self.databases.resolve_type_name(kind, &name)?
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

    fn resolve_db_row_compat(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
        raw_arg: i32,
        ctx: VarContext,
    ) -> Result<usize, WorldError> {
        match self.resolve_db_row(kind, type_id, sel) {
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
        match self.resolve_db_field(kind, type_id, sel) {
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

    fn resolve_db_row(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
    ) -> Result<usize, WorldError> {
        match sel {
            DatabaseValue::Number(n) => {
                usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                    opcode: 250,
                    reason: format!("negative 250 row selector {n}"),
                })
            }
            DatabaseValue::Text(name) => self.databases.resolve_row_name(kind, type_id, name),
        }
    }

    fn resolve_db_field(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        sel: &DatabaseValue,
    ) -> Result<usize, WorldError> {
        match sel {
            DatabaseValue::Number(n) => {
                usize::try_from(*n).map_err(|_| WorldError::InvalidCommand {
                    opcode: 250,
                    reason: format!("negative 250 field selector {n}"),
                })
            }
            DatabaseValue::Text(name) => self.databases.resolve_field_name(kind, type_id, name),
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

        // Special virtual-file existence check (`0x40200` with `<<GET_FILE_EXIST>>` prefix per A30668).
        if (flags & 0x40000) != 0 && op == 0x200 {
            let query = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
            let stripped = if query.starts_with("<<") {
                query.strip_prefix("<<GET_FILE_EXIST>>").ok_or_else(|| {
                    WorldError::InvalidCommand {
                        opcode: 122,
                        reason: format!("unsupported 122 special text query {query:?}"),
                    }
                })?
            } else {
                query.as_str()
            };
            return self.eval_122_file_exists(
                dst_raw,
                stripped,
                ctx,
                save_store,
                assets.as_deref(),
            );
        }

        // Virtual file read (`0x500`) & write (`0x600`):
        // - `0x500` handles `<<GET_FILE_EXIST>>` queries (WOLF 2.x/3.x `flags = 0x500/0x501`)
        //   as well as text reads from `SaveStore` first, falling back to read-only `AssetHost`
        //   (VFS, stripping an optional leading `Data/` prefix) with legacy CJK auto-decoding
        //   and CR stripping (`94FE82..94FEC3`).
        if op == 0x500 {
            let path = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
            if let Some(stripped) = path.strip_prefix("<<GET_FILE_EXIST>>") {
                return self.eval_122_file_exists(
                    dst_raw,
                    stripped,
                    ctx,
                    save_store,
                    assets.as_deref(),
                );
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
            let content = match bytes {
                Some(raw) => wolf_data::decode_text_document(&raw, wolf_data::TextEncoding::Auto)
                    .0
                    .replace('\r', ""),
                None => "<NoFile>".to_owned(),
            };
            check_string_limit(&content)?;
            return self.write_122_destination(dst_raw, content, ctx);
        }
        if op == 0x600 {
            let path = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
            let normalized = normalize_virtual_save_path(&path)?;
            reject_protected_write_path(&normalized)?;
            let payload = if let Ok(str_addr) = decode_string_address(dst_raw, ctx.common_event) {
                self.read_string_with_ctx(str_addr, ctx)?
            } else {
                self.resolve_operand(dst_raw, ctx)?.to_string()
            };
            let store = save_store.ok_or_else(|| {
                WorldError::MissingSaveStore(format!("write {normalized}"))
            })?;
            store.write_named(&normalized, payload.as_bytes())?;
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
                    self.write_string(var, rest)?;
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
                    self.write_string(var, rest)?;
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
                Some(store) => store.read_named(&normalized)?.is_some(),
                None => false,
            };
            in_save
                || assets
                    .and_then(|host| resolve_vfs_candidate(host, &normalized))
                    .is_some()
        };
        self.write_122_destination(
            dst_raw,
            if exists { "1".to_owned() } else { "0".to_owned() },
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
                let raw = cmd
                    .strings
                    .get(str_idx)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                self.expand_text(raw, ctx)
            }
            1 => {
                // IDA-verified `Drago Noka/Game.exe` `0x4602a2..0x4602c7` & `GamePro.exe`
                // `0xa2fe0c..0xa2fff9`: `op=122` source mode `1` (variable reference) copies
                // raw variable text WITHOUT running `94FC50` `expand_text` (only mode `0`
                // string literals expand).
                let raw_addr = *cmd.args.get(arg_idx).ok_or_else(|| {
                    WorldError::InvalidCommand {
                        opcode: 122,
                        reason: format!("missing 122 source address at args[{arg_idx}]"),
                    }
                })?;
                self.read_encoded_as_text(raw_addr, ctx)
            }
            2 => {
                // IDA-verified `Thicc Rogue.exe` `0x45632e..0x47060b`: `op=122` source mode `2`
                // ("read string variable by variable-ID expression", WITHOUT `\v`/`\s` expansion).
                // 1) Resolve the operand `raw_val` to the target variable ID `ptr`.
                let raw_val = *cmd.args.get(arg_idx).ok_or_else(|| {
                    WorldError::InvalidCommand {
                        opcode: 122,
                        reason: format!("missing 122 indirect/numeric source at args[{arg_idx}]"),
                    }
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
        } else if let Ok(str_addr) = decode_string_address(dst_raw, ctx.common_event) {
            self.read_string_with_ctx(str_addr, ctx)
        } else {
            let addr = decode_numeric_address(dst_raw, ctx.common_event)?;
            Ok(self.read_number(addr, ctx)?.to_string())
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
            self.databases.write_cell_unchecked_bank(db_addr, target_val)
        } else if let Ok(str_addr) = decode_string_address(dst_raw, ctx.common_event) {
            self.write_string(str_addr, value)
        } else {
            let addr = decode_numeric_address(dst_raw, ctx.common_event)?;
            let parsed = WolfInteger::parse_native_integer(&value)?;
            self.write_number(addr, parsed, ctx)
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
    if bytes.len() >= 4 && bytes[0] == b'\\' && (b'1'..=b'9').contains(&bytes[2]) && bytes[3] == b'['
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
    let digits_len = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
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
        .ok_or(WorldError::Arithmetic(ArithmeticError::CommonAddressOverflow))?;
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
    names.position(|candidate| candidate == target).ok_or_else(|| {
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
) -> Result<DatabaseValue, WorldError> {
    match (old, rhs) {
        (DatabaseValue::Number(a), DatabaseValue::Number(b)) => {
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
        _ => Err(WorldError::DatabaseTypeMismatch(addr)),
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
    let lower = normalized.to_ascii_lowercase();
    if lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.ends_with(".dat")
        || lower.ends_with(".project")
    {
        return Err(WorldError::ProtectedPath(normalized.to_owned()));
    }
    Ok(())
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
            vec![0, 0, 0, 0x1000 | 0x200 | 0x10000 | 0x20000 | 0x40000, 2_000_001],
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
        assert_eq!(world.databases.row_count(DatabaseKind::Mutable, 0).unwrap(), 2);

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
            .execute_string_command(&raw_cmd(122, vec![3_000_000, 0x000], vec!["alpha\nbeta"]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(0), "alpha\nbeta");
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_000, 0x100], vec!["\ngamma"]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(0), "alpha\nbeta\ngamma");

        // Consume first line from S[0] -> S[1]
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_001, 0x301, 3_000_000], vec![]), ctx, None)
            .unwrap();
        assert_eq!(world.globals.string(1), "alpha");
        assert_eq!(world.globals.string(0), "beta\ngamma");

        // Consume first UTF-8 char (multi-byte Japanese)
        world.globals.set_string(2, "あいう".into()).unwrap();
        world
            .execute_string_command(&raw_cmd(122, vec![3_000_003, 0x401, 3_000_002], vec![]), ctx, None)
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
            .execute_string_command(&raw_cmd(122, vec![2_000_010, 0x000], vec!["  -42px"]), ctx, None)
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
                &raw_cmd(122, vec![3_000_008, 0x40200], vec!["<<UNKNOWN>>Save/note.txt"]),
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
        world.write_number(VarAddress::System(100), -10, ctx).unwrap();
        assert_eq!(world.systems.number(100), 0);
        world.write_number(VarAddress::System(138), 1, ctx).unwrap();
        world.write_number(VarAddress::System(138), 9, ctx).unwrap();
        assert_eq!(world.systems.number(138), 1);

        // Collision swap in Sys[52..=54]
        world.systems.set_number(52, 10);
        world.systems.set_number(53, 20);
        world.write_number(VarAddress::System(52), 20, ctx).unwrap();
        assert_eq!(world.systems.number(52), 20);
        assert_eq!(world.systems.number(53), 10);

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
        assert!(world
            .execute_import_database_251(
                &raw_cmd(251, vec![0, 0, 0, 0x200, 1], vec!["Data/Other texts_EN.csv"]),
                ctx,
                Some(&mut assets),
            )
            .unwrap());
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
        assert!(world
            .execute_import_database_251(
                &raw_cmd(251, vec![0, 1, 0, 0x200, 1], vec!["Data/Other texts_JP.csv"]),
                ctx,
                Some(&mut assets),
            )
            .unwrap());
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
        assert!(world
            .execute_database_csv_251(
                &raw_cmd(251, vec![0, 0, 0, 0x1200, 2], vec!["Save/UDB0.csv"]),
                ctx,
                Some(&mut assets),
                Some(&mut csv_store),
            )
            .unwrap());
        // Overwrite row 0 in memory via 250, then re-import from SaveStore and confirm restoration
        world
            .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x200, 1], vec![]), ctx)
            .unwrap();
        assert!(world
            .execute_database_csv_251(
                &raw_cmd(251, vec![0, 0, 0, 0x200, 2], vec!["Save/UDB0.csv"]),
                ctx,
                Some(&mut assets),
                Some(&mut csv_store),
            )
            .unwrap());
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
        assert!(!world
            .execute_import_database_251(
                &raw_cmd(251, vec![0, 0, 0, 0x200, 1], vec!["Data/Absent.csv"]),
                ctx,
                Some(&mut assets),
            )
            .unwrap());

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
        world.actor_props.insert(-2, [5, 7, 160, 224, 0, 8, 1, 2, 0]);
        world
            .actor_graphics
            .insert(-2, "CharaChip/hero.png".into());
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
            .execute_string_command(&raw_cmd(122, vec![3_000_002, 0x1003, 16], vec![]), ctx, None)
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
            .execute_database_command(
                &raw_cmd(250, vec![0, 0, 1, 0x0001, 2_000_009], vec![]),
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
            world.databases.row_name(DatabaseKind::Mutable, 0, 10).unwrap(),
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
            .write_number(VarAddress::Common { common_id: 146, slot: 11 }, 19, ctx)
            .unwrap();
        world
            .write_number(VarAddress::Common { common_id: 146, slot: 10 }, 45, ctx)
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
        assert!(world
            .execute_import_database_251(
                &raw_cmd(251, vec![0, 0, 0, 0x200, 2], vec!["Data/Lang_CHS.csv"]),
                ctx,
                Some(&mut assets),
            )
            .unwrap());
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
        assert_eq!(world.databases.row_name(DatabaseKind::User, 0, 0).unwrap(), "Potion");
        assert_eq!(world.databases.row_name(DatabaseKind::User, 0, 1).unwrap(), "RenamedRow");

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
        assert_eq!(out_write.warning.as_ref().map(|(c, _)| *c), Some("DB_250_OOB_WRITE"));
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
        let mk_type = |tag: u32, extra: Option<&str>, fields: Vec<u32>, rows: Vec<(Vec<i32>, Vec<&str>)>| {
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
        let sys_db = mk_db(vec![mk_type(0, None, vec![1000], vec![(vec![1], vec![]), (vec![2], vec![])])]);
        let sys_proj = DatabaseProject {
            types: vec![mk_proj("MapList", vec!["Title", "Forest"])],
        };

        // User DB:
        // - Type 0 ("Keys", tag=1 first-string field, with `\v[5]` var expansion in row 1)
        // - Type 1 ("Skills", tag=1 first-string field)
        // - Type 2 ("MapEn", tag=10000 -> System[0])
        // - Type 3 ("CopyOfMapEn", tag=2 -> prev non-2 type = User[2] -> System[0])
        let user_db = mk_db(vec![
            mk_type(1, None, vec![2000, 1000], vec![(vec![144], vec!["決定"]), (vec![145], vec!["Key\\v[5]"])]),
            mk_type(1, None, vec![2000], vec![(vec![], vec!["Shrink"]), (vec![], vec!["Grow"])]),
            mk_type(10_000, None, vec![2000], vec![(vec![], vec!["en0"]), (vec![], vec!["en1"])]),
            mk_type(2, None, vec![1000], vec![(vec![10], vec![]), (vec![20], vec![])]),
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
            mk_type(20_000, None, vec![1000], vec![(vec![144], vec![]), (vec![145], vec![]), (vec![146], vec![])]),
            mk_type(2, None, vec![1000], vec![(vec![144], vec![]), (vec![145], vec![])]),
            mk_type(120_000, Some("Skills"), vec![1000], vec![(vec![1], vec![]), (vec![0], vec![])]),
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
        assert_eq!(world.databases.row_name(DatabaseKind::Mutable, 0, 0).unwrap(), "決定");
        assert_eq!(world.databases.row_name(DatabaseKind::Mutable, 0, 2).unwrap(), "");
        // 2. Chained `tag=2` -> `tag=20000` -> `tag=1`
        assert_eq!(world.databases.row_name(DatabaseKind::Mutable, 1, 0).unwrap(), "決定");
        // 3. By-name cross-bank ref (`tag=120000`, `extra="Skills"`)
        assert_eq!(world.databases.row_name(DatabaseKind::Mutable, 2, 1).unwrap(), "Grow");
        // 4. System cross-bank (`tag=10000`) + `tag=2` chain (`UDB[3] -> UDB[2] -> SDB[0]`)
        assert_eq!(world.databases.row_name(DatabaseKind::User, 3, 1).unwrap(), "Forest");
        // 5. `resolve_row_name` + `\cdb[KeyCfg:決定:0]` work across cross-bank row names!
        assert_eq!(world.databases.resolve_row_name(DatabaseKind::Mutable, 0, "決定").unwrap(), 0);
        assert_eq!(world.databases.resolve_row_name(DatabaseKind::Mutable, 2, "Grow").unwrap(), 1);
        assert_eq!(world.expand_text(r"\cdb[KeyCfg:決定:0]", ctx).unwrap(), "144");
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
        world.databases.load(DatabaseKind::Mutable, &cdb, None).unwrap();
        world.globals.set_number(0, 777);
        world
            .globals
            .set_string(5, r"Raw\v[0]".to_owned())
            .unwrap();
        let ctx = VarContext {
            common_event: Some(219),
            ..VarContext::default()
        };

        // 1. CE#219 bubble-sort probe: cself[19] points to INT CDB[0][0][0] -> "<<ERROR>>"
        world.commons.set_number(219 * 100 + 19, 1_100_000_000);
        world
            .execute_string_command(&raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]), ctx, None)
            .unwrap();
        assert_eq!(world.commons.string(219 * 100 + 9), "<<ERROR>>");

        // 2. cself[19] points to STR CDB[0][0][1] -> exact unexpanded string "\v[0]Sword"
        world.commons.set_number(219 * 100 + 19, 1_100_000_001);
        world
            .execute_string_command(&raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]), ctx, None)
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
            .execute_string_command(&raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]), ctx, None)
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
            .execute_string_command(&raw_cmd(122, vec![3_000_002, 2, 3_000_005], vec![]), ctx, None)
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
            world.expand_text(r"\s[1] | \s[2]", VarContext::default()).unwrap(),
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
        world.databases.load(DatabaseKind::User, &udb, None).unwrap();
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
}
