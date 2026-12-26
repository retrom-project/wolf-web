//! Retrom WebAssembly browser host layer (`wolf-host-v1` ABI) for `wolf-web`.
//!
//! Provides:
//! - [`sab_source`]: On-demand [`SabRandomAccessSource`] with a bounded 16 MiB 64 KiB block LRU cache.
//! - [`save_store`]: Retrom `GAME_SAVE` uncompressed virtual `Save/` store with revision/acknowledge semantics.
//! - [`renderer`]: Automatic `WebGPU -> WebGL2 -> OffscreenCanvas 2D / SoftwareRenderer` backend selection.
//! - [`host_bridge`]: Unified [`WebHostBridge`] integrating `wolf-vfs`, `wolf-media`, `wolf-core`, and `wolf-render`.
//! - `wasm_api` (`wasm32` only): `wasm-bindgen` exports consumed by `platform/web/wolf-worker.mjs`.

#![forbid(unsafe_code)]

pub mod error;
pub mod host_bridge;
pub mod renderer;
pub mod sab_source;
pub mod save_store;
#[cfg(target_arch = "wasm32")]
pub mod wasm_api;

pub use error::WebHostError;
pub use host_bridge::{
    BakedFilterCacheTelemetry, BootSummary, CompatTelemetry, DEFAULT_AUDIO_CACHE_BYTES,
    DEFAULT_ENCODED_AUDIO_CACHE_BYTES, GameMetadataTelemetry, MAX_CACHED_SE_PCM_BYTES,
    ManifestFileEntry, MountSummary, RuntimeTelemetrySnapshot, SanitizedDiagnosticEntry,
    StepSummary, TextInputAnswer, TextInputRequest, TextureAtlasTelemetry, TextureCacheTelemetry,
    VfsAssetStore, WOLF_HOST_ABI, WebHostBridge,
};
pub use renderer::{RenderBackendKind, RendererPreference, SoftwareTarget, WebRenderer};
#[cfg(target_arch = "wasm32")]
pub use sab_source::JsSabRangeReader;
pub use sab_source::{
    BlockCacheStats, DEFAULT_BLOCK_SIZE, DEFAULT_CACHE_BUDGET_BYTES, FnRangeReader,
    LARGE_READ_BYPASS_MULTIPLIER, MAX_SYNC_READ_CHUNK, SabRandomAccessSource, SharedBlockCache,
    SyncRangeReader,
};
pub use save_store::{
    MAX_DECODED_SAVE_BYTES, MAX_SAVE_FILES, MAX_SNAPSHOT_JSON_BYTES, SaveExport, SaveFileEntry,
    SaveSnapshot, SaveStatus, WOLF_SAVE_FORMAT, WOLF_SAVE_VERSION, WebSaveStore,
    base64_decode_canonical, base64_encode, is_progress_save, normalize_save_path,
    parse_slot_number, slot_save_path,
};
#[cfg(target_arch = "wasm32")]
pub use wasm_api::{WolfWebSession, host_abi};
