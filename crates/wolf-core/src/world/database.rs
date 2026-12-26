use super::database_table::{DatabaseTable, FieldDescriptor};
use super::{DatabaseValue, WorldError};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use wolf_data::{Database, DatabaseProject};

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

/// Read-only native WOLF Section 7 (`CDataBase`) table projection for bidirectional `.sav` export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeCdbTableExport {
    pub tag: u32,
    pub fields: Vec<u32>,
    pub rows: Vec<(Vec<i32>, Vec<String>)>,
}

/// Collection of WOLF's three runtime database banks (`User`, `Mutable`/Changeable, `System`).
#[derive(Debug, Default, Clone)]
pub struct DatabaseBank {
    pub(super) tables: BTreeMap<DatabaseKind, Vec<DatabaseTable>>,
    /// `(kind, type_id)` tables in `System` / `User` banks modified after `load()`.
    pub(super) dirty_static_tables: BTreeSet<(DatabaseKind, usize)>,
    /// Sparse modified `System` / `User` tables carried by a save snapshot prior to hydration.
    pub(super) static_overlays: BTreeMap<(DatabaseKind, usize), DatabaseTable>,
    /// Shared immutable boot snapshot of `System` + `User` banks (never serialized).
    pub(super) boot_static: Option<Arc<BTreeMap<DatabaseKind, Vec<DatabaseTable>>>>,
    /// Derived O(1) first-match type-name index per bank (non-serialized).
    type_name_indexes: BTreeMap<DatabaseKind, HashMap<String, usize>>,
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
        let mut bank = Self {
            tables,
            dirty_static_tables,
            static_overlays,
            boot_static: None,
            type_name_indexes: BTreeMap::new(),
        };
        bank.rebuild_all_type_name_indexes();
        Ok(bank)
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
        self.rebuild_type_name_index(kind);
        Ok(())
    }

    fn rebuild_type_name_index(&mut self, kind: DatabaseKind) {
        let index = self.tables_in_bank(kind).ok().map(build_type_name_map);
        match index {
            Some(map) => {
                self.type_name_indexes.insert(kind, map);
            }
            None => {
                self.type_name_indexes.remove(&kind);
            }
        }
    }

    fn rebuild_all_type_name_indexes(&mut self) {
        for kind in [
            DatabaseKind::System,
            DatabaseKind::User,
            DatabaseKind::Mutable,
        ] {
            self.rebuild_type_name_index(kind);
        }
    }

    /// Captures the currently loaded `System`, `User`, and `Mutable` (`CDataBase`) banks as the
    /// immutable clean boot baseline and resets dirty tracking so unmodified static tables are
    /// omitted from saves while native `.sav` imports still have access to clean `.project`
    /// metadata and initial rows for `Mutable`.
    pub fn freeze_boot_static_baseline(&mut self) {
        let mut static_banks = BTreeMap::new();
        for kind in [
            DatabaseKind::System,
            DatabaseKind::User,
            DatabaseKind::Mutable,
        ] {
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
        let mut bank = Self {
            tables: BTreeMap::new(),
            dirty_static_tables: BTreeSet::new(),
            static_overlays: BTreeMap::new(),
            boot_static: self.boot_static.as_ref().map(Arc::clone),
            type_name_indexes: BTreeMap::new(),
        };
        bank.rebuild_all_type_name_indexes();
        bank
    }

    /// Attaches the shared immutable boot `System`/`User` baseline from `source` (`O(1)` when
    /// `source` has frozen boot banks) so sparse snapshot reads (`221`) and patches (`222`)
    /// resolve unmodified static cells without re-hydrating the entire database.
    pub fn attach_boot_static_from(&mut self, source: &Self) {
        if let Some(boot) = &source.boot_static {
            self.boot_static = Some(Arc::clone(boot));
            self.rebuild_all_type_name_indexes();
            return;
        }
        let mut fallback = BTreeMap::new();
        for kind in [
            DatabaseKind::System,
            DatabaseKind::User,
            DatabaseKind::Mutable,
        ] {
            if let Some(list) = source.tables.get(&kind) {
                fallback.insert(kind, list.clone());
            }
        }
        if !fallback.is_empty() {
            self.boot_static = Some(Arc::new(fallback));
            self.rebuild_all_type_name_indexes();
        }
    }

    /// Initializes this bank's `Mutable` (`CDataBase`) tables from `source`'s clean boot
    /// `initial_rows` so auto-created `222` save files and empty-CDB native saves support
    /// mutable DB writes without copying live runtime edits.
    pub fn init_default_mutable_from(&mut self, source: &Self) {
        let src_tables = source.tables.get(&DatabaseKind::Mutable).or_else(|| {
            source
                .boot_static
                .as_ref()
                .and_then(|b| b.get(&DatabaseKind::Mutable))
        });
        if let Some(src_tables) = src_tables {
            let fresh: Vec<DatabaseTable> = src_tables
                .iter()
                .map(|t| {
                    let mut cloned = t.clone();
                    cloned.rows = cloned.initial_rows.clone();
                    cloned.rebuild_row_indexes();
                    cloned
                })
                .collect();
            self.tables.insert(DatabaseKind::Mutable, fresh);
            self.rebuild_type_name_index(DatabaseKind::Mutable);
        }
    }

    /// Loads `Mutable` (`CDataBase`) rows decoded from a native WOLF `.sav` Section 7 payload
    /// while preserving `.project` type/field/row metadata from `template` where indices align.
    pub fn load_mutable_overlay_from_native_sav(
        &mut self,
        db: &Database,
        template: &Self,
    ) -> Result<(), WorldError> {
        let template_tables = template.tables.get(&DatabaseKind::Mutable).or_else(|| {
            template
                .boot_static
                .as_ref()
                .and_then(|b| b.get(&DatabaseKind::Mutable))
        });
        let mut out = Vec::with_capacity(db.types.len());
        for (idx, ty) in db.types.iter().enumerate() {
            let mut table = DatabaseTable::from_data(ty, None);
            if let Some(tpl) = template_tables.and_then(|list| list.get(idx)) {
                table.name.clone_from(&tpl.name);
                table.has_project = tpl.has_project;
                table.field_names.clone_from(&tpl.field_names);
                table.field_defaults.clone_from(&tpl.field_defaults);
                table.row_names.clone_from(&tpl.row_names);
                table.initial_rows.clone_from(&tpl.initial_rows);
                table.rebuild_all_name_indexes();
            }
            out.push(table);
        }
        self.tables.insert(DatabaseKind::Mutable, out);
        self.dirty_static_tables
            .retain(|(k, _)| *k != DatabaseKind::Mutable);
        self.static_overlays
            .retain(|(k, _), _| *k != DatabaseKind::Mutable);
        self.rebuild_type_name_index(DatabaseKind::Mutable);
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
        let mut snapshot = Self {
            tables,
            dirty_static_tables,
            static_overlays,
            boot_static: None,
            type_name_indexes: BTreeMap::new(),
        };
        snapshot.rebuild_all_type_name_indexes();
        snapshot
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
        self.rebuild_all_type_name_indexes();
    }

    /// Returns `true` if `(kind, type_id)` is currently marked dirty for snapshot persistence.
    pub fn is_static_table_dirty(&self, kind: DatabaseKind, type_id: usize) -> bool {
        self.dirty_static_tables.contains(&(kind, type_id))
    }

    /// Read-only export of all `Mutable` (`CDataBase`) tables in native WOLF Section 7 layout
    /// (`tag`, `fields` codes `1000+i`/`2000+i`/`0`, and padded integer/string rows).
    pub(crate) fn export_mutable_native_tables(&self) -> Vec<NativeCdbTableExport> {
        let Some(tables) = self.tables.get(&DatabaseKind::Mutable) else {
            return Vec::new();
        };
        tables
            .iter()
            .map(|t| {
                let fields: Vec<u32> = t
                    .fields
                    .iter()
                    .map(|f| match *f {
                        FieldDescriptor::Integer(slot) => 1000u32.saturating_add(slot as u32),
                        FieldDescriptor::String(slot) => 2000u32.saturating_add(slot as u32),
                        FieldDescriptor::Unused => 0,
                    })
                    .collect();
                let n_int = fields
                    .iter()
                    .filter(|&&c| (1000..2000).contains(&c))
                    .count();
                let n_str = fields
                    .iter()
                    .filter(|&&c| (2000..3000).contains(&c))
                    .count();
                let rows = t
                    .rows
                    .iter()
                    .map(|r| {
                        let mut ints = Vec::with_capacity(n_int);
                        for i in 0..n_int {
                            ints.push(r.integers.get(i).copied().unwrap_or(0));
                        }
                        let mut strs = Vec::with_capacity(n_str);
                        for i in 0..n_str {
                            strs.push(r.strings.get(i).cloned().unwrap_or_default());
                        }
                        (ints, strs)
                    })
                    .collect();
                NativeCdbTableExport {
                    tag: t.tag,
                    fields,
                    rows,
                }
            })
            .collect()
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

    pub(super) fn table(
        &self,
        kind: DatabaseKind,
        type_id: usize,
    ) -> Result<&DatabaseTable, WorldError> {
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

    pub(super) fn table_mut(
        &mut self,
        kind: DatabaseKind,
        type_id: usize,
    ) -> Result<&mut DatabaseTable, WorldError> {
        if kind != DatabaseKind::Mutable {
            match self.static_overlays.entry((kind, type_id)) {
                Entry::Occupied(entry) => return Ok(entry.into_mut()),
                Entry::Vacant(vacant) => {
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
                        return Ok(vacant.insert(cloned));
                    }
                    return Err(WorldError::MissingBank(kind));
                }
            }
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

    pub(super) fn tables_in_bank(
        &self,
        kind: DatabaseKind,
    ) -> Result<&[DatabaseTable], WorldError> {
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

    /// Looks up the first matching type index by `.project` type name in O(1) (preserving native
    /// first-match exact `strcmp` semantics).
    pub fn resolve_type_name(&self, kind: DatabaseKind, name: &str) -> Result<usize, WorldError> {
        let index = self
            .type_name_indexes
            .get(&kind)
            .ok_or(WorldError::MissingBank(kind))?;
        index.get(name).copied().ok_or_else(|| {
            WorldError::DatabaseNameLookup(format!("database name not found: {name:?}"))
        })
    }

    /// Looks up the first matching row index by dynamic row name (`947C80`: manual `.project`
    /// names, first-string-field names, `tag == 2` inherited names, or cross-bank references),
    /// using O(1) indexed lookups for manual (`tag == 0`/`100_000`) and first-string (`tag == 1`)
    /// tables.
    pub fn resolve_row_name(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        name: &str,
    ) -> Result<usize, WorldError> {
        let table = self.table(kind, type_id)?;
        if matches!(table.tag, 0 | 100_000) {
            if !table.row_names.is_empty()
                && let Some(idx) = table.lookup_project_row_name(name)
            {
                return Ok(idx);
            }
            if !table.has_project && table.first_str_slot.is_some() {
                return table.lookup_first_str_row_name(name).ok_or_else(|| {
                    WorldError::DatabaseNameLookup(format!("database name not found: {name:?}"))
                });
            }
            return Err(WorldError::DatabaseNameLookup(format!(
                "row name {name:?} not found in {kind:?} type {type_id}"
            )));
        }
        if table.tag == 1 {
            if table.first_str_slot.is_some() {
                if let Some(idx) = table.lookup_first_str_row_name(name) {
                    return Ok(idx);
                }
            } else if !table.rows.is_empty() && name.is_empty() {
                return Ok(0);
            }
            if !table.row_names.is_empty()
                && let Some(idx) = table.lookup_project_row_name(name)
            {
                return Ok(idx);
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
            && let Some(idx) = table.lookup_project_row_name(name)
        {
            return Ok(idx);
        }
        Err(WorldError::DatabaseNameLookup(format!(
            "row name {name:?} not found in {kind:?} type {type_id}"
        )))
    }

    /// Looks up the first matching field index by `.project` field name in O(1).
    pub fn resolve_field_name(
        &self,
        kind: DatabaseKind,
        type_id: usize,
        name: &str,
    ) -> Result<usize, WorldError> {
        let table = self.table(kind, type_id)?;
        table.lookup_field_name(name).ok_or_else(|| {
            WorldError::DatabaseNameLookup(format!("database name not found: {name:?}"))
        })
    }
}

fn build_type_name_map(tables: &[DatabaseTable]) -> HashMap<String, usize> {
    let mut map = HashMap::with_capacity(tables.len());
    for (idx, table) in tables.iter().enumerate() {
        map.entry(table.name.clone()).or_insert(idx);
    }
    map
}
