//! Standalone lazy-loaded Ogg Theora + Vorbis WASM decoder sidecar for `wolf-web`.
//!
//! Compiled as its own self-contained `wolf-ogv.wasm` (zero JS imports) so games that do not
//! play `.ogv` videos download 0 extra bytes at startup.

pub mod ogg;
pub mod player;
pub mod stream;
pub mod yuv;

pub use player::{DecodeVideoResult, OgvPlayer, VideoMetadata};
pub use stream::{
    KeyframeAnchor, MAX_KEYFRAME_ANCHORS, STREAM_BUFFER_HIGH_WATER_BYTES,
    STREAM_BUFFER_LOW_WATER_BYTES, SparseKeyframeTable, StreamBufferState, StreamDecodeAudioResult,
    StreamDecodeVideoResult, StreamPushOutcome, StreamingOgvPlayer,
};

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) mod registry;

#[cfg(target_arch = "wasm32")]
mod wasm_exports;

#[cfg(test)]
mod test_fixtures;

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
mod tests;
