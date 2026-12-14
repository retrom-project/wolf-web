//! Platform-agnostic WOLF save/load (`220`) and cross-slot variable/string inspection &
//! patching (`221` / `222`) backed exclusively by [`crate::host::SaveStore`].
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_control.rs`: `A1EA83`, `9B3640`).
//! Contains zero `std::fs` or OS path calls; works identically on native Linux and `wasm32`.

use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, decode_address, decode_numeric_address, decode_string_address,
};
use crate::audio::AudioController;
use crate::host::{AssetHost, ExecutionMode, HostError, SaveStore};
use crate::native_sav;
use crate::picture::PictureManager;
use crate::scene::MapScene;
use crate::vm::Vm;
use crate::world::{DatabaseBank, DatabaseValue, VarContext, WorldError, WorldState};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{Read, Write};
use thiserror::Error;
use wolf_data::RawCommand;

/// 8-byte binary magic prefix identifying `wolf-web` deterministic engine snapshots.
pub const SAVE_MAGIC: &[u8; 8] = b"WLFWEB01";
/// Framing byte immediately following [`SAVE_MAGIC`] identifying an RFC 1950 zlib-compressed JSON payload.
pub const SAVE_ENCODING_ZLIB: u8 = 0x01;
/// Snapshot schema version.
pub const SAVE_FORMAT_VERSION: u32 = 1;
/// Hard decode budget (`64 MiB`) preventing unbounded save deserialization and zip-bomb OOMs.
pub const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
/// Fast zlib compression level tuned for low browser save latency with ~15–22× compression ratio.
const SAVE_COMPRESSION_LEVEL: u32 = 3;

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

fn inflate_bounded(compressed: &[u8], max_bytes: usize) -> Result<Vec<u8>, SaveError> {
    let mut decoder = ZlibDecoder::new(compressed);
    let init_cap = compressed
        .len()
        .saturating_mul(4)
        .min(1024 * 1024)
        .min(max_bytes);
    let mut inflated = Vec::with_capacity(init_cap);
    let mut limited = (&mut decoder).take(max_bytes as u64 + 1);
    limited
        .read_to_end(&mut inflated)
        .map_err(|e| SaveError::CorruptSnapshot(format!("decompress failed: {e}")))?;
    if inflated.len() > max_bytes {
        return Err(SaveError::CorruptSnapshot(
            "decompressed snapshot exceeds 64 MiB decode limit".into(),
        ));
    }
    Ok(inflated)
}

/// Extracts the UTF-8 JSON payload from a `WLFWEB01` snapshot envelope.
///
/// Supports both:
/// - Legacy uncompressed snapshots (`b"WLFWEB01{"` or ASCII whitespace before `'{'`), returning
///   a zero-copy borrowed slice (`Cow::Borrowed`);
/// - Zlib-compressed snapshots (`b"WLFWEB01\x01"` + RFC 1950 zlib stream), inflated with a strict
///   [`MAX_SNAPSHOT_BYTES`] decompression cap to reject zip bombs without OOM.
pub fn decode_snapshot_json(bytes: &[u8]) -> Result<Cow<'_, [u8]>, SaveError> {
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
    let Some(&tag) = body.first() else {
        return Err(SaveError::CorruptSnapshot("empty snapshot payload".into()));
    };
    match tag {
        SAVE_ENCODING_ZLIB => {
            let inflated = inflate_bounded(&body[1..], MAX_SNAPSHOT_BYTES)?;
            Ok(Cow::Owned(inflated))
        }
        b'{' => Ok(Cow::Borrowed(body)),
        b if b.is_ascii_whitespace() => {
            if body.iter().copied().find(|c| !c.is_ascii_whitespace()) == Some(b'{') {
                Ok(Cow::Borrowed(body))
            } else {
                Err(SaveError::CorruptSnapshot(
                    "invalid legacy JSON snapshot payload".into(),
                ))
            }
        }
        other => Err(SaveError::CorruptSnapshot(format!(
            "unsupported snapshot framing tag 0x{other:02X}"
        ))),
    }
}

impl EngineSnapshot {
    /// Serializes this snapshot into a compressed `WLFWEB01\x01` envelope.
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
        if json.len() > MAX_SNAPSHOT_BYTES {
            return Err(SaveError::CorruptSnapshot(
                "encoded snapshot exceeds 64 MiB limit".into(),
            ));
        }
        let header_len = SAVE_MAGIC.len() + 1;
        let mut out = Vec::with_capacity(header_len + (json.len() / 8).max(256));
        out.extend_from_slice(SAVE_MAGIC);
        out.push(SAVE_ENCODING_ZLIB);
        let mut encoder = ZlibEncoder::new(out, Compression::new(SAVE_COMPRESSION_LEVEL));
        encoder
            .write_all(&json)
            .map_err(|e| SaveError::CorruptSnapshot(format!("compress failed: {e}")))?;
        let out = encoder
            .finish()
            .map_err(|e| SaveError::CorruptSnapshot(format!("compress finish failed: {e}")))?;
        if out.len() > MAX_SNAPSHOT_BYTES {
            return Err(SaveError::CorruptSnapshot(
                "encoded snapshot exceeds 64 MiB limit".into(),
            ));
        }
        Ok(out)
    }

    /// Validates magic, framing, size budget, and version, decoding an [`EngineSnapshot`] from
    /// either compressed (`WLFWEB01\x01...`) or legacy uncompressed (`WLFWEB01{...}`) bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, SaveError> {
        let json = decode_snapshot_json(bytes)?;
        let snapshot: Self = serde_json::from_slice(&json)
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

/// Attempts a read-only VFS lookup for pre-bundled native `Save/*` package files (e.g.
/// `Save/SaveData99.sav`, `Save/System.sav`, `Save/SaveData`) without seeding `SaveStore`
/// (preserving clean `has_progress == false` boot semantics).
fn read_vfs_save_bytes(
    target: &SaveSlotRef,
    assets: Option<&mut (dyn AssetHost + '_)>,
) -> Option<Vec<u8>> {
    let assets = assets?;
    let canonical = target.canonical_path();
    if let Ok(bytes) = assets.read_bytes(&canonical) {
        return Some(bytes);
    }
    if let SaveSlotRef::Named(key) = target {
        if key != &canonical
            && let Ok(bytes) = assets.read_bytes(key)
        {
            return Some(bytes);
        }
        if !key.contains('/') {
            let prefixed = format!("Save/{key}");
            if let Ok(bytes) = assets.read_bytes(&prefixed) {
                return Some(bytes);
            }
        }
    }
    None
}

/// Reads raw save bytes from `store` first (user/runtime writes take precedence), falling back
/// read-only to pre-bundled VFS `Save/*` package files via `assets` when absent from `store`.
pub fn read_slot_bytes_with_assets(
    store: Option<&dyn SaveStore>,
    target: &SaveSlotRef,
    assets: Option<&mut (dyn AssetHost + '_)>,
) -> Result<Option<Vec<u8>>, SaveError> {
    if let Some(s) = store
        && let Some(bytes) = read_slot_bytes(s, target)?
    {
        return Ok(Some(bytes));
    }
    Ok(read_vfs_save_bytes(target, assets))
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

#[derive(Debug, Deserialize)]
struct VariablePatchOnlyHeaderProbe {
    #[serde(default)]
    tick_count: u64,
    #[serde(default)]
    variable_patch_only: bool,
}

#[derive(Debug, Deserialize)]
struct VariablePatchOnlyProbe {
    header: VariablePatchOnlyHeaderProbe,
    #[serde(default)]
    scene: Option<serde::de::IgnoredAny>,
}

/// Inspects a raw `WLFWEB01` snapshot (compressed `0x01` or legacy uncompressed JSON) and returns:
/// - `Some(true)` if it is a synthetic `op=222` variable-patch-only shell
///   (`header.variable_patch_only == true`, or legacy pre-Wave-12 `tick_count == 0 && scene == null`);
/// - `Some(false)` if it is a valid full gameplay snapshot;
/// - `None` if `bytes` is not a valid `WLFWEB01` snapshot envelope or fails JSON probing.
pub fn inspect_variable_patch_only(bytes: &[u8]) -> Option<bool> {
    let json = decode_snapshot_json(bytes).ok()?;
    let probe: VariablePatchOnlyProbe = serde_json::from_slice(&json).ok()?;
    Some(
        probe.header.variable_patch_only || (probe.header.tick_count == 0 && probe.scene.is_none()),
    )
}

fn decode_header_view(bytes: &[u8], expected_identity: &str) -> Option<SaveHeader> {
    if let Ok(json) = decode_snapshot_json(bytes) {
        let view: SaveHeaderView = serde_json::from_slice(&json).ok()?;
        if view.header.format_version != SAVE_FORMAT_VERSION {
            return None;
        }
        if !expected_identity.is_empty()
            && !view.header.game_identity.is_empty()
            && view.header.game_identity != expected_identity
        {
            return None;
        }
        return Some(view.header);
    }
    native_sav::inspect_native_sav_header(bytes, expected_identity)
}

fn decode_world_view(
    bytes: &[u8],
    expected_identity: &str,
    live_databases: &DatabaseBank,
) -> Option<WorldState> {
    if let Ok(json) = decode_snapshot_json(bytes) {
        let view: SaveReadView = serde_json::from_slice(&json).ok()?;
        if view.header.format_version != SAVE_FORMAT_VERSION {
            return None;
        }
        if !expected_identity.is_empty()
            && !view.header.game_identity.is_empty()
            && view.header.game_identity != expected_identity
        {
            return None;
        }
        return Some(view.world);
    }
    native_sav::decode_native_sav_world(bytes, live_databases)
}

#[derive(Debug, Clone)]
struct SaveReadCacheEntry {
    slot_key: String,
    expected_identity: String,
    has_vfs_assets: bool,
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
        store: Option<&dyn SaveStore>,
        target: &SaveSlotRef,
        expected_identity: &str,
        live_databases: &DatabaseBank,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<Option<&WorldState>, SaveError> {
        let slot_key = target.canonical_path();
        let store_rev = store.and_then(|s| s.revision());
        let has_vfs_assets = assets.is_some();
        let tick_epoch = if self.in_tick { self.epoch } else { 0 };

        if let Some(idx) = self.entries.iter().position(|e| {
            e.slot_key == slot_key
                && e.expected_identity == expected_identity
                && e.has_vfs_assets == has_vfs_assets
        }) {
            // Fast path 1: already verified during this exclusive tick borrow.
            if self.in_tick && self.entries[idx].verified_epoch == tick_epoch {
                self.touch_mru(idx);
                return Ok(self.entries.last().and_then(|e| e.world.as_ref()));
            }
            // Fast path 2: SaveStore reports an unchanged monotonic revision (or no SaveStore).
            if (store.is_none()
                || (store_rev.is_some() && self.entries[idx].store_revision == store_rev))
                && (store.is_some() || has_vfs_assets)
            {
                self.entries[idx].verified_epoch = tick_epoch;
                self.touch_mru(idx);
                return Ok(self.entries.last().and_then(|e| e.world.as_ref()));
            }

            // Cross-tick verification for revisionless stores or after an external mutation.
            match read_slot_bytes_with_assets(store, target, assets)? {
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
                    let mut world = decode_world_view(&bytes, expected_identity, live_databases);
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

        let (byte_len, content_hash, mut world) =
            match read_slot_bytes_with_assets(store, target, assets)? {
                None => (0, 0, None),
                Some(bytes) => {
                    let len = bytes.len();
                    let hash = fnv1a_64(&bytes);
                    let decoded = decode_world_view(&bytes, expected_identity, live_databases);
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
            has_vfs_assets,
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
    execute_read_save_var_221_with_assets(cmd, world, ctx, store, None, game_identity, cache)
}

/// Executes WOLF opcode `221` with optional read-only VFS fallback (`assets`) for pre-bundled
/// native WOLF `.sav` package files (`Save/SaveData99.sav`, `Save/System.sav`, `Save/SaveData`).
pub fn execute_read_save_var_221_with_assets(
    cmd: &RawCommand,
    world: &mut WorldState,
    ctx: VarContext,
    store: Option<&dyn SaveStore>,
    assets: Option<&mut (dyn AssetHost + '_)>,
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
    let saved_world: Option<&WorldState> = match target.as_ref() {
        Some(t) if store.is_some() || assets.is_some() => {
            if let Some(c) = cache {
                c.get_or_load_world(store, t, game_identity, &world.databases, assets)?
            } else {
                owned_world = match read_slot_bytes_with_assets(store, t, assets)? {
                    Some(bytes) => {
                        let mut w = decode_world_view(&bytes, game_identity, &world.databases);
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
    execute_write_save_var_222_with_assets(cmd, world, ctx, store, None, game_identity, cache)
}

/// Executes WOLF opcode `222`, preserving any pre-bundled native `.sav` file from `assets` on
/// first copy-on-write patch into `store` so unpatched settings/flags survive intact.
pub fn execute_write_save_var_222_with_assets(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
    store: Option<&mut (dyn SaveStore + '_)>,
    assets: Option<&mut (dyn AssetHost + '_)>,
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
        // Official SilverSecond WOLF spec: `222` targeting an absent save slot/path either copies
        // on write from a pre-bundled native `.sav` in VFS (preserving existing variables like
        // language/anti-tamper keys) or creates a fresh default save file before applying the patch.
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
        let (base_map_id, base_world) = if let Some(native_bytes) =
            read_vfs_save_bytes(&target, assets)
            && let Some(decoded) = native_sav::decode_native_sav(&native_bytes, &world.databases)
        {
            (decoded.map_id, decoded.world)
        } else {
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
            (world.active_map_id.unwrap_or(0), fresh_world)
        };
        EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: game_identity.to_owned(),
                map_id: base_map_id,
                tick_count: 0,
                player_tile: [0, 0],
                variable_patch_only: true,
            },
            world: base_world,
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
                    match snapshot
                        .world
                        .databases
                        .value_before_mutable_write(db_dst)?
                    {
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
mod tests;
