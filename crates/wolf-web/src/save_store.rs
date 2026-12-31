//! Retrom `GAME_SAVE` uncompressed virtual `Save/` store with revision tracking,
//! safe path normalization, progress detection, and acknowledge semantics.
//!
//! Snapshots exported here are uncompressed canonical JSON (`wolf-save-files` v1)
//! containing sorted lowercase safe paths and canonical RFC 4648 base64 payloads;
//! Retrom's runtime (`retrom-runtime`) wraps the single gzip envelope externally.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use wolf_core::host::{HostError, SaveStore};

use crate::error::WebHostError;

/// Snapshot format identifier for `wolf-web` `GAME_SAVE` exports.
pub const WOLF_SAVE_FORMAT: &str = "wolf-save-files";
/// Current snapshot schema version.
pub const WOLF_SAVE_VERSION: u32 = 1;
/// 8-byte ASCII magic header written by `wolf-core` for full engine save snapshots.
pub const WOLF_ENGINE_SNAPSHOT_MAGIC: &[u8; 8] = b"WLFWEB01";
/// Minimum byte length of a valid `WLFWEB01` engine system snapshot (matching `retrom-runtime`).
pub const MIN_SYSTEM_SNAPSHOT_BYTES: usize = 64;
/// Maximum number of virtual save files permitted per session.
pub const MAX_SAVE_FILES: usize = 10_000;
/// Maximum total decoded save payload bytes (`64 MiB`).
pub const MAX_DECODED_SAVE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum serialized uncompressed snapshot JSON size (`128 MiB`).
pub const MAX_SNAPSHOT_JSON_BYTES: usize = 128 * 1024 * 1024;

/// Single file entry inside an uncompressed [`SaveSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveFileEntry {
    /// Sorted lowercase safe relative path (e.g. `save/savedata01.sav`).
    pub path: String,
    /// Canonical RFC 4648 standard base64-encoded bytes.
    pub data: String,
}

/// Uncompressed Retrom `GAME_SAVE` snapshot payload (`wolf-save-files` v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveSnapshot {
    pub format: String,
    pub version: u32,
    pub scope: String,
    pub files: Vec<SaveFileEntry>,
}

/// Live save persistence status reported to Retrom's host session (`session.status()`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveStatus {
    /// `true` once at least one gameplay save slot exists (settings files alone stay `false`).
    pub progress: bool,
    /// Monotonic decimal revision string incremented on each effective content change.
    pub revision: String,
    /// `true` when `revision` has not yet been acknowledged as persisted by the host.
    pub changed: bool,
}

/// Result returned by [`WebSaveStore::export`] for Retrom `GAME_SAVE` checkpointing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveExport {
    pub snapshot: SaveSnapshot,
    pub revision: String,
    pub screenshot_unchanged: bool,
}

/// Validate and canonicalize a virtual `Save/` relative path.
///
/// Enforces lowercase ASCII/UTF-8 relative paths with `/` separators, rejecting
/// absolute paths, traversal (`..` / `.`), drive letters (`:`), backslashes,
/// control bytes, and protected `BasicData/*.dat` / `.project` game files.
pub fn normalize_save_path(raw: &str) -> Result<String, WebHostError> {
    if raw.is_empty() || raw.len() > 4096 {
        return Err(WebHostError::InvalidPath(
            "save path must be 1..=4096 bytes".into(),
        ));
    }
    if raw
        .bytes()
        .any(|b| b < 0x20 || b == 0x7F || b == b'\\' || b == b':')
    {
        return Err(WebHostError::InvalidPath(format!(
            "save path contains forbidden characters: {raw:?}"
        )));
    }
    if raw.starts_with('/') || raw.ends_with('/') {
        return Err(WebHostError::InvalidPath(format!(
            "save path must be relative without leading/trailing slash: {raw:?}"
        )));
    }
    let lower = raw.to_lowercase();
    for segment in lower.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(WebHostError::InvalidPath(format!(
                "save path contains invalid segment: {raw:?}"
            )));
        }
    }
    // Single authoritative write-protection check from `wolf-core` (#100): blocks `BasicData/*.dat`
    // (including dotfile `BasicData/.dat` bypass) and `*.project` (including `.project`).
    if wolf_core::host::is_protected_write_path(&lower) {
        return Err(WebHostError::InvalidPath(format!(
            "save path targets protected game data: {raw:?}"
        )));
    }
    Ok(lower)
}

