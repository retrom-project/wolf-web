//! Native WOLF RPG Editor 2.x & 3.x `.sav` binary decryption/encryption, checksum
//! verification, full section parsing/serialization (`sub_99A710` / `sub_998350` / `0x9bb0c0`),
//! and bidirectional [`crate::save::EngineSnapshot`] <-> PC native `.sav` conversion.
//!
//! Enables read-only `op=221` inspection, `op=222` copy-on-write patching, full `op=220`
//! gameplay loading, and clean-room PC native `.sav` export across modes `0x00` (2.x LCG),
//! `0x01` (MT19937 raw), `0x02` (3.31+ MT19937 + LZ4), and `0x03` (3.5+ 20-byte swap + MT19937
//! + LZ4).

mod crypto;
mod export;
mod export_sections;
mod import;
mod import_pic;
mod reader;
mod sections;
mod sections_chara;
mod sections_pic;
mod types;
mod writer;

pub use crypto::{decrypt_native_sav, encrypt_native_sav};
pub use export::{
    DEFAULT_EXPORT_ENCRYPTION_MODE, DEFAULT_EXPORT_SAVE_VERSION, NativeSavExportOptions,
    NativeSavExportResult, encode_native_sav, export_snapshot_to_native_sav,
    export_snapshot_to_native_sav_with_metadata, snapshot_to_decoded_native_sav,
};
pub(crate) use import::{
    NativeSavImportCtx, NativeSavImportOutcome, import_decoded_native_sav_to_snapshot,
    import_native_sav_to_snapshot,
};
pub use reader::NativeSavPath;
pub use types::{
    DEFAULT_NATIVE_KEY_ASSIGNS, NativeActorAutoFlash, NativeActorFlash, NativeActorShake,
    NativeAttachedPicture, NativeAudioTrack, NativeAxisTween, NativeBlurTween, NativeChara,
    NativeColorEffect, NativeColorFlash, NativeColorTransition, NativeFreeDeform, NativeHeroState,
    NativeHsbTween, NativeMapState, NativeMoveRoute, NativePatternAnim, NativePicture,
    NativeReplayEntry, NativeReplayStream, NativeRouteCommand, NativeScalarTween, NativeScalePulse,
    NativeScreenFilters, NativeScreenMaskEntry, NativeSwing, NativeSystemMedia, NativeVideoState,
    NativeZoomTween,
};

#[cfg(test)]
use crypto::{MsvcRng, Mt19937, compute_sav_checksum};

use crate::arithmetic::DatabaseKind;
use crate::host::{Diagnostic, DiagnosticSeverity};
use crate::save::{SAVE_FORMAT_VERSION, SaveHeader, SaveOrigin};
use crate::world::{DatabaseBank, WorldError, WorldState};
use reader::SavReader;
use sections::{
    read_sec1_xy_arrays, read_sec2_map, read_sec3_system, read_sec4_vars, read_sec5_hero,
    read_sec7_cdb, read_sec8_replay,
};
use sections_pic::read_sec6_pictures;
use wolf_data::TextEncoding;

const SAV_MARKER: u8 = 0x19;
const CDB_MARKER: u8 = 111;
const CDB_TYPE_SEPARATOR: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];

/// Failure mode returned by [`decode_native_sav_with_diagnostics`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeSavDecodeError {
    /// Input bytes are not a valid decrypted/checksummed native WOLF `.sav` binary.
    NotNativeOrInvalid,
    /// Input decrypted and parsed through Section 6, but Section 7 CDB parsing or fallback
    /// Mutable DB loading failed; structured `NATIVE_SAV_CDB_LOAD_FAILED` diagnostics have been
    /// appended to the caller's diagnostic buffer.
    CorruptCdb(String),
}

/// Decoded native WOLF `.sav` metadata, structured runtime sections, and full [`WorldState`].
#[derive(Debug, Clone)]
pub struct DecodedNativeSav {
    pub title: String,
    pub save_version: u16,
    pub is_utf8: bool,
    /// Clamped non-negative map ID (`0` when raw `map.map_id < 0`).
    pub map_id: u32,
    pub map: NativeMapState,
    pub media: NativeSystemMedia,
    pub hero: NativeHeroState,
    pub pictures: Vec<NativePicture>,
    pub screen_mask_ops: Vec<NativeScreenMaskEntry>,
    /// Legacy compact view of Section 8 input button bytes (`kind < 0xFA`, capped at 256).
    pub sec8_trail: Vec<u8>,
    /// Full decoded Section 8 WOLF replay stream (`flag == 1`, `CReplay::Load` `0x94c300`).
    pub replay: NativeReplayStream,
    pub world: WorldState,
}

