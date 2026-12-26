//! Platform-agnostic deterministic WOLF RPG Editor runtime engine.
//!
//! `wolf-core` owns pure game state, IDA-verified arithmetic/RNG, tile & actor geometry,
//! rich-text parsing/layout/reveal, and picture/screen/transition state machines, emitting
//! pure-data [`render_scene::RenderScene`] draw lists for `wolf-render`.

#![forbid(unsafe_code)]

pub mod arithmetic;
pub mod audio;
pub mod engine;
pub mod host;
pub mod native_sav;
pub mod picture;
pub mod render_scene;
pub mod rich_text;
pub mod save;
pub mod scene;
pub mod stuck;
pub mod text_hook;
pub mod tile_actor;
pub mod video_probe;
pub mod vm;
pub mod world;