fn has_ascii_extension(path: &str, expected: &str) -> bool {
    path.len() > expected.len()
        && path.as_bytes()[path.len() - expected.len() - 1] == b'.'
        && path[path.len() - expected.len()..].eq_ignore_ascii_case(expected)
}

/// Canonical virtual path for a WOLF numbered save slot (`1 -> "save/savedata01.sav"`).
pub fn slot_save_path(slot: u32) -> String {
    wolf_core::host::slot_save_path(slot)
}

/// Extract a WOLF slot index ONLY from exact top-level `save/savedata<N>.sav` (#98).
pub fn parse_slot_number(normalized_path: &str) -> Option<u32> {
    wolf_core::host::parse_slot_number(normalized_path)
}

/// Determine whether a normalized virtual save file represents gameplay progress
/// (as opposed to global settings/config files such as `CommonData.sav` or `Game.ini`,
/// or `op=222` variable-patch-only synthetic shells).
pub fn is_progress_save(normalized_path: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if is_variable_patch_only_wolf_snapshot(bytes) {
        return false;
    }
    let base = normalized_path
        .rsplit('/')
        .next()
        .unwrap_or(normalized_path);
    if is_settings_basename(base) {
        return false;
    }
    // WOLF slot 0 resolves to `Save/SaveData` (exact basename `savedata`).
    if base == "savedata" {
        return true;
    }
    // Any non-settings `*.sav` / `*.save` file (numbered `SaveData01.sav` or custom string-named
    // `220 [0, S[x]]`, e.g. `Save/quick.save` / `Save/QuickSave.save`).
    if has_ascii_extension(base, "sav") || has_ascii_extension(base, "save") {
        return true;
    }
    // Accept numbered `save<N>.dat`, `savedata<N>.dat`, `qsave*.dat`, `quick*.dat`, `auto*.dat`.
    if let Some(stem) = base.strip_suffix(".dat") {
        let is_numbered_save = stem
            .strip_prefix("savedata")
            .or_else(|| stem.strip_prefix("save"))
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
        if is_numbered_save
            || stem.starts_with("qsave")
            || stem.starts_with("quick")
            || stem.starts_with("auto")
        {
            return true;
        }
    }
    false
}

/// Returns `true` for system-snapshot basenames that some WOLF games use to store
/// arcade/meta gameplay progress via full `WLFWEB01` engine snapshots (`220`/`222`).
fn is_system_snapshot_basename(base: &str) -> bool {
    matches!(
        base,
        "system.sav" | "systemdata.sav" | "commondata.sav" | "common.sav"
    )
}

/// Returns `true` when `bytes` is a `WLFWEB01` snapshot (either compressed `WLFWEB01\x01` or
/// legacy raw JSON `WLFWEB01{`) synthesized solely for `op=222` variable patching
/// (`header.variable_patch_only == true`, or legacy pre-Wave-12 shells with
/// `header.tick_count == 0 && scene == null`).
fn is_variable_patch_only_wolf_snapshot(bytes: &[u8]) -> bool {
    wolf_core::save::inspect_variable_patch_only(bytes).unwrap_or(false)
}

/// Returns `true` when `normalized_path` is a system-snapshot file carrying a real
/// full-engine `WLFWEB01` snapshot (`>= 64` bytes, written by `op=220`), supporting both
/// compressed `WLFWEB01\x01` and legacy uncompressed `WLFWEB01{` envelopes.
///
/// Synthetic `op=222` variable-patch shells (marked `header.variable_patch_only == true`, or
/// legacy pre-Wave-12 shells with `header.tick_count == 0 && scene == null`) return `false`
/// so games that patch `Save/System.sav` via `op=222` without ever performing a gameplay save
/// never trigger spurious Retrom `GAME_SAVE` snapshots or screenshots.
pub fn is_wolf_system_snapshot(normalized_path: &str, bytes: &[u8]) -> bool {
    let base = normalized_path
        .rsplit('/')
        .next()
        .unwrap_or(normalized_path);
    if !is_system_snapshot_basename(base)
        || bytes.len() < MIN_SYSTEM_SNAPSHOT_BYTES
        || !bytes.starts_with(WOLF_ENGINE_SNAPSHOT_MAGIC)
    {
        return false;
    }
    let payload = &bytes[WOLF_ENGINE_SNAPSHOT_MAGIC.len()..];
    match wolf_core::save::inspect_variable_patch_only(bytes) {
        Some(true) => false,
        Some(false) => true,
        None => !matches!(payload.first().copied(), Some(b'{' | 0x01)),
    }
}