impl DecodedNativeSav {
    /// Returns the hero's full-tile coordinates `[x, y]` derived from Section 5 half-tile state.
    pub fn hero_tile(&self) -> [i32; 2] {
        [
            self.hero.hero.half_pos[0].div_euclid(2),
            self.hero.hero.half_pos[1].div_euclid(2),
        ]
    }

    /// Returns `true` when this `.sav` carries an active playable map (`map.map_id >= 0`),
    /// as opposed to mapless global/system variable files (`System.sav` / `SaveData99.sav` with
    /// `map_id == -1`).
    pub const fn has_playable_map(&self) -> bool {
        self.map.map_id >= 0
    }
}

/// Fully decodes a native WOLF 2.x/3.x `.sav` binary using default `TextEncoding::Auto`
/// (`UTF-8` when header byte 6 is `0x55`, otherwise legacy CP932/GBK/Big5 auto-detection).
pub fn decode_native_sav(
    raw: &[u8],
    template_databases: &DatabaseBank,
) -> Option<DecodedNativeSav> {
    decode_native_sav_with_encoding(raw, template_databases, TextEncoding::Auto)
}

/// Fully decodes a native WOLF 2.x/3.x `.sav` binary into a [`DecodedNativeSav`] view containing
/// all persisted `Sys[]`, `V[]`, `S[]`, `EvSelf`, `CSelf`, `XY`, `CDB`, map, hero/party, picture,
/// and audio sections.
///
/// Narrative/variable strings use `text_encoding` (overridden by `Utf8` when the `.sav` header
/// declares UTF-8), while asset paths preserve raw bytes in [`NativeSavPath`] for lossless
/// mixed-encoding VFS lookup.
///
/// Matches native `sub_99A710`: sets synthetic `Sys[24] = 1` ONLY after verifying decryption,
/// checksum (`sub_998350`), full section parse, and exact trailing `0x19` EOF marker.
pub fn decode_native_sav_with_encoding(
    raw: &[u8],
    template_databases: &DatabaseBank,
    text_encoding: TextEncoding,
) -> Option<DecodedNativeSav> {
    let mut diagnostics = Vec::new();
    let mut decoded = decode_native_sav_with_diagnostics(
        raw,
        template_databases,
        text_encoding,
        &mut diagnostics,
    )
    .ok()?;
    decoded.world.pending_compat_diagnostics.extend(diagnostics);
    Some(decoded)
}

