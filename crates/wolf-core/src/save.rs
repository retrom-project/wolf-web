//! Platform-agnostic WOLF save/load (`220`) and cross-slot variable/string inspection &
//! patching (`221` / `222`) backed exclusively by [`crate::host::SaveStore`].
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_control.rs`: `A1EA83`, `9B3640`).
//! Contains zero `std::fs` or OS path calls; works identically on native Linux and `wasm32`.

use crate::arithmetic::{
    decode_address, decode_numeric_address, decode_string_address, ArithmeticError,
    DatabaseAddress,
};
use crate::audio::AudioController;
use crate::host::{ExecutionMode, HostError, SaveStore};
use crate::picture::PictureManager;
use crate::scene::MapScene;
use crate::vm::Vm;
use crate::world::{DatabaseBank, DatabaseValue, VarContext, WorldError, WorldState};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use wolf_data::RawCommand;

/// 8-byte binary magic prefix identifying `wolf-web` deterministic engine snapshots.
pub const SAVE_MAGIC: &[u8; 8] = b"WLFWEB01";
/// Snapshot schema version.
pub const SAVE_FORMAT_VERSION: u32 = 1;
/// Hard decode budget (`64 MiB`) preventing unbounded save deserialization.
pub const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

/// Errors returned by save/load (`220`) or cross-slot variable (`221`/`222`) operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SaveError {
    #[error("invalid save command opcode {opcode}: {reason}")]
    InvalidCommand { opcode: u32, reason: String },
    #[error("invalid save slot or path: {0}")]
    InvalidTarget(String),
    #[error("save slot {0} is missing or belongs to another game")]
    MissingOrForeignSlot(String),
    #[error("corrupt or unsupported save snapshot: {0}")]
    CorruptSnapshot(String),
    #[error("save store unavailable for save operation")]
    MissingSaveStore,
    #[error("host save store error: {0}")]
    Host(#[from] HostError),
    #[error("world state error: {0}")]
    World(#[from] WorldError),
    #[error("address/arithmetic error: {0}")]
    Arithmetic(#[from] ArithmeticError),
}

/// Resolved target inside [`SaveStore`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SaveSlotRef {
    /// 1-based numbered save slot (`SaveData01.sav`, etc.).
    Numbered(u32),
    /// Named save blob (e.g., `"Save/SaveData"` for slot `0` or custom string paths).
    Named(String),
}

impl SaveSlotRef {
    /// Canonical relative key used for diagnostics and named fallback lookups.
    pub fn canonical_path(&self) -> String {
        match self {
            Self::Numbered(slot) => format!("Save/SaveData{slot:02}.sav"),
            Self::Named(path) => path.clone(),
        }
    }
}

/// Pending `220` Save or Load request queued by [`Vm`] for [`crate::engine::WolfEngine`] to commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveRequest {
    Save { target: SaveSlotRef },
    Load { target: SaveSlotRef },
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Lightweight metadata stored inside every [`EngineSnapshot`] for save-menu slot inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveHeader {
    pub format_version: u32,
    pub game_identity: String,
    pub map_id: u32,
    pub tick_count: u64,
    pub player_tile: [i32; 2],
    /// `true` when this snapshot was synthesized solely as an empty shell for `op=222`
    /// variable patching (never written by a full `op=220` gameplay save).
    #[serde(default, skip_serializing_if = "is_false")]
    pub variable_patch_only: bool,
}

/// Complete deterministic engine snapshot stored in a [`SaveStore`] slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub header: SaveHeader,
    pub world: WorldState,
    pub vm: Vm,
    pub scene: Option<MapScene>,
    pub pictures: PictureManager,
    pub audio: AudioController,
}

impl EngineSnapshot {
    /// Serializes this snapshot into a versioned `WLFWEB01` envelope.
    ///
    /// Honors WOLF 3.72 `Sys[127]` (`Mapﾀｲﾙ非ｾｰﾌﾞﾌﾗｸﾞ`, IDA `sub_9E2130` `0x9E22AB`):
    /// when `Sys[127] != 0`, skips serializing runtime map tile buffers (`scene.tiles = None`)
    /// so map tile overrides (`op=242`) are omitted from the save payload.
    pub fn encode(&self) -> Result<Vec<u8>, SaveError> {
        let stripped;
        let to_encode = if self.world.systems.number(127) != 0
            && self.scene.as_ref().is_some_and(|s| s.tiles.is_some())
        {
            let mut copy = self.clone();
            if let Some(sc) = copy.scene.as_mut() {
                sc.tiles = None;
            }
            stripped = copy;
            &stripped
        } else {
            self
        };
        let json = serde_json::to_vec(to_encode)
            .map_err(|e| SaveError::CorruptSnapshot(format!("encode failed: {e}")))?;
        if json.len().saturating_add(SAVE_MAGIC.len()) > MAX_SNAPSHOT_BYTES {
            return Err(SaveError::CorruptSnapshot(
                "encoded snapshot exceeds 64 MiB limit".into(),
            ));
        }
        let mut out = Vec::with_capacity(SAVE_MAGIC.len() + json.len());
        out.extend_from_slice(SAVE_MAGIC);
        out.extend_from_slice(&json);
        Ok(out)
    }

    /// Validates magic, size budget, and version, decoding an [`EngineSnapshot`].
    pub fn decode(bytes: &[u8]) -> Result<Self, SaveError> {
        if bytes.len() > MAX_SNAPSHOT_BYTES {
            return Err(SaveError::CorruptSnapshot(
                "snapshot exceeds 64 MiB decode limit".into(),
            ));
        }
        let Some(body) = bytes.strip_prefix(SAVE_MAGIC) else {
            return Err(SaveError::CorruptSnapshot(
                "missing WLFWEB01 snapshot header".into(),
            ));
        };
        let snapshot: Self = serde_json::from_slice(body)
            .map_err(|e| SaveError::CorruptSnapshot(format!("decode failed: {e}")))?;
        if snapshot.header.format_version != SAVE_FORMAT_VERSION {
            return Err(SaveError::CorruptSnapshot(format!(
                "unsupported snapshot format version {}",
                snapshot.header.format_version
            )));
        }
        Ok(snapshot)
    }
}

/// Resolves a WOLF `220`/`221`/`222` slot/path operand matching `native_control.rs:733-753`.
///
/// - String variable operand -> normalized safe relative path (`SaveSlotRef::Named`)
/// - Numeric `0` -> `SaveSlotRef::Named("Save/SaveData")`
/// - Numeric `>= 1` -> `SaveSlotRef::Numbered(slot)`
pub fn resolve_save_target(
    world: &WorldState,
    ctx: VarContext,
    operand: i32,
) -> Result<SaveSlotRef, SaveError> {
    if let Ok(str_addr) = decode_string_address(operand, ctx.common_event) {
        let raw = world.read_string_with_ctx(str_addr, ctx)?;
        let normalized = normalize_save_key(&raw)?;
        return Ok(SaveSlotRef::Named(normalized));
    }
    if let Some(db) = DatabaseAddress::decode(operand)
        && let Ok(DatabaseValue::Text(raw)) = world.databases.read_value(db)
    {
        let normalized = normalize_save_key(&raw)?;
        return Ok(SaveSlotRef::Named(normalized));
    }
    let slot = world.resolve_operand(operand, ctx)?;
    if slot < 0 {
        return Err(SaveError::InvalidTarget(format!(
            "negative save slot {slot}"
        )));
    }
    if slot == 0 {
        Ok(SaveSlotRef::Named("Save/SaveData".to_owned()))
    } else {
        Ok(SaveSlotRef::Numbered(slot as u32))
    }
}

/// Reads raw snapshot bytes from `store` for `target`, falling back to canonical named path
/// (`Save/SaveData{slot:02}.sav`) when a numbered slot is stored under its filename.
pub fn read_slot_bytes(
    store: &dyn SaveStore,
    target: &SaveSlotRef,
) -> Result<Option<Vec<u8>>, SaveError> {
    match target {
        SaveSlotRef::Numbered(slot) => {
            if let Some(bytes) = store.read_slot(*slot)? {
                return Ok(Some(bytes));
            }
            Ok(store.read_named(&target.canonical_path())?)
        }
        SaveSlotRef::Named(key) => Ok(store.read_named(key)?),
    }
}

/// Writes raw snapshot bytes to `store` for `target`.
pub fn write_slot_bytes(
    store: &mut dyn SaveStore,
    target: &SaveSlotRef,
    bytes: &[u8],
) -> Result<(), SaveError> {
    match target {
        SaveSlotRef::Numbered(slot) => store.write_slot(*slot, bytes)?,
        SaveSlotRef::Named(key) => store.write_named(key, bytes)?,
    }
    Ok(())
}

/// Encodes and stores an [`EngineSnapshot`] into `store`.
pub fn save_snapshot(
    store: &mut dyn SaveStore,
    target: &SaveSlotRef,
    snapshot: &EngineSnapshot,
) -> Result<(), SaveError> {
    let bytes = snapshot.encode()?;
    write_slot_bytes(store, target, &bytes)
}

/// Loads and validates an [`EngineSnapshot`] from `store`.
///
/// Returns `Ok(None)` if the slot does not exist OR belongs to a different game identity
/// (matching `native_control.rs:438-442` non-destructive foreign-save handling).
pub fn load_snapshot(
    store: &dyn SaveStore,
    target: &SaveSlotRef,
    expected_identity: &str,
) -> Result<Option<EngineSnapshot>, SaveError> {
    let Some(bytes) = read_slot_bytes(store, target)? else {
        return Ok(None);
    };
    let snapshot = match EngineSnapshot::decode(&bytes) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    if !expected_identity.is_empty()
        && !snapshot.header.game_identity.is_empty()
        && snapshot.header.game_identity != expected_identity
    {
        return Ok(None);
    }
    Ok(Some(snapshot))
}

/// Maximum number of decoded world views retained by [`SaveReadCache`].
pub const MAX_SAVE_READ_CACHE_ENTRIES: usize = 32;

/// Partial snapshot view decoding ONLY `header` (skipping `world`/`vm`/`scene`/`pictures`/`audio`).
#[derive(Debug, Deserialize)]
struct SaveHeaderView {
    header: SaveHeader,
}

/// Partial snapshot view decoding ONLY `header` and `world` for `op=221` inspection while
/// skipping `vm`, `scene`, `pictures`, and `audio` via `serde::de::IgnoredAny`.
#[derive(Debug, Deserialize)]
struct SaveReadView {
    header: SaveHeader,
    world: WorldState,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn decode_header_view(bytes: &[u8], expected_identity: &str) -> Option<SaveHeader> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let body = bytes.strip_prefix(SAVE_MAGIC)?;
    let view: SaveHeaderView = serde_json::from_slice(body).ok()?;
    if view.header.format_version != SAVE_FORMAT_VERSION {
        return None;
    }
    if !expected_identity.is_empty()
        && !view.header.game_identity.is_empty()
        && view.header.game_identity != expected_identity
    {
        return None;
    }
    Some(view.header)
}

fn decode_world_view(bytes: &[u8], expected_identity: &str) -> Option<WorldState> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let body = bytes.strip_prefix(SAVE_MAGIC)?;
    let view: SaveReadView = serde_json::from_slice(body).ok()?;
    if view.header.format_version != SAVE_FORMAT_VERSION {
        return None;
    }
    if !expected_identity.is_empty()
        && !view.header.game_identity.is_empty()
        && view.header.game_identity != expected_identity
    {
        return None;
    }
    Some(view.world)
}

#[derive(Debug, Clone)]
struct SaveReadCacheEntry {
    slot_key: String,
    expected_identity: String,
    store_revision: Option<u64>,
    verified_epoch: u64,
    byte_len: usize,
    content_hash: u64,
    world: Option<WorldState>,
}

/// Bounded LRU read-only cache of decoded [`WorldState`] views for `op=221` save-read bursts.
///
/// Save-menu scripts frequently execute dozens of `op=221` reads per occupied slot inside a single
/// tick (e.g. `Drago Noka` `CE#87` issues 28–68 `op=221` calls per slot). Caching the world-only
/// deserialization (skipping `vm`/`scene`/`pictures`/`audio`) and validating via
/// [`SaveStore::revision`] or `(byte_len, fnv1a_64)` eliminates repeated full-snapshot JSON parses
/// while immediately detecting external imports or in-game `220`/`222` writes.
#[derive(Debug, Default, Clone)]
pub struct SaveReadCache {
    entries: Vec<SaveReadCacheEntry>,
    epoch: u64,
    in_tick: bool,
    decode_count: u64,
}