fn is_settings_basename(base: &str) -> bool {
    matches!(
        base,
        "common.sav"
            | "common.save"
            | "commondata.sav"
            | "commondata.save"
            | "game.ini"
            | "config.ini"
            | "config.dat"
            | "config.sav"
            | "config.save"
            | "system.dat"
            | "system.sav"
            | "system.save"
            | "systemdata.sav"
            | "systemdata.save"
            | "sys.dat"
            | "sys.sav"
            | "sys.save"
            | "settings.dat"
            | "settings.sav"
            | "settings.save"
            | "options.dat"
            | "options.sav"
            | "options.save"
            | "global.sav"
            | "global.save"
            | "ver.sav"
            | "ver.save"
            | "version.sav"
            | "version.save"
            | "savedata99.sav"
    ) || ((base.starts_with("option") || base.starts_with("opption"))
        && (has_ascii_extension(base, "sav")
            || has_ascii_extension(base, "save")
            || has_ascii_extension(base, "dat")))
}

/// In-memory virtual `Save/` store implementing [`SaveStore`] and Retrom's `GAME_SAVE`
/// revision / acknowledge / uncompressed snapshot export-import contract.
#[derive(Debug, Clone)]
pub struct WebSaveStore {
    scope: String,
    files: BTreeMap<String, Vec<u8>>,
    /// Normalized paths written passively during `boot_baseline_phase` (before user interaction).
    /// Entries stay non-progress until mutated after active user interaction.
    boot_baseline_files: BTreeSet<String>,
    /// Normalized paths of `WLFWEB01` system snapshots promoted to gameplay progress
    /// (either restored from a prior snapshot or mutated after their initial boot baseline).
    promoted_system_snapshots: BTreeSet<String>,
    /// While `true`, any writes stay passive boot baselines (`progress == false`)
    /// until the host records user input via [`Self::note_user_interaction`].
    boot_baseline_phase: bool,
    total_bytes: usize,
    revision: u64,
    acknowledged: u64,
    slot_revision: u64,
    acknowledged_slot_revision: Option<u64>,
    exported_slot_revisions: VecDeque<(String, u64)>,
}

