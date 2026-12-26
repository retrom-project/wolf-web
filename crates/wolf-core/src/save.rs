//! Platform-agnostic WOLF save/load (`220`) and cross-slot variable/string inspection &
//! patching (`221` / `222`) backed exclusively by [`crate::host::SaveStore`].
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_control.rs`: `A1EA83`, `9B3640`).
//! Contains zero `std::fs` or OS path calls; works identically on native Linux and `wasm32`.

mod cache;
mod commands;

pub use cache::{MAX_SAVE_READ_CACHE_ENTRIES, SaveReadCache};
pub(crate) use commands::{SaveWrite222Env, execute_write_save_var_222_with_ctx};
pub use commands::{
    execute_read_save_var_221, execute_read_save_var_221_cached,
    execute_read_save_var_221_with_assets, execute_read_save_var_221_with_warning,
    execute_write_save_var_222, execute_write_save_var_222_cached,
    execute_write_save_var_222_with_assets, parse_save_command_220,
};

use crate::arithmetic::{ArithmeticError, DatabaseAddress, decode_string_address};
use crate::audio::AudioController;
use crate::host::{AssetHost, HostError, SaveStore};
use crate::native_sav;
use crate::picture::PictureManager;
use crate::scene::MapScene;
use crate::vm::{FiberKind, FiberWait, Vm};
use crate::world::{DatabaseBank, DatabaseValue, VarContext, WorldError, WorldState};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{Read, Write};
use thiserror::Error;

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

/// Provenance of a decoded [`SaveHeader`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveOrigin {
    /// Deterministic `wolf-web` `WLFWEB01` engine snapshot.
    #[default]
    WolfWeb,
    /// PC WOLF RPG Editor native binary `.sav` file (`sub_99A710`).
    NativeSav,
}

/// Lightweight metadata stored inside every [`EngineSnapshot`] for save-menu slot inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveHeader {
    pub format_version: u32,
    pub game_identity: String,
    /// Provenance of this header (`WolfWeb` for `WLFWEB01` snapshots; `NativeSav` for PC `.sav`).
    #[serde(default)]
    pub origin: SaveOrigin,
    /// Original header title stored inside a PC native `.sav` file (absent on `WolfWeb` saves).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sav_title: Option<String>,
    pub map_id: u32,
    pub tick_count: u64,
    pub player_tile: [i32; 2],
    /// `true` when this snapshot was synthesized solely as an empty shell for `op=222`
    /// variable patching (never written by a full `op=220` gameplay save), or when a native
    /// `.sav` has no active map (`map_id == -1`, e.g. `System.sav` / `SaveData99.sav`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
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

    /// Returns `true` when this snapshot carries an active mid-event VM call stack or blocking
    /// mid-event wait (message, choice, text input, key wait, move-route wait, or camera scroll)
    /// that PC native WOLF `.sav` files cannot serialize.
    ///
    /// Returns `false` for:
    /// - Idle map top-level loops (no live foreground `Main` fiber and no fiber suspended on a
    ///   blocking mid-event wait; background parallel fibers in `Ready`/`Ticks`/`Retry` respawn
    ///   naturally on load);
    /// - Native `op=220` save trigger points (`vm.pending_save_request` is `SaveRequest::Save`,
    ///   or a `Main` fiber yielded specifically for `op=220` commit with `FiberWait::Retry` and
    ///   no active transition/picture gate).
    pub fn has_active_mid_event_stack(&self) -> bool {
        if matches!(self.vm.pending_save_request, Some(SaveRequest::Save { .. })) {
            return false;
        }
        let pic_blocking = self.pictures.transition_active() || self.pictures.vm_blocked();
        for fiber in self.vm.fibers() {
            if fiber.stack.is_empty() || matches!(fiber.wait, FiberWait::Done | FiberWait::Fault(_))
            {
                continue;
            }
            if is_blocking_mid_event_wait(&fiber.wait) {
                return true;
            }
            if fiber.kind == FiberKind::Main {
                if matches!(fiber.wait, FiberWait::Retry) && !pic_blocking {
                    // `op=220` Save sets `FiberWait::Retry` before yielding to `commit_post_vm_requests`
                    // (which consumes `pending_save_request` before calling `create_snapshot` and
                    // strips transient transitions). Treat that clean native save point as non-lossy.
                    continue;
                }
                return true;
            }
        }
        false
    }
}

const fn is_blocking_mid_event_wait(wait: &FiberWait) -> bool {
    matches!(
        wait,
        FiberWait::Message(_)
            | FiberWait::Choice(_)
            | FiberWait::TextInput { .. }
            | FiberWait::Input { .. }
            | FiberWait::MoveRoute
            | FiberWait::MoveRouteActor(_)
            | FiberWait::CameraScroll
    )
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
    let Ok(snapshot) = EngineSnapshot::decode(&bytes) else {
        return Ok(None);
    };
    if !expected_identity.is_empty()
        && !snapshot.header.game_identity.is_empty()
        && snapshot.header.game_identity != expected_identity
    {
        return Ok(None);
    }
    Ok(Some(snapshot))
}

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

fn decode_header_view(
    bytes: &[u8],
    expected_identity: &str,
    text_encoding: wolf_data::TextEncoding,
) -> Option<SaveHeader> {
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
    native_sav::inspect_native_sav_header_with_encoding(bytes, text_encoding)
}

fn decode_world_view(
    bytes: &[u8],
    expected_identity: &str,
    live_databases: &DatabaseBank,
    text_encoding: wolf_data::TextEncoding,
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
    native_sav::decode_native_sav_world_with_encoding(bytes, live_databases, text_encoding)
}

/// Inspects only the [`SaveHeader`] of a saved slot (e.g., for host/UI slot lists), skipping
/// full `world`/`vm`/`scene`/`pictures`/`audio` deserialization.
pub fn inspect_slot_header(
    store: &dyn SaveStore,
    target: &SaveSlotRef,
    expected_identity: &str,
) -> Result<Option<SaveHeader>, SaveError> {
    inspect_slot_header_with_encoding(
        store,
        target,
        expected_identity,
        wolf_data::TextEncoding::Auto,
    )
}

/// Inspects only the [`SaveHeader`] of a saved slot using explicit `text_encoding` for native `.sav`.
pub fn inspect_slot_header_with_encoding(
    store: &dyn SaveStore,
    target: &SaveSlotRef,
    expected_identity: &str,
    text_encoding: wolf_data::TextEncoding,
) -> Result<Option<SaveHeader>, SaveError> {
    let Some(bytes) = read_slot_bytes(store, target)? else {
        return Ok(None);
    };
    Ok(decode_header_view(&bytes, expected_identity, text_encoding))
}

fn normalize_save_key(raw: &str) -> Result<String, SaveError> {
    let joined = crate::host::normalize_virtual_path(raw)
        .map_err(|_| SaveError::InvalidTarget(raw.to_owned()))?;
    if crate::host::is_protected_write_path(&joined) {
        return Err(SaveError::InvalidTarget(raw.to_owned()));
    }
    Ok(joined)
}

#[cfg(test)]
mod tests;