impl SaveReadCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the start of a tick during which [`SaveStore`] is exclusively borrowed by the VM.
    pub fn begin_tick(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
            for entry in &mut self.entries {
                entry.verified_epoch = 0;
            }
        }
        self.in_tick = true;
    }

    /// Marks the end of a tick so subsequent cross-tick lookups re-verify `SaveStore`.
    pub fn end_tick(&mut self) {
        self.in_tick = false;
    }

    /// Invalidates any cached entry for `target` after a write (`220` Save / `222` Write).
    pub fn invalidate_slot(&mut self, target: &SaveSlotRef) {
        let key = target.canonical_path();
        self.entries.retain(|e| e.slot_key != key);
    }

    /// Clears all cached entries (e.g., on snapshot restore or bulk `SaveStore` writes).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Number of currently cached slot entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no slot entries are cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Cumulative count of actual JSON world-view decodes performed by this cache (for telemetry/tests).
    pub fn decode_count(&self) -> u64 {
        self.decode_count
    }

    fn touch_mru(&mut self, idx: usize) {
        let last = self.entries.len().saturating_sub(1);
        if idx < last {
            let entry = self.entries.remove(idx);
            self.entries.push(entry);
        }
    }

    fn get_or_load_world(
        &mut self,
        store: &dyn SaveStore,
        target: &SaveSlotRef,
        expected_identity: &str,
        live_databases: &DatabaseBank,
    ) -> Result<Option<&WorldState>, SaveError> {
        let slot_key = target.canonical_path();
        let store_rev = store.revision();
        let tick_epoch = if self.in_tick { self.epoch } else { 0 };

        if let Some(idx) = self
            .entries
            .iter()
            .position(|e| e.slot_key == slot_key && e.expected_identity == expected_identity)
        {
            // Fast path 1: already verified during this exclusive tick borrow.
            if self.in_tick && self.entries[idx].verified_epoch == tick_epoch {
                self.touch_mru(idx);
                return Ok(self.entries.last().and_then(|e| e.world.as_ref()));
            }
            // Fast path 2: SaveStore reports an unchanged monotonic revision.
            if store_rev.is_some() && self.entries[idx].store_revision == store_rev {
                self.entries[idx].verified_epoch = tick_epoch;
                self.touch_mru(idx);
                return Ok(self.entries.last().and_then(|e| e.world.as_ref()));
            }

            // Cross-tick verification for revisionless stores or after an external mutation.
            match read_slot_bytes(store, target)? {
                None => {
                    let entry = &mut self.entries[idx];
                    entry.store_revision = store_rev;
                    entry.verified_epoch = tick_epoch;
                    entry.byte_len = 0;
                    entry.content_hash = 0;
                    entry.world = None;
                    self.touch_mru(idx);
                    return Ok(None);
                }
                Some(bytes) => {
                    let len = bytes.len();
                    let hash = fnv1a_64(&bytes);
                    if self.entries[idx].byte_len == len && self.entries[idx].content_hash == hash {
                        let entry = &mut self.entries[idx];
                        entry.store_revision = store_rev;
                        entry.verified_epoch = tick_epoch;
                        self.touch_mru(idx);
                        return Ok(self.entries.last().and_then(|e| e.world.as_ref()));
                    }
                    let mut world = decode_world_view(&bytes, expected_identity);
                    if let Some(ref mut w) = world {
                        w.databases.attach_boot_static_from(live_databases);
                    }
                    self.decode_count = self.decode_count.saturating_add(1);
                    let entry = &mut self.entries[idx];
                    entry.store_revision = store_rev;
                    entry.verified_epoch = tick_epoch;
                    entry.byte_len = len;
                    entry.content_hash = hash;
                    entry.world = world;
                    self.touch_mru(idx);
                    return Ok(self.entries.last().and_then(|e| e.world.as_ref()));
                }
            }
        }

        let (byte_len, content_hash, mut world) = match read_slot_bytes(store, target)? {
            None => (0, 0, None),
            Some(bytes) => {
                let len = bytes.len();
                let hash = fnv1a_64(&bytes);
                let decoded = decode_world_view(&bytes, expected_identity);
                self.decode_count = self.decode_count.saturating_add(1);
                (len, hash, decoded)
            }
        };
        if let Some(ref mut w) = world {
            w.databases.attach_boot_static_from(live_databases);
        }
        if self.entries.len() >= MAX_SAVE_READ_CACHE_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(SaveReadCacheEntry {
            slot_key,
            expected_identity: expected_identity.to_owned(),
            store_revision: store_rev,
            verified_epoch: tick_epoch,
            byte_len,
            content_hash,
            world,
        });
        Ok(self.entries.last().and_then(|e| e.world.as_ref()))
    }
}

/// Inspects only the [`SaveHeader`] of a saved slot (e.g., for host/UI slot lists), skipping
/// full `world`/`vm`/`scene`/`pictures`/`audio` deserialization.
pub fn inspect_slot_header(
    store: &dyn SaveStore,
    target: &SaveSlotRef,
    expected_identity: &str,
) -> Result<Option<SaveHeader>, SaveError> {
    let Some(bytes) = read_slot_bytes(store, target)? else {
        return Ok(None);
    };
    Ok(decode_header_view(&bytes, expected_identity))
}

