//! WOLF save/load (`220`) command parsing and cross-slot variable read/write (`221` / `222`).

use super::cache::decode_world_view_with_diagnostics;
use super::{
    EngineSnapshot, SAVE_FORMAT_VERSION, SAVE_MAGIC, SaveError, SaveHeader, SaveOrigin,
    SaveReadCache, SaveRequest, SaveSlotRef, load_snapshot, normalize_save_key, read_slot_bytes,
    read_slot_bytes_with_assets, read_vfs_save_bytes, resolve_save_target, save_snapshot,
};
use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, decode_address, decode_numeric_address, decode_string_address,
};
use crate::audio::AudioController;
use crate::host::{AssetHost, ExecutionMode, SaveStore, push_diagnostic_dedup};
use crate::native_sav::{self, NativeSavDecodeError, NativeSavImportCtx};
use crate::picture::PictureManager;
use crate::vm::Vm;
use crate::world::{DatabaseValue, VarContext, WorldError, WorldState};
use wolf_data::RawCommand;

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

    let text_encoding = world.effective_text_encoding();
    let mut decode_diags = Vec::new();
    let owned_world: Option<WorldState>;
    let saved_world: Option<&WorldState> = match target.as_ref() {
        Some(t) if store.is_some() || assets.is_some() => {
            if let Some(c) = cache {
                c.get_or_load_world(
                    store,
                    t,
                    game_identity,
                    &world.databases,
                    text_encoding,
                    assets,
                    &mut decode_diags,
                )?
            } else {
                owned_world = match read_slot_bytes_with_assets(store, t, assets)? {
                    Some(bytes) => {
                        let mut w = decode_world_view_with_diagnostics(
                            &bytes,
                            game_identity,
                            &world.databases,
                            text_encoding,
                            &mut decode_diags,
                        );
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
    for diag in decode_diags {
        push_diagnostic_dedup(&mut world.pending_compat_diagnostics, diag);
    }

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

/// Builds a copy-on-write snapshot from an already-decoded PC native `.sav`.
///
/// When the `.sav` carries a playable map (`has_playable_map()`) and full engine import context
/// (`import_ctx` + `assets`) is available, imports the complete playable [`EngineSnapshot`]
/// (`scene: Some(...)`, `variable_patch_only: false`, preserving pictures/hero/events/BGM) so
/// patching one variable via `op=222` never destroys subsequent `op=220` loading of that save.
/// Mapless global/system files (`System.sav` / `SaveData99.sav` with `map_id < 0`) become
/// `variable_patch_only: true` shells as expected.
fn build_222_snapshot_from_native(
    world: &WorldState,
    decoded: native_sav::DecodedNativeSav,
    assets: Option<&mut (dyn AssetHost + '_)>,
    import_ctx: Option<&NativeSavImportCtx<'_>>,
    game_identity: &str,
) -> Result<EngineSnapshot, SaveError> {
    if decoded.has_playable_map()
        && let (Some(ctx), Some(host)) = (import_ctx, assets)
        && let Ok(full_snapshot) =
            native_sav::import_decoded_native_sav_to_snapshot(&decoded, ctx, host)
    {
        return Ok(full_snapshot);
    }
    let vw = u32::try_from(world.systems.number(116))
        .ok()
        .filter(|&w| w > 0)
        .unwrap_or(320);
    let vh = u32::try_from(world.systems.number(117))
        .ok()
        .filter(|&h| h > 0)
        .unwrap_or(240);
    let hero_tile = decoded.hero_tile();
    let pictures = PictureManager::new(vw, vh)
        .or_else(|_| PictureManager::new(320, 240))
        .map_err(|e| SaveError::CorruptSnapshot(e.to_string()))?;
    Ok(EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: game_identity.to_owned(),
            origin: SaveOrigin::NativeSav,
            sav_title: Some(decoded.title),
            map_id: decoded.map_id,
            tick_count: 0,
            player_tile: hero_tile,
            variable_patch_only: true,
        },
        world: decoded.world,
        vm: Vm::default(),
        scene: None,
        pictures,
        audio: AudioController::new(),
    })
}

/// Builds a fresh or VFS copy-on-write snapshot shell when `op=222` targets an absent slot.
fn build_fresh_222_snapshot(
    world: &WorldState,
    target: &SaveSlotRef,
    mut assets: Option<&mut (dyn AssetHost + '_)>,
    import_ctx: Option<&NativeSavImportCtx<'_>>,
    game_identity: &str,
) -> Result<EngineSnapshot, SaveError> {
    // Official SilverSecond WOLF spec: `222` targeting an absent save slot/path either copies
    // on write from a pre-bundled native `.sav` in VFS (preserving existing variables — and full
    // playable state for map-bearing saves) or creates a fresh default save file before patching.
    if let Some(native_bytes) = read_vfs_save_bytes(target, assets.as_deref_mut()) {
        let mut cdb_diags = Vec::new();
        match native_sav::decode_native_sav_with_diagnostics(
            &native_bytes,
            &world.databases,
            world.effective_text_encoding(),
            &mut cdb_diags,
        ) {
            Ok(mut decoded) => {
                decoded.world.pending_compat_diagnostics.extend(cdb_diags);
                return build_222_snapshot_from_native(
                    world,
                    decoded,
                    assets,
                    import_ctx,
                    game_identity,
                );
            }
            Err(NativeSavDecodeError::CorruptCdb(detail)) => {
                return Err(SaveError::CorruptSnapshot(format!(
                    "NATIVE_SAV_CDB_LOAD_FAILED while copy-on-write importing {} via op=222: {detail}",
                    target.canonical_path()
                )));
            }
            Err(NativeSavDecodeError::NotNativeOrInvalid) => {}
        }
    }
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
    let pictures = PictureManager::new(vw, vh)
        .or_else(|_| PictureManager::new(320, 240))
        .map_err(|e| SaveError::CorruptSnapshot(e.to_string()))?;
    Ok(EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: game_identity.to_owned(),
            origin: SaveOrigin::WolfWeb,
            sav_title: None,
            map_id: world.active_map_id.unwrap_or(0),
            tick_count: 0,
            player_tile: [0, 0],
            variable_patch_only: true,
        },
        world: fresh_world,
        vm: Vm::default(),
        scene: None,
        pictures,
        audio: AudioController::new(),
    })
}

/// Borrowed host environment for executing WOLF `op=222` with full native-`.sav` COW support.
pub(crate) struct SaveWrite222Env<'a, 's, 'h, 'c, 'i> {
    pub store: Option<&'a mut (dyn SaveStore + 's)>,
    pub assets: Option<&'a mut (dyn AssetHost + 'h)>,
    pub import_ctx: Option<&'a NativeSavImportCtx<'i>>,
    pub game_identity: &'a str,
    pub cache: Option<&'c mut SaveReadCache>,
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
    execute_write_save_var_222_with_ctx(
        cmd,
        world,
        ctx,
        SaveWrite222Env {
            store,
            assets,
            import_ctx: None,
            game_identity,
            cache,
        },
    )
}