impl WebSaveStore {
    /// Create a fresh empty save store bound to Retrom's content `scope`.
    pub fn new(scope: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            files: BTreeMap::new(),
            boot_baseline_files: BTreeSet::new(),
            promoted_system_snapshots: BTreeSet::new(),
            boot_baseline_phase: false,
            total_bytes: 0,
            revision: 0,
            acknowledged: 0,
            slot_revision: 0,
            acknowledged_slot_revision: None,
            exported_slot_revisions: VecDeque::new(),
        }
    }

    /// Restore a [`WebSaveStore`] from an uncompressed [`SaveSnapshot`] validated against `scope`.
    pub fn from_snapshot(
        scope: impl Into<String>,
        snapshot: &SaveSnapshot,
    ) -> Result<Self, WebHostError> {
        let scope = scope.into();
        if snapshot.format != WOLF_SAVE_FORMAT || snapshot.version != WOLF_SAVE_VERSION {
            return Err(WebHostError::InvalidSaveSnapshot(format!(
                "unsupported format/version: {} v{}",
                snapshot.format, snapshot.version
            )));
        }
        if snapshot.scope != scope {
            return Err(WebHostError::InvalidSaveSnapshot(format!(
                "snapshot scope '{}' does not match session scope '{scope}'",
                snapshot.scope
            )));
        }
        if snapshot.files.len() > MAX_SAVE_FILES {
            return Err(WebHostError::SaveLimitExceeded {
                actual: snapshot.files.len(),
                limit: MAX_SAVE_FILES,
            });
        }

        let mut files = BTreeMap::new();
        let mut promoted_system_snapshots = BTreeSet::new();
        let mut total_bytes = 0usize;
        for entry in &snapshot.files {
            let path = normalize_save_path(&entry.path)?;
            if files.contains_key(&path) {
                return Err(WebHostError::InvalidSaveSnapshot(format!(
                    "duplicate save file path: {path}"
                )));
            }
            let decoded = base64_decode_canonical(&entry.data)?;
            total_bytes =
                total_bytes
                    .checked_add(decoded.len())
                    .ok_or(WebHostError::SaveLimitExceeded {
                        actual: usize::MAX,
                        limit: MAX_DECODED_SAVE_BYTES,
                    })?;
            if total_bytes > MAX_DECODED_SAVE_BYTES {
                return Err(WebHostError::SaveLimitExceeded {
                    actual: total_bytes,
                    limit: MAX_DECODED_SAVE_BYTES,
                });
            }
            if is_wolf_system_snapshot(&path, &decoded) {
                promoted_system_snapshots.insert(path.clone());
            }
            files.insert(path, decoded);
        }

        Ok(Self {
            scope,
            files,
            boot_baseline_files: BTreeSet::new(),
            promoted_system_snapshots,
            boot_baseline_phase: false,
            total_bytes,
            revision: 0,
            acknowledged: 0,
            slot_revision: 0,
            acknowledged_slot_revision: Some(0),
            exported_slot_revisions: VecDeque::new(),
        })
    }

    /// Parse and restore from an uncompressed JSON snapshot string.
    pub fn from_snapshot_json(scope: impl Into<String>, json: &str) -> Result<Self, WebHostError> {
        if json.len() > MAX_SNAPSHOT_JSON_BYTES {
            return Err(WebHostError::SaveLimitExceeded {
                actual: json.len(),
                limit: MAX_SNAPSHOT_JSON_BYTES,
            });
        }
        let snapshot: SaveSnapshot = serde_json::from_str(json)
            .map_err(|err| WebHostError::InvalidSaveSnapshot(err.to_string()))?;
        Self::from_snapshot(scope, &snapshot)
    }

    /// Content scope identity bound to this store.
    #[inline]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Number of stored virtual save files.
    #[inline]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Total decoded bytes held in the virtual `Save/` tree.
    #[inline]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Read a virtual file by relative path (normalized case-insensitively).
    pub fn read_file(&self, path: &str) -> Result<Option<&[u8]>, WebHostError> {
        let key = normalize_save_path(path)?;
        Ok(self.files.get(&key).map(Vec::as_slice))
    }

    /// Control whether passive boot writes are recorded as non-progress baselines
    /// (before any user interaction).
    pub fn set_boot_baseline_phase(&mut self, active: bool) {
        self.boot_baseline_phase = active;
    }

    /// Record user input (key/pointer/gamepad/text), ending passive boot baseline mode so
    /// subsequent player saves and mutated `WLFWEB01` system snapshots promote to gameplay progress.
    pub fn note_user_interaction(&mut self) {
        self.boot_baseline_phase = false;
    }

    /// Write a virtual file atomically with budget rollback and no-op deduplication.
    ///
    /// Returns `true` if contents changed and `revision` was incremented.
    pub fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<bool, WebHostError> {
        let key = normalize_save_path(path)?;
        if let Some(existing) = self.files.get(&key)
            && existing.as_slice() == bytes
        {
            return Ok(false);
        }

        let existed = self.files.contains_key(&key);
        let prev_len = self.files.get(&key).map_or(0, Vec::len);
        let prev_progress = self.is_entry_progress(&key);
        let new_file_count = if existed {
            self.files.len()
        } else {
            self.files.len() + 1
        };
        if new_file_count > MAX_SAVE_FILES {
            return Err(WebHostError::SaveLimitExceeded {
                actual: new_file_count,
                limit: MAX_SAVE_FILES,
            });
        }
        let next_total = self
            .total_bytes
            .saturating_sub(prev_len)
            .checked_add(bytes.len())
            .ok_or(WebHostError::SaveLimitExceeded {
                actual: usize::MAX,
                limit: MAX_DECODED_SAVE_BYTES,
            })?;
        if next_total > MAX_DECODED_SAVE_BYTES {
            return Err(WebHostError::SaveLimitExceeded {
                actual: next_total,
                limit: MAX_DECODED_SAVE_BYTES,
            });
        }

        // Any file written during passive boot (before user interaction) is recorded as a
        // non-progress boot baseline so opening a game never triggers spurious cloud saves.
        // Once user interaction ends `boot_baseline_phase`, subsequent content-changing writes
        // clear the boot-baseline mark; `WLFWEB01` system snapshots promote after mutation.
        if self.boot_baseline_phase {
            self.boot_baseline_files.insert(key.clone());
            self.promoted_system_snapshots.remove(&key);
        } else {
            self.boot_baseline_files.remove(&key);
            if is_wolf_system_snapshot(&key, bytes) {
                if existed {
                    self.promoted_system_snapshots.insert(key.clone());
                }
            } else {
                self.promoted_system_snapshots.remove(&key);
            }
        }

        self.files.insert(key.clone(), bytes.to_vec());
        self.total_bytes = next_total;
        self.revision = self.revision.saturating_add(1);
        if prev_progress || self.is_entry_progress(&key) {
            self.slot_revision = self.slot_revision.saturating_add(1);
        }
        Ok(true)
    }

    /// Remove a virtual save file if present. Returns `true` if removed.
    pub fn remove_file(&mut self, path: &str) -> Result<bool, WebHostError> {
        let key = normalize_save_path(path)?;
        let was_progress = self.is_entry_progress(&key);
        let Some(prev) = self.files.remove(&key) else {
            return Ok(false);
        };
        self.boot_baseline_files.remove(&key);
        self.promoted_system_snapshots.remove(&key);
        self.total_bytes = self.total_bytes.saturating_sub(prev.len());
        self.revision = self.revision.saturating_add(1);
        if was_progress {
            self.slot_revision = self.slot_revision.saturating_add(1);
        }
        Ok(true)
    }

    fn is_entry_progress(&self, key: &str) -> bool {
        if self.boot_baseline_files.contains(key) {
            return false;
        }
        let Some(bytes) = self.files.get(key) else {
            return false;
        };
        is_progress_save(key, bytes)
            || (self.promoted_system_snapshots.contains(key) && is_wolf_system_snapshot(key, bytes))
    }

    /// Report current Retrom `GAME_SAVE` progress, revision, and dirty state.
    pub fn status(&self) -> SaveStatus {
        let progress = self.files.keys().any(|path| self.is_entry_progress(path));
        SaveStatus {
            progress,
            revision: self.revision.to_string(),
            changed: self.revision != self.acknowledged,
        }
    }

    /// Acknowledge that Retrom durably persisted `revision`.
    ///
    /// Acknowledging an older revision never clears `changed` for subsequent writes and never
    /// regresses `acknowledged_slot_revision` when stale acknowledgements arrive out of order.
    pub fn acknowledge(&mut self, revision: &str) {
        if self.revision.to_string() == revision {
            self.acknowledged = self.revision;
        }
        let mut max_acked_slot: Option<u64> = None;
        self.exported_slot_revisions.retain(|(rev, slot_rev)| {
            if rev == revision {
                max_acked_slot = Some(max_acked_slot.map_or(*slot_rev, |prev| prev.max(*slot_rev)));
                false
            } else {
                true
            }
        });
        if let Some(slot_rev) = max_acked_slot {
            self.acknowledged_slot_revision = Some(
                self.acknowledged_slot_revision
                    .map_or(slot_rev, |prev| prev.max(slot_rev)),
            );
        }
    }

    /// Export all virtual `Save/` files as an uncompressed [`SaveSnapshot`] sorted by safe path.
    pub fn export(&mut self) -> Result<SaveExport, WebHostError> {
        if !self.status().progress {
            return Err(WebHostError::NoProgressSave);
        }
        // `BTreeMap` iteration guarantees lexicographically sorted lowercase safe paths.
        let files: Vec<SaveFileEntry> = self
            .files
            .iter()
            .map(|(path, bytes)| SaveFileEntry {
                path: path.clone(),
                data: base64_encode(bytes),
            })
            .collect();
        let snapshot = SaveSnapshot {
            format: WOLF_SAVE_FORMAT.to_owned(),
            version: WOLF_SAVE_VERSION,
            scope: self.scope.clone(),
            files,
        };
        let serialized_len = serde_json::to_string(&snapshot)
            .map_err(|err| WebHostError::InvalidSaveSnapshot(err.to_string()))?
            .len();
        if serialized_len > MAX_SNAPSHOT_JSON_BYTES {
            return Err(WebHostError::SaveLimitExceeded {
                actual: serialized_len,
                limit: MAX_SNAPSHOT_JSON_BYTES,
            });
        }
        let revision = self.revision.to_string();
        let screenshot_unchanged = self
            .acknowledged_slot_revision
            .is_some_and(|ack_slot| ack_slot == self.slot_revision);
        if self
            .exported_slot_revisions
            .back()
            .is_none_or(|(rev, slot_rev)| rev != &revision || *slot_rev != self.slot_revision)
        {
            self.exported_slot_revisions
                .push_back((revision.clone(), self.slot_revision));
            while self.exported_slot_revisions.len() > 32 {
                self.exported_slot_revisions.pop_front();
            }
        }
        Ok(SaveExport {
            snapshot,
            revision,
            screenshot_unchanged,
        })
    }
}