/// Diagnostic-preserving variant of [`decode_native_sav_with_encoding`].
///
/// Unlike the `Option`-returning wrapper, any structured Sec 7 CDB fallback warning
/// (`NATIVE_SAV_CDB_OVERLAY_FALLBACK`) or fatal error (`NATIVE_SAV_CDB_LOAD_FAILED`) is pushed
/// into `diagnostics` BEFORE returning `Err(NativeSavDecodeError::CorruptCdb(_))`, ensuring
/// callers (`op=220`, `op=221`, `op=222`, and host import paths) never lose failure diagnostics
/// when local decode state is discarded.
pub fn decode_native_sav_with_diagnostics(
    raw: &[u8],
    template_databases: &DatabaseBank,
    text_encoding: TextEncoding,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<DecodedNativeSav, NativeSavDecodeError> {
    decode_native_sav_with_cdb_loaders(
        raw,
        template_databases,
        text_encoding,
        diagnostics,
        DatabaseBank::load_mutable_overlay_from_native_sav,
        |bank, db| bank.load(DatabaseKind::Mutable, db, None),
    )
}

pub(super) fn decode_native_sav_with_cdb_loaders<FOverlay, FRaw>(
    raw: &[u8],
    template_databases: &DatabaseBank,
    text_encoding: TextEncoding,
    diagnostics: &mut Vec<Diagnostic>,
    load_overlay: FOverlay,
    load_raw: FRaw,
) -> Result<DecodedNativeSav, NativeSavDecodeError>
where
    FOverlay:
        FnOnce(&mut DatabaseBank, &wolf_data::Database, &DatabaseBank) -> Result<(), WorldError>,
    FRaw: FnOnce(&mut DatabaseBank, &wolf_data::Database) -> Result<(), WorldError>,
{
    let (is_utf8, payload) =
        decrypt_native_sav(raw).ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let mut r = SavReader::new(&payload, is_utf8, text_encoding);
    if r.u8() != Some(SAV_MARKER) {
        return Err(NativeSavDecodeError::NotNativeOrInvalid);
    }
    let title = r
        .str_u16()
        .ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let save_version = r.u16().ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;

    let mut world = WorldState::new();
    world.is_utf8 = is_utf8;
    world.text_encoding = if is_utf8 {
        TextEncoding::Utf8
    } else {
        text_encoding
    };
    read_sec1_xy_arrays(&mut r, save_version, &mut world)
        .ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let map =
        read_sec2_map(&mut r, save_version).ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let saved_map_id = u32::try_from(map.map_id).ok();
    world.active_map_id = saved_map_id;
    let media = read_sec3_system(&mut r, save_version, &mut world)
        .ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    read_sec4_vars(&mut r, save_version, saved_map_id, &mut world)
        .ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let hero =
        read_sec5_hero(&mut r, save_version).ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let (pictures, screen_mask_ops) =
        read_sec6_pictures(&mut r, save_version).ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let cdb = match read_sec7_cdb(&mut r) {
        Ok(cdb) => cdb,
        Err(reason) => {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                "NATIVE_SAV_CDB_LOAD_FAILED",
                format!("Sec 7 CDB binary payload corrupt ({reason}); rejecting native sav"),
                Some("native_sav/sec7_cdb".to_owned()),
            ));
            return Err(NativeSavDecodeError::CorruptCdb(reason));
        }
    };
    let replay = read_sec8_replay(&mut r).ok_or(NativeSavDecodeError::NotNativeOrInvalid)?;
    let sec8_trail = replay.legacy_input_bytes();

    // Exact trailing `0x19` marker at EOF (`sub_99A710` `0x99bd2a`).
    if r.u8() != Some(SAV_MARKER) || r.pos != payload.len() {
        return Err(NativeSavDecodeError::NotNativeOrInvalid);
    }

    // Populate Mutable DB from Sec 7 CDB (preserving `.project` metadata from `template_databases`,
    // or seeding default mutable tables when Sec 7 CDB has 0 types, e.g. `YAMIKKO SaveData99.sav`).
    if let Err(raw_err) = apply_native_sav_cdb_with_diagnostics(
        &mut world,
        &cdb,
        template_databases,
        diagnostics,
        load_overlay,
        load_raw,
    ) {
        return Err(NativeSavDecodeError::CorruptCdb(raw_err.to_string()));
    }
    world.databases.attach_boot_static_from(template_databases);

    // Synthetic `Sys[24] = 1` confirms valid existing save (`sub_99A710` `0x99bd2a`).
    world.systems.set_number(24, 1);

    Ok(DecodedNativeSav {
        title,
        save_version,
        is_utf8,
        map_id: saved_map_id.unwrap_or(0),
        map,
        media,
        hero,
        pictures,
        screen_mask_ops,
        sec8_trail,
        replay,
        world,
    })
}

#[cfg(test)]
pub(super) fn apply_native_sav_cdb_with<FOverlay, FRaw>(
    world: &mut WorldState,
    cdb: &wolf_data::Database,
    template_databases: &DatabaseBank,
    load_overlay: FOverlay,
    load_raw: FRaw,
) -> Result<(), WorldError>
where
    FOverlay:
        FnOnce(&mut DatabaseBank, &wolf_data::Database, &DatabaseBank) -> Result<(), WorldError>,
    FRaw: FnOnce(&mut DatabaseBank, &wolf_data::Database) -> Result<(), WorldError>,
{
    let mut diagnostics = Vec::new();
    let res = apply_native_sav_cdb_with_diagnostics(
        world,
        cdb,
        template_databases,
        &mut diagnostics,
        load_overlay,
        load_raw,
    );
    world.pending_compat_diagnostics.extend(diagnostics);
    res
}

