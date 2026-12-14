use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::command::{RawCommand, RouteCommand, opcode_name};
use crate::common::CommonEvents;
use crate::database::Database;
use crate::game::GameConfig;
use crate::map::Map;
use crate::tileset::TileSetData;

/// Aggregate opcode frequencies, command/event/page counts, and format versions
/// across one or more parsed WOLF 2.x / 3.x games.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusStats {
    pub games_counted: usize,
    pub game_string_counts: BTreeMap<u32, usize>,
    pub database_versions: BTreeMap<u8, usize>,
    pub database_count: usize,
    pub database_types: usize,
    pub database_rows: usize,
    pub tileset_versions: BTreeMap<u8, usize>,
    pub tileset_files: usize,
    pub tileset_count: usize,
    pub common_event_versions: BTreeMap<u8, usize>,
    pub common_event_files: usize,
    pub common_event_count: usize,
    pub common_command_count: usize,
    pub map_versions: BTreeMap<u32, usize>,
    pub map_count: usize,
    pub map_event_count: usize,
    pub map_page_count: usize,
    pub map_command_count: usize,
    pub total_command_count: usize,
    pub route_command_count: usize,
    pub opcode_counts: BTreeMap<u32, usize>,
    pub route_opcode_counts: BTreeMap<u8, usize>,
    pub utf8_files: usize,
    pub legacy_files: usize,
    pub compressed_files: usize,
    pub uncompressed_files: usize,
}

/// Summary row for reporting top opcodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpcodeFrequency {
    pub opcode: u32,
    pub name: Option<String>,
    pub count: usize,
}

impl CorpusStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_game(&mut self, game: &GameConfig) {
        self.games_counted += 1;
        *self
            .game_string_counts
            .entry(game.string_count)
            .or_insert(0) += 1;
        self.record_encoding_flag(game.is_utf8);
        self.uncompressed_files += 1;
    }

    pub fn record_database(&mut self, db: &Database) {
        self.database_count += 1;
        *self.database_versions.entry(db.version).or_insert(0) += 1;
        self.database_types += db.types.len();
        for ty in &db.types {
            self.database_rows += ty.rows.len();
        }
        self.record_encoding_flag(db.is_utf8);
        self.record_compression_flag(db.compressed);
    }

    pub fn record_tilesets(&mut self, data: &TileSetData) {
        self.tileset_files += 1;
        *self.tileset_versions.entry(data.version).or_insert(0) += 1;
        self.tileset_count += data.tilesets.len();
        self.record_encoding_flag(data.is_utf8);
        self.uncompressed_files += 1;
    }

    pub fn record_common_events(&mut self, common: &CommonEvents) {
        self.common_event_files += 1;
        *self
            .common_event_versions
            .entry(common.version)
            .or_insert(0) += 1;
        self.common_event_count += common.events.len();
        for ev in &common.events {
            self.common_command_count += ev.commands.len();
            for cmd in &ev.commands {
                self.record_command(cmd);
            }
        }
        self.record_encoding_flag(common.is_utf8);
        self.record_compression_flag(common.compressed);
    }

    pub fn record_map(&mut self, map: &Map) {
        self.map_count += 1;
        *self.map_versions.entry(map.version).or_insert(0) += 1;
        self.map_event_count += map.events.len();
        for ev in &map.events {
            self.map_page_count += ev.pages.len();
            for page in &ev.pages {
                for rc in &page.routes {
                    self.record_route_command(rc);
                }
                self.map_command_count += page.commands.len();
                for cmd in &page.commands {
                    self.record_command(cmd);
                }
            }
        }
        self.record_encoding_flag(map.is_utf8);
        self.record_compression_flag(map.compressed);
    }

    pub fn record_command(&mut self, cmd: &RawCommand) {
        self.total_command_count += 1;
        *self.opcode_counts.entry(cmd.opcode).or_insert(0) += 1;
        if let Some(movement) = &cmd.movement {
            for rc in &movement.routes {
                self.record_route_command(rc);
            }
        }
    }

    pub fn record_route_command(&mut self, rc: &RouteCommand) {
        self.route_command_count += 1;
        *self.route_opcode_counts.entry(rc.opcode).or_insert(0) += 1;
    }

    /// Merge another `CorpusStats` snapshot into `self`.
    pub fn merge(&mut self, other: &CorpusStats) {
        self.games_counted += other.games_counted;
        merge_map(&mut self.game_string_counts, &other.game_string_counts);
        merge_map(&mut self.database_versions, &other.database_versions);
        self.database_count += other.database_count;
        self.database_types += other.database_types;
        self.database_rows += other.database_rows;
        merge_map(&mut self.tileset_versions, &other.tileset_versions);
        self.tileset_files += other.tileset_files;
        self.tileset_count += other.tileset_count;
        merge_map(
            &mut self.common_event_versions,
            &other.common_event_versions,
        );
        self.common_event_files += other.common_event_files;
        self.common_event_count += other.common_event_count;
        self.common_command_count += other.common_command_count;
        merge_map(&mut self.map_versions, &other.map_versions);
        self.map_count += other.map_count;
        self.map_event_count += other.map_event_count;
        self.map_page_count += other.map_page_count;
        self.map_command_count += other.map_command_count;
        self.total_command_count += other.total_command_count;
        self.route_command_count += other.route_command_count;
        merge_map(&mut self.opcode_counts, &other.opcode_counts);
        merge_map(&mut self.route_opcode_counts, &other.route_opcode_counts);
        self.utf8_files += other.utf8_files;
        self.legacy_files += other.legacy_files;
        self.compressed_files += other.compressed_files;
        self.uncompressed_files += other.uncompressed_files;
    }

    /// Return the top `limit` opcodes sorted by descending frequency (ties broken by opcode ascending).
    pub fn top_opcodes(&self, limit: usize) -> Vec<OpcodeFrequency> {
        let mut items: Vec<_> = self
            .opcode_counts
            .iter()
            .map(|(&opcode, &count)| OpcodeFrequency {
                opcode,
                name: opcode_name(opcode).map(str::to_owned),
                count,
            })
            .collect();
        items.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.opcode.cmp(&b.opcode)));
        items.truncate(limit);
        items
    }

    pub fn unique_opcode_count(&self) -> usize {
        self.opcode_counts.len()
    }

    fn record_encoding_flag(&mut self, is_utf8: bool) {
        if is_utf8 {
            self.utf8_files += 1;
        } else {
            self.legacy_files += 1;
        }
    }

    fn record_compression_flag(&mut self, compressed: bool) {
        if compressed {
            self.compressed_files += 1;
        } else {
            self.uncompressed_files += 1;
        }
    }
}

fn merge_map<K: Ord + Copy>(dst: &mut BTreeMap<K, usize>, src: &BTreeMap<K, usize>) {
    for (&k, &v) in src {
        *dst.entry(k).or_insert(0) += v;
    }
}