/// Parses WOLF opcode `220` (`[mode, slot_or_path]`: `0` = Save, `1` = Load).
pub fn parse_save_command_220(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
) -> Result<SaveRequest, SaveError> {
    if cmd.opcode != 220 || cmd.args.len() != 2 || !cmd.strings.is_empty() {
        return Err(SaveError::InvalidCommand {
            opcode: cmd.opcode,
            reason: format!(
                "220 expects 2 args and 0 strings, got {} args / {} strings",
                cmd.args.len(),
                cmd.strings.len()
            ),
        });
    }
    let target = resolve_save_target(world, ctx, cmd.args[1])?;
    match cmd.args[0] {
        0 => Ok(SaveRequest::Save { target }),
        1 => Ok(SaveRequest::Load { target }),
        other => Err(SaveError::InvalidCommand {
            opcode: 220,
            reason: format!("unsupported 220 mode {other} (expected 0=save or 1=load)"),
        }),
    }
}

/// Resolves a `221` save-read target. In [`ExecutionMode::Compat`], an empty/whitespace string
/// path or negative slot number returns `Ok((None, Some(warning)))` so `221` degrades cleanly to
/// `0` / `""` (matching native WOLF missing-file reads). Path-traversal and protected `BasicData/`
/// targets remain strictly rejected in ALL modes.
fn resolve_read_save_target_221(
    world: &WorldState,
    ctx: VarContext,
    operand: i32,
) -> Result<(Option<SaveSlotRef>, Option<String>), SaveError> {
    if let Ok(str_addr) = decode_string_address(operand, ctx.common_event) {
        let raw = world.read_string_with_ctx(str_addr, ctx)?;
        if raw.trim().is_empty() {
            if world.execution_mode == ExecutionMode::Compat {
                return Ok((
                    None,
                    Some("221 empty save path target; returning default 0/\"\"".into()),
                ));
            }
            return Err(SaveError::InvalidTarget(raw));
        }
        let normalized = normalize_save_key(&raw)?;
        return Ok((Some(SaveSlotRef::Named(normalized)), None));
    }
    if let Some(db) = DatabaseAddress::decode(operand)
        && let Ok(DatabaseValue::Text(raw)) = world.databases.read_value(db)
    {
        if raw.trim().is_empty() {
            if world.execution_mode == ExecutionMode::Compat {
                return Ok((
                    None,
                    Some("221 empty save path target; returning default 0/\"\"".into()),
                ));
            }
            return Err(SaveError::InvalidTarget(raw));
        }
        let normalized = normalize_save_key(&raw)?;
        return Ok((Some(SaveSlotRef::Named(normalized)), None));
    }
    let slot = world.resolve_operand(operand, ctx)?;
    if slot < 0 {
        if world.execution_mode == ExecutionMode::Compat {
            return Ok((
                None,
                Some(format!(
                    "221 negative save slot {slot}; returning default 0/\"\""
                )),
            ));
        }
        return Err(SaveError::InvalidTarget(format!(
            "negative save slot {slot}"
        )));
    }
    if slot == 0 {
        Ok((Some(SaveSlotRef::Named("Save/SaveData".to_owned())), None))
    } else {
        Ok((Some(SaveSlotRef::Numbered(slot as u32)), None))
    }
}

/// Executes WOLF opcode `221` (Read variable/string from a saved slot without loading the slot).
///
/// Wire args: `[dst, slot_or_path, var_selector, indirect_flag (0|1)]`.
/// Missing or foreign-game slots yield `0` (numeric dst) or `""` (string dst) per `native_control.rs:326-342`.
pub fn execute_read_save_var_221(
    cmd: &RawCommand,
    world: &mut WorldState,
    ctx: VarContext,
    store: Option<&dyn SaveStore>,
    game_identity: &str,
) -> Result<(), SaveError> {
    execute_read_save_var_221_with_warning(cmd, world, ctx, store, game_identity).map(|_| ())
}

/// Executes WOLF opcode `221`, returning an optional non-fatal warning message when
/// [`ExecutionMode::Compat`] degrades an empty/whitespace save path or negative slot to `0`/`""`.
pub fn execute_read_save_var_221_with_warning(
    cmd: &RawCommand,
    world: &mut WorldState,
    ctx: VarContext,
    store: Option<&dyn SaveStore>,
    game_identity: &str,
) -> Result<Option<String>, SaveError> {
    execute_read_save_var_221_cached(cmd, world, ctx, store, game_identity, None)
}

/// Executes WOLF opcode `221` using an optional [`SaveReadCache`] so repeated reads against the
/// same save slot reuse the cached world-only decode without re-parsing JSON.
pub fn execute_read_save_var_221_cached(
    cmd: &RawCommand,
    world: &mut WorldState,
    ctx: VarContext,
    store: Option<&dyn SaveStore>,
    game_identity: &str,
    cache: Option<&mut SaveReadCache>,
) -> Result<Option<String>, SaveError> {
    let indirect_flag = cmd.args.get(3).copied().unwrap_or(0);
    if cmd.opcode != 221
        || !(3..=4).contains(&cmd.args.len())
        || !matches!(indirect_flag, 0 | 1)
        || !cmd.strings.is_empty()
    {
        return Err(SaveError::InvalidCommand {
            opcode: cmd.opcode,
            reason: format!("invalid 221 operands {:?}", cmd.args),
        });
    }
    let dst_raw = cmd.args[0];
    let (target, warning) = resolve_read_save_target_221(world, ctx, cmd.args[1])?;
    let selector = if indirect_flag == 1 {
        world.resolve_operand(cmd.args[2], ctx)?
    } else {
        cmd.args[2]
    };

    let owned_world: Option<WorldState>;
    let saved_world: Option<&WorldState> = match (store, target.as_ref()) {
        (Some(s), Some(t)) => {
            if let Some(c) = cache {
                c.get_or_load_world(s, t, game_identity, &world.databases)?
            } else {
                owned_world = match read_slot_bytes(s, t)? {
                    Some(bytes) => {
                        let mut w = decode_world_view(&bytes, game_identity);
                        if let Some(ref mut decoded) = w {
                            decoded.databases.attach_boot_static_from(&world.databases);
                        }
                        w
                    }
                    None => None,
                };
                owned_world.as_ref()
            }
        }
        _ => None,
    };

    if let Some(db_dst) = DatabaseAddress::decode(dst_raw) {
        let is_text = matches!(
            world.databases.read_value(db_dst),
            Ok(DatabaseValue::Text(_))
        );
        let value = if is_text {
            DatabaseValue::Text(match saved_world {
                Some(saved) => read_saved_string(saved, selector, ctx, world.execution_mode)?,
                None => String::new(),
            })
        } else {
            DatabaseValue::Number(match saved_world {
                Some(saved) => read_saved_number(saved, selector, ctx, world.execution_mode)?,
                None => 0,
            })
        };
        world.databases.write_mutable(db_dst, value)?;
    } else {
        match decode_string_address(dst_raw, ctx.common_event) {
            Ok(dst_str) => {
                let text = match saved_world {
                    Some(saved) => read_saved_string(saved, selector, ctx, world.execution_mode)?,
                    None => String::new(),
                };
                world.write_string(dst_str, text)?;
            }
            Err(ArithmeticError::MissingCommonContext(_))
                if world.execution_mode == ExecutionMode::Compat => {}
            Err(_) => match decode_numeric_address(dst_raw, ctx.common_event) {
                Ok(dst_num) => {
                    let value = match saved_world {
                        Some(saved) => {
                            read_saved_number(saved, selector, ctx, world.execution_mode)?
                        }
                        None => 0,
                    };
                    world.write_number(dst_num, value, ctx)?;
                }
                Err(ArithmeticError::MissingCommonContext(_))
                    if world.execution_mode == ExecutionMode::Compat => {}
                Err(err) => return Err(err.into()),
            },
        }
    }
    Ok(warning)
}