impl SaveStore for WebSaveStore {
    fn read_slot(&self, slot: u32) -> Result<Option<Vec<u8>>, HostError> {
        let path = slot_save_path(slot);
        Ok(self.files.get(&path).cloned())
    }

    fn write_slot(&mut self, slot: u32, data: &[u8]) -> Result<(), HostError> {
        let path = slot_save_path(slot);
        self.write_file(&path, data)
            .map(|_| ())
            .map_err(map_save_err)
    }

    fn delete_slot(&mut self, slot: u32) -> Result<(), HostError> {
        let path = slot_save_path(slot);
        self.remove_file(&path).map(|_| ()).map_err(map_save_err)
    }

    fn list_slots(&self) -> Result<Vec<u32>, HostError> {
        let mut slots: Vec<u32> = self
            .files
            .keys()
            .filter_map(|path| parse_slot_number(path))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        Ok(slots)
    }

    fn read_named(&self, key: &str) -> Result<Option<Vec<u8>>, HostError> {
        // Unified SaveStore key contract (#98): lowercase `/`-separated key with NO forced `save/`
        // prefix and NO write-protection error on read.
        let normalized = wolf_core::host::normalize_save_store_key(key)?;
        Ok(self.files.get(&normalized).cloned())
    }

    fn write_named(&mut self, key: &str, data: &[u8]) -> Result<(), HostError> {
        let normalized = wolf_core::host::normalize_save_store_key(key)?;
        self.write_file(&normalized, data)
            .map(|_| ())
            .map_err(map_save_err)
    }

