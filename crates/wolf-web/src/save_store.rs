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
    // Reject attempts to overwrite immutable core `BasicData/*.dat` or `.project` files while
    // allowing games to virtualize custom files under `Data/BasicData/` (e.g. `*.program`).
    let in_basic_data = lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.contains("/basicdata/");
    if (in_basic_data && lower.ends_with(".dat")) || lower.ends_with(".project") {
        return Err(WebHostError::InvalidPath(format!(
            "save path targets protected game data: {raw:?}"
        )));
    }
    Ok(lower)
}

/// Canonical virtual path for a WOLF numbered save slot (`1 -> "save/savedata01.sav"`).
pub fn slot_save_path(slot: u32) -> String {
    format!("save/savedata{slot:02}.sav")
}

/// Extract a WOLF slot index from a normalized save path, if it matches `SaveData<N>.sav`.
pub fn parse_slot_number(normalized_path: &str) -> Option<u32> {
    let base = normalized_path
        .rsplit('/')
        .next()
        .unwrap_or(normalized_path);
    let stem = base.strip_prefix("savedata")?.strip_suffix(".sav")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok()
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
    if base.ends_with(".sav") || base.ends_with(".save") {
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
        && (base.ends_with(".sav") || base.ends_with(".save") || base.ends_with(".dat")))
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
    /// Acknowledging an older revision never clears `changed` for subsequent writes.
    pub fn acknowledge(&mut self, revision: &str) {
        if self.revision.to_string() == revision {
            self.acknowledged = self.revision;
        }
        if let Some(pos) = self
            .exported_slot_revisions
            .iter()
            .position(|(rev, _)| rev == revision)
            && let Some((_, slot_rev)) = self.exported_slot_revisions.remove(pos)
        {
            self.acknowledged_slot_revision = Some(slot_rev);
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
        self.exported_slot_revisions
            .push_back((revision.clone(), self.slot_revision));
        while self.exported_slot_revisions.len() > 32 {
            self.exported_slot_revisions.pop_front();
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
        let normalized = canonical_named_key(key).map_err(map_save_err)?;
        Ok(self.files.get(&normalized).cloned())
    }

    fn write_named(&mut self, key: &str, data: &[u8]) -> Result<(), HostError> {
        let normalized = canonical_named_key(key).map_err(map_save_err)?;
        self.write_file(&normalized, data)
            .map(|_| ())
            .map_err(map_save_err)
    }
}

fn canonical_named_key(key: &str) -> Result<String, WebHostError> {
    let trimmed = key.trim().replace('\\', "/");
    let stripped = trimmed.trim_start_matches("./");
    let norm = normalize_save_path(stripped)?;
    if norm.starts_with("save/") {
        Ok(norm)
    } else {
        Ok(format!("save/{norm}"))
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
mod tests {
    use super::*;

    #[test]
    fn save_export_import_revision_and_acknowledge_semantics() {
        let mut store = WebSaveStore::new("game:test-scope");
        assert_eq!(
            store.status(),
            SaveStatus {
                progress: false,
                revision: "0".into(),
                changed: false,
            }
        );

        // Global settings alone do not enable progress export.
        store.write_named("CommonData.sav", b"settings-v1").unwrap();
        assert!(!store.status().progress);
        assert!(store.status().changed);
        assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

        // Identical rewrite is a no-op and does not advance revision.
        assert!(
            !store
                .write_file("save/commondata.sav", b"settings-v1")
                .unwrap()
        );
        assert_eq!(store.status().revision, "1");

        // Writing a gameplay slot enables progress export.
        store.write_slot(2, b"slot-two-payload").unwrap();
        store.write_slot(1, b"slot-one-payload").unwrap();
        assert_eq!(store.list_slots().unwrap(), vec![1, 2]);
        assert!(store.status().progress);
        assert_eq!(store.status().revision, "3");

        let exported = store.export().unwrap();
        assert_eq!(exported.revision, "3");
        assert!(!exported.screenshot_unchanged);
        assert_eq!(exported.snapshot.format, WOLF_SAVE_FORMAT);
        assert_eq!(exported.snapshot.version, WOLF_SAVE_VERSION);
        let paths: Vec<&str> = exported
            .snapshot
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "save/commondata.sav",
                "save/savedata01.sav",
                "save/savedata02.sav",
            ]
        );

        // Write a newer change BEFORE acknowledging revision 3 -> ack("3") must NOT clear changed!
        store.write_named("CommonData.sav", b"settings-v2").unwrap();
        assert_eq!(store.status().revision, "4");
        store.acknowledge("3");
        assert!(
            store.status().changed,
            "stale ack must not clear newer revision"
        );

        // Exporting revision 4 sees unchanged slot_revision (only settings changed after acked slot rev).
        let exported2 = store.export().unwrap();
        assert_eq!(exported2.revision, "4");
        assert!(exported2.screenshot_unchanged);
        store.acknowledge("4");
        assert!(!store.status().changed);

        // Round-trip restore via JSON.
        let json = serde_json::to_string(&exported2.snapshot).unwrap();
        let restored = WebSaveStore::from_snapshot_json("game:test-scope", &json).unwrap();
        assert!(!restored.status().changed);
        assert!(restored.status().progress);
        assert_eq!(
            restored.read_slot(1).unwrap().as_deref(),
            Some(&b"slot-one-payload"[..])
        );
        assert_eq!(
            restored.read_named("CommonData.sav").unwrap().as_deref(),
            Some(&b"settings-v2"[..])
        );
    }

    #[test]
    fn unsafe_paths_and_corrupt_snapshots_are_rejected() {
        for bad in [
            "",
            "/save/a.sav",
            "save/a.sav/",
            "save/../secret.sav",
            "save/./a.sav",
            "save\\a.sav",
            "C:a.sav",
            "save/a\0b.sav",
            "BasicData/Game.dat",
            "Data/BasicData/SysDatabase.dat",
            "Save/DataBase.project",
        ] {
            assert!(
                normalize_save_path(bad).is_err(),
                "expected invalid path error for {bad:?}"
            );
        }

        // Scope mismatch and non-canonical base64 must be rejected.
        let bad_scope = SaveSnapshot {
            format: WOLF_SAVE_FORMAT.into(),
            version: WOLF_SAVE_VERSION,
            scope: "wrong".into(),
            files: vec![],
        };
        assert!(WebSaveStore::from_snapshot("right", &bad_scope).is_err());
        assert!(base64_decode_canonical("AB==").is_err()); // non-zero padding bits
        assert!(base64_decode_canonical("abc").is_err());
    }

    #[test]
    fn slot_zero_savedata_and_custom_named_sav_enable_progress_export() {
        // Slot 0 (`Save/SaveData`) enables progress export.
        let mut slot0_store = WebSaveStore::new("scope:slot0");
        slot0_store
            .write_named("Save/SaveData", b"WLFWEB01-slot0")
            .unwrap();
        assert!(slot0_store.status().progress);
        assert!(slot0_store.status().changed);
        let exp0 = slot0_store.export().unwrap();
        assert_eq!(exp0.snapshot.files[0].path, "save/savedata");

        // Custom string-named `*.sav` (WOLF `220 [0, S[x]]`) enables progress export.
        let mut custom_store = WebSaveStore::new("scope:custom");
        custom_store
            .write_named("Save/slot_a.sav", b"WLFWEB01-custom")
            .unwrap();
        assert!(custom_store.status().progress);
        let exp_custom = custom_store.export().unwrap();
        assert_eq!(exp_custom.snapshot.files[0].path, "save/slot_a.sav");

        // Settings `.sav` files still remain non-progress.
        assert!(!is_progress_save("save/commondata.sav", b"settings"));
        assert!(!is_progress_save("save/system.sav", b"settings"));
        assert!(!is_progress_save("save/config.sav", b"settings"));
        assert!(!is_progress_save("save/savedata", b""));
    }

    #[test]
    fn wolf_system_snapshot_promotes_after_mutation_and_restores_as_progress() {
        let mut boot_payload = b"WLFWEB01".to_vec();
        boot_payload.extend_from_slice(&[b'0'; 80]);
        let mut updated_payload = b"WLFWEB01".to_vec();
        updated_payload.extend_from_slice(&[b'1'; 80]);

        let mut store = WebSaveStore::new("scope:sys-snap");
        // (a) Initial boot write to `Save/System.sav` acts as baseline -> progress remains false.
        store.write_named("Save/System.sav", &boot_payload).unwrap();
        assert!(!store.status().progress);
        assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

        // Identical rewrite does not promote progress.
        assert!(!store.write_file("save/system.sav", &boot_payload).unwrap());
        assert!(!store.status().progress);

        // (b) Subsequent content-changing `WLFWEB01` write flips progress = true and exports.
        store
            .write_named("Save/System.sav", &updated_payload)
            .unwrap();
        assert!(store.status().progress);
        let exported = store.export().unwrap();
        assert!(!exported.screenshot_unchanged);
        assert_eq!(exported.snapshot.files[0].path, "save/system.sav");

        // Restoring a snapshot containing a `WLFWEB01` system snapshot keeps progress = true.
        let json = serde_json::to_string(&exported.snapshot).unwrap();
        let restored = WebSaveStore::from_snapshot_json("scope:sys-snap", &json).unwrap();
        assert!(restored.status().progress);
        assert!(!restored.status().changed);

        // (c) Non-`WLFWEB01` or config/settings `.sav` files never promote even after mutation.
        let mut cfg_store = WebSaveStore::new("scope:cfg-only");
        cfg_store
            .write_named("Save/config.sav", &boot_payload)
            .unwrap();
        cfg_store
            .write_named("Save/config.sav", &updated_payload)
            .unwrap();
        assert!(!cfg_store.status().progress);

        cfg_store
            .write_named("Save/settings.sav", &boot_payload)
            .unwrap();
        cfg_store
            .write_named("Save/settings.sav", &updated_payload)
            .unwrap();
        assert!(!cfg_store.status().progress);

        cfg_store
            .write_named("Save/System.sav", b"tiny-cfg-1")
            .unwrap();
        cfg_store
            .write_named("Save/System.sav", b"tiny-cfg-2")
            .unwrap();
        assert!(!cfg_store.status().progress);

        // (d) Passive boot baseline phase keeps repeated boot-time patches non-progress
        // until user interaction occurs, then promotes on the next gameplay mutation.
        let mut boot_patch = b"WLFWEB01".to_vec();
        boot_patch.extend_from_slice(&[b'2'; 80]);
        let mut passive = WebSaveStore::new("scope:passive-boot");
        passive.set_boot_baseline_phase(true);
        passive
            .write_named("Save/System.sav", &boot_payload)
            .unwrap();
        passive.write_named("Save/System.sav", &boot_patch).unwrap();
        assert!(!passive.status().progress);

        passive.note_user_interaction();
        passive
            .write_named("Save/System.sav", &updated_payload)
            .unwrap();
        assert!(passive.status().progress);
    }

    #[test]
    fn passive_boot_writes_and_settings_slots_do_not_create_spurious_progress() {
        // 1. Settings / global slots (`opption.sav`, `option*.sav`, `savedata99.sav`) never
        //    flip `progress = true`, even after user interaction.
        for path in [
            "save/opption.sav",
            "save/opption.dat",
            "save/option.sav",
            "save/option.dat",
            "save/optiondata.sav",
            "save/options.sav",
            "save/savedata99.sav",
        ] {
            assert!(
                !is_progress_save(path, b"WLFWEB01-settings-payload"),
                "expected {path} to be non-progress"
            );
        }
        // Real gameplay slots (`savedata`, `savedata00..98.sav`, `quicksave.sav`) remain progress.
        for path in [
            "save/savedata",
            "save/savedata00.sav",
            "save/savedata01.sav",
            "save/savedata98.sav",
            "save/quicksave.sav",
        ] {
            assert!(
                is_progress_save(path, b"WLFWEB01-slot-payload"),
                "expected {path} to be progress"
            );
        }

        // 2. Passive boot writing `opption.sav`, `savedata99.sav`, AND an arbitrary custom
        //    `boot_init.sav` while `boot_baseline_phase == true` must keep `progress == false`.
        let mut store = WebSaveStore::new("scope:passive-boot-generic");
        store.set_boot_baseline_phase(true);
        store
            .write_named("Save/opption.sav", b"misao-opt-v1")
            .unwrap();
        store.write_slot(99, b"global-clear-v1").unwrap();
        store
            .write_named("Save/boot_init.sav", b"passive-init-v1")
            .unwrap();
        assert!(!store.status().progress);
        assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

        // 3. Merely interacting (or updating settings files after interaction) must STILL keep
        //    `progress == false`!
        store.note_user_interaction();
        assert!(!store.status().progress);
        store
            .write_named("Save/opption.sav", b"misao-opt-v2")
            .unwrap();
        store.write_slot(99, b"global-clear-v2").unwrap();
        assert!(!store.status().progress);
        assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

        // 4. Genuine gameplay slot save flips `progress = true`, and exported snapshots retain
        //    both gameplay and settings/global files for round-trip restore.
        store.write_slot(1, b"player-slot-1").unwrap();
        assert!(store.status().progress);
        let exported = store.export().unwrap();
        assert!(!exported.screenshot_unchanged);
        let paths: Vec<&str> = exported
            .snapshot
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "save/boot_init.sav",
                "save/opption.sav",
                "save/savedata01.sav",
                "save/savedata99.sav",
            ]
        );

        let restored =
            WebSaveStore::from_snapshot("scope:passive-boot-generic", &exported.snapshot).unwrap();
        assert!(restored.status().progress);
        assert_eq!(
            restored.read_named("Save/opption.sav").unwrap().as_deref(),
            Some(&b"misao-opt-v2"[..])
        );
        assert_eq!(
            restored.read_slot(99).unwrap().as_deref(),
            Some(&b"global-clear-v2"[..])
        );
        assert_eq!(
            restored.read_slot(1).unwrap().as_deref(),
            Some(&b"player-slot-1"[..])
        );

        // 5. A non-settings file written during passive boot only promotes once genuinely mutated
        //    AFTER user interaction.
        let mut custom_boot = WebSaveStore::new("scope:custom-boot");
        custom_boot.set_boot_baseline_phase(true);
        custom_boot
            .write_named("Save/autosave.sav", b"boot-empty")
            .unwrap();
        assert!(!custom_boot.status().progress);
        custom_boot.note_user_interaction();
        assert!(!custom_boot.status().progress);
        // Identical rewrite after interaction is a no-op -> still non-progress.
        assert!(
            !custom_boot
                .write_file("save/autosave.sav", b"boot-empty")
                .unwrap()
        );
        assert!(!custom_boot.status().progress);
        // Real content change after interaction promotes it to gameplay progress.
        custom_boot
            .write_named("Save/autosave.sav", b"chapter-1-progress")
            .unwrap();
        assert!(custom_boot.status().progress);
    }

    #[test]
    fn wave12_op222_variable_patch_only_system_sav_never_promotes_progress() {
        let make_wlfweb_json = |tick_count: u64,
                                variable_patch_only: Option<bool>,
                                has_scene: bool,
                                tag: &str| {
            let vpo = match variable_patch_only {
                Some(true) => ",\"variable_patch_only\":true",
                Some(false) => ",\"variable_patch_only\":false",
                None => "",
            };
            let scene = if has_scene { "{\"map_id\":1}" } else { "null" };
            format!(
                "WLFWEB01{{\"header\":{{\"format_version\":1,\"game_identity\":\"Zettai\",\"map_id\":0,\"tick_count\":{tick_count},\"player_tile\":[0,0]{vpo}}},\"world\":{{\"tag\":\"{tag}\"}},\"scene\":{scene}}}"
            )
            .into_bytes()
        };

        // 1. Exact `絶体絶命少女` (`0889e300`) flow:
        //    - Boot (`boot_baseline_phase = true`): `CE#317` `op=222` creates fresh `Save/System.sav`
        //      shell (`variable_patch_only: true`, `tick_count: 0`, `scene: null`).
        //    - Player interacts (`note_user_interaction()`) and opens menu without saving.
        //    - Gameplay: `CE#253` `op=222` mutates `Save/System.sav` (still `variable_patch_only: true`).
        //    Must stay `progress == false`, `slot_revision == 0`, and refuse export (`NoProgressSave`).
        let mut store = WebSaveStore::new("scope:zettai");
        store.set_boot_baseline_phase(true);
        let boot_222 = make_wlfweb_json(0, Some(true), false, "boot");
        store.write_named("Save/System.sav", &boot_222).unwrap();
        assert!(!is_wolf_system_snapshot("save/system.sav", &boot_222));
        assert!(!store.status().progress);

        store.note_user_interaction();
        let gameplay_222 = make_wlfweb_json(0, Some(true), false, "ce253-patch");
        store.write_named("Save/System.sav", &gameplay_222).unwrap();
        assert!(!is_wolf_system_snapshot("save/system.sav", &gameplay_222));
        assert!(!store.status().progress);
        assert_eq!(store.slot_revision, 0);
        assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

        // 2. Legacy pre-Wave-12 `op=222` fresh shell (without `variable_patch_only` key,
        //    `tick_count: 0`, `scene: null`) ALSO stays non-progress!
        let legacy_222_a = make_wlfweb_json(0, None, false, "legacy-boot");
        let legacy_222_b = make_wlfweb_json(0, None, false, "legacy-patch");
        assert!(!is_wolf_system_snapshot("save/system.sav", &legacy_222_a));
        let mut legacy_store = WebSaveStore::new("scope:legacy-222");
        legacy_store.set_boot_baseline_phase(true);
        legacy_store
            .write_named("Save/System.sav", &legacy_222_a)
            .unwrap();
        legacy_store.note_user_interaction();
        legacy_store
            .write_named("Save/System.sav", &legacy_222_b)
            .unwrap();
        assert!(!legacy_store.status().progress);
        assert_eq!(legacy_store.slot_revision, 0);

        // 3. Genuine `op=220` full snapshot on `Save/System.sav` (`variable_patch_only: false`,
        //    `tick_count > 0`) DOES promote to gameplay progress and round-trips through restore.
        let full_sys_a = make_wlfweb_json(120, None, true, "full-1");
        let full_sys_b = make_wlfweb_json(240, Some(false), true, "full-2");
        assert!(is_wolf_system_snapshot("save/system.sav", &full_sys_a));
        assert!(is_wolf_system_snapshot("save/system.sav", &full_sys_b));
        store.write_named("Save/System.sav", &full_sys_b).unwrap();
        assert!(store.status().progress);
        let exported_sys = store.export().unwrap();
        let restored_sys =
            WebSaveStore::from_snapshot("scope:zettai", &exported_sys.snapshot).unwrap();
        assert!(restored_sys.status().progress);

        // 4. Real `SaveData01.sav` save alongside a `222`-patched `Save/System.sav` exports BOTH
        //    files (`progress == true`), and subsequent `222` patches to `System.sav` keep
        //    `screenshot_unchanged == true` (no spurious screenshot capture).
        let mut mixed = WebSaveStore::new("scope:mixed");
        mixed.set_boot_baseline_phase(true);
        mixed.write_named("Save/System.sav", &boot_222).unwrap();
        mixed.note_user_interaction();
        mixed.write_named("Save/System.sav", &gameplay_222).unwrap();
        assert!(!mixed.status().progress);

        let slot1 = make_wlfweb_json(300, None, true, "slot1-save");
        mixed.write_slot(1, &slot1).unwrap();
        assert!(mixed.status().progress);
        let exp1 = mixed.export().unwrap();
        assert!(!exp1.screenshot_unchanged);
        assert_eq!(exp1.snapshot.files.len(), 2);
        mixed.acknowledge(&exp1.revision);

        let gameplay_222_v2 = make_wlfweb_json(0, Some(true), false, "ce253-patch-v2");
        mixed
            .write_named("Save/System.sav", &gameplay_222_v2)
            .unwrap();
        let exp2 = mixed.export().unwrap();
        assert!(
            exp2.screenshot_unchanged,
            "222 variable-patch on System.sav must not mark screenshot changed"
        );

        // 5. Wave 13: `op=222` variable-patch-only shells NEVER flip `progress = true` even on
        //    numbered slots (e.g. `Drago Noka` slot 100 `SaveData100.sav`) or custom `.sav` files!
        let mut slot100_store = WebSaveStore::new("scope:drago-slot100");
        slot100_store.note_user_interaction();
        assert!(!is_progress_save("save/savedata100.sav", &gameplay_222));
        assert!(!is_progress_save("save/custom_flags.sav", &gameplay_222));
        assert!(!is_progress_save("save/savedata100.sav", &legacy_222_a));
        slot100_store.write_slot(100, &gameplay_222).unwrap();
        slot100_store
            .write_named("Save/custom_flags.sav", &gameplay_222_v2)
            .unwrap();
        assert!(!slot100_store.status().progress);
        assert_eq!(slot100_store.slot_revision, 0);
        assert!(matches!(
            slot100_store.export(),
            Err(WebHostError::NoProgressSave)
        ));

        // Genuine `op=220` full save on slot 1 flips `progress = true` and exports all files!
        assert!(is_progress_save("save/savedata01.sav", &slot1));
        slot100_store.write_slot(1, &slot1).unwrap();
        assert!(slot100_store.status().progress);
        let exp_all = slot100_store.export().unwrap();
        assert_eq!(exp_all.snapshot.files.len(), 3);
    }

    #[test]
    fn wave13b_dot_save_extension_progress_vs_ver_save_non_progress() {
        let mut store = WebSaveStore::new("scope:wave13b-dot-save");
        store.note_user_interaction();

        // Full `WLFWEB01` gameplay payload.
        let mut full_save = Vec::from(WOLF_ENGINE_SNAPSHOT_MAGIC.as_slice());
        full_save.extend_from_slice(
            br#"{"header":{"tick_count":180,"variable_patch_only":false},"scene":{"map_id":1}}"#,
        );
        // Synthetic `op=222` variable-patch shell.
        let mut patch_222 = Vec::from(WOLF_ENGINE_SNAPSHOT_MAGIC.as_slice());
        patch_222.extend_from_slice(
            br#"{"header":{"tick_count":0,"variable_patch_only":true},"scene":null}"#,
        );

        // Version marker files (`save/ver.save` in GIA) and `222` shells stay non-progress.
        assert!(!is_progress_save("save/ver.save", &full_save));
        assert!(!is_progress_save("save/version.save", &full_save));
        assert!(!is_progress_save("save/quick.save", &patch_222));
        store.write_named("save/ver.save", &full_save).unwrap();
        store.write_named("save/quick.save", &patch_222).unwrap();
        assert!(!store.status().progress);

        // Real gameplay `.save` files (`save/quick.save`, `Save/QuickSave.save`) flip `progress = true`!
        assert!(is_progress_save("save/quick.save", &full_save));
        assert!(is_progress_save("save/quicksave.save", &full_save));
        store
            .write_named("Save/QuickSave.save", &full_save)
            .unwrap();
        assert!(store.status().progress);
        let exported = store.export().unwrap();
        assert_eq!(exported.snapshot.files.len(), 3);

        // Issue #16: custom non-.dat/.project files under Data/BasicData/ virtualize cleanly.
        store
            .write_named("Data/BasicData/DestinyDrive.program", b"custom-data")
            .unwrap();
        assert_eq!(
            store
                .read_named("Data/BasicData/DestinyDrive.program")
                .unwrap()
                .as_deref(),
            Some(&b"custom-data"[..])
        );

        // OWH-style `Save/Savedata01.dat` is recognized as progress (aligned with audit.rs).
        assert!(is_progress_save("save/savedata01.dat", &full_save));
        assert!(!is_progress_save("save/savedata01.dat", &patch_222));
    }

    #[test]
    fn compressed_wlfweb01_system_sav_respects_variable_patch_only_guard() {
        use wolf_core::audio::AudioController;
        use wolf_core::picture::PictureManager;
        use wolf_core::save::{EngineSnapshot, SAVE_FORMAT_VERSION, SaveHeader};
        use wolf_core::vm::{Vm, VmConfig};
        use wolf_core::world::WorldState;

        let make_compressed = |tick_count: u64, variable_patch_only: bool| -> Vec<u8> {
            let snap = EngineSnapshot {
                header: SaveHeader {
                    format_version: SAVE_FORMAT_VERSION,
                    game_identity: "compressed-guard-test".into(),
                    map_id: 1,
                    tick_count,
                    player_tile: [1, 2],
                    variable_patch_only,
                },
                world: WorldState::new(),
                vm: Vm::new(VmConfig::default()),
                scene: None,
                pictures: PictureManager::new(320, 240).unwrap(),
                audio: AudioController::new(),
            };
            let encoded = snap.encode().unwrap();
            assert_eq!(
                encoded.get(8),
                Some(&0x01),
                "expected WLFWEB01\\x01 compressed framing"
            );
            encoded
        };

        let patch_222 = make_compressed(0, true);
        let full_220 = make_compressed(120, false);

        // 1. Compressed `op=222` variable-patch-only shell never promotes System.sav or numbered slots.
        assert!(!is_wolf_system_snapshot("save/system.sav", &patch_222));
        assert!(!is_progress_save("save/system.sav", &patch_222));
        assert!(!is_progress_save("save/savedata100.sav", &patch_222));

        let mut store = WebSaveStore::new("scope:compressed-222");
        store.set_boot_baseline_phase(true);
        store.write_named("Save/System.sav", &patch_222).unwrap();
        store.note_user_interaction();
        store.write_named("Save/System.sav", &patch_222).unwrap();
        assert!(!store.status().progress);

        // 2. Corrupt compressed `WLFWEB01\x01` payload never promotes System.sav.
        let mut corrupt_z = b"WLFWEB01\x01".to_vec();
        corrupt_z.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef].repeat(20));
        assert!(!is_wolf_system_snapshot("save/system.sav", &corrupt_z));

        // 3. Genuine compressed `op=220` full snapshot on System.sav promotes after interaction.
        assert!(is_wolf_system_snapshot("save/system.sav", &full_220));
        store.write_named("Save/System.sav", &full_220).unwrap();
        assert!(store.status().progress);
        assert!(is_progress_save("save/savedata01.sav", &full_220));

        // 4. `Save/common.sav` & `Save/common.save` (e.g. YAMIKKO TROUBLEMAKER passive boot
        // `op=222` variable-patch shell) mirror `commondata.sav`: non-progress on passive boot /
        // `op=222` shell, while a genuine `op=220` full snapshot on `common.sav` promotes after input.
        assert!(!is_wolf_system_snapshot("save/common.sav", &patch_222));
        assert!(!is_progress_save("save/common.sav", &patch_222));
        assert!(!is_progress_save("save/common.save", &full_220));
        let mut common_store = WebSaveStore::new("scope:common-sav");
        common_store.set_boot_baseline_phase(true);
        common_store
            .write_named("Save/common.sav", &patch_222)
            .unwrap();
        assert!(!common_store.status().progress);
        common_store.note_user_interaction();
        common_store
            .write_named("Save/common.sav", &patch_222)
            .unwrap();
        assert!(!common_store.status().progress);
        assert!(is_wolf_system_snapshot("save/common.sav", &full_220));
        common_store
            .write_named("Save/common.sav", &full_220)
            .unwrap();
        assert!(common_store.status().progress);
    }
}
