//! Standalone lazy-loaded Ogg Theora + Vorbis WASM decoder sidecar for `wolf-web`.
//!
//! Compiled as its own self-contained `wolf-ogv.wasm` (zero JS imports) so games that do not
//! play `.ogv` videos download 0 extra bytes at startup.

pub mod ogg;
pub mod player;
pub mod yuv;

pub use player::{DecodeVideoResult, OgvPlayer, VideoMetadata};

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) mod registry;

#[cfg(target_arch = "wasm32")]
mod wasm_exports;

#[cfg(test)]
mod test_fixtures;

#[cfg(test)]
mod tests;