    fn delete_named(&mut self, key: &str) -> Result<(), HostError> {
        let normalized = wolf_core::host::normalize_save_store_key(key)?;
        self.remove_file(&normalized)
            .map(|_| ())
            .map_err(map_save_err)
    }

    fn list_named(&self) -> Result<Vec<String>, HostError> {
        Ok(self
            .files
            .keys()
            .filter(|path| parse_slot_number(path).is_none())
            .cloned()
            .collect())
    }

    fn revision(&self) -> Option<u64> {
        Some(self.revision)
    }
}

fn map_save_err(err: WebHostError) -> HostError {
    match err {
        WebHostError::SaveLimitExceeded { actual, limit } => {
            HostError::BudgetExceeded(format!("save limit exceeded ({actual} > {limit})"))
        }
        other => HostError::InvalidArgument(other.to_string()),
    }
}

/// Pure-Rust canonical RFC 4648 standard base64 encoder.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    if rem.len() == 1 {
        let n = u32::from(rem[0]) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem.len() == 2 {
        let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}

/// Pure-Rust strict canonical RFC 4648 standard base64 decoder.
pub fn base64_decode_canonical(input: &str) -> Result<Vec<u8>, WebHostError> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(WebHostError::InvalidSaveSnapshot(
            "non-canonical base64 length".into(),
        ));
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let total_groups = bytes.len() / 4;
    for (group_idx, quad) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = group_idx + 1 == total_groups;
        let a = decode_b64_char(quad[0])?;
        let b = decode_b64_char(quad[1])?;
        if quad[2] == b'=' {
            if !is_last || quad[3] != b'=' || (b & 0x0F) != 0 {
                return Err(WebHostError::InvalidSaveSnapshot(
                    "invalid base64 padding".into(),
                ));
            }
            out.push((a << 2) | (b >> 4));
        } else if quad[3] == b'=' {
            if !is_last {
                return Err(WebHostError::InvalidSaveSnapshot(
                    "mid-stream base64 padding".into(),
                ));
            }
            let c = decode_b64_char(quad[2])?;
            if (c & 0x03) != 0 {
                return Err(WebHostError::InvalidSaveSnapshot(
                    "non-canonical base64 trailing bits".into(),
                ));
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = decode_b64_char(quad[2])?;
            let d = decode_b64_char(quad[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn decode_b64_char(b: u8) -> Result<u8, WebHostError> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(WebHostError::InvalidSaveSnapshot(format!(
            "invalid base64 byte 0x{b:02X}"
        ))),
    }
}

#[cfg(test)]
mod tests;
