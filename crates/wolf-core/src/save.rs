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
use crate::world::{DatabaseValue, VarContext, WorldError, WorldState};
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

/// Lightweight metadata stored inside every [`EngineSnapshot`] for save-menu slot inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveHeader {
    pub format_version: u32,
    pub game_identity: String,
    pub map_id: u32,
    pub tick_count: u64,
    pub player_tile: [i32; 2],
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
    pub fn encode(&self) -> Result<Vec<u8>, SaveError> {
        let json = serde_json::to_vec(self)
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
        let raw = world.read_string(str_addr)?;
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

/// Inspects only the [`SaveHeader`] of a saved slot (e.g., for host/UI slot lists).
pub fn inspect_slot_header(
    store: &dyn SaveStore,
    target: &SaveSlotRef,
    expected_identity: &str,
) -> Result<Option<SaveHeader>, SaveError> {
    Ok(load_snapshot(store, target, expected_identity)?.map(|s| s.header))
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
        let raw = world.read_string(str_addr)?;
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
    if cmd.opcode != 221
        || cmd.args.len() != 4
        || !matches!(cmd.args[3], 0 | 1)
        || !cmd.strings.is_empty()
    {
        return Err(SaveError::InvalidCommand {
            opcode: cmd.opcode,
            reason: format!("invalid 221 operands {:?}", cmd.args),
        });
    }
    let dst_raw = cmd.args[0];
    let (target, warning) = resolve_read_save_target_221(world, ctx, cmd.args[1])?;
    let selector = if cmd.args[3] == 1 {
        world.resolve_operand(cmd.args[2], ctx)?
    } else {
        cmd.args[2]
    };

    let mut snapshot = match (store, target.as_ref()) {
        (Some(s), Some(t)) => load_snapshot(s, t, game_identity)?,
        _ => None,
    };
    if let Some(ref mut snap) = snapshot {
        snap.world.databases.attach_boot_static_from(&world.databases);
    }

    if let Some(db_dst) = DatabaseAddress::decode(dst_raw) {
        let is_text = matches!(
            world.databases.read_value(db_dst),
            Ok(DatabaseValue::Text(_))
        );
        let value = if is_text {
            DatabaseValue::Text(match snapshot {
                Some(snap) => read_saved_string(&snap.world, selector, ctx)?,
                None => String::new(),
            })
        } else {
            DatabaseValue::Number(match snapshot {
                Some(snap) => read_saved_number(&snap.world, selector, ctx)?,
                None => 0,
            })
        };
        world.databases.write_mutable(db_dst, value)?;
    } else if let Ok(dst_str) = decode_string_address(dst_raw, ctx.common_event) {
        let text = match snapshot {
            Some(snap) => read_saved_string(&snap.world, selector, ctx)?,
            None => String::new(),
        };
        world.write_string(dst_str, text)?;
    } else {
        let dst_num = decode_numeric_address(dst_raw, ctx.common_event)?;
        let value = match snapshot {
            Some(snap) => read_saved_number(&snap.world, selector, ctx)?,
            None => 0,
        };
        world.write_number(dst_num, value, ctx)?;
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
    if cmd.opcode != 222
        || cmd.args.len() != 4
        || !matches!(cmd.args[3], 0 | 1)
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
    let selector = if cmd.args[3] == 1 {
        world.resolve_operand(cmd.args[2], ctx)?
    } else {
        cmd.args[2]
    };

    let mut snapshot = if let Some(existing) = load_snapshot(&*store, &target, game_identity)? {
        existing
    } else if read_slot_bytes(&*store, &target)?.is_none() {
        // Official SilverSecond WOLF spec: `222` targeting an absent save slot/path
        // automatically creates a fresh default save file before applying the patch.
        let mut fresh_world = WorldState::new();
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
            },
            world: fresh_world,
            vm: Vm::default(),
            scene: None,
            pictures: PictureManager::new(320, 240).expect("default 320x240 viewport is valid"),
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
            world.databases.read_value(src_db)?
        } else {
            DatabaseValue::Number(world.resolve_operand(src_raw, ctx)?)
        };
        snapshot.world.databases.write_mutable(db_dst, value)?;
    } else if let Ok(src_str) = decode_string_address(src_raw, ctx.common_event) {
        let value = world.read_string_with_ctx(src_str, ctx)?;
        let dst_str = decode_string_address(selector, ctx.common_event)?;
        snapshot.world.write_string(dst_str, value)?;
    } else {
        let value = world.resolve_operand(src_raw, ctx)?;
        let dst_num = decode_numeric_address(selector, ctx.common_event)?;
        snapshot.world.write_number(dst_num, value, ctx)?;
    }

    save_snapshot(store, &target, &snapshot)
}

fn read_saved_number(
    saved: &WorldState,
    selector: i32,
    ctx: VarContext,
) -> Result<i32, SaveError> {
    // IDA `native_save_payload.rs:183` / `native_control.rs:682`:
    // `Sys[24]` (`9_000_024`) is WOLF's save-slot-exists sentinel (`1` on any valid
    // existing snapshot; `221` already returns `0` on missing/foreign slots).
    if selector == 9_000_024 {
        return Ok(1);
    }
    let addr = decode_address(selector, ctx.common_event)?;
    Ok(saved.read_number(addr, ctx)?)
}

fn read_saved_string(
    saved: &WorldState,
    selector: i32,
    ctx: VarContext,
) -> Result<String, SaveError> {
    if let Ok(str_addr) = decode_string_address(selector, ctx.common_event) {
        return Ok(saved.read_string(str_addr)?);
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
}
