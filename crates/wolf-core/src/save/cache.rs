//! Bounded LRU read-only cache of decoded [`WorldState`] views for `op=221` save-read bursts.

use super::{SAVE_MAGIC, SaveError, SaveSlotRef, decode_world_view, read_slot_bytes_with_assets};
use crate::host::{AssetHost, Diagnostic, SaveStore, push_diagnostic_dedup};
use crate::native_sav;
use crate::world::{DatabaseBank, WorldState};
use wolf_data::TextEncoding;

/// Decodes a saved slot's world view, routing PC native `.sav` binaries through the
/// diagnostic-preserving decoder so `NATIVE_SAV_CDB_LOAD_FAILED` / fallback diagnostics are
/// captured instead of discarded.
pub(super) fn decode_world_view_with_diagnostics(
    bytes: &[u8],
    expected_identity: &str,
    live_databases: &DatabaseBank,
    text_encoding: TextEncoding,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<WorldState> {
    if bytes.starts_with(SAVE_MAGIC) {
        return decode_world_view(bytes, expected_identity, live_databases, text_encoding);
    }
    native_sav::decode_native_sav_world_with_diagnostics(
        bytes,
        live_databases,
        text_encoding,
        diagnostics,
    )
    .ok()
}

/// Maximum number of decoded world views retained by [`SaveReadCache`].
pub const MAX_SAVE_READ_CACHE_ENTRIES: usize = 32;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[derive(Debug, Clone)]
struct SaveReadCacheEntry {
    slot_key: String,
    expected_identity: String,
    text_encoding: TextEncoding,
    has_vfs_assets: bool,
    store_revision: Option<u64>,
    verified_epoch: u64,
    byte_len: usize,
    content_hash: u64,
    world: Option<WorldState>,
    diagnostics: Vec<Diagnostic>,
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

    fn return_mru_world(
        &mut self,
        idx: usize,
        out_diagnostics: &mut Vec<Diagnostic>,
    ) -> Option<&WorldState> {
        self.touch_mru(idx);
        let entry = self.entries.last()?;
        for diag in &entry.diagnostics {
            push_diagnostic_dedup(out_diagnostics, diag.clone());
        }
        entry.world.as_ref()
    }

    fn decode_and_record(
        &mut self,
        bytes: &[u8],
        expected_identity: &str,
        live_databases: &DatabaseBank,
        text_encoding: TextEncoding,
        out_diagnostics: &mut Vec<Diagnostic>,
    ) -> (Option<WorldState>, Vec<Diagnostic>) {
        let mut diags = Vec::new();
        let mut world = decode_world_view_with_diagnostics(
            bytes,
            expected_identity,
            live_databases,
            text_encoding,
            &mut diags,
        );
        if let Some(ref mut w) = world {
            w.databases.attach_boot_static_from(live_databases);
        }
        for diag in &diags {
            push_diagnostic_dedup(out_diagnostics, diag.clone());
        }
        self.decode_count = self.decode_count.saturating_add(1);
        (world, diags)
    }

    pub(super) fn get_or_load_world(
        &mut self,
        store: Option<&dyn SaveStore>,
        target: &SaveSlotRef,
        expected_identity: &str,
        live_databases: &DatabaseBank,
        text_encoding: TextEncoding,
        assets: Option<&mut (dyn AssetHost + '_)>,
        out_diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<Option<&WorldState>, SaveError> {
        let slot_key = target.canonical_path();
        let store_rev = store.and_then(SaveStore::revision);
        let has_vfs_assets = assets.is_some();
        let tick_epoch = if self.in_tick { self.epoch } else { 0 };

        if let Some(idx) = self.entries.iter().position(|e| {
            e.slot_key == slot_key
                && e.expected_identity == expected_identity
                && e.text_encoding == text_encoding
                && e.has_vfs_assets == has_vfs_assets
        }) {
            // Fast path 1: already verified during this exclusive tick borrow.
            if self.in_tick && self.entries[idx].verified_epoch == tick_epoch {
                return Ok(self.return_mru_world(idx, out_diagnostics));
            }
            // Fast path 2: SaveStore reports an unchanged monotonic revision (or no SaveStore).
            if (store.is_none()
                || (store_rev.is_some() && self.entries[idx].store_revision == store_rev))
                && (store.is_some() || has_vfs_assets)
            {
                self.entries[idx].verified_epoch = tick_epoch;
                return Ok(self.return_mru_world(idx, out_diagnostics));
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
                    entry.diagnostics.clear();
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
                        return Ok(self.return_mru_world(idx, out_diagnostics));
                    }
                    let (world, diags) = self.decode_and_record(
                        &bytes,
                        expected_identity,
                        live_databases,
                        text_encoding,
                        out_diagnostics,
                    );
                    let entry = &mut self.entries[idx];
                    entry.store_revision = store_rev;
                    entry.verified_epoch = tick_epoch;
                    entry.byte_len = len;
                    entry.content_hash = hash;
                    entry.world = world;
                    entry.diagnostics = diags;
                    self.touch_mru(idx);
                    return Ok(self.entries.last().and_then(|e| e.world.as_ref()));
                }
            }
        }

        let (byte_len, content_hash, world, diagnostics) =
            match read_slot_bytes_with_assets(store, target, assets)? {
                None => (0, 0, None, Vec::new()),
                Some(bytes) => {
                    let len = bytes.len();
                    let hash = fnv1a_64(&bytes);
                    let (world, diags) = self.decode_and_record(
                        &bytes,
                        expected_identity,
                        live_databases,
                        text_encoding,
                        out_diagnostics,
                    );
                    (len, hash, world, diags)
                }
            };
        if self.entries.len() >= MAX_SAVE_READ_CACHE_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(SaveReadCacheEntry {
            slot_key,
            expected_identity: expected_identity.to_owned(),
            text_encoding,
            has_vfs_assets,
            store_revision: store_rev,
            verified_epoch: tick_epoch,
            byte_len,
            content_hash,
            world,
            diagnostics,
        });
        Ok(self.entries.last().and_then(|e| e.world.as_ref()))
    }
}