fn apply_native_sav_cdb_with_diagnostics<FOverlay, FRaw>(
    world: &mut WorldState,
    cdb: &wolf_data::Database,
    template_databases: &DatabaseBank,
    diagnostics: &mut Vec<Diagnostic>,
    load_overlay: FOverlay,
    load_raw: FRaw,
) -> Result<(), WorldError>
where
    FOverlay:
        FnOnce(&mut DatabaseBank, &wolf_data::Database, &DatabaseBank) -> Result<(), WorldError>,
    FRaw: FnOnce(&mut DatabaseBank, &wolf_data::Database) -> Result<(), WorldError>,
{
    if cdb.types.is_empty() {
        world
            .databases
            .init_default_mutable_from(template_databases);
        return Ok(());
    }
    if let Err(overlay_err) = load_overlay(&mut world.databases, cdb, template_databases) {
        diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Warning,
            "NATIVE_SAV_CDB_OVERLAY_FALLBACK",
            format!(
                "Sec 7 CDB overlay merge against boot template failed ({overlay_err}); falling back to raw Mutable DB load"
            ),
            Some("native_sav/sec7_cdb".to_owned()),
        ));
        if let Err(raw_err) = load_raw(&mut world.databases, cdb) {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                "NATIVE_SAV_CDB_LOAD_FAILED",
                format!(
                    "Sec 7 CDB fallback raw Mutable DB load failed ({raw_err}); rejecting unrecoverable CDB payload"
                ),
                Some("native_sav/sec7_cdb".to_owned()),
            ));
            return Err(raw_err);
        }
    }
    Ok(())
}

/// Decodes a native WOLF `.sav` into a [`WorldState`] for `op=221` / `op=222`.
pub fn decode_native_sav_world(
    raw: &[u8],
    template_databases: &DatabaseBank,
) -> Option<WorldState> {
    decode_native_sav(raw, template_databases).map(|d| d.world)
}

/// Decodes a native WOLF `.sav` into a [`WorldState`] using explicit project `text_encoding`.
pub fn decode_native_sav_world_with_encoding(
    raw: &[u8],
    template_databases: &DatabaseBank,
    text_encoding: TextEncoding,
) -> Option<WorldState> {
    decode_native_sav_with_encoding(raw, template_databases, text_encoding).map(|d| d.world)
}

/// Diagnostic-preserving world-only decode for `op=221` / `SaveReadCache`.
pub(crate) fn decode_native_sav_world_with_diagnostics(
    raw: &[u8],
    template_databases: &DatabaseBank,
    text_encoding: TextEncoding,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<WorldState, NativeSavDecodeError> {
    decode_native_sav_with_diagnostics(raw, template_databases, text_encoding, diagnostics)
        .map(|d| d.world)
}

/// Inspects a native WOLF `.sav` header with default encoding (`TextEncoding::Auto`).
///
/// Preserves genuine provenance (`SaveOrigin::NativeSav`), leaves `game_identity` empty instead
/// of spoofing an expected `wolf-web` identity, stores the real `.sav` header title in
/// `sav_title`, and extracts `player_tile` from Section 5 hero half-tile coordinates rather than
/// Section 2 camera offset.
pub fn inspect_native_sav_header(raw: &[u8]) -> Option<SaveHeader> {
    inspect_native_sav_header_with_encoding(raw, TextEncoding::Auto)
}

/// Inspects a native WOLF `.sav` header using explicit project `text_encoding`.
pub fn inspect_native_sav_header_with_encoding(
    raw: &[u8],
    text_encoding: TextEncoding,
) -> Option<SaveHeader> {
    let (is_utf8, payload) = decrypt_native_sav(raw)?;
    let mut r = SavReader::new(&payload, is_utf8, text_encoding);
    if r.u8()? != SAV_MARKER {
        return None;
    }
    let title = r.str_u16()?;
    let save_version = r.u16()?;
    let mut dummy = WorldState::new();
    read_sec1_xy_arrays(&mut r, save_version, &mut dummy)?;
    let map = read_sec2_map(&mut r, save_version)?;
    let saved_map_id = u32::try_from(map.map_id).ok();
    let _media = read_sec3_system(&mut r, save_version, &mut dummy)?;
    read_sec4_vars(&mut r, save_version, saved_map_id, &mut dummy)?;
    let hero = read_sec5_hero(&mut r, save_version)?;
    let player_tile = [
        hero.hero.half_pos[0].div_euclid(2),
        hero.hero.half_pos[1].div_euclid(2),
    ];
    let tick_count = u64::from(dummy.systems.number(29).max(0) as u32).saturating_mul(60);
    Some(SaveHeader {
        format_version: SAVE_FORMAT_VERSION,
        game_identity: String::new(),
        origin: SaveOrigin::NativeSav,
        sav_title: Some(title),
        map_id: saved_map_id.unwrap_or(0),
        tick_count,
        player_tile,
        variable_patch_only: map.map_id < 0,
    })
}

#[cfg(test)]
mod cdb_diag_tests;
#[cfg(test)]
mod compat_roundtrip_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod corpus_tests;
#[cfg(test)]
mod export_tests;
#[cfg(test)]
mod fidelity_tests;
#[cfg(test)]
pub(crate) mod import_tests;
#[cfg(test)]
pub(crate) mod tests;