/// Internal `op=222` executor with optional engine [`NativeSavImportCtx`] so copy-on-write
/// patches against playable PC native `.sav` slots upgrade into full loadable snapshots.
pub(crate) fn execute_write_save_var_222_with_ctx(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
    env: SaveWrite222Env<'_, '_, '_, '_, '_>,
) -> Result<(), SaveError> {
    let SaveWrite222Env {
        store,
        assets,
        import_ctx,
        game_identity,
        cache,
    } = env;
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
    } else if let Some(existing_raw) = read_slot_bytes(&*store, &target)? {
        // If `SaveStore` already holds an imported PC native `.sav` (not a foreign `WLFWEB01`
        // snapshot or corrupt blob), upgrade it via COW preserving all existing variables (and
        // full playable map/hero/picture/audio state when `import_ctx` is available).
        if !existing_raw.starts_with(SAVE_MAGIC) {
            let mut cdb_diags = Vec::new();
            match native_sav::decode_native_sav_with_diagnostics(
                &existing_raw,
                &world.databases,
                world.effective_text_encoding(),
                &mut cdb_diags,
            ) {
                Ok(mut decoded) => {
                    decoded.world.pending_compat_diagnostics.extend(cdb_diags);
                    build_222_snapshot_from_native(
                        world,
                        decoded,
                        assets,
                        import_ctx,
                        game_identity,
                    )?
                }
                Err(NativeSavDecodeError::CorruptCdb(detail)) => {
                    return Err(SaveError::CorruptSnapshot(format!(
                        "NATIVE_SAV_CDB_LOAD_FAILED while upgrading {} via op=222: {detail}",
                        target.canonical_path()
                    )));
                }
                Err(NativeSavDecodeError::NotNativeOrInvalid) => {
                    // Non-destructive guard: never overwrite an existing foreign-game or corrupt file.
                    return Err(SaveError::MissingOrForeignSlot(target.canonical_path()));
                }
            }
        } else {
            // Non-destructive guard: never overwrite an existing foreign-game or corrupt file.
            return Err(SaveError::MissingOrForeignSlot(target.canonical_path()));
        }
    } else {
        build_fresh_222_snapshot(world, &target, assets, import_ctx, game_identity)?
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