/// Executes WOLF opcode `222` (Patch a variable/string directly inside an existing saved slot).
///
/// Wire args: `[src, slot_or_path, var_selector, indirect_flag (0|1)]`.
/// Fails with [`SaveError::MissingOrForeignSlot`] if the target slot does not exist or belongs
/// to another game (matching `native_control.rs:358-361`).
pub fn execute_write_save_var_222(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
    store: Option<&mut (dyn SaveStore + '_)>,
    game_identity: &str,
) -> Result<(), SaveError> {
    execute_write_save_var_222_cached(cmd, world, ctx, store, game_identity, None)
}

/// Executes WOLF opcode `222` and invalidates the patched slot in `cache` if provided.
pub fn execute_write_save_var_222_cached(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
    store: Option<&mut (dyn SaveStore + '_)>,
    game_identity: &str,
    cache: Option<&mut SaveReadCache>,
) -> Result<(), SaveError> {
    let indirect_flag = cmd.args.get(3).copied().unwrap_or(0);
    if cmd.opcode != 222
        || !(3..=4).contains(&cmd.args.len())
        || !matches!(indirect_flag, 0 | 1)
        || !cmd.strings.is_empty()
    {
        return Err(SaveError::InvalidCommand {
            opcode: cmd.opcode,
            reason: format!("invalid 222 operands {:?}", cmd.args),
        });
    }
    let store = store.ok_or(SaveError::MissingSaveStore)?;
    let src_raw = cmd.args[0];
    let target = resolve_save_target(world, ctx, cmd.args[1])?;
    let selector = if indirect_flag == 1 {
        world.resolve_operand(cmd.args[2], ctx)?
    } else {
        cmd.args[2]
    };
    if world.execution_mode == ExecutionMode::Compat
        && ctx.common_event.is_none()
        && (1_600_000..=1_699_999).contains(&selector)
    {
        return Ok(());
    }

    let mut snapshot = if let Some(existing) = load_snapshot(&*store, &target, game_identity)? {
        existing
    } else if read_slot_bytes(&*store, &target)?.is_none() {
        // Official SilverSecond WOLF spec: `222` targeting an absent save slot/path
        // automatically creates a fresh default save file before applying the patch.
        // Seed native boot `Sys[N]` defaults (key bindings `Sys[52..=57]`, audio volumes
        // `Sys[100..=102]`, UI coords `Sys[1..=4]`, etc.) so subsequent `op=221` reads from a
        // freshly created settings file (e.g. `SaveData99.sav`) never wipe bindings or mute audio.
        let vw = u32::try_from(world.systems.number(116))
            .ok()
            .filter(|&w| w > 0)
            .unwrap_or(320);
        let vh = u32::try_from(world.systems.number(117))
            .ok()
            .filter(|&h| h > 0)
            .unwrap_or(240);
        let tile_size = {
            let t = world.systems.number(118);
            if t > 0 { t } else { 32 }
        };
        let mut fresh_world = WorldState::new();
        fresh_world.apply_native_boot_sys_defaults([vw, vh], tile_size);
        for &slot in &[115_i32, 119, 141] {
            let v = world.systems.number(slot);
            if v != 0 {
                fresh_world.systems.set_number(slot, v);
            }
        }
        fresh_world
            .databases
            .init_default_mutable_from(&world.databases);
        EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: game_identity.to_owned(),
                map_id: world.active_map_id.unwrap_or(0),
                tick_count: 0,
                player_tile: [0, 0],
                variable_patch_only: true,
            },
            world: fresh_world,
            vm: Vm::default(),
            scene: None,
            pictures: PictureManager::new(vw, vh)
                .unwrap_or_else(|_| PictureManager::new(320, 240).expect("320x240 is valid")),
            audio: AudioController::new(),
        }
    } else {
        // Non-destructive guard: never overwrite an existing foreign-game or corrupt file.
        return Err(SaveError::MissingOrForeignSlot(target.canonical_path()));
    };
    snapshot
        .world
        .databases
        .attach_boot_static_from(&world.databases);

    if let Some(db_dst) = DatabaseAddress::decode(selector) {
        let value = if let Ok(src_str) = decode_string_address(src_raw, ctx.common_event) {
            DatabaseValue::Text(world.read_string_with_ctx(src_str, ctx)?)
        } else if let Some(src_db) = DatabaseAddress::decode(src_raw) {
            match world.databases.read_value(src_db) {
                Ok(val) => val,
                Err(err)
                    if world.execution_mode == ExecutionMode::Compat
                        && matches!(
                            err,
                            WorldError::InvalidField { .. }
                                | WorldError::MissingCell(_)
                                | WorldError::MissingType { .. }
                                | WorldError::MissingBank(_)
                        ) =>
                {
                    match snapshot.world.databases.value_before_mutable_write(db_dst)? {
                        DatabaseValue::Text(_) => DatabaseValue::Text(String::new()),
                        DatabaseValue::Number(_) => DatabaseValue::Number(0),
                    }
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            DatabaseValue::Number(world.resolve_operand(src_raw, ctx)?)
        };
        snapshot.world.databases.write_mutable(db_dst, value)?;
    } else if let Ok(dst_str) = decode_string_address(selector, ctx.common_event) {
        // Native GamePro `0xa0a700 -> 0xa0a756` (`CEvent::GetStringVar` -> `0x9d0870`):
        // destination is a string variable; source may be a string variable OR a DB cell (`1_0xx`/`1_1xx`/`1_3xx`).
        let value = world.read_encoded_as_text(src_raw, ctx)?;
        snapshot.world.write_string(dst_str, value)?;
    } else {
        let value = world.resolve_operand(src_raw, ctx)?;
        let dst_num = decode_numeric_address(selector, ctx.common_event)?;
        snapshot.world.write_number(dst_num, value, ctx)?;
    }

    save_snapshot(store, &target, &snapshot)?;
    if let Some(c) = cache {
        c.invalidate_slot(&target);
    }
    Ok(())
}

fn read_saved_number(
    saved: &WorldState,
    selector: i32,
    ctx: VarContext,
    mode: ExecutionMode,
) -> Result<i32, SaveError> {
    // IDA `native_save_payload.rs:183` / `native_control.rs:682`:
    // `Sys[24]` (`9_000_024`) is WOLF's save-slot-exists sentinel (`1` on any valid
    // existing snapshot; `221` already returns `0` on missing/foreign slots).
    if selector == 9_000_024 {
        return Ok(1);
    }
    let addr = match decode_address(selector, ctx.common_event) {
        Ok(addr) => addr,
        Err(ArithmeticError::MissingCommonContext(_)) if mode == ExecutionMode::Compat => {
            return Ok(0);
        }
        Err(err) => return Err(err.into()),
    };
    Ok(saved.read_number(addr, ctx)?)
}

fn read_saved_string(
    saved: &WorldState,
    selector: i32,
    ctx: VarContext,
    mode: ExecutionMode,
) -> Result<String, SaveError> {
    match decode_string_address(selector, ctx.common_event) {
        Ok(str_addr) => return Ok(saved.read_string_with_ctx(str_addr, ctx)?),
        Err(ArithmeticError::MissingCommonContext(_)) if mode == ExecutionMode::Compat => {
            return Ok(String::new());
        }
        Err(_) => {}
    }
    let saved_mode = saved.execution_mode;
    if saved_mode != mode
        && mode == ExecutionMode::Compat
        && let Err(ArithmeticError::MissingCommonContext(_)) =
            decode_address(selector, ctx.common_event)
    {
        return Ok("0".to_owned());
    }
    Ok(saved.read_encoded_as_text(selector, ctx)?)
}

fn normalize_save_key(raw: &str) -> Result<String, SaveError> {
    let cleaned = raw.trim().replace('\\', "/");
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains(':')
        || cleaned.contains('\0')
    {
        return Err(SaveError::InvalidTarget(raw.to_owned()));
    }
    let mut parts = Vec::new();
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err(SaveError::InvalidTarget(raw.to_owned())),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(SaveError::InvalidTarget(raw.to_owned()));
    }
    let joined = parts.join("/");
    let lower = joined.to_ascii_lowercase();
    if lower.starts_with("basicdata/") || lower.starts_with("data/basicdata/") {
        return Err(SaveError::InvalidTarget(raw.to_owned()));
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::InMemorySaveStore;
    use wolf_data::Span;

    fn raw_cmd(opcode: u32, args: Vec<i32>) -> RawCommand {
        RawCommand {
            span: Span::new(0, 0),
            opcode,
            args,
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        }
    }

    fn make_snapshot(identity: &str, v5: i32, s2: &str) -> EngineSnapshot {
        let mut world = WorldState::new();
        world.globals.set_number(5, v5);
        world.globals.set_string(2, s2.to_owned()).unwrap();
        world.commons.set_number(100, 777);
        EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: identity.to_owned(),
                map_id: 3,
                tick_count: 1200,
                player_tile: [4, 5],
                variable_patch_only: false,
            },
            world,
            vm: Vm::default(),
            scene: None,
            pictures: PictureManager::new(320, 240).unwrap(),
            audio: AudioController::new(),
        }
    }

    #[test]
    fn snapshot_encode_decode_header_and_identity_isolation() {
        let mut store = InMemorySaveStore::new();
        let snap = make_snapshot("WolfQuest", 42, "Chapter 2");
        save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

        let hdr = inspect_slot_header(&store, &SaveSlotRef::Numbered(1), "WolfQuest")
            .unwrap()
            .unwrap();
        assert_eq!(hdr.map_id, 3);
        assert_eq!(hdr.tick_count, 1200);
        assert_eq!(hdr.player_tile, [4, 5]);

        // Foreign game identity is safely treated as absent
        assert!(
            load_snapshot(&store, &SaveSlotRef::Numbered(1), "OtherGame")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn opcodes_220_221_222_read_patch_and_missing_slot_defaults() {
        let mut store = InMemorySaveStore::new();
        let snap = make_snapshot("WolfQuest", 1234, "Town Square");
        save_snapshot(&mut store, &SaveSlotRef::Numbered(2), &snap).unwrap();

        let mut world = WorldState::new();
        let ctx = VarContext::default();

        // 220 parse check (save slot 2, load slot 2, slot 0 -> Save/SaveData)
        assert_eq!(
            parse_save_command_220(&raw_cmd(220, vec![0, 2]), &world, ctx).unwrap(),
            SaveRequest::Save {
                target: SaveSlotRef::Numbered(2)
            }
        );
        assert_eq!(
            parse_save_command_220(&raw_cmd(220, vec![1, 0]), &world, ctx).unwrap(),
            SaveRequest::Load {
                target: SaveSlotRef::Named("Save/SaveData".into())
            }
        );

        // 221 read numeric V[5] and string S[2] from slot 2 into live V[10] / S[10]
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_010, 2, 2_000_005, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.number(10), 1234);

        execute_read_save_var_221(
            &raw_cmd(221, vec![3_000_010, 2, 3_000_002, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.string(10), "Town Square");

        // 221 on missing slot 9 writes 0 / "" without failing
        world.globals.set_number(10, 99);
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_010, 9, 2_000_005, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.number(10), 0);

        // 222 patches V[5] = 5678 and S[2] = "Castle" inside slot 2
        world.globals.set_number(20, 5678);
        world.globals.set_string(20, "Castle".into()).unwrap();
        execute_write_save_var_222(
            &raw_cmd(222, vec![2_000_020, 2, 2_000_005, 0]),
            &world,
            ctx,
            Some(&mut store),
            "WolfQuest",
        )
        .unwrap();
        execute_write_save_var_222(
            &raw_cmd(222, vec![3_000_020, 2, 3_000_002, 0]),
            &world,
            ctx,
            Some(&mut store),
            "WolfQuest",
        )
        .unwrap();

        // Re-read patched values via 221
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_011, 2, 2_000_005, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        execute_read_save_var_221(
            &raw_cmd(221, vec![3_000_011, 2, 3_000_002, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.number(11), 5678);
        assert_eq!(world.globals.string(11), "Castle");

        // 221 on Sys[24] (`9_000_024`) returns `1` for existing valid slot, `0` for missing or foreign slot!
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_012, 2, 9_000_024, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.number(12), 1);

        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_012, 9, 9_000_024, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.number(12), 0);

        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_012, 2, 9_000_024, 0]),
            &mut world,
            ctx,
            Some(&store),
            "OtherGame",
        )
        .unwrap();
        assert_eq!(world.globals.number(12), 0);

        // 222 on an absent slot auto-creates a valid save file with matching game identity
        // (matching native WOLF SaveData99.sav / System.sav settings initialization).
        execute_write_save_var_222(
            &raw_cmd(222, vec![2_000_020, 99, 2_000_008, 0]),
            &world,
            ctx,
            Some(&mut store),
            "WolfQuest",
        )
        .unwrap();
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_013, 99, 2_000_008, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.number(13), 5678);
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_014, 99, 9_000_024, 0]),
            &mut world,
            ctx,
            Some(&store),
            "WolfQuest",
        )
        .unwrap();
        assert_eq!(world.globals.number(14), 1);

        // 222 on an existing foreign-game slot still refuses to overwrite it!
        assert!(matches!(
            execute_write_save_var_222(
                &raw_cmd(222, vec![2_000_020, 2, 2_000_005, 0]),
                &world,
                ctx,
                Some(&mut store),
                "OtherGame",
            ),
            Err(SaveError::MissingOrForeignSlot(_))
        ));
    }

    #[test]
    fn snapshot_encodes_and_decodes_populated_map_events_tuple_keys() {
        let mut world = WorldState::new();
        let mut slots = crate::world::Slots::new();
        slots.set_number(0, 42);
        slots.set_string(5, "unlocked".into()).unwrap();
        world.map_events.insert((1, 2), slots.clone());
        world.map_events.insert((7, 14), slots);

        let snap = EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: "CrookedTest".into(),
                map_id: 1,
                tick_count: 3776,
                player_tile: [12, 8],
                variable_patch_only: false,
            },
            world,
            vm: Vm::default(),
            scene: None,
            pictures: PictureManager::new(320, 240).unwrap(),
            audio: AudioController::default(),
        };

        let bytes = snap.encode().expect("snapshot with map_events must encode to JSON");
        let decoded = EngineSnapshot::decode(&bytes).expect("snapshot with map_events must decode");
        assert_eq!(decoded.world.map_events.len(), 2);
        assert_eq!(decoded.world.map_events[&(1, 2)].number(0), 42);
        assert_eq!(decoded.world.map_events[&(1, 2)].string(5), "unlocked");
        assert_eq!(decoded.world.map_events[&(7, 14)].number(0), 42);
    }

    #[test]
    fn sparse_static_databases_omit_unmodified_tables_support_221_fallback_and_222_user_patch() {
        use crate::arithmetic::DatabaseKind;
        use wolf_data::{Database, DatabaseRow, DatabaseType, TextEncoding, WolfString};

        let ws = |s: &str| WolfString {
            span: Span::new(0, 0),
            raw: s.as_bytes().to_vec(),
            text: s.to_owned(),
            encoding: TextEncoding::Utf8,
        };
        let make_type = |rows: Vec<(i32, &str)>| DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000, 2000],
            rows: rows
                .into_iter()
                .map(|(n, s)| DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![n],
                    strings: vec![ws(s)],
                })
                .collect(),
        };

        // Build User DB with 3 tables:
        // - Table 0: 120 unmodified rows carrying a distinct sentinel payload
        // - Table 1: will be mutated before saving (`row 0 -> 999`)
        // - Table 2: remains unmodified even after `222` patches Table 0
        let big_rows: Vec<(i32, &str)> = (0..120).map(|i| (100 + i, "UNMODIFIED_STATIC_SENTINEL")).collect();
        let user_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![
                make_type(big_rows),
                make_type(vec![(200, "UserTable1Boot")]),
                make_type(vec![(300, "TABLE2_NEVER_DIRTY_SENTINEL")]),
            ],
            terminator: 0xC4,
        };
        let sys_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![make_type(vec![(7, "SYS_STATIC_SENTINEL")])],
            terminator: 0xC4,
        };
        let mut_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![make_type(vec![(50, "CdbLive")])],
            terminator: 0xC4,
        };

        let mut world = WorldState::new();
        world.databases.load(DatabaseKind::System, &sys_db, None).unwrap();
        world.databases.load(DatabaseKind::User, &user_db, None).unwrap();
        world.databases.load(DatabaseKind::Mutable, &mut_db, None).unwrap();
        world.databases.freeze_boot_static_baseline();
        let boot_baseline = world.databases.boot_static_baseline();

        // Mutate ONLY User table 1 (`row 0, field 0 = 999`)
        world
            .databases
            .write_mutable(
                DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 1,
                    row: 0,
                    field: 0,
                },
                DatabaseValue::Number(999),
            )
            .unwrap();
        assert!(!world.databases.is_static_table_dirty(DatabaseKind::User, 0));
        assert!(world.databases.is_static_table_dirty(DatabaseKind::User, 1));

        // Save snapshot into Slot 1
        let mut store = InMemorySaveStore::new();
        let snap = EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: "SparseDbTest".into(),
                map_id: 0,
                tick_count: 100,
                player_tile: [1, 1],
                variable_patch_only: false,
            },
            world: world.clone_for_snapshot(),
            vm: Vm::default(),
            scene: None,
            pictures: PictureManager::new(320, 240).unwrap(),
            audio: AudioController::new(),
        };
        let raw_bytes = snap.encode().unwrap();
        let raw_text = String::from_utf8_lossy(&raw_bytes);
        assert!(
            !raw_text.contains("UNMODIFIED_STATIC_SENTINEL"),
            "unmodified User table 0 must be omitted from encoded snapshot"
        );
        assert!(
            !raw_text.contains("SYS_STATIC_SENTINEL"),
            "unmodified System table 0 must be omitted from encoded snapshot"
        );
        assert!(raw_text.contains("UserTable1Boot"));
        assert!(raw_text.contains("CdbLive"));
        save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

        // Later live gameplay mutates User table 0 (`row 0 -> 555`) AFTER Slot 1 was saved!
        world
            .databases
            .write_mutable(
                DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                },
                DatabaseValue::Number(555),
            )
            .unwrap();

        // `221` reads unmodified User[0:0:0] (`1_000_000_000`), unmodified System[0:0:0] (`1_300_000_000`),
        // and mutated User[1:0:0] (`1_001_000_000`): unmodified cells must return clean BOOT values (`100`, `7`)!
        let ctx = VarContext::default();
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_010, 1, 1_000_000_000, 0]),
            &mut world,
            ctx,
            Some(&store),
            "SparseDbTest",
        )
        .unwrap();
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_011, 1, 1_001_000_000, 0]),
            &mut world,
            ctx,
            Some(&store),
            "SparseDbTest",
        )
        .unwrap();
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_013, 1, 1_300_000_000, 0]),
            &mut world,
            ctx,
            Some(&store),
            "SparseDbTest",
        )
        .unwrap();
        assert_eq!(world.globals.number(10), 100);
        assert_eq!(world.globals.number(11), 999);
        assert_eq!(world.globals.number(13), 7);

        // `222` patches unmodified User[0:0:0] inside Slot 1 to `777`!
        world.globals.set_number(30, 777);
        execute_write_save_var_222(
            &raw_cmd(222, vec![2_000_030, 1, 1_000_000_000, 0]),
            &world,
            ctx,
            Some(&mut store),
            "SparseDbTest",
        )
        .unwrap();

        // Verify `221` now observes `777`, Table 2 STILL omitted from slot bytes, and hydration restores `777` & `999`!
        execute_read_save_var_221(
            &raw_cmd(221, vec![2_000_012, 1, 1_000_000_000, 0]),
            &mut world,
            ctx,
            Some(&store),
            "SparseDbTest",
        )
        .unwrap();
        assert_eq!(world.globals.number(12), 777);

        let patched_bytes = read_slot_bytes(&store, &SaveSlotRef::Numbered(1))
            .unwrap()
            .unwrap();
        assert!(!String::from_utf8_lossy(&patched_bytes).contains("TABLE2_NEVER_DIRTY_SENTINEL"));

        let mut restored = load_snapshot(&store, &SaveSlotRef::Numbered(1), "SparseDbTest")
            .unwrap()
            .unwrap();
        restored
            .world
            .databases
            .hydrate_from_boot_static(&boot_baseline);
        assert_eq!(
            restored
                .world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            777
        );
        assert_eq!(
            restored
                .world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 1,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            999
        );
        assert_eq!(
            restored
                .world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id: 2,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            300
        );
        assert!(restored.world.databases.is_static_table_dirty(DatabaseKind::User, 0));
        assert!(restored.world.databases.is_static_table_dirty(DatabaseKind::User, 1));
        assert!(!restored.world.databases.is_static_table_dirty(DatabaseKind::User, 2));
    }

    #[test]
    fn wave9_opcode_221_empty_target_and_negative_slot_compat_vs_strict_and_security() {
        let store = InMemorySaveStore::new();
        let ctx = VarContext {
            common_event: Some(220),
            ..VarContext::default()
        };

        // 1. Compat mode: empty string target (`cself[5] == ""`) degrades to 0 / "" with warning.
        let mut compat = WorldState::new();
        compat.execution_mode = ExecutionMode::Compat;
        compat.globals.set_number(10, 999);
        compat.globals.set_string(10, "nonempty".into()).unwrap();

        let read_num_empty = raw_cmd(221, vec![2_000_010, 1_600_005, 9_000_024, 0]);
        let warn = execute_read_save_var_221_with_warning(
            &read_num_empty,
            &mut compat,
            ctx,
            Some(&store),
            "Game",
        )
        .unwrap();
        assert!(warn.is_some());
        assert_eq!(compat.globals.number(10), 0);

        let read_str_empty = raw_cmd(221, vec![3_000_010, 1_600_005, 3_000_001, 0]);
        let warn_str = execute_read_save_var_221_with_warning(
            &read_str_empty,
            &mut compat,
            ctx,
            Some(&store),
            "Game",
        )
        .unwrap();
        assert!(warn_str.is_some());
        assert_eq!(compat.globals.string(10), "");

        // Negative slot in Compat degrades to 0 with warning.
        compat.globals.set_number(10, 123);
        let read_neg_slot = raw_cmd(221, vec![2_000_010, -1, 9_000_024, 0]);
        let warn_neg = execute_read_save_var_221_with_warning(
            &read_neg_slot,
            &mut compat,
            ctx,
            Some(&store),
            "Game",
        )
        .unwrap();
        assert!(warn_neg.is_some());
        assert_eq!(compat.globals.number(10), 0);

        // 2. Security invariants: path traversal & BasicData targets remain rejected in Compat!
        for bad in ["../escape.sav", "/etc/passwd", "C:evil.sav", "BasicData/Game.dat"] {
            compat.globals.set_string(5, bad.into()).unwrap();
            let cmd = raw_cmd(221, vec![2_000_010, 3_000_005, 9_000_024, 0]);
            assert!(
                matches!(
                    execute_read_save_var_221_with_warning(&cmd, &mut compat, ctx, Some(&store), "Game"),
                    Err(SaveError::InvalidTarget(_))
                ),
                "expected InvalidTarget for {bad:?}"
            );
        }

        // 3. Strict mode: empty target and negative slot remain strict InvalidTarget errors.
        let mut strict = WorldState::new();
        strict.execution_mode = ExecutionMode::Strict;
        assert!(matches!(
            execute_read_save_var_221_with_warning(
                &read_num_empty,
                &mut strict,
                ctx,
                Some(&store),
                "Game"
            ),
            Err(SaveError::InvalidTarget(_))
        ));
        assert!(matches!(
            execute_read_save_var_221_with_warning(
                &read_neg_slot,
                &mut strict,
                ctx,
                Some(&store),
                "Game"
            ),
            Err(SaveError::InvalidTarget(_))
        ));
    }

    #[test]
    fn wave10_save_read_cache_coherence_eviction_and_burst_hits() {
        // Revisionless wrapper mimicking `WebSaveStore` / `DirSaveStore` (`revision() == None`)
        struct RevisionlessStore(InMemorySaveStore);
        impl SaveStore for RevisionlessStore {
            fn read_slot(&self, slot: u32) -> Result<Option<Vec<u8>>, HostError> {
                self.0.read_slot(slot)
            }
            fn write_slot(&mut self, slot: u32, data: &[u8]) -> Result<(), HostError> {
                self.0.write_slot(slot, data)
            }
            fn delete_slot(&mut self, slot: u32) -> Result<(), HostError> {
                self.0.delete_slot(slot)
            }
            fn list_slots(&self) -> Result<Vec<u32>, HostError> {
                self.0.list_slots()
            }
            fn read_named(&self, key: &str) -> Result<Option<Vec<u8>>, HostError> {
                self.0.read_named(key)
            }
            fn write_named(&mut self, key: &str, data: &[u8]) -> Result<(), HostError> {
                self.0.write_named(key, data)
            }
        }

        let mut saved_world = WorldState::new();
        for i in 0..68 {
            saved_world.globals.set_number(i, 1000 + i);
        }
        saved_world.globals.set_string(1, "Hero".into()).unwrap();
        let mut pics = PictureManager::new(1280, 720).unwrap();
        for id in 1..=20 {
            let show = [0, id, 0, 1, 1, 1, 255, id * 10, 0, 100, 0];
            pics.execute(150, &show, &show, "pic.png", |_| Ok([64, 64]))
                .unwrap();
        }
        let snap = EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: "DragoNokaTest".into(),
                map_id: 11,
                tick_count: 1234,
                player_tile: [10, 12],
                variable_patch_only: false,
            },
            world: saved_world,
            vm: Vm::default(),
            scene: None,
            pictures: pics,
            audio: AudioController::new(),
        };

        let mut store = RevisionlessStore(InMemorySaveStore::new());
        save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

        // inspect_slot_header uses header-only fast path cleanly
        let hdr = inspect_slot_header(&store, &SaveSlotRef::Numbered(1), "DragoNokaTest")
            .unwrap()
            .unwrap();
        assert_eq!(hdr.map_id, 11);
        assert_eq!(hdr.tick_count, 1234);

        let mut live = WorldState::new();
        let ctx = VarContext::default();
        let mut cache = SaveReadCache::new();

        // 1. Burst of 100 `op=221` reads inside a single tick -> exactly 1 JSON world decode!
        let t_burst = std::time::Instant::now();
        cache.begin_tick();
        for i in 0..100 {
            let slot_var = i % 68;
            let cmd = raw_cmd(221, vec![2_000_000 + slot_var, 1, 2_000_000 + slot_var, 0]);
            execute_read_save_var_221_cached(
                &cmd,
                &mut live,
                ctx,
                Some(&store),
                "DragoNokaTest",
                Some(&mut cache),
            )
            .unwrap();
            assert_eq!(live.globals.number(slot_var), 1000 + slot_var);
        }
        cache.end_tick();
        assert_eq!(cache.decode_count(), 1);
        // Warm cached 100× burst (revisionless store: 1 content-hash check + 99 zero-copy hits)
        let t_warm = std::time::Instant::now();
        cache.begin_tick();
        for i in 0..100 {
            let slot_var = i % 68;
            let cmd = raw_cmd(221, vec![2_000_000 + slot_var, 1, 2_000_000 + slot_var, 0]);
            execute_read_save_var_221_cached(
                &cmd,
                &mut live,
                ctx,
                Some(&store),
                "DragoNokaTest",
                Some(&mut cache),
            )
            .unwrap();
            assert_eq!(live.globals.number(slot_var), 1000 + slot_var);
        }
        cache.end_tick();
        assert_eq!(cache.decode_count(), 1);
        assert!(
            t_burst.elapsed().as_millis() < 500 && t_warm.elapsed().as_millis() < 50,
            "100x cached op=221 regression: cold={:?}, warm={:?}",
            t_burst.elapsed(),
            t_warm.elapsed()
        );

        // 2. Cross-tick page flip on unchanged revisionless store -> content hash matches, STILL 1 decode!
        cache.begin_tick();
        let read_str = raw_cmd(221, vec![3_000_005, 1, 3_000_001, 0]);
        execute_read_save_var_221_cached(
            &read_str,
            &mut live,
            ctx,
            Some(&store),
            "DragoNokaTest",
            Some(&mut cache),
        )
        .unwrap();
        cache.end_tick();
        assert_eq!(live.globals.string(5), "Hero");
        assert_eq!(cache.decode_count(), 1);

        // 3. `op=222` write invalidates cache and subsequent `221` reads patched value immediately!
        live.globals.set_number(90, 7777);
        let patch = raw_cmd(222, vec![2_000_090, 1, 2_000_000, 0]);
        execute_write_save_var_222_cached(
            &patch,
            &live,
            ctx,
            Some(&mut store),
            "DragoNokaTest",
            Some(&mut cache),
        )
        .unwrap();
        let read0 = raw_cmd(221, vec![2_000_091, 1, 2_000_000, 0]);
        execute_read_save_var_221_cached(
            &read0,
            &mut live,
            ctx,
            Some(&store),
            "DragoNokaTest",
            Some(&mut cache),
        )
        .unwrap();
        assert_eq!(live.globals.number(91), 7777);
        assert_eq!(cache.decode_count(), 2);

        // 4. External cloud import mutating the revisionless store out-of-band is detected via hash!
        let mut imported = snap.clone();
        imported.world.globals.set_number(0, 9999);
        save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &imported).unwrap();
        execute_read_save_var_221_cached(
            &read0,
            &mut live,
            ctx,
            Some(&store),
            "DragoNokaTest",
            Some(&mut cache),
        )
        .unwrap();
        assert_eq!(live.globals.number(91), 9999);
        assert_eq!(cache.decode_count(), 3);

        // 5. Bounded LRU eviction caps memory at MAX_SAVE_READ_CACHE_ENTRIES (32).
        for slot in 1..=(MAX_SAVE_READ_CACHE_ENTRIES as i32 + 10) {
            let cmd = raw_cmd(221, vec![2_000_092, slot, 9_000_024, 0]);
            execute_read_save_var_221_cached(
                &cmd,
                &mut live,
                ctx,
                Some(&store),
                "DragoNokaTest",
                Some(&mut cache),
            )
            .unwrap();
        }
        assert!(cache.len() <= MAX_SAVE_READ_CACHE_ENTRIES);
    }

    #[test]
    fn wave12_op222_db_string_operands_and_variable_patch_only_header() {
        use crate::arithmetic::DatabaseKind;
        use wolf_data::{Database, DatabaseRow, DatabaseType, TextEncoding, WolfString};

        let ws = |s: &str| WolfString {
            span: Span::new(0, 0),
            raw: s.as_bytes().to_vec(),
            text: s.to_owned(),
            encoding: TextEncoding::Utf8,
        };
        let empty_type = || DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("")],
            }],
        };

        let mut user_types: Vec<DatabaseType> = (0..=22).map(|_| empty_type()).collect();
        let mut udb22_rows: Vec<DatabaseRow> = (0..=10)
            .map(|_| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("")],
            })
            .collect();
        udb22_rows[10].strings[0] = ws("LockedLabel");
        user_types[22] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: udb22_rows,
        };
        let user_db = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: user_types,
            terminator: 0xC4,
        };

        let mut cdb_types: Vec<DatabaseType> = (0..=2).map(|_| empty_type()).collect();
        let mut cdb2_rows: Vec<DatabaseRow> = (0..=4)
            .map(|_| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![0],
                strings: vec![ws("")],
            })
            .collect();
        cdb2_rows[4].strings[0] = ws("Initial");
        cdb_types[2] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![1000, 2000],
            rows: cdb2_rows,
        };
        let cdb = Database {
            version: 0xC4,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: cdb_types,
            terminator: 0xC4,
        };

        let mut world = WorldState::new();
        world
            .databases
            .load(DatabaseKind::User, &user_db, None)
            .unwrap();
        world
            .databases
            .load(DatabaseKind::Mutable, &cdb, None)
            .unwrap();
        world
            .globals
            .set_string(1, "Save/System.sav".to_owned())
            .unwrap();
        world.globals.set_string(4, "PatchedCdb".to_owned()).unwrap();

        let mut store = InMemorySaveStore::new();
        let ctx = VarContext::default();

        // 1. `op=222` writing from `DatabaseAddress` (`1_022_001_000`) into `S[3]` (`3_000_003`)
        //    on an absent `Save/System.sav` synthesizes a `variable_patch_only == true` shell.
        let patch_db_to_str = raw_cmd(222, vec![1_022_001_000, 3_000_001, 3_000_003, 0]);
        execute_write_save_var_222(&patch_db_to_str, &world, ctx, Some(&mut store), "ZettaiTest")
            .unwrap();

        let target = SaveSlotRef::Named("Save/System.sav".into());
        let first_snap = load_snapshot(&store, &target, "ZettaiTest")
            .unwrap()
            .expect("222 must synthesize shell");
        assert!(first_snap.header.variable_patch_only);
        assert_eq!(first_snap.header.tick_count, 0);
        assert!(first_snap.scene.is_none());
        assert_eq!(first_snap.world.globals.string(3), "LockedLabel");

        // 2. Second `op=222` patch (`S[4]` -> `CDataBase[2][4][1]` `1_102_000_401`) preserves
        //    `variable_patch_only == true` and updates the mutable DB cell cleanly.
        let patch_str_to_db = raw_cmd(222, vec![3_000_004, 3_000_001, 1_102_000_401, 0]);
        execute_write_save_var_222(&patch_str_to_db, &world, ctx, Some(&mut store), "ZettaiTest")
            .unwrap();
        let second_snap = load_snapshot(&store, &target, "ZettaiTest")
            .unwrap()
            .expect("patched shell must reload");
        assert!(second_snap.header.variable_patch_only);
        assert_eq!(
            second_snap
                .world
                .databases
                .read_text(DatabaseAddress::decode(1_102_000_401).unwrap())
                .unwrap(),
            "PatchedCdb"
        );

        // 3. Full snapshot (`variable_patch_only == false`) omits the field from JSON and stays
        //    `variable_patch_only == false` even after a subsequent `222` patch.
        let full = make_snapshot("ZettaiTest", 10, "Full");
        let full_bytes = full.encode().unwrap();
        let full_json = std::str::from_utf8(&full_bytes[SAVE_MAGIC.len()..]).unwrap();
        assert!(!full_json.contains("variable_patch_only"));
        save_snapshot(&mut store, &target, &full).unwrap();
        execute_write_save_var_222(&patch_db_to_str, &world, ctx, Some(&mut store), "ZettaiTest")
            .unwrap();
        let patched_full = load_snapshot(&store, &target, "ZettaiTest")
            .unwrap()
            .expect("patched full snapshot must reload");
        assert!(!patched_full.header.variable_patch_only);
        assert_eq!(patched_full.world.globals.string(3), "LockedLabel");

        // 4. `#316` backward compatibility: legacy `SaveHeader` JSON without `variable_patch_only`.
        let legacy_header_json = r#"{"format_version":1,"game_identity":"Old","map_id":2,"tick_count":50,"player_tile":[1,2]}"#;
        let legacy_header: SaveHeader = serde_json::from_str(legacy_header_json).unwrap();
        assert!(!legacy_header.variable_patch_only);
    }

    #[test]
    fn wave13_save_221_222_map_event_cself_compat_noop_vs_strict_error() {
        let mut store = InMemorySaveStore::new();
        let snap = make_snapshot("CselfSaveGame", 10, "ok");
        save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

        let map_ctx = VarContext {
            map_id: Some(1),
            event_id: Some(3),
            common_event: None,
        };
        let read_to_cself_num = raw_cmd(221, vec![1_600_000, 1, 2_000_000, 0]);
        let read_to_cself_str = raw_cmd(221, vec![1_600_005, 1, 3_000_000, 0]);
        let write_to_cself_num = raw_cmd(222, vec![42, 1, 1_600_000, 0]);
        let write_to_cself_str = raw_cmd(222, vec![3_000_000, 1, 1_600_005, 0]);

        let mut strict = WorldState::new();
        strict.execution_mode = ExecutionMode::Strict;
        assert!(execute_read_save_var_221(
            &read_to_cself_num,
            &mut strict,
            map_ctx,
            Some(&store),
            "CselfSaveGame",
        )
        .is_err());
        assert!(execute_read_save_var_221(
            &read_to_cself_str,
            &mut strict,
            map_ctx,
            Some(&store),
            "CselfSaveGame",
        )
        .is_err());
        assert!(execute_write_save_var_222(
            &write_to_cself_num,
            &strict,
            map_ctx,
            Some(&mut store),
            "CselfSaveGame",
        )
        .is_err());
        assert!(execute_write_save_var_222(
            &write_to_cself_str,
            &strict,
            map_ctx,
            Some(&mut store),
            "CselfSaveGame",
        )
        .is_err());

        let mut compat = WorldState::new();
        compat.execution_mode = ExecutionMode::Compat;
        execute_read_save_var_221(
            &read_to_cself_num,
            &mut compat,
            map_ctx,
            Some(&store),
            "CselfSaveGame",
        )
        .unwrap();
        execute_read_save_var_221(
            &read_to_cself_str,
            &mut compat,
            map_ctx,
            Some(&store),
            "CselfSaveGame",
        )
        .unwrap();
        execute_write_save_var_222(
            &write_to_cself_num,
            &compat,
            map_ctx,
            Some(&mut store),
            "CselfSaveGame",
        )
        .unwrap();
        execute_write_save_var_222(
            &write_to_cself_str,
            &compat,
            map_ctx,
            Some(&mut store),
            "CselfSaveGame",
        )
        .unwrap();
    }

    #[test]
    fn wave13c_222_fresh_save_preserves_native_sys_defaults_and_221_boogie_man_sequence() {
        let mut store = InMemorySaveStore::new();
        let mut live = WorldState::new();
        live.apply_native_boot_sys_defaults([320, 240], 16);
        let ctx = VarContext::default();

        // 1. Simulate `The Boogie Man` `CE#400[16]`: `op=222 args=[1, 99, 2_300_001, 0]` patches
        //    1 global flag into absent `SaveData99.sav`.
        let patch_flag = raw_cmd(222, vec![1, 99, 2_300_001, 0]);
        execute_write_save_var_222(&patch_flag, &live, ctx, Some(&mut store), "BoogieMan")
            .unwrap();

        // 2. Simulate `CE#223`: `op=221` reads `Sys[24]`, `Sys[100..=102]`, `Sys[52..=57]`,
        //    `Sys[1..=4]`, `Sys[17..=20]`, `Sys[37]`, `Sys[61]`, `Sys[65]`, `Sys[125]`,
        //    `Sys[129..=130]` and `V3[1]` (`2_300_001`) back from `SaveData99.sav` into live world.
        let mut cache = SaveReadCache::default();
        let read_sys24 = raw_cmd(221, vec![2_000_000, 99, 9_000_024, 0]);
        execute_read_save_var_221_cached(
            &read_sys24,
            &mut live,
            ctx,
            Some(&store),
            "BoogieMan",
            Some(&mut cache),
        )
        .unwrap();
        assert_eq!(live.globals.number(0), 1, "Sys[24] exists sentinel");

        let read_flag = raw_cmd(221, vec![2_000_001, 99, 2_300_001, 0]);
        execute_read_save_var_221_cached(
            &read_flag,
            &mut live,
            ctx,
            Some(&store),
            "BoogieMan",
            Some(&mut cache),
        )
        .unwrap();
        assert_eq!(live.globals.number(1), 1, "patched V3[1] must round-trip");

        for slot in [
            1, 2, 3, 4, 17, 18, 19, 20, 37, 52, 53, 54, 55, 56, 57, 61, 65, 100, 101, 102, 125,
            129, 130,
        ] {
            let sys_addr = 9_000_000 + slot;
            let read_sys = raw_cmd(221, vec![sys_addr, 99, sys_addr, 0]);
            execute_read_save_var_221_cached(
                &read_sys,
                &mut live,
                ctx,
                Some(&store),
                "BoogieMan",
                Some(&mut cache),
            )
            .unwrap();
        }

        // Audio volumes & keyboard/gamepad bindings remain at WOLF native boot defaults!
        assert_eq!(
            [
                live.systems.number(52),
                live.systems.number(53),
                live.systems.number(54),
                live.systems.number(55),
                live.systems.number(56),
                live.systems.number(57),
            ],
            [144, 145, 146, 301, 302, 303]
        );
        assert_eq!(
            [
                live.systems.number(100),
                live.systems.number(101),
                live.systems.number(102),
            ],
            [100, 100, 100]
        );
        assert_eq!(
            [
                live.systems.number(1),
                live.systems.number(2),
                live.systems.number(3),
                live.systems.number(4),
            ],
            [8, 152, 160, 85]
        );
        assert_eq!(
            [
                live.systems.number(17),
                live.systems.number(18),
                live.systems.number(19),
                live.systems.number(20),
            ],
            [-1, -1, -1, -1]
        );
        assert_eq!(live.systems.number(37), 1);
        assert_eq!(live.systems.number(61), -1);
        assert_eq!(live.systems.number(65), 255);
        assert_eq!(live.systems.number(125), 5);
        assert_eq!(live.systems.number(129), 100);
        assert_eq!(live.systems.number(130), 100);

        // 3. Defense-in-depth: even if a legacy pre-Wave-13C `SaveData99.sav` contains zeroed
        //    `Sys[52..=57] == [0; 6]`, loading them via `op=221` NEVER wipes live key bindings!
        let legacy_zero_snap = EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: "BoogieMan".into(),
                map_id: 0,
                tick_count: 0,
                player_tile: [0, 0],
                variable_patch_only: true,
            },
            world: WorldState::new(),
            vm: Vm::default(),
            scene: None,
            pictures: PictureManager::new(320, 240).unwrap(),
            audio: AudioController::new(),
        };
        save_snapshot(&mut store, &SaveSlotRef::Numbered(98), &legacy_zero_snap).unwrap();
        for slot in 52..=57 {
            let sys_addr = 9_000_000 + slot;
            let read_zero = raw_cmd(221, vec![sys_addr, 98, sys_addr, 0]);
            execute_read_save_var_221(&read_zero, &mut live, ctx, Some(&store), "BoogieMan")
                .unwrap();
        }
        assert_eq!(
            [
                live.systems.number(52),
                live.systems.number(53),
                live.systems.number(54),
                live.systems.number(55),
                live.systems.number(56),
                live.systems.number(57),
            ],
            [144, 145, 146, 301, 302, 303]
        );
    }

    #[test]
    fn issue26_wolf1_three_arg_221_and_222_default_indirect_flag_to_zero() {
        let mut store = InMemorySaveStore::default();
        let mut world = WorldState::new();
        let ctx = VarContext::default();
        world.globals.set_number(10, 4242);

        // WOLF 1.x 3-arg op=222: [src=V[10], slot=1, dst_in_save=V[10]] (no 4th indirect flag).
        let write3 = raw_cmd(222, vec![2_000_010, 1, 2_000_010]);
        execute_write_save_var_222(&write3, &world, ctx, Some(&mut store), "Makai").unwrap();

        // WOLF 1.x 3-arg op=221: [dst=V[11], slot=1, src_in_save=V[10]].
        let read3 = raw_cmd(221, vec![2_000_011, 1, 2_000_010]);
        execute_read_save_var_221(&read3, &mut world, ctx, Some(&store), "Makai").unwrap();
        assert_eq!(world.globals.number(11), 4242);
    }

    #[test]
    fn phase2_sys127_skips_serializing_map_tile_overrides_in_snapshot() {
        let mut world = WorldState::new();
        let ws = |s: &str| wolf_data::WolfString {
            text: s.into(),
            raw: s.as_bytes().to_vec(),
            encoding: wolf_data::TextEncoding::Utf8,
            span: wolf_data::Span { start: 0, end: 0 },
        };
        let map = wolf_data::Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("TestMap"),
            tileset: 0,
            width: 2,
            height: 2,
            unknown: None,
            layers: 1,
            tiles_span: wolf_data::Span { start: 0, end: 0 },
            tiles: Some(vec![10, 20, 30, 40]),
            events: vec![],
        };
        let ts = wolf_data::TileSet {
            span: wolf_data::Span { start: 0, end: 0 },
            name: ws("Base"),
            images: vec![ws(""); 16],
            tags: vec![0; 64],
            flags_marker: 0xFF,
            flags: vec![0; 64],
        };
        let scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();

        // Sys[127] == 0: map tiles are serialized normally.
        let snap_keep = EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: "Sys127Test".into(),
                map_id: 0,
                tick_count: 1,
                player_tile: [0, 0],
                variable_patch_only: false,
            },
            world: world.clone(),
            vm: Vm::default(),
            scene: Some(scene.clone()),
            pictures: PictureManager::new(320, 240).unwrap(),
            audio: AudioController::new(),
        };
        let decoded_keep = EngineSnapshot::decode(&snap_keep.encode().unwrap()).unwrap();
        assert_eq!(
            decoded_keep.scene.as_ref().unwrap().tiles.as_deref(),
            Some(&[10, 20, 30, 40][..])
        );

        // Sys[127] == 1: map tile overrides are omitted from encoded snapshot (`tiles == None`).
        world.systems.set_number(127, 1);
        let snap_skip = EngineSnapshot {
            world,
            scene: Some(scene),
            ..snap_keep
        };
        let decoded_skip = EngineSnapshot::decode(&snap_skip.encode().unwrap()).unwrap();
        assert!(
            decoded_skip.scene.as_ref().unwrap().tiles.is_none(),
            "Sys[127]=1 must omit serialized map tile buffer"
        );
    }
}
