//! Cross-version (WOLF RPG Editor 2.x & 3.x) data models, text encoding,
//! bounded LZ4 decompression, and binary parsers.

#![forbid(unsafe_code)]

pub mod command;
pub mod common;
pub mod database;
pub mod encoding;
pub mod error;
pub mod game;
pub mod ini;
pub mod lz4;
pub mod map;
pub mod reader;
pub mod stats;
pub mod tileset;

pub use command::{MoveData, RawCommand, RouteCommand, opcode_name};
pub use common::{
    CommonCondition, CommonEvent, CommonEvents, CommonMetadata, CommonTail, parse_common_events,
};
pub use database::{
    Database, DatabaseProject, DatabaseProjectField, DatabaseProjectType, DatabaseRow,
    DatabaseType, parse_database, parse_database_project,
};
pub use encoding::{
    TextEncoding, WolfString, decode_bytes, decode_text_document, detect_dominant_cjk_hint,
    detect_legacy_encoding, encode_cp932, harmonize_legacy_cjk, harmonize_legacy_cjk_with_hint,
};
pub use error::{DataError, Domain, Result};
pub use game::{GameConfig, parse_game};
pub use ini::{GameIni, parse_game_ini};
pub use lz4::decode_block;
pub use map::{
    Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, parse_map,
};
pub use reader::{
    ENCRYPTED_GUIDELINES_NOTICE, Limits, ParseOptions, Parsed, Reader, Span,
    strip_guidelines_notice,
};
pub use stats::{CorpusStats, OpcodeFrequency};
pub use tileset::{TileSet, TileSetData, parse_tilesets};

#[cfg(test)]
mod tests;
