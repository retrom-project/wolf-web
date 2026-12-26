//! Error types for the Retrom WebAssembly host layer (`wolf-web`).

use thiserror::Error;

/// Unified error type returned by `wolf-web` host, SAB VFS, save store, and renderer APIs.
#[derive(Debug, Error)]
pub enum WebHostError {
    /// Virtual save or package path failed strict safety normalization.
    #[error("invalid virtual path: {0}")]
    InvalidPath(String),

    /// Restored `GAME_SAVE` snapshot JSON/schema or base64 payload was invalid.
    #[error("invalid save snapshot: {0}")]
    InvalidSaveSnapshot(String),

    /// Virtual `Save/` files exceeded Retrom's file-count or byte budget.
    #[error("save store budget exceeded: {actual} > {limit}")]
    SaveLimitExceeded { actual: usize, limit: usize },

    /// Attempted to export `GAME_SAVE` when no gameplay progress save exists yet.
    #[error("no gameplay progress save available to export")]
    NoProgressSave,

    /// Synchronous SAB / Worker Content I/O read failure.
    #[error("SAB host read failed: {0}")]
    SabRead(String),

    /// WebGPU / WebGL2 / OffscreenCanvas2D initialization or presentation failure.
    #[error("renderer error: {0}")]
    Gpu(String),

    /// Invalid host configuration or ABI parameter.
    #[error("invalid host config: {0}")]
    InvalidConfig(String),

    /// Error propagated from `wolf-vfs`.
    #[error(transparent)]
    Vfs(#[from] wolf_vfs::VfsError),

    /// Error propagated from `wolf-media`.
    #[error(transparent)]
    Media(#[from] wolf_media::MediaError),

    /// Error propagated from `wolf-render`.
    #[error(transparent)]
    Render(#[from] wolf_render::RenderError),

    /// Error propagated from `wolf-core` host contracts.
    #[error(transparent)]
    Host(#[from] wolf_core::host::HostError),

    /// Error propagated from `wolf-core` [`wolf_core::engine::WolfEngine`].
    #[error(transparent)]
    Engine(#[from] wolf_core::engine::EngineError),

    /// Error parsing a `RTXTTHK1` custom translation hook payload.
    #[error(transparent)]
    TextHook(#[from] wolf_core::text_hook::TextHookError),
}
