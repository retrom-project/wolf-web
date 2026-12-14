//! Native WOLF RPG Editor 2.x & 3.x `.sav` binary decryption, checksum verification,
//! and payload reader (`sub_99A710` / `sub_998350` / `woditor.wasm:f6382`).
//!
//! Enables read-only `op=221` inspection and `op=222` copy-on-write patching of pre-bundled
//! native WOLF `.sav` files (e.g. `Save/SaveData99.sav`, `Save/System.sav`, `Save/SaveData`)
//! across modes `0x00` (2.x LCG), `0x01` (MT19937 raw), `0x02` (3.31+ MT19937 + LZ4), and
//! `0x03` (3.5+ 20-byte swap + MT19937 + LZ4).

mod crypto;
mod reader;
mod sections;

pub use crypto::decrypt_native_sav;

#[cfg(test)]
use crypto::{MsvcRng, Mt19937, compute_sav_checksum};

use crate::arithmetic::DatabaseKind;
use crate::save::{SAVE_FORMAT_VERSION, SaveHeader};
use crate::world::{DatabaseBank, WorldState};
use reader::SavReader;
use sections::{
    read_sec1_xy_arrays, read_sec2_map, read_sec3_system, read_sec4_vars, read_sec7_cdb,
    skip_sec5_hero, skip_sec6_pictures, skip_sec8_trail,
};

const SAV_MARKER: u8 = 0x19;
const CDB_MARKER: u8 = 111;
const CDB_TYPE_SEPARATOR: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];

/// Decoded native WOLF `.sav` metadata + full [`WorldState`] view.
#[derive(Debug, Clone)]
pub struct DecodedNativeSav {
    pub title: String,
    pub save_version: u16,
    pub map_id: u32,
    pub world: WorldState,
}

/// Fully decodes a native WOLF 2.x/3.x `.sav` binary into a [`DecodedNativeSav`] view containing
/// all persisted `Sys[]`, `V[]`, `S[]`, `EvSelf`, `CSelf`, `XY`, and `CDB` tables.
///
/// Matches native `sub_99A710`: sets synthetic `Sys[24] = 1` ONLY after verifying decryption,
/// checksum (`sub_998350`), full section parse, and exact trailing `0x19` EOF marker.
pub fn decode_native_sav(
    raw: &[u8],
    template_databases: &DatabaseBank,
) -> Option<DecodedNativeSav> {
    let (is_utf8, payload) = decrypt_native_sav(raw)?;
    let mut r = SavReader::new(&payload, is_utf8);
    if r.u8()? != SAV_MARKER {
        return None;
    }
    let title = r.str_u16()?;
    let save_version = r.u16()?;

    let mut world = WorldState::new();
    read_sec1_xy_arrays(&mut r, save_version, &mut world)?;
    let raw_map_id = read_sec2_map(&mut r, save_version)?;
    let saved_map_id = u32::try_from(raw_map_id).ok();
    world.active_map_id = saved_map_id;
    read_sec3_system(&mut r, save_version, &mut world)?;
    read_sec4_vars(&mut r, save_version, saved_map_id, &mut world)?;
    skip_sec5_hero(&mut r, save_version)?;
    skip_sec6_pictures(&mut r, save_version)?;
    let cdb = read_sec7_cdb(&mut r, is_utf8)?;
    skip_sec8_trail(&mut r)?;

    // Exact trailing `0x19` marker at EOF (`sub_99A710` `0x99bd2a`)
    if r.u8()? != SAV_MARKER || r.pos != payload.len() {
        return None;
    }

    // Populate Mutable DB from Sec 7 CDB (preserving `.project` metadata from `template_databases`,
    // or seeding default mutable tables when Sec 7 CDB has 0 types, e.g. `YAMIKKO SaveData99.sav`).
    if cdb.types.is_empty() {
        world
            .databases
            .init_default_mutable_from(template_databases);
    } else if world
        .databases
        .load_mutable_overlay_from_native_sav(&cdb, template_databases)
        .is_err()
    {
        let _ = world.databases.load(DatabaseKind::Mutable, &cdb, None);
    }
    world.databases.attach_boot_static_from(template_databases);

    // Synthetic `Sys[24] = 1` confirms valid existing save (`sub_99A710` `0x99bd2a`).
    world.systems.set_number(24, 1);

    Some(DecodedNativeSav {
        title,
        save_version,
        map_id: saved_map_id.unwrap_or(0),
        world,
    })
}

/// Decodes a native WOLF `.sav` into a [`WorldState`] for `op=221` / `op=222`.
pub fn decode_native_sav_world(
    raw: &[u8],
    template_databases: &DatabaseBank,
) -> Option<WorldState> {
    decode_native_sav(raw, template_databases).map(|d| d.world)
}

/// Inspects a native WOLF `.sav` header without exposing a foreign-game mismatch.
pub fn inspect_native_sav_header(raw: &[u8], expected_identity: &str) -> Option<SaveHeader> {
    let (is_utf8, payload) = decrypt_native_sav(raw)?;
    let mut r = SavReader::new(&payload, is_utf8);
    if r.u8()? != SAV_MARKER {
        return None;
    }
    let _title = r.str_u16()?;
    let save_version = r.u16()?;
    let mut dummy = WorldState::new();
    read_sec1_xy_arrays(&mut r, save_version, &mut dummy)?;
    let raw_map_id = read_sec2_map(&mut r, save_version)?;
    Some(SaveHeader {
        format_version: SAVE_FORMAT_VERSION,
        game_identity: expected_identity.to_owned(),
        map_id: u32::try_from(raw_map_id).unwrap_or(0),
        tick_count: 0,
        player_tile: [0, 0],
        variable_patch_only: false,
    })
}

#[cfg(test)]
pub(crate) mod tests;
