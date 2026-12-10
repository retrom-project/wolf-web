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

pub use command::{opcode_name, MoveData, RawCommand, RouteCommand};
pub use common::{
    parse_common_events, CommonCondition, CommonEvent, CommonEvents, CommonMetadata, CommonTail,
};
pub use database::{
    parse_database, parse_database_project, Database, DatabaseProject, DatabaseProjectField,
    DatabaseProjectType, DatabaseRow, DatabaseType,
};
pub use encoding::{
    decode_bytes, decode_text_document, detect_legacy_encoding, harmonize_legacy_cjk, TextEncoding,
    WolfString,
};
pub use error::{DataError, Domain, Result};
pub use game::{parse_game, GameConfig};
pub use ini::{parse_game_ini, GameIni};
pub use lz4::decode_block;
pub use map::{
    parse_map, Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement,
};
pub use reader::{
    strip_guidelines_notice, Limits, ParseOptions, Parsed, Reader, Span,
    ENCRYPTED_GUIDELINES_NOTICE,
};
pub use stats::{CorpusStats, OpcodeFrequency};
pub use tileset::{parse_tilesets, TileSet, TileSetData};

#[cfg(test)]
mod tests;
