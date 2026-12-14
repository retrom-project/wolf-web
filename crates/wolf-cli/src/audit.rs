use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wolf_core::rich_text::{InlineImageSlice, parse_inline_image_spec};
use wolf_core::world::wolf_screen_size_class;
use wolf_data::{
    Database, GameConfig, Map, ParseOptions, RawCommand, RouteCommand, Span, TextEncoding,
    TileSetData, WolfString, detect_legacy_encoding, opcode_name, parse_common_events,
    parse_database, parse_game, parse_game_ini, parse_map, parse_tilesets,
};
use wolf_media::{FontBank, FontSelector};
use wolf_vfs::WolfVfs;

use crate::mount::mount_game_with_dxa_keys;

/// Per-font-face static vertical metrics audit entry (Permanent Audit Rule 1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FontMetricsAuditEntry {
    pub game: String,
    pub path: String,
    pub face_index: usize,
    pub family_names: Vec<String>,
    pub size_px: u32,
    pub ascent: f32,
    pub descent: f32,
    pub cell_height: u32,
    pub sample_chars_tested: usize,
    /// Worst (most negative) `baseline_y + glyph.top` across representative glyphs (`< 0` = top overhang).
    pub min_glyph_y: i32,
    /// Worst bottom overhang past `max(cell_height, size_px)` across representative glyphs.
    pub max_bottom_overflow: i32,
    /// Character that produced `min_glyph_y`, if any.
    pub worst_top_char: Option<String>,
    /// `ascent / (ascent - descent)` vertical balance ratio.
    pub ascent_ratio: f32,
    pub issues: Vec<String>,
}

/// Aggregated static all-font vertical metrics audit summary (Permanent Audit Rule 1).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FontAuditSummary {
    pub font_files_scanned: usize,
    pub faces_scanned: usize,
    pub healthy_faces: usize,
    #[serde(default)]
    pub load_errors: Vec<String>,
    #[serde(default)]
    pub clipped_faces: Vec<FontMetricsAuditEntry>,
    #[serde(default)]
    pub unbalanced_faces: Vec<FontMetricsAuditEntry>,
}

impl FontAuditSummary {
    pub fn merge(&mut self, other: &Self) {
        self.font_files_scanned += other.font_files_scanned;
        self.faces_scanned += other.faces_scanned;
        self.healthy_faces += other.healthy_faces;
        self.load_errors.extend(other.load_errors.iter().cloned());
        self.clipped_faces
            .extend(other.clipped_faces.iter().cloned());
        self.unbalanced_faces
            .extend(other.unbalanced_faces.iter().cloned());
    }

    pub fn has_failures(&self) -> bool {
        !self.load_errors.is_empty() || !self.clipped_faces.is_empty()
    }
}

/// Single missing static asset reference detected during VFS reachability audit (Permanent Audit Rule 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetReachabilityIssue {
    pub game: String,
    pub category: String,
    pub asset_path: String,
    pub source: String,
}

/// Aggregated static all-asset VFS reachability audit summary (Permanent Audit Rule 2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetReachabilityAudit {
    pub tileset_refs_checked: usize,
    pub parallax_refs_checked: usize,
    pub inline_icon_refs_checked: usize,
    pub static_file_refs_checked: usize,
    #[serde(default)]
    pub missing_tilesets: Vec<AssetReachabilityIssue>,
    #[serde(default)]
    pub missing_parallaxes: Vec<AssetReachabilityIssue>,
    #[serde(default)]
    pub missing_inline_icons: Vec<AssetReachabilityIssue>,
    #[serde(default)]
    pub missing_static_files: Vec<AssetReachabilityIssue>,
}

impl AssetReachabilityAudit {
    pub fn merge(&mut self, other: &Self) {
        self.tileset_refs_checked += other.tileset_refs_checked;
        self.parallax_refs_checked += other.parallax_refs_checked;
        self.inline_icon_refs_checked += other.inline_icon_refs_checked;
        self.static_file_refs_checked += other.static_file_refs_checked;
        self.missing_tilesets
            .extend(other.missing_tilesets.iter().cloned());
        self.missing_parallaxes
            .extend(other.missing_parallaxes.iter().cloned());
        self.missing_inline_icons
            .extend(other.missing_inline_icons.iter().cloned());
        self.missing_static_files
            .extend(other.missing_static_files.iter().cloned());
    }

    pub fn has_critical_missing(&self) -> bool {
        !self.missing_tilesets.is_empty()
            || !self.missing_parallaxes.is_empty()
            || !self.missing_inline_icons.is_empty()
    }
}

/// Literal parameter domain statistics for an `op=150` / `op=290` parameter (Permanent Audit Rule 4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamDomainStat {
    pub hits: u64,
    pub min: i32,
    pub max: i32,
    pub zero_hits: u64,
    pub negative_hits: u64,
    pub games: BTreeSet<String>,
    pub min_sample: String,
    pub max_sample: String,
    #[serde(default)]
    pub outside_typical_hits: u64,
    #[serde(default)]
    pub outside_typical_sample: String,
}

impl Default for ParamDomainStat {
    fn default() -> Self {
        Self {
            hits: 0,
            min: i32::MAX,
            max: i32::MIN,
            zero_hits: 0,
            negative_hits: 0,
            games: BTreeSet::new(),
            min_sample: String::new(),
            max_sample: String::new(),
            outside_typical_hits: 0,
            outside_typical_sample: String::new(),
        }
    }
}

impl ParamDomainStat {
    fn record(
        &mut self,
        game: &str,
        value: i32,
        typical_range: Option<(i32, i32)>,
        sample_fn: impl FnOnce() -> String,
    ) {
        self.hits += 1;
        self.games.insert(game.to_owned());
        if value == 0 {
            self.zero_hits += 1;
        }
        if value < 0 {
            self.negative_hits += 1;
        }
        let is_new_min = value < self.min;
        let is_new_max = value > self.max;
        let outside = typical_range.is_some_and(|(lo, hi)| value < lo || value > hi);
        let need_sample =
            is_new_min || is_new_max || (outside && self.outside_typical_sample.is_empty());
        let sample = if need_sample { Some(sample_fn()) } else { None };
        if is_new_min {
            self.min = value;
            if let Some(ref s) = sample {
                self.min_sample = s.clone();
            }
        }
        if is_new_max {
            self.max = value;
            if let Some(ref s) = sample {
                self.max_sample = s.clone();
            }
        }
        if outside {
            self.outside_typical_hits += 1;
            if self.outside_typical_sample.is_empty()
                && let Some(s) = sample
            {
                self.outside_typical_sample = s;
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        if other.hits == 0 {
            return;
        }
        self.hits += other.hits;
        self.zero_hits += other.zero_hits;
        self.negative_hits += other.negative_hits;
        self.games.extend(other.games.iter().cloned());
        if other.min < self.min {
            self.min = other.min;
            self.min_sample = other.min_sample.clone();
        }
        if other.max > self.max {
            self.max = other.max;
            self.max_sample = other.max_sample.clone();
        }
        self.outside_typical_hits += other.outside_typical_hits;
        if self.outside_typical_sample.is_empty() && !other.outside_typical_sample.is_empty() {
            self.outside_typical_sample = other.outside_typical_sample.clone();
        }
    }
}

/// Hard `wolf-core` parameter/form rejection detected statically across corpus scripts (Rule 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamDomainViolation {
    pub game: String,
    pub opcode: u32,
    pub submode: String,
    pub param: String,
    pub value: i32,
    pub expected: String,
    pub source: String,
}

/// Aggregated `op=290` / `op=150` parameter domain audit plus `op=121 real_math` & `op=174` tracking (Rule 4).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParamDomainAudit {
    #[serde(default)]
    pub domains: BTreeMap<String, ParamDomainStat>,
    /// Hard violations where a corpus literal/flag would trigger `InvalidArgs` / `Unsupported` in `wolf-core`.
    #[serde(default)]
    pub violations: Vec<ParamDomainViolation>,
    /// `op=121` invocations with `flags & 0x02` (`実数計算` / real-number `f64` mode), keyed by `bin=<b:x>,upd=<u:x>`.
    #[serde(default)]
    pub real_math_121: BTreeMap<String, UsageEntry>,
    /// `op=174` (`ReturnToTitle`) invocations across the corpus.
    #[serde(default)]
    pub return_to_title_174: UsageEntry,
    /// `op=101` (`Message`) immediately followed by `op=102` (`Choice`) in the same command list
    /// (native attached-choice lookahead per `fe2.exe 0x452c56..0x452ce9`).
    #[serde(default)]
    pub attached_choice_101_102: UsageEntry,
    /// `op=122` with `source_mode == 2` (`flags & 0x0F == 2`: indirect string-var pointer read
    /// returning `"<<ERROR>>"` on numeric/non-string targets per `Thicc Rogue.exe 0x45632e..0x47060b`).
    #[serde(default)]
    pub indirect_str_122_mode2: UsageEntry,
    /// `op=150` (`Create`) passing non-zero/variable rotation (`args[10] != 0 && != -1_000_000`) to
    /// picture kinds that suppress rotation natively (`"window"` always; `"string_pre230"` for `word[18] < 230`).
    #[serde(default)]
    pub suppressed_pic_rotation_150: BTreeMap<String, UsageEntry>,
    /// Rich-text cursor positioning controls (`\ax[]`, `\ay[]`, `\mx[]`, `\my[]`) in games with
    /// `base_draw_scale >= 2` (`viewport == [320, 240]` OR `cfg[32] >= 2` OR `cfg[21] >= 2`,
    /// where native `GamePro.exe` scales cursor deltas by `1 / base_draw_scale`).
    #[serde(default)]
    pub scaled_320x240_cursor_controls: BTreeMap<String, UsageEntry>,
    /// Database string cells containing deferred variable-expansion templates (`\cself[]`, `\s[]`,
    /// `\v[]`, `\udb[]`, `\cdb[]`, `\sdb[]`, etc.), e.g. `Drago Noka UDB[32]` (`\cself[5]`).
    #[serde(default)]
    pub db_expansion_templates: BTreeMap<String, UsageEntry>,
    /// `op=290` `0x02` map zoom-out invocations with literal `1..100` percent (`< 100%` zoom).
    #[serde(default)]
    pub map_zoom_out_290: UsageEntry,
    /// `op=150` `b0=0x30` (`operation == 0, variant == 3`) static `<...>` generated window/shape tags
    /// (e.g. `<SQUARE>`, `<CIRCLE>FRAME`, `<GRADY-000-999>`). Unsupported tags emit hard violations.
    #[serde(default)]
    pub generated_window_tags_150: BTreeMap<String, UsageEntry>,
    /// `op=150` file-picture (`variant 0|1`) static `<...>` tags (`<SCREENSHOT>`, `<MAP_SCREENSHOT>`,
    /// `<CUT/X..-../Y..-..>` crop prefix, or unrecognized tags), keyed `"file:<TAG>"`.
    #[serde(default)]
    pub picture_tags_150: BTreeMap<String, UsageEntry>,
    /// `op=112` (`lhs` and `rhs_mode == 1`) and `op=210` / `op=300` non-literal string-arg operands
    /// referencing `DatabaseAddress` (`>= 1_000_000_000`: `UserDB` / `ChangeDB` / `SysDB`).
    #[serde(default)]
    pub string_operand_db_refs: BTreeMap<String, UsageEntry>,
    /// MapEvent (`ctx.common_event == None`) `op=210` / `op=300` / `op=112` operands referencing
    /// contextual CommonEvent self variables (`cself`, `1_600_000..=1_699_999`), e.g. `Misao HD`
    /// `Map#17 Ev#1 p2[83]` passing unused optional `1_600_005` (`CSelf5`) from a MapEvent.
    #[serde(default)]
    pub map_event_cself_calls: BTreeMap<String, UsageEntry>,
    /// `op=123` / `op=124` gamepad button code checks (`301..=315`, dynamic var refs, and `any` polls).
    #[serde(default)]
    pub gamepad_button_checks: BTreeMap<String, UsageEntry>,
    /// Commands, submodes, or selectors that `wolf-core` silently ignores, falls through via `_ =>`,
    /// or degrades via `Compat` warning (Wave 13 Surface 1).
    #[serde(default)]
    pub silent_fallbacks: BTreeMap<String, UsageEntry>,
}

impl ParamDomainAudit {
    pub fn merge(&mut self, other: &Self) {
        for (k, v) in &other.domains {
            self.domains.entry(k.clone()).or_default().merge(v);
        }
        self.violations.extend(other.violations.iter().cloned());
        merge_usage_map(&mut self.real_math_121, &other.real_math_121);
        self.return_to_title_174.merge(&other.return_to_title_174);
        self.attached_choice_101_102
            .merge(&other.attached_choice_101_102);
        self.indirect_str_122_mode2
            .merge(&other.indirect_str_122_mode2);
        merge_usage_map(
            &mut self.suppressed_pic_rotation_150,
            &other.suppressed_pic_rotation_150,
        );
        merge_usage_map(
            &mut self.scaled_320x240_cursor_controls,
            &other.scaled_320x240_cursor_controls,
        );
        merge_usage_map(
            &mut self.db_expansion_templates,
            &other.db_expansion_templates,
        );
        self.map_zoom_out_290.merge(&other.map_zoom_out_290);
        merge_usage_map(
            &mut self.generated_window_tags_150,
            &other.generated_window_tags_150,
        );
        merge_usage_map(&mut self.picture_tags_150, &other.picture_tags_150);
        merge_usage_map(
            &mut self.string_operand_db_refs,
            &other.string_operand_db_refs,
        );
        merge_usage_map(
            &mut self.map_event_cself_calls,
            &other.map_event_cself_calls,
        );
        merge_usage_map(
            &mut self.gamepad_button_checks,
            &other.gamepad_button_checks,
        );
        merge_usage_map(&mut self.silent_fallbacks, &other.silent_fallbacks);
    }

    pub fn has_violations(&self) -> bool {
        !self.violations.is_empty()
    }
}

/// Audit summary for a single `Sys[N]` (`9_000_000+N`) or `SysS[N]` (`9_900_000+N`) slot (Rule 5).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemVarSlotAudit {
    pub index: i32,
    /// `"populated"`, `"zero_default_handled"`, or `"uninitialized"` in `wolf-core`.
    pub wolf_core_status: String,
    pub read_hits: u64,
    pub write_hits: u64,
    pub read_games: BTreeSet<String>,
    pub write_games: BTreeSet<String>,
    /// Games that READ this slot without any script write to it in that game.
    pub read_without_write_games: BTreeSet<String>,
    pub sample_read: String,
    #[serde(default)]
    pub sample_write: String,
}

/// Aggregated `Sys[N]` & `SysS[N]` uninitialized-read and unconsumed-write audit (Permanent Audit Rule 5).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemVarAudit {
    /// Per-slot `Sys[N]` (`9_000_000 + N`) audit entries for every read slot.
    #[serde(default)]
    pub sys_var_reads: BTreeMap<i32, SystemVarSlotAudit>,
    /// Per-slot `SysS[N]` (`9_900_000 + N`) audit entries for every read slot.
    #[serde(default)]
    pub sys_str_reads: BTreeMap<i32, SystemVarSlotAudit>,
    /// `Sys[N]` slots read without script write that `wolf-core` never initializes or handles.
    #[serde(default)]
    pub uninitialized_sys_var_reads: Vec<SystemVarSlotAudit>,
    /// `SysS[N]` slots read without script write that `wolf-core` never initializes or handles.
    #[serde(default)]
    pub uninitialized_sys_str_reads: Vec<SystemVarSlotAudit>,
    /// `Sys[N]` slots written by games that `wolf-core` classifies as `"uninitialized"` (informational).
    #[serde(default)]
    pub unconsumed_sys_var_writes: Vec<SystemVarSlotAudit>,
    /// `Sys[N]` slots `wolf-core` populates itself whose script writes are silently discarded
    /// (`wolf_core_status = "overwritten"`) or never read back (`"not_consumed"`).
    #[serde(default)]
    pub readonly_sys_var_writes: Vec<SystemVarSlotAudit>,
    /// `SysS[N]` slots written by games that `wolf-core` classifies as `"uninitialized"` (informational).
    #[serde(default)]
    pub unconsumed_sys_str_writes: Vec<SystemVarSlotAudit>,
}

impl SystemVarAudit {
    pub fn recompute_from_report(report: &AuditReport) -> Self {
        let mut out = Self::default();

        for (&idx, rd) in &report.sys_vars_read {
            let wr = report.sys_vars_write.get(&idx);
            let write_games = wr.map(|u| u.games.clone()).unwrap_or_default();
            let read_without_write_games: BTreeSet<String> =
                rd.games.difference(&write_games).cloned().collect();
            let status = classify_wolf_core_sys_var(idx);
            let entry = SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.hits,
                write_hits: wr.map_or(0, |u| u.hits),
                read_games: rd.games.clone(),
                write_games,
                read_without_write_games: read_without_write_games.clone(),
                sample_read: rd.sample.clone(),
                sample_write: wr.map(|u| u.sample.clone()).unwrap_or_default(),
            };
            if status == "uninitialized" && !read_without_write_games.is_empty() {
                out.uninitialized_sys_var_reads.push(entry.clone());
            }
            out.sys_var_reads.insert(idx, entry);
        }

        for (&idx, wr) in &report.sys_vars_write {
            let write_status = classify_wolf_core_sys_var_write(idx);
            if matches!(
                write_status,
                "overwritten" | "not_consumed" | "native_readonly"
            ) && !wr.games.is_empty()
            {
                let rd = report.sys_vars_read.get(&idx);
                let read_games = rd.map(|u| u.games.clone()).unwrap_or_default();
                let read_without_write_games: BTreeSet<String> =
                    read_games.difference(&wr.games).cloned().collect();
                out.readonly_sys_var_writes.push(SystemVarSlotAudit {
                    index: idx,
                    wolf_core_status: write_status.to_owned(),
                    read_hits: rd.map_or(0, |u| u.hits),
                    write_hits: wr.hits,
                    read_games,
                    write_games: wr.games.clone(),
                    read_without_write_games,
                    sample_read: rd.map(|u| u.sample.clone()).unwrap_or_default(),
                    sample_write: wr.sample.clone(),
                });
            }
            let status = classify_wolf_core_sys_var(idx);
            if status != "uninitialized" || wr.games.is_empty() {
                continue;
            }
            let rd = report.sys_vars_read.get(&idx);
            let read_games = rd.map(|u| u.games.clone()).unwrap_or_default();
            let read_without_write_games: BTreeSet<String> =
                read_games.difference(&wr.games).cloned().collect();
            out.unconsumed_sys_var_writes.push(SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.map_or(0, |u| u.hits),
                write_hits: wr.hits,
                read_games,
                write_games: wr.games.clone(),
                read_without_write_games,
                sample_read: rd.map(|u| u.sample.clone()).unwrap_or_default(),
                sample_write: wr.sample.clone(),
            });
        }

        // Actual WOLF `SysS[N]` lives at `9_900_000..=9_999_999` (stored in `high_sys_vars_*`).
        for (&raw_addr, rd) in &report.high_sys_vars_read {
            if !(9_900_000..=9_999_999).contains(&raw_addr) {
                continue;
            }
            let idx = raw_addr - 9_900_000;
            let wr = report.high_sys_vars_write.get(&raw_addr);
            let write_games = wr.map(|u| u.games.clone()).unwrap_or_default();
            let read_without_write_games: BTreeSet<String> =
                rd.games.difference(&write_games).cloned().collect();
            let status = classify_wolf_core_sys_str(idx);
            let entry = SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.hits,
                write_hits: wr.map_or(0, |u| u.hits),
                read_games: rd.games.clone(),
                write_games,
                read_without_write_games: read_without_write_games.clone(),
                sample_read: rd.sample.clone(),
                sample_write: wr.map(|u| u.sample.clone()).unwrap_or_default(),
            };
            if status == "uninitialized" && !read_without_write_games.is_empty() {
                out.uninitialized_sys_str_reads.push(entry.clone());
            }
            out.sys_str_reads.insert(idx, entry);
        }

        for (&raw_addr, wr) in &report.high_sys_vars_write {
            if !(9_900_000..=9_999_999).contains(&raw_addr) {
                continue;
            }
            let idx = raw_addr - 9_900_000;
            let status = classify_wolf_core_sys_str(idx);
            if status != "uninitialized" || wr.games.is_empty() {
                continue;
            }
            let rd = report.high_sys_vars_read.get(&raw_addr);
            let read_games = rd.map(|u| u.games.clone()).unwrap_or_default();
            let read_without_write_games: BTreeSet<String> =
                read_games.difference(&wr.games).cloned().collect();
            out.unconsumed_sys_str_writes.push(SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.map_or(0, |u| u.hits),
                write_hits: wr.hits,
                read_games,
                write_games: wr.games.clone(),
                read_without_write_games,
                sample_read: rd.map(|u| u.sample.clone()).unwrap_or_default(),
                sample_write: wr.sample.clone(),
            });
        }

        out
    }
}

/// Audit entry for a single `Game.dat` `configuration[index]` byte slot (Rule 6).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameConfigSlotAudit {
    pub index: usize,
    pub consumed_by_wolf_core: bool,
    pub distinct_values: BTreeMap<u8, BTreeSet<String>>,
}

/// Bucket statistics for picture ID layer bands (`<= -100_000`, `-99_999..=-1`, `0..=99_999`, `>= 100_000`) (Rule 6).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PictureLayerBucketStat {
    pub hits: u64,
    pub min_id: i32,
    pub max_id: i32,
    pub games: BTreeSet<String>,
    pub sample: String,
}

impl Default for PictureLayerBucketStat {
    fn default() -> Self {
        Self {
            hits: 0,
            min_id: i32::MAX,
            max_id: i32::MIN,
            games: BTreeSet::new(),
            sample: String::new(),
        }
    }
}

impl PictureLayerBucketStat {
    fn record(&mut self, game: &str, id: i32, sample_fn: impl FnOnce() -> String) {
        self.hits += 1;
        self.games.insert(game.to_owned());
        if id < self.min_id {
            self.min_id = id;
        }
        if id > self.max_id {
            self.max_id = id;
        }
        if self.sample.is_empty() {
            self.sample = sample_fn();
        }
    }

    fn merge(&mut self, other: &Self) {
        if other.hits == 0 {
            return;
        }
        self.hits += other.hits;
        self.games.extend(other.games.iter().cloned());
        if other.min_id < self.min_id {
            self.min_id = other.min_id;
        }
        if other.max_id > self.max_id {
            self.max_id = other.max_id;
        }
        if self.sample.is_empty() && !other.sample.is_empty() {
            self.sample = other.sample.clone();
        }
    }
}

/// Aggregated `Game.dat` `configuration[0..42]`, negative picture layer, and `DatabaseType.tag` audit (Rule 6).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameConfigAndLayerAudit {
    /// Non-zero or multi-value `Game.dat` `configuration[0..42]` slots NOT yet consumed by `wolf-core`.
    #[serde(default)]
    pub unconsumed_config_slots: Vec<GameConfigSlotAudit>,
    /// Consumed `Game.dat` `configuration[0..42]` slots observed across the corpus.
    #[serde(default)]
    pub consumed_config_slots: Vec<GameConfigSlotAudit>,
    /// Picture ID layer band usage (`background_le_neg100k`, `map_floor_neg99999_to_neg1`, `map_0_to_99999`, `ui_ge_100k`, `dynamic_var_ref`).
    #[serde(default)]
    pub picture_layer_buckets: BTreeMap<String, PictureLayerBucketStat>,
    /// `DatabaseType.tag` values observed across `SysDB` / `UserDB` / `ChangeDB` (`"<kind>:tag=<tag>"`).
    #[serde(default)]
    pub database_type_tags: BTreeMap<String, UsageEntry>,
}

impl GameConfigAndLayerAudit {
    pub fn merge(&mut self, other: &Self) {
        for (k, v) in &other.picture_layer_buckets {
            self.picture_layer_buckets
                .entry(k.clone())
                .or_default()
                .merge(v);
        }
        merge_usage_map(&mut self.database_type_tags, &other.database_type_tags);
    }

    pub fn recompute_config_slots(
        &mut self,
        game_dat_config: &BTreeMap<usize, BTreeMap<u8, BTreeSet<String>>>,
    ) {
        self.unconsumed_config_slots.clear();
        self.consumed_config_slots.clear();
        for (&idx, vals) in game_dat_config {
            let consumed = is_wolf_core_consumed_game_dat_config(idx);
            let slot = GameConfigSlotAudit {
                index: idx,
                consumed_by_wolf_core: consumed,
                distinct_values: vals.clone(),
            };
            if consumed {
                self.consumed_config_slots.push(slot);
            } else {
                let has_nonzero_or_varies = vals.len() > 1 || vals.keys().any(|&b| b != 0);
                if has_nonzero_or_varies {
                    self.unconsumed_config_slots.push(slot);
                }
            }
        }
    }
}

/// Static operand address-domain matrix and type-mismatch anomalies across WOLF opcodes (Wave 13 Surface 2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OperandDomainAudit {
    /// Observed operand address classes keyed by `"<op>:<slot>:<ctx(map|ce)>:<domain>"`.
    #[serde(default)]
    pub matrix: BTreeMap<String, UsageEntry>,
    /// Operand-domain mismatches against `wolf-core`'s actual decoder
    /// (e.g. MapEvent `cself` write/read, string-var in numeric-dst, numeric-var in string slot).
    #[serde(default)]
    pub anomalies: BTreeMap<String, UsageEntry>,
    /// Operands in non-standard high address banks that `wolf-core::arithmetic::decode_address`
    /// rejects (`high_16m` = `16_000_000..=16_999_999`, `high_sys_other` = `9_200_000..=9_899_999`,
    /// `other_high` = any other unmapped `>= 1_000_000` value), keyed `"<domain>:<op>:<slot>:<value>"`.
    #[serde(default)]
    pub high_address_operands: BTreeMap<String, UsageEntry>,
}

impl OperandDomainAudit {
    pub fn merge(&mut self, other: &Self) {
        merge_usage_map(&mut self.matrix, &other.matrix);
        merge_usage_map(&mut self.anomalies, &other.anomalies);
        merge_usage_map(
            &mut self.high_address_operands,
            &other.high_address_operands,
        );
    }
}

/// Exact rich-text & inline-escape coverage matrix across display scripts and databases (Wave 13 Surface 3).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RichTextAudit {
    /// Display-script control codes (`101`, `102`, `150` variant 2, non-file `122`),
    /// keyed by `"<status>:<token>"` (`rendered`, `expanded`, `noop_parsed`, `unrecognized_skipped`).
    #[serde(default)]
    pub controls_by_status: BTreeMap<String, UsageEntry>,
    /// Database (`SysDB`/`UserDB`/`ChangeDB`) text-cell control codes, keyed by `"<status>:<token>"`.
    #[serde(default)]
    pub db_controls_by_status: BTreeMap<String, UsageEntry>,
    /// Font scale / `cfg[14]` matrix (`"scale=<1|2|3>,cfg14=<0|1|2>:<token>"`) for layout-sensitive controls.
    #[serde(default)]
    pub scale_cfg14_matrix: BTreeMap<String, UsageEntry>,
    /// Valid WOLF 3.5+ inline rich-text image tags (`<CUT/...>`, `<DIV/...>`, `<ANIME/...>`)
    /// inside `\img[...]` / `\imgS[...]` across scripts and databases.
    #[serde(default)]
    pub inline_image_tags: BTreeMap<String, UsageEntry>,
    /// Malformed known `<CUT/...>`/`<DIV/...>`/`<ANIME/...>` tags or unknown `<...>` prefixes
    /// inside `\img[...]` / `\imgS[...]`.
    #[serde(default)]
    pub malformed_inline_image_tags: BTreeMap<String, UsageEntry>,
}

impl RichTextAudit {
    pub fn merge(&mut self, other: &Self) {
        merge_usage_map(&mut self.controls_by_status, &other.controls_by_status);
        merge_usage_map(
            &mut self.db_controls_by_status,
            &other.db_controls_by_status,
        );
        merge_usage_map(&mut self.scale_cfg14_matrix, &other.scale_cfg14_matrix);
        merge_usage_map(&mut self.inline_image_tags, &other.inline_image_tags);
        merge_usage_map(
            &mut self.malformed_inline_image_tags,
            &other.malformed_inline_image_tags,
        );
    }
}

/// Static audio codec/container coverage audit across Map BGM/BGS, `op=140`, SysDB BGM/BGS/SE,
/// inline `\se[...]`, and VFS audio files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioCodecAudit {
    /// Supported pure-Rust `wolf-media` audio extensions (`ogg`, `oga`, `opus`, `flac`, `m4a`,
    /// `aac`, `mp3`, `wav`, `mid`, `midi`, plus `mp4` in audio contexts), keyed by `"<ext>"`.
    #[serde(default)]
    pub supported_extensions: BTreeMap<String, UsageEntry>,
    /// Supported audio refs broken down by `"<source>:<ext>"` (`vfs`, `op140`, `sysdb_bgm`,
    /// `sysdb_bgs`, `sysdb_se`, `map_bgm`, `map_bgs`, `rt_se`).
    #[serde(default)]
    pub supported_by_source: BTreeMap<String, UsageEntry>,
    /// Unsupported or exotic audio extensions (`wma`, `aiff`, `ape`, etc.) keyed by `"<ext>"`.
    #[serde(default)]
    pub unsupported_extensions: BTreeMap<String, UsageEntry>,
    /// Unsupported audio refs broken down by `"<source>:<ext>"`.
    #[serde(default)]
    pub unsupported_by_source: BTreeMap<String, UsageEntry>,
}

impl AudioCodecAudit {
    pub fn merge(&mut self, other: &Self) {
        merge_usage_map(&mut self.supported_extensions, &other.supported_extensions);
        merge_usage_map(&mut self.supported_by_source, &other.supported_by_source);
        merge_usage_map(
            &mut self.unsupported_extensions,
            &other.unsupported_extensions,
        );
        merge_usage_map(
            &mut self.unsupported_by_source,
            &other.unsupported_by_source,
        );
    }

    pub fn has_unsupported(&self) -> bool {
        !self.unsupported_extensions.is_empty()
    }
}

/// Static video container browser-compatibility audit across `op=150` video pictures and VFS video files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoCompatAudit {
    /// Browser-playable video containers (HTML `<video>`: `mp4`, `webm`, `m4v`; built-in lazy
    /// `wolf-ogv.wasm` Theora/Vorbis decoder: `ogv`) keyed by `"<ext>"`.
    #[serde(default)]
    pub browser_native: BTreeMap<String, UsageEntry>,
    /// Browser-playable video refs broken down by `"<source>:<ext>"` (`op150`, `vfs`).
    #[serde(default)]
    pub browser_native_by_source: BTreeMap<String, UsageEntry>,
    /// Browser-incompatible Windows/legacy video containers (`avi`, `wmv`, `mpg`, `mpeg`, `mkv`,
    /// `mov`, etc.) keyed by `"<ext>"`.
    #[serde(default)]
    pub browser_incompatible: BTreeMap<String, UsageEntry>,
    /// Browser-incompatible video refs broken down by `"<source>:<ext>"`.
    #[serde(default)]
    pub browser_incompatible_by_source: BTreeMap<String, UsageEntry>,
}

impl VideoCompatAudit {
    pub fn merge(&mut self, other: &Self) {
        merge_usage_map(&mut self.browser_native, &other.browser_native);
        merge_usage_map(
            &mut self.browser_native_by_source,
            &other.browser_native_by_source,
        );
        merge_usage_map(&mut self.browser_incompatible, &other.browser_incompatible);
        merge_usage_map(
            &mut self.browser_incompatible_by_source,
            &other.browser_incompatible_by_source,
        );
    }

    pub fn has_incompatible(&self) -> bool {
        !self.browser_incompatible.is_empty()
    }
}

/// Static save/load/patch target & trigger-context audit across `op=220/222/122(0x600)/251(export)` (Wave 13 Surface 4).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SaveTargetAudit {
    /// Observed save/file-write targets keyed by `"<op>:<action>:<trigger>:<target_class>"`.
    #[serde(default)]
    pub entries: BTreeMap<String, UsageEntry>,
    /// High-interest save-persistence patterns worth reviewing against `save_store.rs`
    /// (`222` on non-system-snapshot targets, or writes inside Auto/Parallel triggers).
    #[serde(default)]
    pub review_flags: BTreeMap<String, UsageEntry>,
    /// Pre-bundled `Save/*` files shipped inside the game archive VFS, keyed by
    /// `classify_save_store_path` class (e.g. `custom_sav_progress`, `settings_basename`).
    #[serde(default)]
    pub prebundled_save_files: BTreeMap<String, UsageEntry>,
}

impl SaveTargetAudit {
    pub fn merge(&mut self, other: &Self) {
        merge_usage_map(&mut self.entries, &other.entries);
        merge_usage_map(&mut self.review_flags, &other.review_flags);
        merge_usage_map(
            &mut self.prebundled_save_files,
            &other.prebundled_save_files,
        );
    }
}

/// Permanent static coverage audit for universal WOLF 3.x differential-compatibility classes
/// discovered during the `cmp-3x` campaign (looping maps, `SysDB[9]` shadow sheets, pre-bundled
/// `Save/*` COW files, `op=123` mode 4 hold-tick polling & extended pad buttons `317..=320`,
/// `op=150` Move pattern switching, `op=250` dynamic name-selector escapes, `op=300` dynamic
/// name calls, `Sys[52..=57]`/`SysS[1..=6]` key-binding sync, `Sys[84]` on non-standard HD
/// resolutions, and `\f+[n]` relative font-size deltas).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Wolf3xCompatAudit {
    #[serde(default)]
    pub signals: BTreeMap<String, UsageEntry>,
}

impl Wolf3xCompatAudit {
    pub fn merge(&mut self, other: &Self) {
        merge_usage_map(&mut self.signals, &other.signals);
    }
}

/// Returns `"populated"`, `"zero_default_handled"`, or `"uninitialized"` for `Sys[idx]` in `wolf-core`.
pub fn classify_wolf_core_sys_var(idx: i32) -> &'static str {
    match idx {
        // Boot-initialized or runtime-updated by `wolf-core` (`engine.rs`, `world.rs`, `vm.rs`, `scene.rs`, `audio.rs`)
        0..=20
        | 22..=23
        | 25..=32
        | 35..=37
        | 39
        | 49..=50
        | 52..=57
        | 59..=68
        | 71..=72
        | 74
        | 77..=85
        | 87..=91
        | 93..=98
        | 100..=102
        | 104..=105
        | 108
        | 110..=111
        | 113..=120
        | 125
        | 129..=132
        | 134..=136
        | 140..=141
        | 143
        | 150
        | 155..=160
        | 163 => "populated",
        // Native `0` default and explicitly honored on read/write (`21` text drop shadow,
        // `34` char Y offset, `38` key-wait mouse/pad mask, `75` UTC clock mode, `99` active BGS
        // channel, `122` map smooth zoom, `123` one-shot sharp picture scale, `127` skip map tile
        // save), or browser-host desktop/offline no-op (`43..=48` HTTP DL, `112` test-play,
        // `137..=138`/`146`/`148` desktop window/DirectInput).
        21
        | 24
        | 33..=34
        | 38
        | 40..=48
        | 73
        | 75
        | 99
        | 112
        | 122..=123
        | 127
        | 137..=138
        | 146
        | 148 => "zero_default_handled",
        _ => "uninitialized",
    }
}

/// Returns how `wolf-core` treats a script write to `Sys[idx]` (synced with `world.rs::write_system_number`,
/// `engine.rs`, `vm.rs`, `scene.rs`, `audio.rs`, `save.rs`, and WOLF 3.72 `sub_9CF060`):
/// - `"write_consumed"`: `wolf-core` reads the written value back and it affects runtime behavior
///   (UI coords, font size/weight `8`/`125`, writable frame counter `28`, play time `29..=30`,
///   char Y offset `34`, key-wait mask `38`, key bindings, fog/parallax, mouse `71..=72`, UTC/clock
///   `75`/`83`, audio pan/vol/pitch `93..=102`, camera `104..=105`, RNG `110`, map smooth zoom `122`,
///   map tile no-save `127`, gamepad POV/stick `134..=135`, smooth scale `140`, escape disable `150`).
/// - `"script_persistent"`: writable & persisted in `wolf-core` for script read-back matching native
///   WOLF 3.72 (`0` face ID, `25` save slot, `120` reset history; 0 native engine readers).
/// - `"desktop_noop"`: desktop/OS-only or host-layer echo slots stored/clamped in `world.rs`
///   without a core consumer (`136`, `137`, `138`, `146`, `148`, `163`).
/// - `"native_readonly"`: explicitly ignored in both native WOLF 3.72 `sub_9CF060` and
///   `world.rs::write_system_number` (`12, 13, 20, 24, 31, 32, 35, 39, 43..=47, 51, 69, 70,
///   76..=82, 84, 85, 108, 111..=119, 121, 143, 155..=160`).
/// - `"zero_default_handled"` / `"uninitialized"`: other slots matching [`classify_wolf_core_sys_var`].
pub fn classify_wolf_core_sys_var_write(idx: i32) -> &'static str {
    match idx {
        // Actively read back by `engine.rs`, `vm.rs`, `scene.rs`, `audio.rs`, `save.rs`, `world.rs`.
        1..=11
        | 14..=19
        | 21..=23
        | 26..=30
        | 34
        | 36..=38
        | 49..=50
        | 52..=57
        | 59..=68
        | 71..=75
        | 83
        | 87..=91
        | 93..=102
        | 104..=105
        | 110
        | 122..=123
        | 125
        | 127
        | 129..=132
        | 134..=135
        | 140
        | 150 => "write_consumed",
        // Writable script-persistent slots with 0 native engine readers in WOLF 3.72 (`sub_9CF060`).
        0 | 25 | 120 => "script_persistent",
        // Desktop/OS-only or host-layer echo slots (stored/clamped in `world.rs`, no core reader).
        136 | 137 | 138 | 146 | 148 | 163 => "desktop_noop",
        // Native read-only slots explicitly ignored in `world.rs::write_system_number` (`sub_9CF060`).
        12
        | 13
        | 20
        | 24
        | 31
        | 32
        | 35
        | 39
        | 43..=47
        | 51
        | 69
        | 70
        | 76..=82
        | 84
        | 85
        | 108
        | 111..=119
        | 121
        | 143
        | 155..=160 => "native_readonly",
        _ => classify_wolf_core_sys_var(idx),
    }
}

/// Returns `true` when a script write to `Sys[idx]` is read back and honored by `wolf-core`
/// (see [`classify_wolf_core_sys_var_write`]).
pub fn is_wolf_core_sys_var_write_consumed(idx: i32) -> bool {
    classify_wolf_core_sys_var_write(idx) == "write_consumed"
}

/// Returns `"populated"`, `"zero_default_handled"`, or `"uninitialized"` for `SysS[idx]` (`9_900_000+idx`) in `wolf-core`.
pub fn classify_wolf_core_sys_str(idx: i32) -> &'static str {
    match idx {
        // Boot-initialized or runtime-updated by `wolf-core` (`engine.rs`, `vm.rs`, `scene.rs`, `audio.rs`)
        1..=6 | 10 | 20..=21 | 25 | 30..=31 | 33..=34 | 40..=49 | 60 | 70..=71 | 79..=80 => {
            "populated"
        }
        // Empty-string default and honored by `wolf-core` (`19` third-party runtime ID = `""` on
        // standard `Game.exe`, `26..=27` 101 message prefix/suffix, `62..=65` & `67` font slot overrides 0..=4).
        19 | 26..=27 | 62..=65 | 67 => "zero_default_handled",
        _ => "uninitialized",
    }
}

/// Returns `true` when `Game.dat` `configuration[idx]` is consumed by `wolf-data` / `wolf-core`.
pub fn is_wolf_core_consumed_game_dat_config(idx: usize) -> bool {
    matches!(
        idx,
        0 | 1
            | 2
            | 4
            | 5
            | 7
            | 8
            | 9
            | 10
            | 11
            | 12
            | 14
            | 17
            | 18
            | 21
            | 32
            | 34
            | 35
            | 36
            | 37
            | 38
            | 39
            | 40
    )
}

/// Returns `true` when `Game.dat` `configuration[idx]` is binary-verified in WOLF 3.72 as a
/// Windows/desktop-only setting or unused/zero-xref slot (`wolf372_gap_spec.md` §6.1).
pub fn is_known_noop_game_dat_config(idx: usize) -> bool {
    matches!(idx, 3 | 6 | 13 | 15 | 16 | 19 | 20 | 22..=31 | 33 | 41 | 42)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageEntry {
    pub hits: u64,
    pub games: BTreeSet<String>,
    pub sample: String,
}

impl UsageEntry {
    fn record(&mut self, game: &str, sample_fn: impl FnOnce() -> String) {
        self.hits += 1;
        self.games.insert(game.to_owned());
        if self.sample.is_empty() {
            self.sample = sample_fn();
        }
    }

    fn merge(&mut self, other: &Self) {
        self.hits += other.hits;
        for g in &other.games {
            self.games.insert(g.clone());
        }
        if self.sample.is_empty() && !other.sample.is_empty() {
            self.sample = other.sample.clone();
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditReport {
    pub root: String,
    pub games_scanned: Vec<String>,
    pub maps_scanned: usize,
    pub common_events_scanned: usize,
    pub commands_scanned: u64,
    pub routes_scanned: u64,
    pub failures: Vec<String>,
    /// `(opcode -> submode_signature -> UsageEntry)` for every opcode observed across all maps & CEs.
    pub opcode_submodes: BTreeMap<u32, BTreeMap<String, UsageEntry>>,
    /// Route sub-opcodes (`0..=255`) from both `MapEventPage.routes` and `op=201`, keyed as `"<code>(argc=<n>,src=<page|201>)"`.
    pub route_opcodes: BTreeMap<u8, BTreeMap<String, UsageEntry>>,
    /// System numeric variables `9_000_000 + N` read across commands & conditions.
    pub sys_vars_read: BTreeMap<i32, UsageEntry>,
    /// System numeric variables `9_000_000 + N` written across commands.
    pub sys_vars_write: BTreeMap<i32, UsageEntry>,
    /// System string variables `3_000_000 + N` read across commands & text escapes.
    pub sys_strs_read: BTreeMap<i32, UsageEntry>,
    /// System string variables `3_000_000 + N` written across commands.
    pub sys_strs_write: BTreeMap<i32, UsageEntry>,
    /// Actor property variables `9_1xx_xxP` (`prop = P` in `0..=9`) read.
    pub actor_props_read: BTreeMap<i32, UsageEntry>,
    /// Actor property variables `9_1xx_xxP` (`prop = P` in `0..=9`) written.
    pub actor_props_write: BTreeMap<i32, UsageEntry>,
    /// High system variables `9_200_000..=9_999_999` read.
    pub high_sys_vars_read: BTreeMap<i32, UsageEntry>,
    /// High system variables `9_200_000..=9_999_999` written.
    pub high_sys_vars_write: BTreeMap<i32, UsageEntry>,
    /// Inline text control codes (`\c`, `\s`, `\v`, `\f`, `\i`, `@1`, etc.) across `101`/`102`/`122`/`150`.
    pub text_control_codes: BTreeMap<String, UsageEntry>,
    /// `MapEventPage.flags` bit index (`0..=7`).
    pub page_flag_bits: BTreeMap<u8, UsageEntry>,
    /// `Page.conditions.trigger` values.
    pub page_triggers: BTreeMap<u8, UsageEntry>,
    /// `Page.conditions.conditions[i].op` values.
    pub page_cond_ops: BTreeMap<u8, UsageEntry>,
    /// `Page.movement.move_type` values.
    pub page_move_types: BTreeMap<u8, UsageEntry>,
    /// `Page.route_flags` values (when `routes` is non-empty).
    pub page_route_flags: BTreeMap<u8, UsageEntry>,
    /// Non-default page extras (`page_transfer`, `extra_features`, `shadow_graphic`, `collision_w/h`, `render_mode`, `tile_id`).
    pub page_extras: BTreeMap<String, UsageEntry>,
    /// `CommonEvent.condition.flags` values.
    pub common_cond_flags: BTreeMap<u8, UsageEntry>,
    /// TileSet `flags` bit index (`0..=31`) defined in `TileSetData.dat`.
    pub tile_flag_bits_defined: BTreeMap<u8, UsageEntry>,
    /// TileSet `flags` bit index (`0..=31`) actually placed on a map layer.
    pub tile_flag_bits_placed: BTreeMap<u8, UsageEntry>,
    /// `Game.dat` `word[index] -> value -> set of games`.
    pub game_dat_words: BTreeMap<usize, BTreeMap<i16, BTreeSet<String>>>,
    /// `Game.dat` `configuration[index] -> value -> set of games`.
    pub game_dat_config: BTreeMap<usize, BTreeMap<u8, BTreeSet<String>>>,
    /// Database summaries (`kind:version:types:compressed`).
    pub database_profiles: BTreeMap<String, UsageEntry>,
    /// Permanent Audit Rule 1: Static all-font vertical metrics audit across VFS fonts.
    #[serde(default)]
    pub font_audit: FontAuditSummary,
    /// Permanent Audit Rule 2: Static all-asset VFS reachability audit (tilesets, parallax, icons, static files).
    #[serde(default)]
    pub asset_audit: AssetReachabilityAudit,
    /// Permanent Audit Rule 4: `op=290` / `op=150` parameter domain & bounds audit + `op=121 real_math` & `op=174`.
    #[serde(default)]
    pub param_domain_audit: ParamDomainAudit,
    /// Permanent Audit Rule 5: `Sys[N]` & `SysS[N]` uninitialized-read audit against `wolf-core`.
    #[serde(default)]
    pub system_var_audit: SystemVarAudit,
    /// Permanent Audit Rule 6: `Game.dat` `configuration[0..42]` consumer audit, negative picture layers & `DatabaseType.tag`.
    #[serde(default)]
    pub config_layer_audit: GameConfigAndLayerAudit,
    /// Wave 13 Surface 2: Operand address-domain matrix and type-mismatch anomalies.
    #[serde(default)]
    pub operand_domain_audit: OperandDomainAudit,
    /// Wave 13 Surface 3: Exact rich-text & inline-escape coverage across scripts and databases.
    #[serde(default)]
    pub rich_text_audit: RichTextAudit,
    /// Wave 13 Surface 4: Save/load/patch target & trigger-context audit against `save_store.rs`.
    #[serde(default)]
    pub save_target_audit: SaveTargetAudit,
    /// Audio codec/container coverage audit across Map BGM/BGS, `op=140`, SysDB BGM/BGS/SE, and VFS.
    #[serde(default)]
    pub audio_codec_audit: AudioCodecAudit,
    /// Video container browser-compatibility audit across `op=150` video pictures and VFS video files.
    #[serde(default)]
    pub video_compat_audit: VideoCompatAudit,
    /// Permanent WOLF 3.x differential-compatibility signal audit (`cmp-3x`).
    #[serde(default)]
    pub wolf3x_compat_audit: Wolf3xCompatAudit,
}

impl AuditReport {
    /// Returns `true` when parsing succeeded with zero hard Rule 1 / Rule 2 / Rule 4 invariant violations.
    pub fn passed_invariants(&self) -> bool {
        self.failures.is_empty()
            && !self.font_audit.has_failures()
            && !self.asset_audit.has_critical_missing()
            && !self.param_domain_audit.has_violations()
    }

    /// Recomputes derived cross-game summaries (Rule 5 `SystemVarAudit` & Rule 6 `Game.dat` config slots).
    pub fn finalize_derived_audits(&mut self) {
        self.system_var_audit = SystemVarAudit::recompute_from_report(self);
        self.config_layer_audit
            .recompute_config_slots(&self.game_dat_config);
    }

    pub fn merge(&mut self, other: &Self) {
        self.games_scanned
            .extend(other.games_scanned.iter().cloned());
        self.maps_scanned += other.maps_scanned;
        self.common_events_scanned += other.common_events_scanned;
        self.commands_scanned += other.commands_scanned;
        self.routes_scanned += other.routes_scanned;
        self.failures.extend(other.failures.iter().cloned());

        for (&op, submap) in &other.opcode_submodes {
            let dst = self.opcode_submodes.entry(op).or_default();
            for (k, v) in submap {
                dst.entry(k.clone()).or_default().merge(v);
            }
        }
        for (&rc, submap) in &other.route_opcodes {
            let dst = self.route_opcodes.entry(rc).or_default();
            for (k, v) in submap {
                dst.entry(k.clone()).or_default().merge(v);
            }
        }
        merge_usage_map(&mut self.sys_vars_read, &other.sys_vars_read);
        merge_usage_map(&mut self.sys_vars_write, &other.sys_vars_write);
        merge_usage_map(&mut self.sys_strs_read, &other.sys_strs_read);
        merge_usage_map(&mut self.sys_strs_write, &other.sys_strs_write);
        merge_usage_map(&mut self.actor_props_read, &other.actor_props_read);
        merge_usage_map(&mut self.actor_props_write, &other.actor_props_write);
        merge_usage_map(&mut self.high_sys_vars_read, &other.high_sys_vars_read);
        merge_usage_map(&mut self.high_sys_vars_write, &other.high_sys_vars_write);
        merge_usage_map(&mut self.text_control_codes, &other.text_control_codes);
        merge_usage_map(&mut self.page_flag_bits, &other.page_flag_bits);
        merge_usage_map(&mut self.page_triggers, &other.page_triggers);
        merge_usage_map(&mut self.page_cond_ops, &other.page_cond_ops);
        merge_usage_map(&mut self.page_move_types, &other.page_move_types);
        merge_usage_map(&mut self.page_route_flags, &other.page_route_flags);
        merge_usage_map(&mut self.page_extras, &other.page_extras);
        merge_usage_map(&mut self.common_cond_flags, &other.common_cond_flags);
        merge_usage_map(
            &mut self.tile_flag_bits_defined,
            &other.tile_flag_bits_defined,
        );
        merge_usage_map(
            &mut self.tile_flag_bits_placed,
            &other.tile_flag_bits_placed,
        );
        merge_usage_map(&mut self.database_profiles, &other.database_profiles);

        for (&idx, vals) in &other.game_dat_words {
            let dst = self.game_dat_words.entry(idx).or_default();
            for (&val, games) in vals {
                dst.entry(val).or_default().extend(games.iter().cloned());
            }
        }
        for (&idx, vals) in &other.game_dat_config {
            let dst = self.game_dat_config.entry(idx).or_default();
            for (&val, games) in vals {
                dst.entry(val).or_default().extend(games.iter().cloned());
            }
        }
        self.font_audit.merge(&other.font_audit);
        self.asset_audit.merge(&other.asset_audit);
        self.param_domain_audit.merge(&other.param_domain_audit);
        self.config_layer_audit.merge(&other.config_layer_audit);
        self.operand_domain_audit.merge(&other.operand_domain_audit);
        self.rich_text_audit.merge(&other.rich_text_audit);
        self.save_target_audit.merge(&other.save_target_audit);
        self.audio_codec_audit.merge(&other.audio_codec_audit);
        self.video_compat_audit.merge(&other.video_compat_audit);
        self.wolf3x_compat_audit.merge(&other.wolf3x_compat_audit);
        self.finalize_derived_audits();
    }
}

fn merge_usage_map<K: Ord + Clone>(
    dst: &mut BTreeMap<K, UsageEntry>,
    src: &BTreeMap<K, UsageEntry>,
) {
    for (k, v) in src {
        dst.entry(k.clone()).or_default().merge(v);
    }
}

/// Deep static audit of a single game directory or `.zip` package.
pub fn audit_game(path: &Path, options: &ParseOptions) -> Result<AuditReport, String> {
    audit_game_with_dxa_keys(path, options, &[])
}

/// Deep static audit of a single game directory or `.zip` package with optional custom DXA v8 keys.
pub fn audit_game_with_dxa_keys(
    path: &Path,
    options: &ParseOptions,
    dxa_keys: &[String],
) -> Result<AuditReport, String> {
    let mounted = mount_game_with_dxa_keys(path, dxa_keys)?;
    let vfs = &mounted.vfs;
    let game_label = mounted.label.clone();

    let mut report = AuditReport {
        root: path.display().to_string(),
        ..AuditReport::default()
    };
    report.games_scanned.push(game_label.clone());

    let ini_bytes = if vfs.exists("Game.ini") {
        vfs.read_bytes("Game.ini").ok()
    } else {
        None
    };
    if let Some(ref b) = ini_bytes {
        let _ = parse_game_ini(b, options);
    }

    let mut icon_list_encoding = options.encoding;
    let mut game_ctx = GameAuditContext::default();
    let game_dat_bytes = vfs.read_basic_data_auto("BasicData/Game.dat").or_else(|_| {
        vfs.read_bytes("Game.dat")
            .and_then(|raw| wolf_vfs::unprotect_basic_data(&raw, wolf_vfs::BasicDataKind::GameDat))
    });
    if let Ok(bytes) = game_dat_bytes {
        match parse_game(&bytes, options) {
            Ok(game) => {
                if options.encoding == TextEncoding::Auto {
                    icon_list_encoding = detect_game_encoding(&game, ini_bytes.as_deref());
                }
                game_ctx = GameAuditContext::from_game(&game);
                record_game_dat(&mut report, &game_label, &game);
            }
            Err(err) => report
                .failures
                .push(format!("{game_label}: Game.dat: {err}")),
        }
    } else {
        report
            .failures
            .push(format!("{game_label}: missing BasicData/Game.dat"));
    }

    // Preserve `TextEncoding::Auto` per-file harmonization (matching `WolfEngine::boot`) so
    // localized games with mixed GBK UI text + CP932 archive asset filenames resolve cleanly.
    let parse_opts = *options;

    // Permanent Audit Rule 1: Static all-font vertical metrics audit across all VFS fonts.
    audit_vfs_fonts(&mut report.font_audit, &game_label, vfs);

    // Proactive static media audits: VFS audio codec/container & browser video container coverage.
    audit_vfs_media_codecs(&mut report, &game_label, vfs);

    // Permanent cmp-3x Rule: audit pre-bundled `Save/*` files shipped in VFS (COW save fallback).
    for entry in vfs.entries() {
        let norm = entry.path.replace('\\', "/");
        if norm.to_ascii_lowercase().starts_with("save/") {
            let cls = classify_save_store_path(&norm);
            report
                .save_target_audit
                .prebundled_save_files
                .entry(cls.to_owned())
                .or_default()
                .record(&game_label, || format!("{game_label}:vfs:{norm}"));
            report
                .wolf3x_compat_audit
                .signals
                .entry(format!("vfs:prebundled_save:{cls}"))
                .or_default()
                .record(&game_label, || format!("{game_label}:vfs:{norm}"));
        }
    }

    // Permanent Audit Rule 2: Track VFS asset reachability across databases, tilesets, CEs, and maps.
    let mut asset_ctx = AssetAuditContext::new(&game_label, vfs, icon_list_encoding);
    asset_ctx.verify_encoded_icon_list(&mut report.asset_audit);

    // Databases
    let mut sys_db_opt: Option<Database> = None;
    for (dat_path, kind) in [
        ("BasicData/SysDatabase.dat", "SysDB"),
        ("BasicData/DataBase.dat", "UserDB"),
        ("BasicData/CDataBase.dat", "ChangeDB"),
    ] {
        if !vfs.exists(dat_path) {
            continue;
        }
        match vfs
            .read_basic_data_auto(dat_path)
            .map_err(|e| e.to_string())
            .and_then(|b| parse_database(&b, &parse_opts).map_err(|e| e.to_string()))
        {
            Ok(parsed) => {
                let db = parsed.value;
                let non_empty_rows: usize = db.types.iter().map(|t| t.rows.len()).sum();
                let key = format!(
                    "{kind}:v0x{:02x}:comp={}:utf8={}",
                    db.version, db.compressed, db.is_utf8
                );
                report
                    .database_profiles
                    .entry(key)
                    .or_default()
                    .record(&game_label, || {
                        format!(
                            "{game_label}:{dat_path} types={} rows={non_empty_rows}",
                            db.types.len()
                        )
                    });
                for (ti, ty) in db.types.iter().enumerate() {
                    let tag_key = format!("{kind}:tag={}", ty.tag);
                    report
                        .config_layer_audit
                        .database_type_tags
                        .entry(tag_key)
                        .or_default()
                        .record(&game_label, || {
                            format!(
                                "{game_label}:{dat_path}[{ti}] tag={} rows={} fields={}",
                                ty.tag,
                                ty.rows.len(),
                                ty.fields.len()
                            )
                        });
                }
                audit_database_expansion_templates(
                    &mut report.param_domain_audit,
                    &game_label,
                    kind,
                    &db,
                );
                audit_database_rich_text(&mut report.rich_text_audit, &game_label, kind, &db);
                asset_ctx.scan_database_inline_icons(&mut report.asset_audit, kind, &db);
                if kind == "SysDB" {
                    asset_ctx.audit_sysdb_parallax(&mut report.asset_audit, &db);
                    audit_sysdb_audio(&mut report.audio_codec_audit, &game_label, &db);
                    audit_sysdb_cmp3x_features(&mut report, &mut asset_ctx, &game_label, &db);
                    sys_db_opt = Some(db);
                }
            }
            Err(err) => report
                .failures
                .push(format!("{game_label}: {dat_path}: {err}")),
        }
    }
    let _ = sys_db_opt;

    // Tilesets
    let mut tilesets_opt: Option<TileSetData> = None;
    match vfs
        .read_basic_data_auto("BasicData/TileSetData.dat")
        .map_err(|e| e.to_string())
        .and_then(|b| parse_tilesets(&b, &parse_opts).map_err(|e| e.to_string()))
    {
        Ok(ts) => {
            for (tsi, tset) in ts.tilesets.iter().enumerate() {
                for (fi, &flag) in tset.flags.iter().enumerate() {
                    let bits = flag as u32;
                    for bit in 0..32u8 {
                        if (bits & (1u32 << bit)) != 0 {
                            report
                                .tile_flag_bits_defined
                                .entry(bit)
                                .or_default()
                                .record(&game_label, || {
                                    format!("{game_label}:ts#{tsi}[{fi}]=0x{bits:x}")
                                });
                        }
                    }
                }
            }
            tilesets_opt = Some(ts);
        }
        Err(err) => report
            .failures
            .push(format!("{game_label}: BasicData/TileSetData.dat: {err}")),
    }

    // Common events
    match vfs
        .read_basic_data_auto("BasicData/CommonEvent.dat")
        .map_err(|e| e.to_string())
        .and_then(|b| parse_common_events(&b, &parse_opts).map_err(|e| e.to_string()))
    {
        Ok(parsed) => {
            for ce in &parsed.value.events {
                report.common_events_scanned += 1;
                let loc_prefix = format!("{game_label}:CE#{}", ce.id);
                report
                    .common_cond_flags
                    .entry(ce.condition.flags)
                    .or_default()
                    .record(&game_label, || {
                        format!(
                            "{loc_prefix}({:?}) lhs={} rhs={}",
                            ce.name.text, ce.condition.encoded_lhs, ce.condition.raw_rhs
                        )
                    });
                record_var_ref(
                    &mut report,
                    &game_label,
                    ce.condition.encoded_lhs,
                    false,
                    || format!("{loc_prefix}:cond.lhs"),
                );
                let ce_trigger = match ce.condition.trigger_mode() {
                    0 => "ce_call",
                    1 => "ce_auto",
                    2 => "ce_parallel_if",
                    3 => "ce_parallel_always",
                    _ => "ce_other",
                };
                let ce_ctx = GameAuditContext {
                    in_map_event: false,
                    trigger_kind: ce_trigger,
                    ..game_ctx
                };
                audit_command_list(
                    &mut report,
                    &game_label,
                    &loc_prefix,
                    &ce.commands,
                    ce_ctx,
                    Some(&mut asset_ctx),
                );
            }
        }
        Err(err) => report
            .failures
            .push(format!("{game_label}: BasicData/CommonEvent.dat: {err}")),
    }

    // Maps (discover all `*.mps` across VFS so WOLF 1.x games using non-`MapData/` folders are covered)
    let mut map_paths: Vec<String> = vfs
        .list("")
        .into_iter()
        .filter(|p| p.to_ascii_lowercase().ends_with(".mps"))
        .collect();
    map_paths.sort();

    for map_path in map_paths {
        match vfs
            .read_bytes(&map_path)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                let b = wolf_vfs::unprotect_map_data(&raw);
                parse_map(&b, &parse_opts).map_err(|e| e.to_string())
            }) {
            Ok(parsed) => {
                audit_map(
                    &mut report,
                    &game_label,
                    &map_path,
                    &parsed.value,
                    tilesets_opt.as_ref(),
                    game_ctx,
                    &mut asset_ctx,
                );
            }
            Err(err) => report
                .failures
                .push(format!("{game_label}: {map_path}: {err}")),
        }
    }

    record_cmp3x_game_signals(&mut report, &game_label, game_ctx);
    report.finalize_derived_audits();
    Ok(report)
}

/// Deep static audit across every `.zip` game package in `corpus_dir`.
pub fn audit_corpus(corpus_dir: &Path, options: &ParseOptions) -> Result<AuditReport, String> {
    audit_corpus_with_dxa_keys(corpus_dir, options, &[])
}

/// Deep static audit across every `.zip` game package in `corpus_dir` with optional custom DXA v8 keys.
pub fn audit_corpus_with_dxa_keys(
    corpus_dir: &Path,
    options: &ParseOptions,
    dxa_keys: &[String],
) -> Result<AuditReport, String> {
    let entries = fs::read_dir(corpus_dir).map_err(|e| {
        format!(
            "failed to read corpus directory '{}': {e}",
            corpus_dir.display()
        )
    })?;
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        })
        .collect();
    paths.sort();
    if paths.is_empty() {
        return Err(format!(
            "no .zip game archives found in '{}'",
            corpus_dir.display()
        ));
    }

    let mut total = AuditReport {
        root: corpus_dir.display().to_string(),
        ..AuditReport::default()
    };
    for p in paths {
        match audit_game_with_dxa_keys(&p, options, dxa_keys) {
            Ok(r) => total.merge(&r),
            Err(err) => total.failures.push(format!("{}: {err}", p.display())),
        }
    }
    Ok(total)
}

fn detect_game_encoding(game: &GameConfig, ini_bytes: Option<&[u8]>) -> TextEncoding {
    if game.is_utf8 {
        return TextEncoding::Utf8;
    }
    let mut samples: Vec<&[u8]> = Vec::new();
    if !game.title.raw_bytes().is_ascii() {
        samples.push(game.title.raw_bytes());
    }
    if !game.font.raw_bytes().is_ascii() {
        samples.push(game.font.raw_bytes());
    }
    if let Some(b) = ini_bytes
        && !b.is_ascii()
    {
        samples.push(b);
    }
    if samples.is_empty() {
        for s in &game.extra_strings {
            if !s.raw_bytes().is_ascii() {
                samples.push(s.raw_bytes());
            }
        }
    }
    if samples.is_empty() {
        for s in &game.fallback_fonts {
            if !s.raw_bytes().is_ascii() {
                samples.push(s.raw_bytes());
            }
        }
    }
    detect_legacy_encoding(&samples)
}

fn record_game_dat(report: &mut AuditReport, game_label: &str, game: &GameConfig) {
    for (idx, word) in game.words().into_iter().enumerate() {
        report
            .game_dat_words
            .entry(idx)
            .or_default()
            .entry(word)
            .or_default()
            .insert(game_label.to_owned());
    }
    for (idx, &byte) in game.configuration.iter().enumerate() {
        report
            .game_dat_config
            .entry(idx)
            .or_default()
            .entry(byte)
            .or_default()
            .insert(game_label.to_owned());
    }
}

fn audit_map(
    report: &mut AuditReport,
    game_label: &str,
    map_path: &str,
    map: &Map,
    tilesets: Option<&TileSetData>,
    game_ctx: GameAuditContext,
    asset_ctx: &mut AssetAuditContext<'_>,
) {
    report.maps_scanned += 1;

    // Placed tile flags & Permanent Audit Rule 2: TileSet / MapChip VFS reachability
    if let (Some(ts_data), Some(tiles)) = (tilesets, map.tiles.as_ref())
        && let Some(tset) = ts_data.tilesets.get(map.tileset as usize)
    {
        let mut used_autotile_indices: BTreeSet<usize> = BTreeSet::new();
        for &word in tiles {
            if word >= 200_000 {
                let group = (word as usize) / 100_000;
                if let Some(img_idx) = group.checked_sub(1)
                    && img_idx < tset.images.len()
                {
                    used_autotile_indices.insert(img_idx);
                }
            }
            if let Some(flag) = tset.tile_flag(word) {
                let bits = flag as u32;
                for bit in 0..32u8 {
                    if (bits & (1u32 << bit)) != 0 {
                        report.tile_flag_bits_placed.entry(bit).or_default().record(
                            game_label,
                            || {
                                format!(
                                    "{game_label}:{map_path} ts={} word={word} flag=0x{bits:x}",
                                    map.tileset
                                )
                            },
                        );
                    }
                }
            }
        }
        if let Some(base) = tset.base_image() {
            asset_ctx.check_tileset_image(&mut report.asset_audit, &base.text, || {
                format!("{map_path} ts#{} base", map.tileset)
            });
        }
        for img_idx in used_autotile_indices {
            if let Some(img) = tset.images.get(img_idx) {
                asset_ctx.check_tileset_image(&mut report.asset_audit, &img.text, || {
                    format!("{map_path} ts#{} autotile[{img_idx}]", map.tileset)
                });
            }
        }
    }

    for ev in &map.events {
        for (pi, page) in ev.pages.iter().enumerate() {
            let loc_prefix = format!("{game_label}:{map_path}:Ev#{}p{pi}", ev.id);
            if page.graphic.tile_id < 0
                && !page.graphic.name.text.is_empty()
                && !contains_wolf_var_escape(&page.graphic.name.text)
            {
                asset_ctx.check_static_path_allow_backslash(
                    &mut report.asset_audit,
                    "event_graphic",
                    &page.graphic.name.text,
                    || format!("{loc_prefix}:graphic"),
                );
            }

            // Page flags bits
            for bit in 0..8u8 {
                if (page.flags & (1u8 << bit)) != 0 {
                    report
                        .page_flag_bits
                        .entry(bit)
                        .or_default()
                        .record(game_label, || {
                            format!("{loc_prefix} flags=0x{:02x}", page.flags)
                        });
                }
            }
            report
                .page_triggers
                .entry(page.conditions.trigger)
                .or_default()
                .record(game_label, || loc_prefix.to_owned());

            for (ci, cond) in page.conditions.conditions.iter().enumerate() {
                if cond.op != 0 {
                    report
                        .page_cond_ops
                        .entry(cond.op)
                        .or_default()
                        .record(game_label, || {
                            format!(
                                "{loc_prefix}:c{ci} op=0x{:02x} var={} val={}",
                                cond.op, cond.var, cond.value
                            )
                        });
                    record_var_ref(report, game_label, cond.var, false, || {
                        format!("{loc_prefix}:c{ci}.var")
                    });
                }
            }

            report
                .page_move_types
                .entry(page.movement.move_type)
                .or_default()
                .record(game_label, || loc_prefix.to_owned());

            if !page.routes.is_empty() {
                report
                    .page_route_flags
                    .entry(page.route_flags)
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix} routes={}", page.routes.len())
                    });
                for rc in &page.routes {
                    audit_route(report, game_label, &loc_prefix, "page", rc);
                }
            }

            if let Some(pt) = page.page_transfer
                && pt != 0
            {
                report
                    .page_extras
                    .entry(format!("page_transfer={pt}"))
                    .or_default()
                    .record(game_label, || loc_prefix.clone());
            }
            if !page.extra_features.is_empty() {
                let nonzero = page.extra_features.iter().any(|&b| b != 0);
                report
                    .page_extras
                    .entry(format!(
                        "extra_features(len={},nonzero={nonzero})",
                        page.extra_features.len()
                    ))
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix} bytes={:?}", page.extra_features)
                    });
            }
            if page.shadow_graphic != 0 {
                report
                    .page_extras
                    .entry(format!("shadow_graphic={}", page.shadow_graphic))
                    .or_default()
                    .record(game_label, || loc_prefix.clone());
            }
            if page.collision_width != 0 || page.collision_height != 0 {
                report
                    .page_extras
                    .entry(format!(
                        "trigger_expand=({},{})",
                        page.collision_width, page.collision_height
                    ))
                    .or_default()
                    .record(game_label, || loc_prefix.clone());
            }
            if page.graphic.render_mode != 0 {
                report
                    .page_extras
                    .entry(format!("render_mode={}", page.graphic.render_mode))
                    .or_default()
                    .record(game_label, || loc_prefix.clone());
            }
            if page.graphic.tile_id >= 0 {
                report
                    .page_extras
                    .entry("graphic_tile_id>=0".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix} tile_id={}", page.graphic.tile_id)
                    });
            }

            let page_trigger = match page.conditions.trigger {
                0 => "map_decide",
                1 => "map_auto",
                2 => "map_parallel",
                3 => "map_player_touch",
                4 => "map_event_touch",
                _ => "map_other",
            };
            let map_ctx = GameAuditContext {
                in_map_event: true,
                trigger_kind: page_trigger,
                ..game_ctx
            };
            audit_command_list(
                report,
                game_label,
                &loc_prefix,
                &page.commands,
                map_ctx,
                Some(asset_ctx),
            );
        }
    }
}

fn audit_route(
    report: &mut AuditReport,
    game_label: &str,
    loc: &str,
    src: &str,
    rc: &RouteCommand,
) {
    report.routes_scanned += 1;
    let key = format!("argc={},src={src}", rc.args.len());
    report
        .route_opcodes
        .entry(rc.opcode)
        .or_default()
        .entry(key)
        .or_default()
        .record(game_label, || {
            format!("{loc} rc={} args={:?}", rc.opcode, rc.args)
        });

    // Route 28 (VarSet) / 27 (SelfSwitch?) / 42/43/etc. can reference system vars
    for (ai, &v) in rc.args.iter().enumerate() {
        let is_write = rc.opcode == 28 && ai == 0;
        record_var_ref(report, game_label, v, is_write, || {
            format!("{loc}:rc{}[a{ai}]={v}", rc.opcode)
        });
    }

    // Wave 13 Surface 1: verify route sub-opcode coverage against `wolf-core::scene`
    if !is_wolf_core_handled_route_opcode(rc.opcode) {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(format!("route:unhandled_op={}", rc.opcode))
            .or_default()
            .record(game_label, || {
                format!("{loc} src={src} rc={} args={:?}", rc.opcode, rc.args)
            });
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct GameAuditContext {
    /// `true` when `Game.dat` `native_version_word().unwrap_or(0) < 230` (pre-2.30: String pictures suppress rotation).
    is_pre230: bool,
    /// `true` when native `base_draw_scale >= 2` (`viewport == [320, 240]` OR `cfg[32] >= 2` OR `cfg[21] >= 2`,
    /// matching `wolf-core`'s `resolve_base_screen_scale` & `resolve_rich_text_cursor_scale`).
    has_scaled_cursor: bool,
    /// Resolved native draw scale (`1..=3`: `2` for `320x240`, else `cfg[32]` / `cfg[21]`, default `1`).
    base_draw_scale: u8,
    /// `Game.dat` `configuration[14]` (font render mode: `0`=AA, `1`=pixel/no-AA, `2`=2x supersampled).
    cfg14: u8,
    /// `true` when `wolf_screen_size_class(viewport) < 0` (non-standard resolution like `1024x576` / `1280x720`).
    is_nonstandard_screen_class: bool,
    /// `true` when scanning commands inside a `MapEventPage` (`ctx.common_event == None`),
    /// `false` inside a `CommonEvent`.
    in_map_event: bool,
    /// Enclosing trigger kind (`"ce_call"`, `"ce_auto"`, `"ce_parallel_if"`, `"ce_parallel_always"`,
    /// `"map_decide"`, `"map_auto"`, `"map_parallel"`, `"map_player_touch"`, `"map_event_touch"`).
    trigger_kind: &'static str,
}

impl GameAuditContext {
    fn from_game(game: &GameConfig) -> Self {
        let is_320x240 = game.logical_resolution() == Some((320, 240));
        let base_screen_scale = game
            .configuration
            .get(32)
            .copied()
            .filter(|&s| (1..=3).contains(&s))
            .or_else(|| {
                game.configuration
                    .get(21)
                    .copied()
                    .filter(|&s| (1..=3).contains(&s))
            })
            .unwrap_or(1);
        let base_draw_scale = if is_320x240 && base_screen_scale < 2 {
            2
        } else {
            base_screen_scale
        };
        let is_nonstandard_screen_class = game
            .logical_resolution()
            .is_some_and(|(w, h)| wolf_screen_size_class([w, h]) < 0);
        Self {
            is_pre230: game.native_version_word().unwrap_or(0) < 230,
            has_scaled_cursor: is_320x240 || base_screen_scale >= 2,
            base_draw_scale,
            cfg14: game.configuration.get(14).copied().unwrap_or(0),
            is_nonstandard_screen_class,
            in_map_event: false,
            trigger_kind: "",
        }
    }

    fn effective_trigger(self) -> &'static str {
        if !self.trigger_kind.is_empty() {
            self.trigger_kind
        } else if self.in_map_event {
            "map_unknown"
        } else {
            "ce_unknown"
        }
    }

    fn effective_scale(self) -> u8 {
        if self.base_draw_scale > 0 {
            self.base_draw_scale
        } else if self.has_scaled_cursor {
            2
        } else {
            1
        }
    }
}

fn audit_command_list(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    cmds: &[RawCommand],
    game_ctx: GameAuditContext,
    mut asset_ctx: Option<&mut AssetAuditContext<'_>>,
) {
    // Track variables written by `op=123` gamepad-any (`(flags & 0x0F00) == 0x0200 && (flags & 0x1000) == 0`)
    // within this command list so subsequent `op=111` literal comparisons against `301..=315` are
    // captured alongside direct `op=123` `0x1200` specific-button queries.
    let mut pad_any_dsts: BTreeSet<i32> = BTreeSet::new();
    // Intraprocedural string-literal propagation for `op=122` -> `op=220/222/122(0x600)` save target classification.
    let mut local_str_literals: BTreeMap<i32, String> = BTreeMap::new();
    for (ci, cmd) in cmds.iter().enumerate() {
        if cmd.opcode == 101 && cmds.get(ci + 1).is_some_and(|next| next.opcode == 102) {
            report
                .param_domain_audit
                .attached_choice_101_102
                .record(game_label, || {
                    format!("{loc_prefix}[{ci}..={}] 101->102", ci + 1)
                });
        }
        match cmd.opcode {
            123 => {
                if let (Some(&dst), Some(&raw_flags)) = (cmd.args.first(), cmd.args.get(1)) {
                    let flags = raw_flags as u32;
                    if (flags & 0x0F00) == 0x0200 && (flags & 0x1000) == 0 {
                        pad_any_dsts.insert(dst);
                    } else {
                        pad_any_dsts.remove(&dst);
                    }
                }
            }
            111 if !pad_any_dsts.is_empty() => {
                let count = (cmd.args.first().copied().unwrap_or(0) & 0x0F) as usize;
                for i in 0..count {
                    if let (Some(&lhs), Some(&rhs)) =
                        (cmd.args.get(1 + i * 3), cmd.args.get(1 + i * 3 + 1))
                        && pad_any_dsts.contains(&lhs)
                        && (301..=315).contains(&rhs)
                    {
                        report
                            .param_domain_audit
                            .gamepad_button_checks
                            .entry(format!("111(from_123):pad_{rhs}"))
                            .or_default()
                            .record(game_label, || {
                                format!(
                                    "{loc_prefix}[{ci}] c{i} lhs={lhs} rhs={rhs} args={:?}",
                                    cmd.args
                                )
                            });
                    }
                }
            }
            121 | 124 => {
                if let Some(&dst) = cmd.args.first() {
                    pad_any_dsts.remove(&dst);
                }
            }
            250 => {
                // Native WOLF `250`: `args[3]` is flags, `0x1000` = Read (writes `args[4]` when `src_mode != 1`).
                let f = cmd.args.get(3).copied().unwrap_or(0) as u32;
                if (f & 0x1000) != 0
                    && (f & 0x0F) != 1
                    && let Some(&dst) = cmd.args.get(4)
                {
                    pad_any_dsts.remove(&dst);
                }
            }
            _ => {}
        }
        audit_command_with_context(
            report,
            game_label,
            loc_prefix,
            ci,
            cmd,
            game_ctx,
            Some(&local_str_literals),
        );
        update_local_str_literals(&mut local_str_literals, cmd);
        if let Some(ctx) = asset_ctx.as_deref_mut() {
            ctx.audit_command_assets(&mut report.asset_audit, loc_prefix, ci, cmd);
        }
    }
}

fn update_local_str_literals(literals: &mut BTreeMap<i32, String>, cmd: &RawCommand) {
    match cmd.opcode {
        122 => {
            if let (Some(&dst), Some(&raw_flags)) = (cmd.args.first(), cmd.args.get(1)) {
                let flags = raw_flags as u32;
                let subop = flags & 0x0F00;
                let src_mode = flags & 0x0F;
                if (flags & 0x10) != 0 {
                    literals.clear();
                } else if subop == 0x000 && src_mode == 0 && (flags & 0x40000) == 0 {
                    if let Some(s) = cmd.strings.first() {
                        literals.insert(dst, s.text.clone());
                    }
                } else if subop == 0x100 && src_mode == 0 && (flags & 0x40000) == 0 {
                    if let (Some(existing), Some(s)) = (literals.get_mut(&dst), cmd.strings.first())
                        && existing.len() + s.text.len() <= 256
                    {
                        existing.push_str(&s.text);
                    }
                } else if subop != 0x600 {
                    literals.remove(&dst);
                }
            }
        }
        221 => {
            if let Some(&dst) = cmd.args.first() {
                literals.remove(&dst);
            }
        }
        250 => {
            let f = cmd.args.get(3).copied().unwrap_or(0) as u32;
            if (f & 0x1000) != 0 {
                if (f & 0x0F) == 1 {
                    literals.clear();
                } else if let Some(&dst) = cmd.args.get(4) {
                    literals.remove(&dst);
                }
            }
        }
        210 | 300 => {
            let f = cmd.args.get(1).copied().unwrap_or(0) as u32;
            if (f & 0x0100_0000) != 0
                && let Some(&dst) = cmd.args.last()
            {
                literals.remove(&dst);
            }
        }
        212 => {
            // Label boundary: conservatively invalidate intraprocedural string-literal state.
            literals.clear();
        }
        _ => {}
    }
}

#[cfg(test)]
fn audit_command(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
) {
    audit_command_with_context(
        report,
        game_label,
        loc_prefix,
        ci,
        cmd,
        GameAuditContext::default(),
        None,
    );
}

fn audit_command_with_context(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
    local_str_literals: Option<&BTreeMap<i32, String>>,
) {
    report.commands_scanned += 1;
    let op = cmd.opcode;
    let args = &cmd.args;
    let strs = &cmd.strings;
    let argc = args.len();
    let strc = strs.len();

    let submode = classify_submode(cmd);
    report
        .opcode_submodes
        .entry(op)
        .or_default()
        .entry(submode)
        .or_default()
        .record(game_label, || {
            let s_preview: Vec<&str> = strs
                .iter()
                .take(2)
                .map(|s| {
                    let t = s.text.as_str();
                    if t.len() > 24 {
                        &t[..t.floor_char_boundary(24)]
                    } else {
                        t
                    }
                })
                .collect();
            format!("{loc_prefix}[{ci}] args={args:?} strs={s_preview:?}")
        });

    // Extra per-clause decomposition for 111 and 112
    if op == 111 && !args.is_empty() {
        let count = (args[0] & 0x0F) as usize;
        for i in 0..count {
            if let Some(&clause_op) = args.get(1 + i * 3 + 2) {
                let cmp = clause_op & 0x0F;
                let hi = clause_op & !0x0F;
                let key = format!("clause:op=0x{:x}(cmp={cmp},hi=0x{hi:x})", clause_op as u32);
                report
                    .opcode_submodes
                    .entry(111)
                    .or_default()
                    .entry(key)
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] c{i} args={args:?}")
                    });
            }
        }
    } else if op == 112 && !args.is_empty() {
        let count = (args[0] & 0x0F) as usize;
        for i in 0..count {
            if let Some(&packed_raw) = args.get(1 + i) {
                let packed = packed_raw as u32;
                let cmp = packed >> 28;
                let rhs_mode = (packed >> 24) & 0x0F;
                let lhs_addr = (packed & 0x00FF_FFFF) as i32;
                let key = format!("clause:cmp={cmp},rhs_mode={rhs_mode}");
                report
                    .opcode_submodes
                    .entry(112)
                    .or_default()
                    .entry(key)
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] c{i} packed=0x{packed:08x}")
                    });
                record_var_ref(report, game_label, lhs_addr, false, || {
                    format!("{loc_prefix}[{ci}]:112.lhs={lhs_addr}")
                });
                if rhs_mode == 1
                    && let Some(&rhs_addr) = args.get(1 + count + i)
                {
                    record_var_ref(report, game_label, rhs_addr, false, || {
                        format!("{loc_prefix}[{ci}]:112.rhs={rhs_addr}")
                    });
                }
            }
        }
    }

    // Route commands inside op=201
    if let Some(mv) = &cmd.movement {
        let loc = format!("{loc_prefix}[{ci}]");
        for rc in &mv.routes {
            audit_route(report, game_label, &loc, "201", rc);
        }
    }

    // Inline control codes in text-bearing commands
    if matches!(op, 101 | 102 | 122 | 150) {
        for s in strs {
            scan_text_control_codes(report, game_label, loc_prefix, ci, op, &s.text, game_ctx);
        }
        // Wave 13 Surface 3: exact rich-text & escape coverage on display text only (excluding file paths)
        audit_command_rich_text(report, game_label, loc_prefix, ci, cmd, game_ctx);
    }

    // Variable read/write dataflow extraction
    audit_command_var_refs(report, game_label, loc_prefix, ci, op, args, argc, strc);

    // Permanent Audit Rule 4 & 6 + Wave 13 Surfaces 1, 2, 4 + Audio/Video codec coverage
    audit_command_domains_and_layers(report, game_label, loc_prefix, ci, cmd, game_ctx);
    audit_command_operand_domains(report, game_label, loc_prefix, ci, cmd, game_ctx);
    audit_command_save_targets(
        report,
        game_label,
        loc_prefix,
        ci,
        cmd,
        game_ctx,
        local_str_literals,
    );
    audit_command_media_codecs(report, game_label, loc_prefix, ci, cmd);
}

fn target_kind_label(id: i32) -> &'static str {
    match id {
        -2 => "player(-2)",
        -1 => "this(-1)",
        -7..=-3 => "follower",
        v if v >= 1_000_000 => "var_ref",
        v if v >= 0 => "event",
        _ => "other_neg",
    }
}

fn classify_submode(cmd: &RawCommand) -> String {
    let op = cmd.opcode;
    let args = &cmd.args;
    let argc = args.len();
    let strc = cmd.strings.len();
    let a0 = args.first().copied();
    let a1 = args.get(1).copied();

    match op {
        0 | 99 | 103 | 230 | 231 | 401 | 420 | 498 | 499 => format!("argc={argc}"),
        402 => format!("a0={a0:?},argc={argc}"),
        101 => format!("argc={argc},strs={strc}"),
        102 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(cnt={},cancel=0x{:x},hi=0x{:x}),argc={argc}",
                f & 0x0F,
                (f >> 4) & 0x0F,
                f >> 8
            )
        }
        105..=107 => format!("a0={a0:?},argc={argc},strs={strc}"),
        111 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "hdr=0x{f:x}(cnt={},else={},hi=0x{:x})",
                f & 0x0F,
                (f >> 4) & 1,
                f >> 5
            )
        }
        112 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "hdr=0x{f:x}(cnt={},else={},hi=0x{:x})",
                f & 0x0F,
                (f >> 4) & 1,
                f >> 5
            )
        }
        121 => {
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!(
                "op=0x{f:04x}(lo=0x{:02x},hi=0x{:x}),argc={argc}",
                f & 0xFF,
                f >> 8
            )
        }
        122 => {
            let f = a1.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        123 => {
            let f = a1.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc}")
        }
        124 => {
            let f = a1.unwrap_or(0) as u32;
            let cat = (f >> 12) & 0x0F;
            let sub = f & 0x0FFF;
            let sel = args.get(3).copied().map(|s| {
                if cat == 1 || cat == 4 || cat == 8 {
                    format!("{s}")
                } else if s >= 1_000_000 {
                    "var".to_owned()
                } else {
                    "val".to_owned()
                }
            });
            format!("cat=0x{cat:x},sub=0x{sub:03x},sel={sel:?},argc={argc}")
        }
        125 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc}")
        }
        126 => {
            let f = a0.unwrap_or(0) as u32;
            format!("mask=0x{f:x},argc={argc}")
        }
        130 => {
            let t = a0.unwrap_or(0);
            let tk = match t {
                -1 => "player(-1)",
                -2 => "this(-2)",
                v if v >= 1_000_000 => "var_ref",
                v if v >= 0 => "event",
                _ => "other_neg",
            };
            let f = args.get(4).copied();
            format!("target={tk},a4={f:?},argc={argc}")
        }
        140 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:08x}(b0=0x{:02x},b1=0x{:02x},hi=0x{:x}),argc={argc},strs={strc}",
                f & 0xFF,
                (f >> 8) & 0xFF,
                f >> 16
            )
        }
        150 => {
            let f = a0.unwrap_or(0) as u32;
            let mode = f & 0x0F;
            let b0 = f & 0xFF;
            let b1 = (f >> 8) & 0xFF;
            let b2 = (f >> 16) & 0xFF;
            let b3 = (f >> 24) & 0xFF;
            let extra = args.get(12).copied().map(|v| format!("0x{:x}", v as u32));
            format!(
                "mode={mode},b0=0x{b0:02x},b1=0x{b1:02x},b2=0x{b2:02x},b3=0x{b3:02x},a12={extra:?},argc={argc},strs={strc}"
            )
        }
        151 | 160 | 161 | 162 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        170..=178 => format!("a0={a0:?},argc={argc}"),
        179 => {
            let k = match a0 {
                Some(v) if v >= 1_000_000 => "var",
                Some(_) => "const",
                None => "none",
            };
            format!("count={k},argc={argc}")
        }
        180 => {
            let k = match a0 {
                Some(v) if v >= 1_000_000 => "var",
                Some(_) => "const",
                None => "none",
            };
            format!("wait={k},argc={argc}")
        }
        201 => {
            let tk = target_kind_label(a0.unwrap_or(0));
            let mv_fl = cmd.movement.as_ref().map(|m| m.flags);
            format!("target={tk},mv_flags={mv_fl:?},argc={argc}")
        }
        202 => format!("a0={a0:?},argc={argc}"),
        210 => {
            let t = a0.unwrap_or(0);
            let tk = if t >= 1_000_000 {
                "var_ref"
            } else if t >= 500_000 {
                "common"
            } else if t < 0 {
                "neg"
            } else {
                "map_ev"
            };
            let f = a1.unwrap_or(0) as u32;
            format!(
                "target={tk},flags=0x{f:x}(ints={},strs={},ret={}),argc={argc},strs={strc}",
                f & 0x0F,
                (f >> 4) & 0x0F,
                (f >> 24) & 1
            )
        }
        211 => {
            let t = a0.unwrap_or(0);
            let tk = if t >= 1_000_000 { "var_ref" } else { "common" };
            let f = a1.unwrap_or(0) as u32;
            format!("target={tk},flags=0x{f:x},argc={argc}")
        }
        212..=214 => format!("argc={argc},strs={strc}"),
        220 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        221 | 222 => {
            let f = args.get(3).copied().unwrap_or(0) as u32;
            let slot_kind = match a1.unwrap_or(0) {
                v if (3_000_000..=3_099_999).contains(&v) => "str_var",
                v if v >= 1_000_000 => "num_var",
                _ => "slot_lit",
            };
            format!("flags=0x{f:x},slot={slot_kind},argc={argc}")
        }
        240..=249 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        250 => {
            // Native WOLF `250`: `args = [type_sel, row_sel, field_sel, flags, dst_or_src]` (`world.rs:1971`).
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!(
                "flags=0x{f:08x}(bank=0x{:x},mode=0x{:x},op={},src={},names=0x{:x}),argc={argc},strs={strc}",
                f & 0x0F00,
                f & 0xF000,
                (f >> 4) & 0x0F,
                f & 0x0F,
                (f >> 16) & 0x07
            )
        }
        251 => {
            // Native WOLF `251`: `args = [type_sel, start_row, reserved, flags, (row_limit)]` (`world.rs:2405`).
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(bank=0x{:x},export={},by_name={}),argc={argc},strs={strc}",
                f & 0x0F00,
                (f & 0x1000) != 0,
                (f & 0x10000) != 0
            )
        }
        270 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(mode={},sub=0x{:02x},hi=0x{:x}),argc={argc},strs={strc}",
                f & 0x0F,
                f & 0xF0,
                f >> 8
            )
        }
        280 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc}")
        }
        281 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc}")
        }
        290 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(target={},eff=0x{:x}),argc={argc},strs={strc}",
                f & 0x0F,
                f & !0x0F
            )
        }
        300 => {
            let f = a1.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(ints={},strs={},ret={}),argc={argc},strs={strc}",
                f & 0x0F,
                (f >> 4) & 0x0F,
                (f >> 24) & 1
            )
        }
        _ => format!("a0={a0:?},argc={argc},strs={strc}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn audit_command_var_refs(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    op: u32,
    args: &[i32],
    argc: usize,
    _strc: usize,
) {
    match op {
        111 => {
            let count = (args.first().copied().unwrap_or(0) & 0x0F) as usize;
            for i in 0..count {
                if let Some(&lhs) = args.get(1 + i * 3) {
                    record_var_ref(report, game_label, lhs, false, || {
                        format!("{loc_prefix}[{ci}]:111.c{i}.lhs")
                    });
                }
                if let Some(&rhs) = args.get(1 + i * 3 + 1) {
                    let cop = args.get(1 + i * 3 + 2).copied().unwrap_or(0);
                    if (cop & 0x10) == 0 {
                        record_var_ref(report, game_label, rhs, false, || {
                            format!("{loc_prefix}[{ci}]:111.c{i}.rhs")
                        });
                    }
                }
            }
        }
        112 => {
            // Already handled in audit_command
        }
        121 => {
            let flags = args.get(3).copied().unwrap_or(0);
            let indirect_dst = (flags & 0x10) != 0;
            let literal_lhs = (flags & 0x04) != 0;
            let literal_rhs = (flags & 0x08) != 0;
            if let Some(&dst) = args.first() {
                // Indirect destination (`0x10`) reads `dst` as a pointer rather than writing directly to `dst`.
                record_var_ref(report, game_label, dst, !indirect_dst, || {
                    format!("{loc_prefix}[{ci}]:121.dst(op=0x{:x})", flags as u32)
                });
            }
            if let Some(&rhs1) = args.get(1)
                && !literal_lhs
            {
                record_var_ref(report, game_label, rhs1, false, || {
                    format!("{loc_prefix}[{ci}]:121.rhs1")
                });
            }
            if let Some(&rhs2) = args.get(2)
                && !literal_rhs
            {
                record_var_ref(report, game_label, rhs2, false, || {
                    format!("{loc_prefix}[{ci}]:121.rhs2")
                });
            }
            // 7-arg dynamic DB write (`args[4..=6]` = type/row/field) can also reference variables.
            if args.len() == 7 {
                for (ai, &v) in args.iter().enumerate().skip(4) {
                    record_var_ref(report, game_label, v, false, || {
                        format!("{loc_prefix}[{ci}]:121.db_a{ai}")
                    });
                }
            }
        }
        122 => {
            let flags = args.get(1).copied().unwrap_or(0) as u32;
            let indirect_dst = (flags & 0x10) != 0;
            let is_file_write = (flags & 0x0F00) == 0x600 && (flags & 0x0F) != 3;
            if let Some(&dst) = args.first() {
                // `flags & 0x10` resolves `args[0]` as a pointer; `0x600` (file write) reads `args[0]` as payload.
                record_var_ref(
                    report,
                    game_label,
                    dst,
                    !indirect_dst && !is_file_write,
                    || format!("{loc_prefix}[{ci}]:122.dst"),
                );
            }
            for (ai, &v) in args.iter().enumerate().skip(2) {
                record_var_ref(report, game_label, v, false, || {
                    format!("{loc_prefix}[{ci}]:122.a{ai}")
                });
            }
        }
        123 => {
            if let Some(&dst) = args.first() {
                record_var_ref(report, game_label, dst, true, || {
                    format!("{loc_prefix}[{ci}]:123.dst")
                });
            }
            if let Some(&v) = args.get(2) {
                record_var_ref(report, game_label, v, false, || {
                    format!("{loc_prefix}[{ci}]:123.a2")
                });
            }
        }
        124 => {
            let flags = args.get(1).copied().unwrap_or(0) as u32;
            let indirect_dst = (flags & 0x10) != 0;
            if let Some(&dst) = args.first() {
                record_var_ref(report, game_label, dst, !indirect_dst, || {
                    format!("{loc_prefix}[{ci}]:124.dst")
                });
            }
            for (ai, &v) in args.iter().enumerate().skip(2) {
                record_var_ref(report, game_label, v, false, || {
                    format!("{loc_prefix}[{ci}]:124.a{ai}")
                });
            }
        }
        221 => {
            // LoadVarFromSave: args[0] = dst, args[1] = slot/file, args[2] = src_var
            if let Some(&dst) = args.first() {
                record_var_ref(report, game_label, dst, true, || {
                    format!("{loc_prefix}[{ci}]:221.dst")
                });
            }
            if let Some(&slot) = args.get(1) {
                record_var_ref(report, game_label, slot, false, || {
                    format!("{loc_prefix}[{ci}]:221.slot")
                });
            }
            if let Some(&src) = args.get(2) {
                record_var_ref(report, game_label, src, false, || {
                    format!("{loc_prefix}[{ci}]:221.src")
                });
            }
        }
        222 => {
            // SaveVarToSave: args[0] = value/var, args[1] = slot/file, args[2] = target_var
            if let Some(&val) = args.first() {
                record_var_ref(report, game_label, val, false, || {
                    format!("{loc_prefix}[{ci}]:222.val")
                });
            }
            if let Some(&slot) = args.get(1) {
                record_var_ref(report, game_label, slot, false, || {
                    format!("{loc_prefix}[{ci}]:222.slot")
                });
            }
            if let Some(&dst) = args.get(2) {
                record_var_ref(report, game_label, dst, true, || {
                    format!("{loc_prefix}[{ci}]:222.dst")
                });
            }
        }
        250 => {
            // Native WOLF `250`: `args = [type_sel, row_sel, field_sel, flags, dst_or_src]` (`world.rs:1971`).
            // `mode = flags & 0xF000`: `0x1000` = Read (writes `args[4]` when `src_mode != 1`), `0x0000` = Write.
            let f = args.get(3).copied().unwrap_or(0) as u32;
            let is_read = (f & 0xF000) == 0x1000;
            let indirect_slot4 = (f & 0x0F) == 1;
            for (ai, &v) in args.iter().enumerate() {
                if ai == 3 {
                    continue;
                }
                if ai < 3 && (f & (0x10000 << ai)) != 0 {
                    continue;
                }
                let is_var_write = is_read && !indirect_slot4 && ai == 4;
                record_var_ref(report, game_label, v, is_var_write, || {
                    format!("{loc_prefix}[{ci}]:250.a{ai}")
                });
            }
        }
        251 => {
            // Native WOLF `251`: `args = [type_sel, start_row, reserved, flags, (row_limit)]` (`world.rs:2405`).
            let f = args.get(3).copied().unwrap_or(0) as u32;
            for (ai, &v) in args.iter().enumerate() {
                if ai == 3 || (ai == 0 && (f & 0x10000) != 0) {
                    continue;
                }
                record_var_ref(report, game_label, v, false, || {
                    format!("{loc_prefix}[{ci}]:251.a{ai}")
                });
            }
        }
        210 | 300 => {
            // CallEvent / CallCommonByName: if return bit (flags & 0x1000000) set, last arg is dst
            let f = args.get(1).copied().unwrap_or(0) as u32;
            let has_ret = (f & 0x0100_0000) != 0;
            for (ai, &v) in args.iter().enumerate().skip(2) {
                let is_write = has_ret && ai + 1 == argc;
                record_var_ref(report, game_label, v, is_write, || {
                    format!("{loc_prefix}[{ci}]:{op}.a{ai}")
                });
            }
        }
        _ => {
            for (ai, &v) in args.iter().enumerate() {
                // Skip flag/header args[0] for commands whose args[0] is a bitmask
                if ai == 0
                    && matches!(op, 102 | 125 | 126 | 140 | 150 | 151 | 160..=162 | 220 | 240..=249 | 270 | 280 | 281 | 290)
                {
                    continue;
                }
                record_var_ref(report, game_label, v, false, || {
                    format!("{loc_prefix}[{ci}]:{op}.a{ai}")
                });
            }
        }
    }
}

fn record_var_ref(
    report: &mut AuditReport,
    game_label: &str,
    raw: i32,
    is_write: bool,
    sample: impl FnOnce() -> String,
) {
    if (9_000_000..=9_099_999).contains(&raw) {
        let idx = raw - 9_000_000;
        let map = if is_write {
            &mut report.sys_vars_write
        } else {
            &mut report.sys_vars_read
        };
        map.entry(idx).or_default().record(game_label, sample);
    } else if (3_000_000..=3_099_999).contains(&raw) {
        let idx = raw - 3_000_000;
        let map = if is_write {
            &mut report.sys_strs_write
        } else {
            &mut report.sys_strs_read
        };
        map.entry(idx).or_default().record(game_label, sample);
    } else if (9_100_000..=9_199_999).contains(&raw) {
        let prop = raw % 10;
        let map = if is_write {
            &mut report.actor_props_write
        } else {
            &mut report.actor_props_read
        };
        map.entry(prop).or_default().record(game_label, sample);
    } else if (9_200_000..=9_999_999).contains(&raw) {
        let map = if is_write {
            &mut report.high_sys_vars_write
        } else {
            &mut report.high_sys_vars_read
        };
        map.entry(raw).or_default().record(game_label, sample);
    }
}

fn is_literal_wolf_operand(v: i32) -> bool {
    v < 1_000_000
}

fn record_picture_layer_id(
    report: &mut AuditReport,
    game_label: &str,
    id: i32,
    sample_fn: impl FnOnce() -> String,
) {
    let bucket = if id >= 1_000_000 {
        "dynamic_var_ref"
    } else if id <= -100_000 {
        "background_le_neg100k"
    } else if id < 0 {
        "map_floor_neg99999_to_neg1"
    } else if id < 100_000 {
        "map_0_to_99999"
    } else {
        "ui_ge_100k"
    };
    report
        .config_layer_audit
        .picture_layer_buckets
        .entry(bucket.to_owned())
        .or_default()
        .record(game_label, id, sample_fn);
}

fn record_param_domain(
    audit: &mut ParamDomainAudit,
    game_label: &str,
    key: &str,
    value: i32,
    typical_range: Option<(i32, i32)>,
    sample_fn: impl FnOnce() -> String,
) {
    audit.domains.entry(key.to_owned()).or_default().record(
        game_label,
        value,
        typical_range,
        sample_fn,
    );
}

/// Returns `true` when a static `op=150` `b0=0x30` (`variant == 3`) `<...>` tag matches
/// a generated window/shape specification supported by `wolf-core::picture::parse_generated_window_spec`
/// (including WOLF 3.5+ `<LINE-n>` #34 and composite `<SQUARE>FRAME<GRADX-000-999>` #40).
pub fn is_supported_generated_window_tag(trimmed: &str) -> bool {
    let upper = trimmed.to_ascii_uppercase();
    // Native WOLF 3.72 (`0x970f1b..0x97148c`) matches shape prefixes (`<SQUARE>`, `<LINE>`,
    // `<LINE-n>`, `<CIRCLE>`, `<TRI-UP/DOWN/LEFT/RIGHT>`) with optional `FRAME` and trailing tags.
    if upper.starts_with("<SQUARE>")
        || upper.starts_with("<CIRCLE>")
        || upper.starts_with("<TRI-UP>")
        || upper.starts_with("<TRI-DOWN>")
        || upper.starts_with("<TRI-LEFT>")
        || upper.starts_with("<TRI-RIGHT>")
        || upper.starts_with("<LINE>")
    {
        return true;
    }
    if let Some(after_line) = upper.strip_prefix("<LINE-") {
        let num_part = after_line.split('>').next().unwrap_or("");
        return !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit());
    }
    let b = upper.as_bytes();
    b.len() >= 15
        && matches!(&b[..7], b"<GRADX-" | b"<GRADY-")
        && b[10] == b'-'
        && b[14] == b'>'
        && [7, 8, 9, 11, 12, 13]
            .into_iter()
            .all(|i| b[i].is_ascii_digit())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WolfStringOperandClass {
    StringVar,
    Database(&'static str),
    Invalid,
}

fn classify_wolf_string_operand(encoded: i32) -> WolfStringOperandClass {
    match encoded {
        // StringVarAddress banks (matches `wolf_core::arithmetic::decode_string_address`)
        1_600_000..=1_699_999 if (5..=9).contains(&(encoded % 100)) => {
            WolfStringOperandClass::StringVar
        }
        15_000_000..=15_999_999 if (5..=9).contains(&(encoded % 100)) => {
            WolfStringOperandClass::StringVar
        }
        3_000_000..=3_999_999 => WolfStringOperandClass::StringVar,
        9_100_000..=9_199_999 if encoded % 10 == 9 => WolfStringOperandClass::StringVar,
        9_900_000..=9_999_999 => WolfStringOperandClass::StringVar,
        // DatabaseAddress banks (matches `wolf_core::arithmetic::DatabaseAddress::decode`)
        1_000_000_000..=1_099_999_999 => WolfStringOperandClass::Database("UserDB"),
        1_100_000_000..=1_199_999_999 => WolfStringOperandClass::Database("ChangeDB"),
        1_300_000_000..=1_399_999_999 => WolfStringOperandClass::Database("SysDB"),
        _ => WolfStringOperandClass::Invalid,
    }
}

/// Returns `true` when `opcode` is directly executed by `wolf-core`'s VM dispatch (`vm.rs`).
pub fn is_wolf_core_handled_opcode(opcode: u32) -> bool {
    matches!(
        opcode,
        0 | 99
            | 101..=107
            | 111
            | 112
            | 121..=126
            | 130
            | 140
            | 141
            | 150
            | 151
            | 160..=162
            | 170..=180
            | 201
            | 202
            | 210..=213
            | 220..=222
            | 230
            | 231
            | 240..=242
            | 250..=252
            | 255..=257
            | 260
            | 270
            | 280
            | 281
            | 290
            | 300
            | 401
            | 402
            | 420
            | 421
            | 498
            | 499
            | 10001
    )
}

/// Returns `true` when `opcode` is an optional external/Pro extension opcode skipped in `vm.rs`.
pub fn is_wolf_core_optional_ext_opcode(opcode: u32) -> bool {
    matches!(opcode, 4 | 1000 | 1001 | 1002)
}

/// Returns `true` when movement route sub-opcode `rc` is handled in `wolf-core::scene`.
pub fn is_wolf_core_handled_route_opcode(rc: u8) -> bool {
    matches!(rc, 0..=41 | 44..=62 | 159..=161)
}

/// Returns `true` when an `op=122` `<<...>>` special query tag is supported by `wolf-core::world`.
pub fn is_supported_122_special_query(query: &str) -> bool {
    query.starts_with("<<GET_FILE_EXIST>>")
        || query.starts_with("<<GET_DIRECTORY_EXIST>>")
        || query.starts_with("<<GET_MAPEV_FILENAME>>")
        || query.starts_with("<<GET_MAPEV_FILENAME_WITH_LAYER>>")
        || query.starts_with("<<GET_MAPEVENT_NAME_FROM_ID>>")
        || query.starts_with("<<GET_MAPEVENT_ID_FROM_NAME>>")
        || query.starts_with("<<SET_EVENT_NAME_ID=")
        || query.starts_with("<<GET_COMMONEVENT_ID_FROM_NAME>>")
        || query.starts_with("<<GET_COMMONEVENT_NAME_FROM_ID>>")
        || query.starts_with("<<GET_FILENAME_FROM_PICTURE>>")
        || query.starts_with("<<GET_TILE_FILENAME>>")
        || query.starts_with("<<GET_STRING_WIDTH_COUNT>>")
        || query.starts_with("<<GET_STRING_BYTE_COUNT>>")
        || query.starts_with("<<CUT_STRING_WIDTH_COUNT=")
        || query.starts_with("<<CUT_STRING_")
        || query.starts_with("<<CUT_LINE_STRING_")
        || query.starts_with("<<AUTO_RETURN_STRING_WIDTH_COUNT=")
        || query.starts_with("<<AUTO_RETURN_STRING_WIDTH_PX=")
        || query.starts_with("<<GET_ISNUMBER_")
        || query.starts_with("<<GET_TYPENUM_")
        || query.starts_with("<<GET_IMAGE_SIZE>>")
        || query.starts_with("<<GET_IMAGE_ARGB_X=")
        || query.starts_with("<<LOAD_IMAGE_TO_XY")
        || query.starts_with("<<SAVE_PNG_FROM_XY")
        || query.starts_with("<<MAKE_EVENT_X=")
        || query.starts_with("<<DELETE_EVENT_ID>>")
        || query == "<<GET_XY_LIST>>"
        || query == "<<GET_XYN_LIST>>"
        || query.starts_with("<<DATA_TO_XY/")
        || query == "<<DELETE_SAVE_CACHE>>"
        || query.starts_with("<<LOAD_CHECK_WOLFX_FILE>>")
        || query.starts_with("<<GET_SOUNDTIME>>")
        || (query.starts_with("<<FIND_PATH_DIR") && query.contains("SX="))
        || query.starts_with("<<XY_FIND_PATH_DIR")
        || query.starts_with("<<XY_MAKE_COSTMAP_DIR")
        || query == "<<GET_TITLE>>"
        || query == "<<GET_TITLE_PLUS>>"
        || query == "<<GET_MS_VOICE_PLAYING>>"
        || query == "<<GET_MS_VOICE_LIST>>"
        || query.starts_with("<<MS_VOICE_PLAY")
}

/// Returns `true` when an `op=122` `<<...>>` special query degrades cleanly in `Compat` mode
/// with a structured diagnostic instead of crashing the VM.
fn is_compat_degraded_122_special_query(query: &str) -> bool {
    query.starts_with("<<MS_VOICE_STOP") || query.starts_with("<<FIND_PATH_DIR")
}

/// Returns `true` when an `op=290` Target=1 (Character Effect) submode `(flags >> 4) & 0xFFF`
/// is implemented in `wolf-core::scene` (including `0x34` = `0x341` actor-picture attach, #32).
pub fn is_wolf_core_handled_290_chara_submode(submode: u32) -> bool {
    matches!(submode, 0x00..=0x13 | 0x32 | 0x33 | 0x34)
}

/// Returns `true` when an `op=290` Target=2 (Map Effect) `flags` word is implemented in `wolf-core::scene`.
pub fn is_wolf_core_handled_290_map_flags(flags: u32) -> bool {
    matches!(
        flags,
        0x02 | 0xa2 | 0xb2 | 0xc2 | 0xd2 | 0x102 | 0x112 | 0x122
    )
}

/// Returns `true` when an `op=290` Target=0 (Picture Effect) `flags` word performs real work in
/// `wolf-core::picture::execute_picture_effect` (all 29 WOLF 3.72 modes `0x00..=0x1C0` step `0x10`,
/// including `0x0B0` local offset, `0x0F0`/`0x100` copy/move ID, `0x120..=0x140` video controls,
/// `0x180` color invert, and `0x1A0` level correction).
pub fn is_wolf_core_handled_290_pic_flags(flags: u32) -> bool {
    (flags & 0x0F) == 0 && (flags & !0xFF0) == 0 && ((flags >> 4) & 0xFF) <= 28
}

/// Returns `true` when an `op=290` Target=3 (Screen Mask) mode `(flags >> 4) & 0xFF` is implemented
/// in `wolf-core::picture::execute_screen_mask` (`0..=10`, including `9`=`0x93` & `10`=`0xA3` map
/// tile masking; `11..=15` are proven native no-ops in WOLF 3.72 Standard & Pro).
pub fn is_wolf_core_handled_290_mask_mode(mode: u32) -> bool {
    mode <= 10
}

/// Returns `true` when a literal `op=124` selector is implemented by `wolf-core` for `category`:
/// `0x1000` actor (`scene.query_actor_with_context` `0..=30`), `0x2000` tile/screen
/// (`scene.query_tile_124_ext` + `vm.rs` `(flags >> 16) & 0xFF` in `0..=30 | 150..=162`),
/// `0x2001` = `0x2000` 5-arg legacy form (`scene.query_tile_or_map` `0..=7`),
/// `0x3000` system (`vm.rs` `0..=35`, including real `5`/`6` BGM/BGS duration ms, `28` triggered
/// event ID, and `34`/`35` prev-frame timings), and `0x4000` picture (`vm.rs` `0..=37`).
pub fn is_wolf_core_handled_124_selector(category: u32, sel: i32) -> bool {
    match category {
        0x1000 => (0..=30).contains(&sel),
        0x2000 => matches!(sel, 0..=30 | 150..=162),
        0x2001 => (0..=7).contains(&sel),
        0x3000 => (0..=35).contains(&sel),
        0x4000 => (0..=37).contains(&sel),
        _ => false,
    }
}

/// Opcode display name for audit reports, extending `wolf_data::opcode_name` with obsolete
/// WOLF 1.x opcodes (`141` = `ObsoleteVoice1x`, clean no-op in `vm.rs`).
pub fn audit_opcode_name(opcode: u32) -> Option<&'static str> {
    match opcode {
        141 => Some("ObsoleteVoice1x"),
        _ => opcode_name(opcode),
    }
}

/// Splits a static string into its `<...>` tags (uppercase), returning tags in order.
fn extract_angle_tags(text: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let after = &rest[start..];
        let Some(end) = after.find('>') else {
            tags.push(after.to_ascii_uppercase());
            break;
        };
        tags.push(after[..=end].to_ascii_uppercase());
        rest = &after[end + 1..];
    }
    tags
}

/// Returns `true` when a single `<TAG>` is recognized by `wolf-core::picture::parse_generated_window_spec`
/// (shape prefixes, `<FRAME>`, `<LINE-n>`, `<GRADX/Y-ddd-ddd>`).
fn is_known_generated_window_tag(tag: &str) -> bool {
    matches!(
        tag,
        "<SQUARE>"
            | "<CIRCLE>"
            | "<TRI-UP>"
            | "<TRI-DOWN>"
            | "<TRI-LEFT>"
            | "<TRI-RIGHT>"
            | "<LINE>"
            | "<FRAME>"
    ) || tag
        .strip_prefix("<LINE-")
        .and_then(|s| s.strip_suffix('>'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        || (tag.len() == 15 && is_supported_generated_window_tag(tag))
}

/// Mirrors `wolf-core::picture::parse_cut_prefix`: returns `Some(remainder)` when `text` starts
/// with a well-formed `<CUT/X{x1}-{x2}/Y{y1}-{y2}>` prefix, `None` otherwise.
fn strip_150_cut_prefix(text: &str) -> Option<&str> {
    let head = text.get(..6)?;
    if !head.eq_ignore_ascii_case("<CUT/X") {
        return None;
    }
    let gt = text.find('>')?;
    let body = &text[6..gt];
    let slash_y = body.to_ascii_uppercase().find("/Y")?;
    let parse_span = |part: &str| -> Option<()> {
        let dash = part.get(1..)?.find('-').map(|idx| idx + 1)?;
        part[..dash].trim().parse::<i32>().ok()?;
        part[dash + 1..].trim().parse::<i32>().ok()?;
        Some(())
    };
    parse_span(&body[..slash_y])?;
    parse_span(&body[slash_y + 2..])?;
    Some(&text[gt + 1..])
}

fn extract_122_special_tag(query: &str) -> &str {
    if let Some(end) = query.find(">>") {
        &query[..end + 2]
    } else {
        let end = query.floor_char_boundary(query.len().min(28));
        &query[..end]
    }
}

#[allow(clippy::too_many_lines)]
fn audit_command_domains_and_layers(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    const MAX_WOLF_DURATION: i32 = 1_000_000;
    let op = cmd.opcode;
    let args = &cmd.args;

    // Wave 13 Surface 1: Top-level VM opcode dispatch coverage
    if !is_wolf_core_handled_opcode(op) {
        let key = if is_wolf_core_optional_ext_opcode(op) {
            format!("vm:optional_ext_op={op}")
        } else {
            format!("vm:unsupported_op={op}")
        };
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(key)
            .or_default()
            .record(game_label, || {
                format!(
                    "{loc_prefix}[{ci}] op={op} args={args:?} strs={}",
                    cmd.strings.len()
                )
            });
    }

    match op {
        111 => {
            let audit = &mut report.param_domain_audit;
            let Some(&header) = args.first() else {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 111,
                    submode: "missing_header".to_owned(),
                    param: "argc".to_owned(),
                    value: 0,
                    expected: ">= 1".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
                return;
            };
            let count = (header & 0x0F) as usize;
            let available = args.len().saturating_sub(1) / 3;
            if !(1..=4).contains(&count) || available == 0 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 111,
                    submode: format!("count={count}"),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: format!("count in 1..=4, >= {} args", 1 + count * 3),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            if available < count {
                // `wolf-core::vm::eval_numeric_branch_111` degrades short clauses in `Compat` (`SHORT_111_CLAUSES`).
                audit
                    .silent_fallbacks
                    .entry(format!("111:short_clauses_compat({available}_of_{count})"))
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] count={count} avail={available} args={args:?}")
                    });
            }
            for i in 0..count.min(available) {
                let cmp = args[1 + i * 3 + 2] & 0x0F;
                if !(0..=6).contains(&cmp) {
                    audit
                        .silent_fallbacks
                        .entry(format!("111:cmp={cmp}"))
                        .or_default()
                        .record(game_label, || {
                            format!("{loc_prefix}[{ci}] c{i} cmp={cmp} args={args:?}")
                        });
                }
            }
        }
        112 => {
            let Some(&header) = args.first() else {
                report
                    .param_domain_audit
                    .violations
                    .push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 112,
                        submode: "missing_header".to_owned(),
                        param: "argc".to_owned(),
                        value: 0,
                        expected: ">= 1".to_owned(),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                return;
            };
            let count = (header & 0x0F) as usize;
            let audit = &mut report.param_domain_audit;
            for i in 0..count {
                let Some(&packed_raw) = args.get(1 + i) else {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 112,
                        submode: format!("clause={i}"),
                        param: "argc".to_owned(),
                        value: args.len() as i32,
                        expected: format!(">= {}", 2 + i),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                    continue;
                };
                let packed = packed_raw as u32;
                let cmp = packed >> 28;
                let rhs_mode = (packed >> 24) & 0x0F;
                let lhs_addr = (packed & 0x00FF_FFFF) as i32;
                if cmp > 6 {
                    audit
                        .silent_fallbacks
                        .entry(format!("112:cmp={cmp}"))
                        .or_default()
                        .record(game_label, || {
                            format!("{loc_prefix}[{ci}] c{i} packed=0x{packed:08x} args={args:?}")
                        });
                }
                if rhs_mode > 1 {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 112,
                        submode: format!("clause={i},cmp={cmp}"),
                        param: "rhs_mode".to_owned(),
                        value: rhs_mode as i32,
                        expected: "0..=1".to_owned(),
                        source: format!("{loc_prefix}[{ci}] packed=0x{packed:08x}"),
                    });
                }
                if game_ctx.in_map_event && (1_600_000..=1_699_999).contains(&lhs_addr) {
                    audit
                        .map_event_cself_calls
                        .entry("112:lhs:cself".to_owned())
                        .or_default()
                        .record(game_label, || {
                            format!("{loc_prefix}[{ci}] c{i} lhs={lhs_addr} args={args:?}")
                        });
                }
                match classify_wolf_string_operand(lhs_addr) {
                    WolfStringOperandClass::StringVar => {}
                    WolfStringOperandClass::Database(kind) => {
                        audit
                            .string_operand_db_refs
                            .entry(format!("112:lhs:{kind}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] c{i} lhs={lhs_addr} args={args:?}")
                            });
                    }
                    WolfStringOperandClass::Invalid => {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 112,
                            submode: format!("clause={i},rhs_mode={rhs_mode}"),
                            param: "lhs_string_addr".to_owned(),
                            value: lhs_addr,
                            expected: "StringVarAddress or DatabaseAddress".to_owned(),
                            source: format!("{loc_prefix}[{ci}] args={args:?}"),
                        });
                    }
                }
                if rhs_mode == 1 {
                    let Some(&rhs_addr) = args.get(1 + count + i) else {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 112,
                            submode: format!("clause={i},rhs_mode=1"),
                            param: "argc".to_owned(),
                            value: args.len() as i32,
                            expected: format!(">= {}", 2 + count + i),
                            source: format!("{loc_prefix}[{ci}] args={args:?}"),
                        });
                        continue;
                    };
                    if game_ctx.in_map_event && (1_600_000..=1_699_999).contains(&rhs_addr) {
                        audit
                            .map_event_cself_calls
                            .entry("112:rhs:cself".to_owned())
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] c{i} rhs={rhs_addr} args={args:?}")
                            });
                    }
                    match classify_wolf_string_operand(rhs_addr) {
                        WolfStringOperandClass::StringVar => {}
                        WolfStringOperandClass::Database(kind) => {
                            audit
                                .string_operand_db_refs
                                .entry(format!("112:rhs:{kind}"))
                                .or_default()
                                .record(game_label, || {
                                    format!("{loc_prefix}[{ci}] c{i} rhs={rhs_addr} args={args:?}")
                                });
                        }
                        WolfStringOperandClass::Invalid => {
                            audit.violations.push(ParamDomainViolation {
                                game: game_label.to_owned(),
                                opcode: 112,
                                submode: format!("clause={i},rhs_mode=1"),
                                param: "rhs_string_addr".to_owned(),
                                value: rhs_addr,
                                expected: "StringVarAddress or DatabaseAddress".to_owned(),
                                source: format!("{loc_prefix}[{ci}] args={args:?}"),
                            });
                        }
                    }
                }
            }
        }
        121 => {
            let audit = &mut report.param_domain_audit;
            if args.len() < 4 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 121,
                    submode: "short_args".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 4".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            let flags = args[3] as u32;
            let bin = (flags >> 12) & 0x0F;
            let upd = (flags >> 8) & 0x0F;
            // Matches `wolf-core::vm::exec_compute_121` (`(9, 15)` = Angle, `(_, 0..=9)` = standard bin ops; `upd` in `0..=12`).
            if !matches!((upd, bin), (9, 15) | (_, 0..=9)) {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 121,
                    submode: format!("flags=0x{flags:x}"),
                    param: "binary_op".to_owned(),
                    value: bin as i32,
                    expected: "0..=9 or (upd=9,bin=15)".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            if upd > 12 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 121,
                    submode: format!("flags=0x{flags:x}"),
                    param: "update_op".to_owned(),
                    value: upd as i32,
                    expected: "0..=12".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            if (flags & 0x02) != 0 {
                let key = format!("bin=0x{bin:x},upd=0x{upd:x}");
                audit
                    .real_math_121
                    .entry(key)
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                    });
            }
        }
        122 => {
            let audit = &mut report.param_domain_audit;
            if args.len() < 2 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 122,
                    submode: "short_args".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 2".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            let flags = args[1] as u32;
            let subop = flags & 0x0F00;
            let src_mode = flags & 0x0F;
            if src_mode == 2 {
                audit.indirect_str_122_mode2.record(game_label, || {
                    format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                });
            }
            if src_mode > 3 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 122,
                    submode: format!("flags=0x{flags:x}"),
                    param: "source_mode".to_owned(),
                    value: src_mode as i32,
                    expected: "0..=3".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            if src_mode != 3 {
                if (flags & 0x40000) != 0 {
                    if subop == 0x200 {
                        if src_mode == 0
                            && let Some(raw_q) = cmd.strings.first()
                            && raw_q.text.starts_with("<<")
                            && !is_supported_122_special_query(&raw_q.text)
                        {
                            let tag = extract_122_special_tag(&raw_q.text);
                            audit
                                .silent_fallbacks
                                .entry(format!("122:0x40200_unsupported_query={tag}"))
                                .or_default()
                                .record(game_label, || {
                                    format!(
                                        "{loc_prefix}[{ci}] flags=0x{flags:x} q={:?}",
                                        raw_q.text
                                    )
                                });
                            if !is_compat_degraded_122_special_query(&raw_q.text) {
                                audit.violations.push(ParamDomainViolation {
                                    game: game_label.to_owned(),
                                    opcode: 122,
                                    submode: format!("flags=0x{flags:x}"),
                                    param: "special_query".to_owned(),
                                    value: flags as i32,
                                    expected: "supported 122 <<...>> special query".to_owned(),
                                    source: format!("{loc_prefix}[{ci}] query={:?}", raw_q.text),
                                });
                            }
                        }
                    } else if !matches!(subop, 0x000 | 0x100 | 0x300 | 0x400 | 0x500 | 0x600) {
                        audit
                            .silent_fallbacks
                            .entry(format!("122:high_flag_0x{:x}", flags & 0x00FF_0F00))
                            .or_default()
                            .record(game_label, || {
                                let sp: Vec<&str> = cmd
                                    .strings
                                    .iter()
                                    .take(2)
                                    .map(|s| s.text.as_str())
                                    .collect();
                                format!(
                                    "{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?} strs={sp:?}"
                                )
                            });
                    }
                }
                if (flags & 0x40000) == 0
                    && subop == 0x500
                    && src_mode == 0
                    && let Some(raw_q) = cmd.strings.first()
                    && raw_q.text.starts_with("<<")
                    && !is_supported_122_special_query(&raw_q.text)
                {
                    let tag = extract_122_special_tag(&raw_q.text);
                    audit
                        .silent_fallbacks
                        .entry(format!("122:0x500_unsupported_query={tag}"))
                        .or_default()
                        .record(game_label, || {
                            format!("{loc_prefix}[{ci}] flags=0x{flags:x} q={:?}", raw_q.text)
                        });
                }
                if (flags & 0x40000) == 0
                    && matches!(subop, 0x500 | 0x600)
                    && let Some(&extra_a3) = args.get(3)
                    && is_literal_wolf_operand(extra_a3)
                    && !(0..=2).contains(&extra_a3)
                {
                    audit
                        .silent_fallbacks
                        .entry(format!("122:0x{subop:x}_unknown_encoding={extra_a3}"))
                        .or_default()
                        .record(game_label, || {
                            let sp: Vec<&str> = cmd
                                .strings
                                .iter()
                                .take(2)
                                .map(|s| s.text.as_str())
                                .collect();
                            format!(
                                "{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?} strs={sp:?}"
                            )
                        });
                }
                if !matches!(
                    subop,
                    0x000
                        | 0x100
                        | 0x200
                        | 0x300
                        | 0x400
                        | 0x500
                        | 0x600
                        | 0x700
                        | 0x800
                        | 0x900
                        | 0xA00
                        | 0xB00
                ) {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 122,
                        submode: format!("flags=0x{flags:x}"),
                        param: "subop".to_owned(),
                        value: subop as i32,
                        expected: "0x000..=0xB00 step 0x100".to_owned(),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                }
            }
        }
        123 => {
            let audit = &mut report.param_domain_audit;
            if args.len() < 2 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 123,
                    submode: "short_args".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 2".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            let flags = args[1] as u32;
            let device = flags & 0x0F00;
            let poll_mode = (flags >> 16) & 0x0F;
            if poll_mode > 4 {
                audit
                    .silent_fallbacks
                    .entry(format!("123:unknown_mode={poll_mode}"))
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                    });
            } else if poll_mode == 4 {
                let dev_name = match device {
                    0x0000 => "basic",
                    0x0100 => "keyboard",
                    0x0200 => "pad",
                    0x0300 => "mouse",
                    _ => "other",
                };
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry(format!("op123:mode4_hold_ticks:{dev_name}"))
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                    });
            }
            if device == 0x0200 {
                let key = if (flags & 0x1000) != 0
                    && let Some(&key_filter) = args.get(2)
                {
                    if (317..=320).contains(&key_filter) {
                        report
                            .wolf3x_compat_audit
                            .signals
                            .entry("op123:pad_ext_317_320".to_owned())
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                    if (301..=320).contains(&key_filter) {
                        format!("123:pad_{key_filter}")
                    } else if key_filter >= 1_000_000 {
                        "123:pad_var_ref".to_owned()
                    } else {
                        format!("123:pad_other_{key_filter}")
                    }
                } else {
                    "123:pad_any".to_owned()
                };
                report
                    .param_domain_audit
                    .gamepad_button_checks
                    .entry(key)
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                    });
            }
        }
        124 => {
            let audit = &mut report.param_domain_audit;
            if args.len() < 3 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 124,
                    submode: "short_args".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 3".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            let flags = args[1] as u32;
            let category = flags & 0xF000;
            match category {
                0x1000 => {
                    if args.len() < 4 {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 124,
                            submode: format!("cat=0x1000,flags=0x{flags:x}"),
                            param: "argc".to_owned(),
                            value: args.len() as i32,
                            expected: ">= 4".to_owned(),
                            source: format!("{loc_prefix}[{ci}] args={args:?}"),
                        });
                    } else if is_literal_wolf_operand(args[3])
                        && !is_wolf_core_handled_124_selector(0x1000, args[3])
                    {
                        audit
                            .silent_fallbacks
                            .entry(format!("124:0x1000_unknown_sel={}", args[3]))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                }
                0x2000 => {
                    if args.len() < 4 {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 124,
                            submode: format!("cat=0x2000,flags=0x{flags:x}"),
                            param: "argc".to_owned(),
                            value: args.len() as i32,
                            expected: ">= 4".to_owned(),
                            source: format!("{loc_prefix}[{ci}] args={args:?}"),
                        });
                    } else if let Some(&legacy_sel) = args.get(4) {
                        // `vm.rs` 5-arg legacy form routes `args[4]` to `scene.query_tile_or_map` (`0..=7`).
                        if is_literal_wolf_operand(legacy_sel)
                            && !is_wolf_core_handled_124_selector(0x2001, legacy_sel)
                        {
                            audit
                                .silent_fallbacks
                                .entry(format!("124:0x2000_legacy_unknown_sel={legacy_sel}"))
                                .or_default()
                                .record(game_label, || {
                                    format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                                });
                        }
                    } else {
                        // `scene.query_tile_124`: selector packed in `(flags >> 16) & 0xFF` (`0..=10`).
                        let sel = ((flags >> 16) & 0xFF) as i32;
                        if !is_wolf_core_handled_124_selector(0x2000, sel) {
                            audit
                                .silent_fallbacks
                                .entry(format!("124:0x2000_unknown_sel={sel}"))
                                .or_default()
                                .record(game_label, || {
                                    format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                                });
                        }
                    }
                }
                0x3000 => {
                    let sel = args[2];
                    if sel == 28 {
                        report
                            .wolf3x_compat_audit
                            .signals
                            .entry("op124:0x3000_sel28_triggered_event".to_owned())
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                    let audit = &mut report.param_domain_audit;
                    if (301..=320).contains(&sel) {
                        audit
                            .gamepad_button_checks
                            .entry(format!("124:pad_{sel}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                    if is_literal_wolf_operand(sel)
                        && !is_wolf_core_handled_124_selector(0x3000, sel)
                    {
                        audit
                            .silent_fallbacks
                            .entry(format!("124:0x3000_unknown_sel={sel}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                }
                0x4000 => {
                    if args.len() < 4 {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 124,
                            submode: format!("cat=0x4000,flags=0x{flags:x}"),
                            param: "argc".to_owned(),
                            value: args.len() as i32,
                            expected: ">= 4".to_owned(),
                            source: format!("{loc_prefix}[{ci}] args={args:?}"),
                        });
                    } else if is_literal_wolf_operand(args[3])
                        && !is_wolf_core_handled_124_selector(0x4000, args[3])
                    {
                        audit
                            .silent_fallbacks
                            .entry(format!("124:0x4000_unknown_sel={}", args[3]))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                }
                _ => {
                    audit
                        .silent_fallbacks
                        .entry(format!("124:unknown_category=0x{category:x}"))
                        .or_default()
                        .record(game_label, || {
                            format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                        });
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 124,
                        submode: format!("flags=0x{flags:x}"),
                        param: "category".to_owned(),
                        value: category as i32,
                        expected: "0x1000 | 0x2000 | 0x3000 | 0x4000".to_owned(),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                }
            }
        }
        140 => {
            let audit = &mut report.param_domain_audit;
            let Some(&raw_flags) = args.first() else {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 140,
                    submode: "missing_flags".to_owned(),
                    param: "argc".to_owned(),
                    value: 0,
                    expected: ">= 1".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
                return;
            };
            let flags = raw_flags as u32;
            let source = flags & 0x0F00_0000;
            let kind = (flags >> 4) & 0x0F;
            let action = flags & 0x0F;
            let submode = format!("flags=0x{flags:08x}");
            if kind > 2 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 140,
                    submode: submode.clone(),
                    param: "audio_kind".to_owned(),
                    value: kind as i32,
                    expected: "0..=2".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            if action > 3 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 140,
                    submode: submode.clone(),
                    param: "audio_action".to_owned(),
                    value: action as i32,
                    expected: "0..=3".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            if action != 3 {
                if !matches!(source, 0 | 0x0100_0000 | 0x0200_0000 | 0x0F00_0000) {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 140,
                        submode: submode.clone(),
                        param: "audio_source".to_owned(),
                        value: source as i32,
                        expected: "0 | 0x01000000 | 0x02000000 | 0x0F000000".to_owned(),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                    return;
                }
                // Matches `audio.rs:parse_140_spec`: inline-row (`0`) and stop (`0x0F00_0000`) accept `1..=9`
                // args (e.g. 1-arg inline Preload `args=[0x3201]`); var-row requires `>= 3`, file requires `>= 6`.
                let min_argc = match source {
                    0 | 0x0F00_0000 => 1,
                    0x0100_0000 => 3,
                    0x0200_0000 => 6,
                    _ => 3,
                };
                if !(min_argc..=9).contains(&args.len()) {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 140,
                        submode: submode.clone(),
                        param: "argc".to_owned(),
                        value: args.len() as i32,
                        expected: format!("{min_argc}..=9"),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                    return;
                }
                if let Some(&dur) = args.get(1)
                    && is_literal_wolf_operand(dur)
                    && !(0..=MAX_WOLF_DURATION).contains(&dur)
                {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 140,
                        submode: submode.clone(),
                        param: "duration".to_owned(),
                        value: dur,
                        expected: format!("0..={MAX_WOLF_DURATION}"),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                }
                let group_opt = match kind {
                    2 => args.get(6).copied(),
                    1 => args.get(8).copied(),
                    _ => None,
                };
                if let Some(grp) = group_opt
                    && is_literal_wolf_operand(grp)
                    && grp < -1
                {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 140,
                        submode,
                        param: "group".to_owned(),
                        value: grp,
                        expected: ">= -1".to_owned(),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                }
            }
        }
        201 => {
            if cmd.movement.is_none() {
                report
                    .param_domain_audit
                    .violations
                    .push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 201,
                        submode: "missing_movement".to_owned(),
                        param: "movement".to_owned(),
                        value: 0,
                        expected: "Some(MoveData)".to_owned(),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
            }
        }
        220 => {
            let audit = &mut report.param_domain_audit;
            if args.len() != 2 || !cmd.strings.is_empty() {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 220,
                    submode: "invalid_shape".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: "argc==2, strs==0".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            } else if !matches!(args[0], 0 | 1) {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 220,
                    submode: format!("mode={}", args[0]),
                    param: "save_mode".to_owned(),
                    value: args[0],
                    expected: "0 | 1".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
        }
        221 | 222 => {
            let audit = &mut report.param_domain_audit;
            // WOLF 1.x uses 3-arg `221`/`222` (omitting `args[3]` indirect flag, defaulting to `0`, #26);
            // WOLF 2.x/3.x uses 4-arg `221`/`222` with `args[3] in 0..=1`.
            let valid_len = matches!(args.len(), 3 | 4);
            let valid_indirect = args.get(3).copied().unwrap_or(0);
            if !valid_len || !matches!(valid_indirect, 0 | 1) || !cmd.strings.is_empty() {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: op,
                    submode: "invalid_shape".to_owned(),
                    param: "operands".to_owned(),
                    value: args.len() as i32,
                    expected: "argc in 3..=4, args[3] in 0..=1, strs==0".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
        }
        250 => {
            let audit = &mut report.param_domain_audit;
            if !matches!(args.len(), 4 | 5) {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 250,
                    submode: "invalid_argc".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: "4 | 5".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            let flags = args[3] as u32;
            let submode = format!("flags=0x{flags:08x}");
            if (flags & !0x7_1FFF) != 0 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 250,
                    submode: submode.clone(),
                    param: "flags".to_owned(),
                    value: args[3],
                    expected: "mask 0x7_1FFF".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            let bank = flags & 0x0F00;
            if !matches!(bank, 0x000 | 0x100 | 0x200) {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 250,
                    submode: submode.clone(),
                    param: "db_bank".to_owned(),
                    value: bank as i32,
                    expected: "0x000 | 0x100 | 0x200".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            let mode = flags & 0xF000;
            if !matches!(mode, 0x0000 | 0x1000) {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 250,
                    submode: submode.clone(),
                    param: "db_mode".to_owned(),
                    value: mode as i32,
                    expected: "0x0000 | 0x1000".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            let src_mode = flags & 0x0F;
            if src_mode > 2 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 250,
                    submode: submode.clone(),
                    param: "source_mode".to_owned(),
                    value: src_mode as i32,
                    expected: "0..=2".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            let operator = (flags >> 4) & 0x0F;
            if operator > 7 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 250,
                    submode: submode.clone(),
                    param: "operator".to_owned(),
                    value: operator as i32,
                    expected: "0..=7".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            if mode == 0x0000 && bank == 0x100 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 250,
                    submode: submode.clone(),
                    param: "write_system_db".to_owned(),
                    value: bank as i32,
                    expected: "Mutable (0x000) or User (0x200) bank on write".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
            }
            for i in 0..3 {
                if (flags & (0x10000 << i)) != 0 {
                    match cmd.strings.get(i + 1) {
                        None => {
                            report
                                .param_domain_audit
                                .violations
                                .push(ParamDomainViolation {
                                    game: game_label.to_owned(),
                                    opcode: 250,
                                    submode: submode.clone(),
                                    param: format!("name_selector_str_{}", i + 1),
                                    value: cmd.strings.len() as i32,
                                    expected: format!("> {}", i + 1),
                                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                                });
                        }
                        Some(s) if contains_wolf_var_escape(&s.text) => {
                            report
                                .wolf3x_compat_audit
                                .signals
                                .entry("op250:dynamic_name_selector_escape".to_owned())
                                .or_default()
                                .record(game_label, || {
                                    format!(
                                        "{loc_prefix}[{ci}] str[{}]={:?} flags=0x{flags:x}",
                                        i + 1,
                                        s.text
                                    )
                                });
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        251 => {
            let audit = &mut report.param_domain_audit;
            if args.len() < 4 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 251,
                    submode: "short_args".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 4".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            let bank = (args[3] as u32) & 0x0F00;
            if !matches!(bank, 0x000 | 0x100 | 0x200) {
                audit
                    .silent_fallbacks
                    .entry(format!("251:unknown_bank=0x{bank:x}"))
                    .or_default()
                    .record(game_label, || format!("{loc_prefix}[{ci}] args={args:?}"));
            }
        }
        280 => {
            let audit = &mut report.param_domain_audit;
            if let Some(&raw_flags) = args.first() {
                if is_literal_wolf_operand(raw_flags) {
                    let mode = ((raw_flags as u32) >> 8) & 0x0F;
                    if mode > 2 {
                        audit
                            .silent_fallbacks
                            .entry(format!("280:unknown_mode={mode}"))
                            .or_default()
                            .record(game_label, || {
                                format!(
                                    "{loc_prefix}[{ci}] flags=0x{:x} args={args:?}",
                                    raw_flags as u32
                                )
                            });
                    }
                }
            } else {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 280,
                    submode: "missing_flags".to_owned(),
                    param: "argc".to_owned(),
                    value: 0,
                    expected: ">= 1".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
            }
        }
        281 => {
            let audit = &mut report.param_domain_audit;
            if let Some(&raw_flags) = args.first() {
                if is_literal_wolf_operand(raw_flags) {
                    let mode = (raw_flags as u32) & 0x0F;
                    if mode > 5 {
                        audit
                            .silent_fallbacks
                            .entry(format!("281:unknown_mode={mode}"))
                            .or_default()
                            .record(game_label, || {
                                format!(
                                    "{loc_prefix}[{ci}] flags=0x{:x} args={args:?}",
                                    raw_flags as u32
                                )
                            });
                    }
                }
            } else {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 281,
                    submode: "missing_flags".to_owned(),
                    param: "argc".to_owned(),
                    value: 0,
                    expected: ">= 1".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
            }
        }
        210 | 300 => {
            let audit = &mut report.param_domain_audit;
            if args.len() < 2 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: op,
                    submode: "short_args".to_owned(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 2".to_owned(),
                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                });
                return;
            }
            let selector = args[0];
            let flags = args[1] as u32;
            if op == 300
                && let Some(raw_name) = cmd.strings.first()
                && contains_wolf_var_escape(&raw_name.text)
            {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("op300:dynamic_name_call".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] name={:?}", raw_name.text)
                    });
            }
            let audit = &mut report.param_domain_audit;
            let is_common_call =
                op == 300 || (500_000..1_000_000).contains(&selector) || args.len() > 2;
            if op == 300 || selector >= 500_000 {
                let rest = &args[2..];
                let numeric_count = (flags & 0x0F) as usize;
                let string_count = ((flags >> 4) & 0x0F) as usize;
                let literals = (flags >> 12) & 0x1F;
                let has_output = (flags & 0x0100_0000) != 0;
                // Matches `vm.rs:exec_common_call`: WOLF 2.x omits `rest` slots for literal string args
                // while WOLF 3.x pads them; accept `>= numeric_count + var_string_count + has_output`.
                let var_string_count = (0..string_count)
                    .filter(|&i| (literals & (1 << i)) == 0)
                    .count();
                let min_needed = numeric_count + var_string_count + usize::from(has_output);
                let padded = rest.len() >= numeric_count + string_count + usize::from(has_output);
                if is_common_call
                    && (numeric_count > 5 || string_count > 5 || rest.len() < min_needed)
                {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: op,
                        submode: format!("flags=0x{flags:x}"),
                        param: "common_call_args".to_owned(),
                        value: rest.len() as i32,
                        expected: format!("ints<=5, strs<=5, rest>={min_needed}"),
                        source: format!("{loc_prefix}[{ci}] args={args:?}"),
                    });
                } else if numeric_count <= 5 && string_count <= 5 && rest.len() >= min_needed {
                    if game_ctx.in_map_event {
                        for (i, &num_raw) in rest[..numeric_count].iter().enumerate() {
                            if (1_600_000..=1_699_999).contains(&num_raw) {
                                audit
                                    .map_event_cself_calls
                                    .entry(format!("{op}:num_arg:cself"))
                                    .or_default()
                                    .record(game_label, || {
                                        format!(
                                            "{loc_prefix}[{ci}] num[{i}]={num_raw} args={args:?}"
                                        )
                                    });
                            }
                        }
                        if has_output {
                            let out_idx = if padded {
                                numeric_count + string_count
                            } else {
                                numeric_count + var_string_count
                            };
                            let out_raw = rest[out_idx];
                            if (1_600_000..=1_699_999).contains(&out_raw) {
                                audit
                                    .map_event_cself_calls
                                    .entry(format!("{op}:out_arg:cself"))
                                    .or_default()
                                    .record(game_label, || {
                                        format!("{loc_prefix}[{ci}] out={out_raw} args={args:?}")
                                    });
                            }
                        }
                    }
                    let mut var_slot = 0usize;
                    for i in 0..string_count {
                        if (literals & (1 << i)) != 0 {
                            continue;
                        }
                        let str_raw = if padded {
                            rest[numeric_count + i]
                        } else {
                            let v = rest[numeric_count + var_slot];
                            var_slot += 1;
                            v
                        };
                        if game_ctx.in_map_event && (1_600_000..=1_699_999).contains(&str_raw) {
                            audit
                                .map_event_cself_calls
                                .entry(format!("{op}:str_arg:cself"))
                                .or_default()
                                .record(game_label, || {
                                    format!("{loc_prefix}[{ci}] str[{i}]={str_raw} args={args:?}")
                                });
                        }
                        match classify_wolf_string_operand(str_raw) {
                            WolfStringOperandClass::StringVar => {}
                            WolfStringOperandClass::Database(kind) => {
                                audit
                                    .string_operand_db_refs
                                    .entry(format!("{op}:str_arg:{kind}"))
                                    .or_default()
                                    .record(game_label, || {
                                        format!(
                                            "{loc_prefix}[{ci}] arg[{i}]={str_raw} args={args:?}"
                                        )
                                    });
                            }
                            WolfStringOperandClass::Invalid => {
                                audit.violations.push(ParamDomainViolation {
                                    game: game_label.to_owned(),
                                    opcode: op,
                                    submode: format!("flags=0x{flags:x},str_arg={i}"),
                                    param: "string_arg_addr".to_owned(),
                                    value: str_raw,
                                    expected: "StringVarAddress or DatabaseAddress".to_owned(),
                                    source: format!("{loc_prefix}[{ci}] args={args:?}"),
                                });
                            }
                        }
                    }
                }
            }
        }
        174 => {
            report
                .param_domain_audit
                .return_to_title_174
                .record(game_label, || format!("{loc_prefix}[{ci}] op=174"));
        }
        150 => {
            let Some(&raw_flags) = args.first() else {
                report
                    .param_domain_audit
                    .violations
                    .push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 150,
                        submode: "missing_flags".to_owned(),
                        param: "argc".to_owned(),
                        value: 0,
                        expected: ">= 2".to_owned(),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                return;
            };
            let flags = raw_flags as u32;
            let operation = flags & 0x0F;
            let range = (flags & 0x0100_0000) != 0;
            let submode = format!("op={operation},flags=0x{flags:08x}");

            if let Some(&pic_id) = args.get(1) {
                record_picture_layer_id(report, game_label, pic_id, || {
                    format!("{loc_prefix}[{ci}] op=150({operation}) id={pic_id}")
                });
            }
            if range {
                let end_arg = match operation {
                    0 | 1 => args.get(14).copied(),
                    2 => args.get(5).or_else(|| args.get(4)).copied(),
                    3 => args.get(2).copied(),
                    _ => None,
                };
                if let Some(end_id) = end_arg {
                    record_picture_layer_id(report, game_label, end_id, || {
                        format!("{loc_prefix}[{ci}] op=150({operation}) range_end={end_id}")
                    });
                }
            }

            let audit = &mut report.param_domain_audit;
            if operation == 3 {
                let min_argc = if range { 3 } else { 2 };
                if args.len() < min_argc {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 150,
                        submode,
                        param: "argc".to_owned(),
                        value: args.len() as i32,
                        expected: format!(">= {min_argc}"),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                }
                return;
            }
            if operation > 3 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode,
                    param: "operation".to_owned(),
                    value: operation as i32,
                    expected: "0..=3".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
                return;
            }
            if args.len() < 3 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode,
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 3".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
                return;
            }
            if (flags & !0x0771_ff7f) != 0 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode: submode.clone(),
                    param: "flags".to_owned(),
                    value: raw_flags,
                    expected: "mask 0x0771_ff7f".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
            }
            let dur = args[2];
            if is_literal_wolf_operand(dur) {
                record_param_domain(
                    audit,
                    game_label,
                    "150:duration",
                    dur,
                    Some((0, MAX_WOLF_DURATION)),
                    || format!("{loc_prefix}[{ci}] dur={dur} args={args:?}"),
                );
                if dur > MAX_WOLF_DURATION {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 150,
                        submode: submode.clone(),
                        param: "duration".to_owned(),
                        value: dur,
                        expected: format!("<= {MAX_WOLF_DURATION}"),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                }
            }

            if operation == 2 {
                if args.len() > 6 {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 150,
                        submode: submode.clone(),
                        param: "argc".to_owned(),
                        value: args.len() as i32,
                        expected: "3..=6".to_owned(),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                }
                if let Some(&delay) = args.get(3)
                    && is_literal_wolf_operand(delay)
                {
                    record_param_domain(
                        audit,
                        game_label,
                        "150:delay",
                        delay,
                        Some((0, MAX_WOLF_DURATION)),
                        || format!("{loc_prefix}[{ci}] del_delay={delay}"),
                    );
                    if delay > MAX_WOLF_DURATION {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 150,
                            submode,
                            param: "delay".to_owned(),
                            value: delay,
                            expected: format!("<= {MAX_WOLF_DURATION}"),
                            source: format!("{loc_prefix}[{ci}]"),
                        });
                    }
                }
                return;
            }

            // operation 0 (Create) or 1 (Move)
            let variant = (flags >> 4) & 0x0F;
            if operation == 0 && variant > 4 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode: submode.clone(),
                    param: "variant".to_owned(),
                    value: variant as i32,
                    expected: "0..=4".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
            }
            let blend = (flags >> 8) & 0x0F;
            if !matches!(blend, 0..=3 | 15) {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode: submode.clone(),
                    param: "blend".to_owned(),
                    value: blend as i32,
                    expected: "0..=3 | 15".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
            }
            let anchor = (flags >> 12) & 0x0F;
            if anchor > 8 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode: submode.clone(),
                    param: "anchor".to_owned(),
                    value: anchor as i32,
                    expected: "0..=8".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
            }
            let scale_mode = (flags >> 20) & 0x0F;
            if scale_mode > 4 {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode: submode.clone(),
                    param: "scale_mode".to_owned(),
                    value: scale_mode as i32,
                    expected: "0..=4".to_owned(),
                    source: format!("{loc_prefix}[{ci}]"),
                });
            }
            let min_argc = if range { 15 } else { 11 };
            if args.len() < min_argc {
                audit.violations.push(ParamDomainViolation {
                    game: game_label.to_owned(),
                    opcode: 150,
                    submode: submode.clone(),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: format!(">= {min_argc}"),
                    source: format!("{loc_prefix}[{ci}]"),
                });
                return;
            }
            if let Some(&delay) = args.get(13)
                && is_literal_wolf_operand(delay)
            {
                record_param_domain(
                    audit,
                    game_label,
                    "150:delay",
                    delay,
                    Some((0, MAX_WOLF_DURATION)),
                    || format!("{loc_prefix}[{ci}] delay={delay}"),
                );
                if delay > MAX_WOLF_DURATION {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 150,
                        submode: submode.clone(),
                        param: "delay".to_owned(),
                        value: delay,
                        expected: format!("<= {MAX_WOLF_DURATION}"),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                }
            }
            let opacity = args[6];
            if is_literal_wolf_operand(opacity) && opacity != -1_000_000 {
                record_param_domain(
                    audit,
                    game_label,
                    "150:opacity",
                    opacity,
                    Some((0, 255)),
                    || format!("{loc_prefix}[{ci}] opacity={opacity}"),
                );
            }
            if operation == 1
                && let Some(&pat) = args.get(5)
                && pat != 0
                && pat != -1_000_000
            {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("op150:move_pattern_div".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] pat={pat} args={args:?}")
                    });
            }
            let audit = &mut report.param_domain_audit;
            let free_deform = (flags & 0x0400_0000) != 0 && args.len() >= 25;
            if !free_deform && scale_mode <= 3 {
                let sx = args[9];
                if is_literal_wolf_operand(sx) && sx != -1_000_000 {
                    record_param_domain(
                        audit,
                        game_label,
                        "150:scale_x",
                        sx,
                        Some((-999_999, 999_999)),
                        || format!("{loc_prefix}[{ci}] scale_x={sx} (mode={scale_mode})"),
                    );
                }
                if scale_mode == 3
                    && let Some(&sy) = args.get(18)
                    && is_literal_wolf_operand(sy)
                    && sy != -1_000_000
                {
                    record_param_domain(
                        audit,
                        game_label,
                        "150:scale_y",
                        sy,
                        Some((-999_999, 999_999)),
                        || format!("{loc_prefix}[{ci}] scale_y={sy}"),
                    );
                }
            }
            if operation == 0
                && matches!(variant, 0 | 1)
                && let Some(raw_str) = cmd.strings.first()
                && raw_str.text.trim_start().starts_with('<')
                && !contains_wolf_var_escape(&raw_str.text)
            {
                // Mirrors `picture.rs::execute_picture_inner` + `world.rs::build_xy_image_rgba`:
                // strip `<CUT/X..-../Y..-..>`, then `<SCREENSHOT>`, `<MAP_SCREENSHOT>` (pre-UI
                // `TextureRef::MapCapture`), `<XY_IMAGE/...>` and `<XYN_IMAGE/...>` are all supported.
                let text = raw_str.text.trim();
                let cut_rest = strip_150_cut_prefix(text);
                let effective = cut_rest.unwrap_or(text).trim();
                if cut_rest.is_some() {
                    audit
                        .picture_tags_150
                        .entry("file:<CUT/X..-../Y..-..>".to_owned())
                        .or_default()
                        .record(game_label, || format!("{loc_prefix}[{ci}] text={text:?}"));
                } else if text
                    .get(..6)
                    .is_some_and(|h| h.eq_ignore_ascii_case("<CUT/X"))
                {
                    audit
                        .silent_fallbacks
                        .entry("150[file]:malformed_cut_prefix".to_owned())
                        .or_default()
                        .record(game_label, || {
                            format!("{loc_prefix}[{ci}] text={text:?} args={args:?}")
                        });
                }
                if effective.starts_with('<') {
                    let is_xy_img = effective.starts_with("<XY_IMAGE/") && effective.contains('>');
                    let is_xyn_img =
                        effective.starts_with("<XYN_IMAGE/") && effective.contains('>');
                    let first_tag = extract_angle_tags(effective)
                        .into_iter()
                        .next()
                        .unwrap_or_default();
                    let tag_bucket = if is_xy_img {
                        "file:<XY_IMAGE/...>".to_owned()
                    } else if is_xyn_img {
                        "file:<XYN_IMAGE/...>".to_owned()
                    } else {
                        format!("file:{first_tag}")
                    };
                    audit
                        .picture_tags_150
                        .entry(tag_bucket)
                        .or_default()
                        .record(game_label, || format!("{loc_prefix}[{ci}] text={text:?}"));
                    let supported = effective == "<SCREENSHOT>"
                        || effective == "<MAP_SCREENSHOT>"
                        || is_xy_img
                        || is_xyn_img;
                    if !supported {
                        audit
                            .silent_fallbacks
                            .entry(format!("150[file]:unhandled_tag={first_tag}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] text={text:?} args={args:?}")
                            });
                    }
                }
            }
            if operation == 0
                && matches!(variant, 3 | 4)
                && let Some(raw_str) = cmd.strings.first()
            {
                let trimmed = raw_str.text.trim();
                if trimmed.starts_with('<') {
                    if contains_wolf_var_escape(trimmed) {
                        audit
                            .generated_window_tags_150
                            .entry("<dynamic_var_escape>".to_owned())
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] tag={trimmed:?} args={args:?}")
                            });
                    } else {
                        let upper = trimmed.to_ascii_uppercase();
                        audit
                            .generated_window_tags_150
                            .entry(upper)
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] tag={trimmed:?} args={args:?}")
                            });
                        if !is_supported_generated_window_tag(trimmed) {
                            audit.violations.push(ParamDomainViolation {
                                game: game_label.to_owned(),
                                opcode: 150,
                                submode: submode.clone(),
                                param: "generated_window_tag".to_owned(),
                                value: variant as i32,
                                expected: "supported <GRADX/Y-ddd-ddd> or ShapeKind (<SQUARE|CIRCLE|TRI-*>[FRAME|<FRAME>]|<LINE>)".to_owned(),
                                source: format!("{loc_prefix}[{ci}] tag={trimmed:?}"),
                            });
                        }
                        // `parse_generated_window_spec` silently falls back to a plain `<SQUARE>`
                        // for an unknown leading tag and ignores unknown trailing tags.
                        for tag in extract_angle_tags(trimmed) {
                            if !is_known_generated_window_tag(&tag) {
                                audit
                                    .silent_fallbacks
                                    .entry(format!("150[generated]:unhandled_tag={tag}"))
                                    .or_default()
                                    .record(game_label, || {
                                        format!("{loc_prefix}[{ci}] variant={variant} tag={trimmed:?} args={args:?}")
                                    });
                            }
                        }
                    }
                }
            }
            if operation == 0 && !free_deform {
                let rotation = args[10];
                if rotation != 0 && rotation != -1_000_000 {
                    let suppressed_kind = match variant {
                        3 | 4 => Some("window"),
                        2 if game_ctx.is_pre230 => Some("string_pre230"),
                        _ => None,
                    };
                    if let Some(kind) = suppressed_kind {
                        audit
                            .suppressed_pic_rotation_150
                            .entry(kind.to_owned())
                            .or_default()
                            .record(game_label, || {
                                format!(
                                    "{loc_prefix}[{ci}] variant={variant} rot={rotation} args={args:?}"
                                )
                            });
                    }
                }
            }
            if operation == 0 && matches!(variant, 0 | 1) {
                for (name, val) in [("150:div_x", args[3]), ("150:div_y", args[4])] {
                    if is_literal_wolf_operand(val) && val != -1_000_000 {
                        record_param_domain(audit, game_label, name, val, Some((1, 4096)), || {
                            format!("{loc_prefix}[{ci}] {name}={val}")
                        });
                    }
                }
            }
        }
        290 => {
            let Some(&raw_flags) = args.first() else {
                report
                    .param_domain_audit
                    .violations
                    .push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 290,
                        submode: "missing_flags".to_owned(),
                        param: "argc".to_owned(),
                        value: 0,
                        expected: ">= 1".to_owned(),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                return;
            };
            let flags = raw_flags as u32;
            let target = flags & 0x0F;
            let submode = format!("target={target},flags=0x{flags:x}");

            if target == 0 {
                if let Some(&first_id) = args.get(2) {
                    record_picture_layer_id(report, game_label, first_id, || {
                        format!("{loc_prefix}[{ci}] op=290(0x{flags:x}) first={first_id}")
                    });
                }
                if let Some(&last_id) = args.get(3) {
                    record_picture_layer_id(report, game_label, last_id, || {
                        format!("{loc_prefix}[{ci}] op=290(0x{flags:x}) last={last_id}")
                    });
                }
            }

            let audit = &mut report.param_domain_audit;
            match target {
                0 => {
                    let known_pic_eff = (raw_flags & 0x0F) == 0 && (0..=0x1c0).contains(&raw_flags);
                    let text_nonempty = cmd.strings.first().is_some_and(|s| !s.text.is_empty());
                    if !known_pic_eff || !(7..=8).contains(&args.len()) || text_nonempty {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 290,
                            submode: submode.clone(),
                            param: "picture_effect_form".to_owned(),
                            value: raw_flags,
                            expected: "flags in 0x00..=0x1c0 step 0x10, argc 7..=8, empty text"
                                .to_owned(),
                            source: format!(
                                "{loc_prefix}[{ci}] argc={} strs={}",
                                args.len(),
                                cmd.strings.len()
                            ),
                        });
                        return;
                    }
                    if !is_wolf_core_handled_290_pic_flags(flags) {
                        audit
                            .silent_fallbacks
                            .entry(format!("290[pic]:unhandled_flags=0x{flags:x}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                    if is_literal_wolf_operand(args[1]) {
                        record_param_domain(
                            audit,
                            game_label,
                            "290[pic]:duration",
                            args[1],
                            Some((0, MAX_WOLF_DURATION)),
                            || format!("{loc_prefix}[{ci}] flags=0x{flags:x} dur={}", args[1]),
                        );
                        if args[1] > MAX_WOLF_DURATION {
                            audit.violations.push(ParamDomainViolation {
                                game: game_label.to_owned(),
                                opcode: 290,
                                submode: submode.clone(),
                                param: "duration".to_owned(),
                                value: args[1],
                                expected: format!("<= {MAX_WOLF_DURATION}"),
                                source: format!("{loc_prefix}[{ci}]"),
                            });
                        }
                    }
                    if let Some(&delay) = args.get(7)
                        && is_literal_wolf_operand(delay)
                    {
                        record_param_domain(
                            audit,
                            game_label,
                            "290[pic]:delay",
                            delay,
                            Some((0, MAX_WOLF_DURATION)),
                            || format!("{loc_prefix}[{ci}] flags=0x{flags:x} delay={delay}"),
                        );
                        if delay > MAX_WOLF_DURATION {
                            audit.violations.push(ParamDomainViolation {
                                game: game_label.to_owned(),
                                opcode: 290,
                                submode: submode.clone(),
                                param: "delay".to_owned(),
                                value: delay,
                                expected: format!("<= {MAX_WOLF_DURATION}"),
                                source: format!("{loc_prefix}[{ci}]"),
                            });
                        }
                    }
                    match raw_flags {
                        0xc0 => {
                            for (name, val) in [
                                ("290[0xc0]:scale_x", args[4]),
                                ("290[0xc0]:scale_y", args[5]),
                            ] {
                                if is_literal_wolf_operand(val) {
                                    record_param_domain(
                                        audit,
                                        game_label,
                                        name,
                                        val,
                                        Some((-999_999, 999_999)),
                                        || format!("{loc_prefix}[{ci}] {name}={val} args={args:?}"),
                                    );
                                }
                            }
                        }
                        0x70 => {
                            for (name, val) in [
                                ("290[0x70]:amount_x", args[4]),
                                ("290[0x70]:amount_y", args[5]),
                            ] {
                                if is_literal_wolf_operand(val) {
                                    record_param_domain(
                                        audit,
                                        game_label,
                                        name,
                                        val,
                                        Some((-999_999, 999_999)),
                                        || format!("{loc_prefix}[{ci}] {name}={val}"),
                                    );
                                }
                            }
                            if is_literal_wolf_operand(args[6]) {
                                record_param_domain(
                                    audit,
                                    game_label,
                                    "290[0x70]:pause",
                                    args[6],
                                    Some((0, MAX_WOLF_DURATION)),
                                    || format!("{loc_prefix}[{ci}] pause={}", args[6]),
                                );
                                if args[6] > MAX_WOLF_DURATION {
                                    audit.violations.push(ParamDomainViolation {
                                        game: game_label.to_owned(),
                                        opcode: 290,
                                        submode,
                                        param: "pause".to_owned(),
                                        value: args[6],
                                        expected: format!("<= {MAX_WOLF_DURATION}"),
                                        source: format!("{loc_prefix}[{ci}]"),
                                    });
                                }
                            }
                        }
                        0x20 | 0x30 => {
                            let tag = if raw_flags == 0x20 { "0x20" } else { "0x30" };
                            for (axis, val) in [("dx", args[4]), ("dy", args[5])] {
                                if is_literal_wolf_operand(val) {
                                    let key = format!("290[{tag}]:{axis}");
                                    record_param_domain(
                                        audit,
                                        game_label,
                                        &key,
                                        val,
                                        Some((-32_768, 32_768)),
                                        || format!("{loc_prefix}[{ci}] {key}={val}"),
                                    );
                                }
                            }
                        }
                        0x40 => {
                            if is_literal_wolf_operand(args[6]) {
                                record_param_domain(
                                    audit,
                                    game_label,
                                    "290[0x40]:zoom_pct",
                                    args[6],
                                    Some((0, 10_000)),
                                    || format!("{loc_prefix}[{ci}] pic_zoom_pct={}", args[6]),
                                );
                            }
                        }
                        0x170 => {
                            if is_literal_wolf_operand(args[4]) {
                                record_param_domain(
                                    audit,
                                    game_label,
                                    "290[0x170]:blur_radius",
                                    args[4],
                                    Some((0, 16)),
                                    || format!("{loc_prefix}[{ci}] blur={}", args[4]),
                                );
                            }
                        }
                        0x150 | 0x160 => {
                            for (ch, val) in [("h", args[4]), ("s", args[5]), ("b", args[6])] {
                                if is_literal_wolf_operand(val) {
                                    let key = format!("290[hsb]:{ch}");
                                    record_param_domain(
                                        audit,
                                        game_label,
                                        &key,
                                        val,
                                        Some((-200, 360)),
                                        || {
                                            format!(
                                                "{loc_prefix}[{ci}] flags=0x{flags:x} {ch}={val}"
                                            )
                                        },
                                    );
                                }
                            }
                        }
                        0x00 | 0x10 | 0x50 | 0x60 | 0x110 | 0x1a0 => {
                            for &val in &args[4..=6] {
                                if is_literal_wolf_operand(val) {
                                    record_param_domain(
                                        audit,
                                        game_label,
                                        "290[color]:channel",
                                        val,
                                        Some((-200, 200)),
                                        || {
                                            format!(
                                                "{loc_prefix}[{ci}] flags=0x{flags:x} rgb={:?}",
                                                &args[4..=6]
                                            )
                                        },
                                    );
                                }
                            }
                        }
                        0xe0 if is_literal_wolf_operand(args[4]) => {
                            record_param_domain(
                                audit,
                                game_label,
                                "290[0xe0]:opacity",
                                args[4],
                                Some((-255, 255)),
                                || format!("{loc_prefix}[{ci}] opacity_delta={}", args[4]),
                            );
                        }
                        0x1c0 if is_literal_wolf_operand(args[4]) => {
                            record_param_domain(
                                audit,
                                game_label,
                                "290[0x1c0]:draw_priority",
                                args[4],
                                Some((-100, 100)),
                                || format!("{loc_prefix}[{ci}] draw_priority={}", args[4]),
                            );
                        }
                        _ => {}
                    }
                }
                1 => {
                    let submode_id = (flags >> 4) & 0xFFF;
                    if !is_wolf_core_handled_290_chara_submode(submode_id) {
                        audit
                            .silent_fallbacks
                            .entry(format!("290[chara]:unhandled_flags=0x{flags:x}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                    if let Some(&dur) = args.get(1)
                        && is_literal_wolf_operand(dur)
                    {
                        record_param_domain(
                            audit,
                            game_label,
                            "290[chara]:duration",
                            dur,
                            Some((0, MAX_WOLF_DURATION)),
                            || format!("{loc_prefix}[{ci}] flags=0x{flags:x} dur={dur}"),
                        );
                    }
                }
                2 => {
                    if !is_wolf_core_handled_290_map_flags(flags) {
                        audit
                            .silent_fallbacks
                            .entry(format!("290[map]:unhandled_flags=0x{flags:x}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                    if !(7..=8).contains(&args.len()) {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 290,
                            submode,
                            param: "argc".to_owned(),
                            value: args.len() as i32,
                            expected: "7..=8".to_owned(),
                            source: format!("{loc_prefix}[{ci}]"),
                        });
                        return;
                    }
                    if is_literal_wolf_operand(args[1]) {
                        record_param_domain(
                            audit,
                            game_label,
                            "290[map]:duration",
                            args[1],
                            Some((0, MAX_WOLF_DURATION)),
                            || format!("{loc_prefix}[{ci}] flags=0x{flags:x} dur={}", args[1]),
                        );
                        if args[1] > MAX_WOLF_DURATION {
                            audit.violations.push(ParamDomainViolation {
                                game: game_label.to_owned(),
                                opcode: 290,
                                submode: submode.clone(),
                                param: "duration".to_owned(),
                                value: args[1],
                                expected: format!("<= {MAX_WOLF_DURATION}"),
                                source: format!("{loc_prefix}[{ci}]"),
                            });
                        }
                    }
                    if raw_flags == 0x02 && is_literal_wolf_operand(args[6]) {
                        record_param_domain(
                            audit,
                            game_label,
                            "290[0x02]:map_zoom_pct",
                            args[6],
                            Some((0, 10_000)),
                            || format!("{loc_prefix}[{ci}] map_zoom_pct={} args={args:?}", args[6]),
                        );
                        if (1..100).contains(&args[6]) {
                            audit.map_zoom_out_290.record(game_label, || {
                                format!("{loc_prefix}[{ci}] map_zoom_pct={} args={args:?}", args[6])
                            });
                        }
                    } else if raw_flags == 0x122 && is_literal_wolf_operand(args[4]) {
                        record_param_domain(
                            audit,
                            game_label,
                            "290[0x122]:screen_blur",
                            args[4],
                            Some((0, 16)),
                            || format!("{loc_prefix}[{ci}] screen_blur={}", args[4]),
                        );
                    }
                }
                3 => {
                    let mode = (flags >> 4) & 0xFF;
                    if mode > 15 {
                        audit.violations.push(ParamDomainViolation {
                            game: game_label.to_owned(),
                            opcode: 290,
                            submode,
                            param: "screen_mask_mode".to_owned(),
                            value: mode as i32,
                            expected: "0..=15".to_owned(),
                            source: format!("{loc_prefix}[{ci}]"),
                        });
                    } else if !is_wolf_core_handled_290_mask_mode(mode) {
                        audit
                            .silent_fallbacks
                            .entry(format!("290[mask]:unhandled_mode={mode}"))
                            .or_default()
                            .record(game_label, || {
                                format!("{loc_prefix}[{ci}] flags=0x{flags:x} args={args:?}")
                            });
                    }
                }
                _ => {
                    audit.violations.push(ParamDomainViolation {
                        game: game_label.to_owned(),
                        opcode: 290,
                        submode,
                        param: "target".to_owned(),
                        value: target as i32,
                        expected: "0..=3".to_owned(),
                        source: format!("{loc_prefix}[{ci}]"),
                    });
                }
            }
        }
        _ => {}
    }
}

/// Classifies a static WOLF `i32` operand into its address-domain bucket (Wave 13 Surface 2).
pub fn classify_wolf_operand_domain(encoded: i32) -> &'static str {
    match encoded {
        i32::MIN..=999_999 => "literal",
        1_000_000..=1_099_999 => "self_var",
        1_100_000..=1_199_999 => "map_event_self",
        1_600_000..=1_699_999 => {
            if (5..=9).contains(&(encoded % 100)) {
                "cself_str"
            } else {
                "cself_num"
            }
        }
        15_000_000..=15_999_999 => {
            if (5..=9).contains(&(encoded % 100)) {
                "cself_other_str"
            } else {
                "cself_other_num"
            }
        }
        2_000_000..=2_099_999 => "normal_var",
        2_100_000..=2_999_999 => "extra_var",
        3_000_000..=3_999_999 => "str_var",
        8_000_000..=8_099_999 => "random",
        9_000_000..=9_099_999 => "sys_var",
        9_100_000..=9_199_999 => {
            if encoded % 10 == 9 {
                "actor_prop_str"
            } else {
                "actor_prop_num"
            }
        }
        9_200_000..=9_899_999 => "high_sys_other",
        9_900_000..=9_999_999 => "sys_str",
        16_000_000..=16_999_999 => "high_16m",
        1_000_000_000..=1_099_999_999 => "db_user",
        1_100_000_000..=1_199_999_999 => "db_change",
        1_300_000_000..=1_399_999_999 => "db_sys",
        _ => "other_high",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedOperandDomain {
    NumericDst,
    NumericRead,
    StringOrDbRead,
    StringOrNumOrDbDst,
    SaveSlotOrPath,
    AnyVarOrLiteral,
}

#[allow(clippy::too_many_arguments)]
fn record_operand_domain(
    audit: &mut OperandDomainAudit,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    op: u32,
    slot: &str,
    encoded: i32,
    expected: ExpectedOperandDomain,
    game_ctx: GameAuditContext,
) {
    let ctx_tag = if game_ctx.in_map_event { "map" } else { "ce" };
    let domain = classify_wolf_operand_domain(encoded);
    audit
        .matrix
        .entry(format!("{op}:{slot}:{ctx_tag}:{domain}"))
        .or_default()
        .record(game_label, || {
            format!("{loc_prefix}[{ci}] {slot}={encoded}")
        });

    if matches!(domain, "high_16m" | "high_sys_other" | "other_high") {
        audit
            .high_address_operands
            .entry(format!("{domain}:{op}:{slot}:{encoded}"))
            .or_default()
            .record(game_label, || {
                format!("{loc_prefix}[{ci}] op={op} {slot}={encoded}")
            });
    }

    let is_cself = matches!(domain, "cself_num" | "cself_str");
    let anomaly_reason: Option<&'static str> = if game_ctx.in_map_event && is_cself {
        match expected {
            ExpectedOperandDomain::NumericDst | ExpectedOperandDomain::StringOrNumOrDbDst => {
                Some("map_event_cself_write")
            }
            _ => Some("map_event_cself_read"),
        }
    } else {
        match expected {
            ExpectedOperandDomain::NumericDst => match domain {
                "normal_var" | "extra_var" | "self_var" | "map_event_self" | "cself_num"
                | "cself_other_num" | "sys_var" | "actor_prop_num" | "db_change" | "db_user" => {
                    None
                }
                "db_sys" => Some("write_readonly_sys_db"),
                "str_var" | "sys_str" | "cself_str" | "cself_other_str" | "actor_prop_str" => {
                    Some("str_in_numeric_dst")
                }
                _ => Some("non_numeric_dst"),
            },
            ExpectedOperandDomain::NumericRead => match domain {
                // `wolf-core::arithmetic::decode_address` + `world.read_number` natively converts
                // string variables via `atoi` (`parse_native_integer`), so string vars are valid reads.
                "literal" | "normal_var" | "extra_var" | "self_var" | "map_event_self"
                | "cself_num" | "cself_other_num" | "sys_var" | "actor_prop_num" | "random"
                | "db_user" | "db_change" | "db_sys" | "str_var" | "sys_str" | "cself_str"
                | "cself_other_str" | "actor_prop_str" => None,
                _ => Some("unexpected_numeric_read"),
            },
            ExpectedOperandDomain::StringOrDbRead => match domain {
                "str_var" | "sys_str" | "cself_str" | "cself_other_str" | "actor_prop_str"
                | "db_user" | "db_change" | "db_sys" => None,
                _ => Some("non_string_in_string_read"),
            },
            ExpectedOperandDomain::StringOrNumOrDbDst => match domain {
                "str_var" | "sys_str" | "cself_str" | "cself_other_str" | "actor_prop_str"
                | "normal_var" | "extra_var" | "self_var" | "map_event_self" | "cself_num"
                | "cself_other_num" | "sys_var" | "actor_prop_num" | "db_change" | "db_user" => {
                    None
                }
                "db_sys" => Some("write_readonly_sys_db"),
                _ => Some("non_writable_dst"),
            },
            ExpectedOperandDomain::SaveSlotOrPath => match domain {
                "random" | "high_sys_other" | "high_16m" | "other_high" => {
                    Some("unexpected_save_target_domain")
                }
                _ => None,
            },
            ExpectedOperandDomain::AnyVarOrLiteral => match domain {
                "high_sys_other" | "high_16m" | "other_high" => Some("unexpected_operand_domain"),
                _ => None,
            },
        }
    };

    if let Some(reason) = anomaly_reason {
        audit
            .anomalies
            .entry(format!("{op}:{slot}:{ctx_tag}:{domain}:{reason}"))
            .or_default()
            .record(game_label, || {
                format!("{loc_prefix}[{ci}] {slot}={encoded}")
            });
    }
}

#[allow(clippy::too_many_lines)]
fn audit_command_operand_domains(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let op = cmd.opcode;
    let args = &cmd.args;
    let audit = &mut report.operand_domain_audit;

    match op {
        111 if !args.is_empty() => {
            let count = (args[0] & 0x0F) as usize;
            for i in 0..count {
                if let Some(&lhs) = args.get(1 + i * 3) {
                    record_operand_domain(
                        audit,
                        game_label,
                        loc_prefix,
                        ci,
                        111,
                        "lhs",
                        lhs,
                        ExpectedOperandDomain::NumericRead,
                        game_ctx,
                    );
                }
                if let Some(&rhs) = args.get(1 + i * 3 + 1) {
                    let cop = args.get(1 + i * 3 + 2).copied().unwrap_or(0);
                    if (cop & 0x10) == 0 {
                        record_operand_domain(
                            audit,
                            game_label,
                            loc_prefix,
                            ci,
                            111,
                            "rhs",
                            rhs,
                            ExpectedOperandDomain::NumericRead,
                            game_ctx,
                        );
                    }
                }
            }
        }
        112 if !args.is_empty() => {
            let count = (args[0] & 0x0F) as usize;
            for i in 0..count {
                let Some(&packed_raw) = args.get(1 + i) else {
                    continue;
                };
                let packed = packed_raw as u32;
                let rhs_mode = (packed >> 24) & 0x0F;
                let lhs_addr = (packed & 0x00FF_FFFF) as i32;
                record_operand_domain(
                    audit,
                    game_label,
                    loc_prefix,
                    ci,
                    112,
                    "lhs",
                    lhs_addr,
                    ExpectedOperandDomain::StringOrDbRead,
                    game_ctx,
                );
                if rhs_mode == 1
                    && let Some(&rhs_addr) = args.get(1 + count + i)
                {
                    record_operand_domain(
                        audit,
                        game_label,
                        loc_prefix,
                        ci,
                        112,
                        "rhs",
                        rhs_addr,
                        ExpectedOperandDomain::StringOrDbRead,
                        game_ctx,
                    );
                }
            }
        }
        121 if args.len() >= 4 => {
            let flags = args[3] as u32;
            let dst_exp = if (flags & 0x10) != 0 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::NumericDst
            };
            record_operand_domain(
                audit, game_label, loc_prefix, ci, 121, "dst", args[0], dst_exp, game_ctx,
            );
            if (flags & 0x04) == 0 {
                record_operand_domain(
                    audit,
                    game_label,
                    loc_prefix,
                    ci,
                    121,
                    "rhs1",
                    args[1],
                    ExpectedOperandDomain::NumericRead,
                    game_ctx,
                );
            }
            if (flags & 0x08) == 0 {
                record_operand_domain(
                    audit,
                    game_label,
                    loc_prefix,
                    ci,
                    121,
                    "rhs2",
                    args[2],
                    ExpectedOperandDomain::NumericRead,
                    game_ctx,
                );
            }
            if args.len() == 7 {
                for (ai, &v) in args.iter().enumerate().skip(4) {
                    let slot = match ai {
                        4 => "db_type",
                        5 => "db_row",
                        _ => "db_field",
                    };
                    record_operand_domain(
                        audit,
                        game_label,
                        loc_prefix,
                        ci,
                        121,
                        slot,
                        v,
                        ExpectedOperandDomain::NumericRead,
                        game_ctx,
                    );
                }
            }
        }
        122 if args.len() >= 2 => {
            let flags = args[1] as u32;
            let subop = flags & 0x0F00;
            let src_mode = flags & 0x0F;
            let dst_exp = if (flags & 0x10) != 0 {
                ExpectedOperandDomain::NumericRead
            } else if subop == 0x600 && src_mode != 3 {
                ExpectedOperandDomain::AnyVarOrLiteral
            } else {
                ExpectedOperandDomain::StringOrNumOrDbDst
            };
            record_operand_domain(
                audit, game_label, loc_prefix, ci, 122, "dst", args[0], dst_exp, game_ctx,
            );
            if src_mode != 0
                && src_mode != 3
                && let Some(&src_val) = args.get(2)
            {
                let src_exp = if src_mode == 2 {
                    ExpectedOperandDomain::NumericRead
                } else {
                    ExpectedOperandDomain::AnyVarOrLiteral
                };
                record_operand_domain(
                    audit, game_label, loc_prefix, ci, 122, "src", src_val, src_exp, game_ctx,
                );
            }
        }
        123 if args.len() >= 2 => {
            record_operand_domain(
                audit,
                game_label,
                loc_prefix,
                ci,
                123,
                "dst",
                args[0],
                ExpectedOperandDomain::NumericDst,
                game_ctx,
            );
            if ((args[1] as u32) & 0x1000) != 0
                && let Some(&kf) = args.get(2)
            {
                record_operand_domain(
                    audit,
                    game_label,
                    loc_prefix,
                    ci,
                    123,
                    "key_filter",
                    kf,
                    ExpectedOperandDomain::NumericRead,
                    game_ctx,
                );
            }
        }
        124 if args.len() >= 3 => {
            let flags = args[1] as u32;
            let dst_exp = if (flags & 0x10) != 0 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::NumericDst
            };
            record_operand_domain(
                audit, game_label, loc_prefix, ci, 124, "dst", args[0], dst_exp, game_ctx,
            );
            record_operand_domain(
                audit,
                game_label,
                loc_prefix,
                ci,
                124,
                "arg2",
                args[2],
                ExpectedOperandDomain::NumericRead,
                game_ctx,
            );
            if let Some(&a3) = args.get(3) {
                record_operand_domain(
                    audit,
                    game_label,
                    loc_prefix,
                    ci,
                    124,
                    "arg3",
                    a3,
                    ExpectedOperandDomain::NumericRead,
                    game_ctx,
                );
            }
        }
        210 | 300 if args.len() >= 2 => {
            let selector = args[0];
            let flags = args[1] as u32;
            if op == 300 || (500_000..1_000_000).contains(&selector) || args.len() > 2 {
                let rest = &args[2..];
                let numeric_count = (flags & 0x0F) as usize;
                let string_count = ((flags >> 4) & 0x0F) as usize;
                let literals = (flags >> 12) & 0x1F;
                let has_output = (flags & 0x0100_0000) != 0;
                let var_string_count = (0..string_count)
                    .filter(|&i| (literals & (1 << i)) == 0)
                    .count();
                let min_needed = numeric_count + var_string_count + usize::from(has_output);
                let padded = rest.len() >= numeric_count + string_count + usize::from(has_output);
                if numeric_count <= 5 && string_count <= 5 && rest.len() >= min_needed {
                    for &v in &rest[..numeric_count] {
                        record_operand_domain(
                            audit,
                            game_label,
                            loc_prefix,
                            ci,
                            op,
                            "num_arg",
                            v,
                            ExpectedOperandDomain::NumericRead,
                            game_ctx,
                        );
                    }
                    let mut var_slot = 0usize;
                    for i in 0..string_count {
                        if (literals & (1 << i)) == 0 {
                            let str_raw = if padded {
                                rest[numeric_count + i]
                            } else {
                                let v = rest[numeric_count + var_slot];
                                var_slot += 1;
                                v
                            };
                            record_operand_domain(
                                audit,
                                game_label,
                                loc_prefix,
                                ci,
                                op,
                                "str_arg",
                                str_raw,
                                ExpectedOperandDomain::StringOrDbRead,
                                game_ctx,
                            );
                        }
                    }
                    if has_output {
                        let out_idx = if padded {
                            numeric_count + string_count
                        } else {
                            numeric_count + var_string_count
                        };
                        record_operand_domain(
                            audit,
                            game_label,
                            loc_prefix,
                            ci,
                            op,
                            "out_arg",
                            rest[out_idx],
                            ExpectedOperandDomain::StringOrNumOrDbDst,
                            game_ctx,
                        );
                    }
                }
            }
        }
        220 if args.len() == 2 => {
            record_operand_domain(
                audit,
                game_label,
                loc_prefix,
                ci,
                220,
                "slot",
                args[1],
                ExpectedOperandDomain::SaveSlotOrPath,
                game_ctx,
            );
        }
        221 if args.len() == 4 => {
            record_operand_domain(
                audit,
                game_label,
                loc_prefix,
                ci,
                221,
                "dst",
                args[0],
                ExpectedOperandDomain::StringOrNumOrDbDst,
                game_ctx,
            );
            record_operand_domain(
                audit,
                game_label,
                loc_prefix,
                ci,
                221,
                "slot",
                args[1],
                ExpectedOperandDomain::SaveSlotOrPath,
                game_ctx,
            );
            let sel_exp = if args[3] == 1 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::AnyVarOrLiteral
            };
            record_operand_domain(
                audit, game_label, loc_prefix, ci, 221, "src_sel", args[2], sel_exp, game_ctx,
            );
        }
        222 if args.len() == 4 => {
            record_operand_domain(
                audit,
                game_label,
                loc_prefix,
                ci,
                222,
                "val",
                args[0],
                ExpectedOperandDomain::AnyVarOrLiteral,
                game_ctx,
            );
            record_operand_domain(
                audit,
                game_label,
                loc_prefix,
                ci,
                222,
                "slot",
                args[1],
                ExpectedOperandDomain::SaveSlotOrPath,
                game_ctx,
            );
            let sel_exp = if args[3] == 1 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::StringOrNumOrDbDst
            };
            record_operand_domain(
                audit, game_label, loc_prefix, ci, 222, "dst_sel", args[2], sel_exp, game_ctx,
            );
        }
        250 if matches!(args.len(), 4 | 5) => {
            let flags = args[3] as u32;
            let mode = flags & 0xF000;
            let src_mode = flags & 0x0F;
            for (i, slot) in ["type_sel", "row_sel", "field_sel"].into_iter().enumerate() {
                if (flags & (0x10000 << i)) == 0 {
                    record_operand_domain(
                        audit,
                        game_label,
                        loc_prefix,
                        ci,
                        250,
                        slot,
                        args[i],
                        ExpectedOperandDomain::NumericRead,
                        game_ctx,
                    );
                }
            }
            if let Some(&slot4) = args.get(4) {
                if mode == 0x1000 {
                    let exp = if src_mode == 1 {
                        ExpectedOperandDomain::NumericRead
                    } else {
                        ExpectedOperandDomain::StringOrNumOrDbDst
                    };
                    record_operand_domain(
                        audit, game_label, loc_prefix, ci, 250, "read_dst", slot4, exp, game_ctx,
                    );
                } else if mode == 0x0000 && src_mode != 2 {
                    let exp = if src_mode == 1 {
                        ExpectedOperandDomain::NumericRead
                    } else {
                        ExpectedOperandDomain::AnyVarOrLiteral
                    };
                    record_operand_domain(
                        audit,
                        game_label,
                        loc_prefix,
                        ci,
                        250,
                        "write_src",
                        slot4,
                        exp,
                        game_ctx,
                    );
                }
            }
        }
        _ => {}
    }
}

/// Classifies a virtual save/file path against `crates/wolf-web/src/save_store.rs` heuristics (Wave 13 Surface 4).
pub fn classify_save_store_path(raw_path: &str) -> &'static str {
    let norm = raw_path.trim().replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    if matches!(
        base.as_str(),
        "system.sav" | "systemdata.sav" | "commondata.sav" | "common.sav"
    ) {
        return "system_snapshot_basename";
    }
    if matches!(
        base.as_str(),
        "game.ini"
            | "config.ini"
            | "config.dat"
            | "config.sav"
            | "config.save"
            | "system.dat"
            | "system.save"
            | "systemdata.save"
            | "commondata.save"
            | "common.save"
            | "sys.dat"
            | "sys.sav"
            | "sys.save"
            | "settings.dat"
            | "settings.sav"
            | "settings.save"
            | "options.dat"
            | "options.sav"
            | "options.save"
            | "global.sav"
            | "global.save"
            | "savedata99.sav"
            | "savedata99.save"
            | "ver.sav"
            | "ver.save"
            | "version.sav"
            | "version.save"
    ) || ((base.starts_with("option") || base.starts_with("opption"))
        && (base.ends_with(".sav") || base.ends_with(".save") || base.ends_with(".dat")))
    {
        return "settings_basename";
    }
    if base == "savedata"
        || base.ends_with(".sav")
        || base.ends_with(".save")
        || (base.starts_with("save") && base.ends_with(".dat"))
        || (base.starts_with("qsave") && base.ends_with(".dat"))
        || (base.starts_with("quick") && base.ends_with(".dat"))
        || (base.starts_with("auto") && base.ends_with(".dat"))
    {
        return "custom_sav_progress";
    }
    "non_progress_file"
}

fn is_auto_or_parallel_trigger(trigger: &str) -> bool {
    matches!(
        trigger,
        "ce_auto" | "ce_parallel_if" | "ce_parallel_always" | "map_auto" | "map_parallel"
    )
}

fn classify_save_path_or_template(raw: &str) -> &'static str {
    if contains_wolf_var_escape(raw) {
        let lower = raw.to_ascii_lowercase();
        if lower.ends_with(".sav") || lower.contains("savedata") {
            "dynamic_sav_template"
        } else {
            "dynamic_file_template"
        }
    } else {
        classify_save_store_path(raw)
    }
}

fn audit_command_save_targets(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
    local_str_literals: Option<&BTreeMap<i32, String>>,
) {
    let op = cmd.opcode;
    let args = &cmd.args;
    let trigger = game_ctx.effective_trigger();
    let audit = &mut report.save_target_audit;

    let mut record = |action: &str, target_class: &str, is_write: bool, detail: String| {
        audit
            .entries
            .entry(format!("{op}:{action}:{trigger}:{target_class}"))
            .or_default()
            .record(game_label, || detail.clone());
        if op == 222 && target_class != "system_snapshot_basename" {
            audit
                .review_flags
                .entry(format!("222:non_system_snapshot:{target_class}"))
                .or_default()
                .record(game_label, || detail.clone());
        }
        if is_write && is_auto_or_parallel_trigger(trigger) {
            audit
                .review_flags
                .entry(format!(
                    "auto_parallel_write:{op}:{action}:{trigger}:{target_class}"
                ))
                .or_default()
                .record(game_label, || detail);
        }
    };

    match op {
        220 if args.len() == 2 && matches!(args[0], 0 | 1) => {
            let is_save = args[0] == 0;
            let action = if is_save { "save" } else { "load" };
            let slot_arg = args[1];
            let (target_class, resolved_note) =
                classify_220_222_slot_arg(slot_arg, local_str_literals);
            record(
                action,
                target_class,
                is_save,
                format!("{loc_prefix}[{ci}] op=220({action}) slot={slot_arg}{resolved_note}"),
            );
        }
        222 if args.len() == 4 => {
            let slot_arg = args[1];
            let (target_class, resolved_note) =
                classify_220_222_slot_arg(slot_arg, local_str_literals);
            record(
                "patch",
                target_class,
                true,
                format!(
                    "{loc_prefix}[{ci}] op=222 slot={slot_arg}{resolved_note} dst_sel={}",
                    args[2]
                ),
            );
        }
        122 if args.len() >= 2 => {
            let flags = args[1] as u32;
            let subop = flags & 0x0F00;
            let src_mode = flags & 0x0F;
            if subop == 0x600 && src_mode != 3 {
                let (target_class, note) = if src_mode == 0
                    && let Some(raw_p) = cmd.strings.first()
                {
                    (
                        classify_save_path_or_template(&raw_p.text),
                        format!(" path={:?}", raw_p.text),
                    )
                } else if src_mode == 1
                    && let Some(&src_var) = args.get(2)
                    && let Some(lit) = local_str_literals.and_then(|m| m.get(&src_var))
                {
                    (
                        classify_save_path_or_template(lit),
                        format!(" var={src_var}=>{lit:?}"),
                    )
                } else {
                    ("dynamic_var_path", format!(" args={args:?}"))
                };
                record(
                    "write",
                    target_class,
                    true,
                    format!("{loc_prefix}[{ci}] op=122(0x600){note}"),
                );
            }
        }
        251 if args.len() >= 4 && ((args[3] as u32) & 0x1000) != 0 => {
            let raw_p = cmd.strings.first().map(|s| s.text.as_str()).unwrap_or("");
            let target_class = classify_save_path_or_template(raw_p);
            record(
                "export",
                target_class,
                true,
                format!("{loc_prefix}[{ci}] op=251(export) path={raw_p:?}"),
            );
        }
        _ => {}
    }
}

fn classify_220_222_slot_arg(
    slot_arg: i32,
    local_str_literals: Option<&BTreeMap<i32, String>>,
) -> (&'static str, String) {
    if is_literal_wolf_operand(slot_arg) {
        let cls = if slot_arg < 0 {
            "negative_slot"
        } else if slot_arg == 0 {
            "slot_0_savedata"
        } else if slot_arg == 99 {
            // `SaveData99.sav` is explicitly classified as `settings_basename` in `save_store.rs`.
            "settings_slot_99"
        } else if slot_arg >= 100 {
            "high_slot_non_settings"
        } else {
            "numbered_slot"
        };
        return (cls, String::new());
    }
    if let Some(lit) = local_str_literals.and_then(|m| m.get(&slot_arg)) {
        return (classify_save_path_or_template(lit), format!("=>{lit:?}"));
    }
    match classify_wolf_string_operand(slot_arg) {
        WolfStringOperandClass::StringVar => ("dynamic_str_var", String::new()),
        WolfStringOperandClass::Database(_) => ("dynamic_db_cell", String::new()),
        WolfStringOperandClass::Invalid => ("dynamic_num_var", String::new()),
    }
}

/// Returns `true` when `text` looks like a raw Windows asset/file path (`Dir\File.ext`)
/// or a partial directory-path fragment (`\itemSet\...`, `\Chapter00\`) rather than WOLF rich text.
fn looks_like_windows_file_path(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.contains('\\') || trimmed.contains('\n') {
        return false;
    }
    if trimmed.contains('[') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const PATH_EXTS: &[&str] = &[
        ".png", ".jpg", ".jpeg", ".bmp", ".gif", ".webp", ".ogg", ".wav", ".mp3", ".mid", ".midi",
        ".m4a", ".txt", ".csv", ".dat", ".sav", ".ini", ".mps", ".wolf", ".ttf", ".otf", ".ttc",
        ".json", ".xml",
    ];
    if PATH_EXTS.iter().any(|ext| lower.ends_with(ext)) {
        return true;
    }
    // Partial Windows subdirectory path fragment like `\itemSet\アイテム` or `\Chapter00\`
    if let Some(rest) = trimmed.strip_prefix('\\') {
        if rest.contains('\\') || rest.contains('/') {
            return true;
        }
        // Leading backslash followed directly by a non-ASCII character (Japanese subdir/file prefix)
        if rest.chars().next().is_some_and(|c| !c.is_ascii()) {
            return true;
        }
    }
    false
}

fn is_layout_sensitive_rich_text_token(tok: &str) -> bool {
    matches!(
        tok,
        "\\ax[]"
            | "\\ay[]"
            | "\\mx[]"
            | "\\my[]"
            | "\\f+[]"
            | "\\f[]"
            | "\\font[]"
            | "\\space[]"
            | "\\isize[]"
            | "\\iS[]"
    )
}

/// Exact WOLF rich-text & variable-expansion tokenizer mirroring `rich_text.rs` and `world.rs` (Wave 13 Surface 3).
/// Invokes `on_token(status, token, snippet)` where `status` is one of:
/// `"rendered"`, `"expanded"`, `"noop_parsed"`, `"unrecognized_skipped"`.
fn tokenize_wolf_rich_text(text: &str, mut on_token: impl FnMut(&'static str, String, String)) {
    const BRACKET_TOKENS: &[(&str, &str, &str, bool)] = &[
        // Rendered (`wolf-core::rich_text`) — longest prefix first
        ("\\imgS[", "rendered", "\\imgS[]", true),
        ("\\img[", "rendered", "\\img[]", true),
        ("\\isize[", "rendered", "\\isize[]", false),
        ("\\space[", "rendered", "\\space[]", false),
        ("\\font[", "rendered", "\\font[]", false),
        ("\\mx[", "rendered", "\\mx[]", false),
        ("\\my[", "rendered", "\\my[]", false),
        ("\\ax[", "rendered", "\\ax[]", false),
        ("\\ay[", "rendered", "\\ay[]", false),
        ("\\cE[", "rendered", "\\cE[]", false),
        ("\\cS[", "rendered", "\\cS[]", false),
        ("\\cR[", "rendered", "\\cR[]", false),
        ("\\wE[", "rendered", "\\wE[]", false),
        ("\\iS[", "rendered", "\\iS[]", false),
        ("\\f+[", "rendered", "\\f+[]", false),
        ("\\-[", "rendered", "\\-[]", false),
        ("\\f[", "rendered", "\\f[]", false),
        ("\\c[", "rendered", "\\c[]", false),
        ("\\w[", "rendered", "\\w[]", false),
        ("\\i[", "rendered", "\\i[]", false),
        ("\\r[", "rendered", "\\r[]", false),
        // Expanded (`wolf-core::world::expand_text`)
        ("\\cself[", "expanded", "\\cself[]", false),
        ("\\self[", "expanded", "\\self[]", false),
        ("\\sysS[", "expanded", "\\sysS[]", false),
        ("\\sys[", "expanded", "\\sys[]", false),
        ("\\udb[", "expanded", "\\udb[]", false),
        ("\\cdb[", "expanded", "\\cdb[]", false),
        ("\\sdb[", "expanded", "\\sdb[]", false),
        ("\\xyN[", "expanded", "\\xyN[]", false),
        ("\\xyn[", "expanded", "\\xyN[]", false),
        ("\\xy[", "expanded", "\\xy[]", false),
        ("\\v[", "expanded", "\\v[]", false),
        ("\\s[", "expanded", "\\s[]", false),
        // Parsed no-op / rendered (`wolf-core::rich_text`)
        ("\\at[", "noop_parsed", "\\at[]", false),
        ("\\sp[", "rendered", "\\sp[]", false),
        ("\\m[", "rendered", "\\m[]", false),
        // Known unrecognized / silently skipped in `rich_text.rs` or `world.rs`
        ("\\ev[", "unrecognized_skipped", "\\ev[]", false),
        ("\\slot[", "unrecognized_skipped", "\\slot[]", false),
        ("\\syss[", "unrecognized_skipped", "\\syss[]", false),
    ];

    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let tail = &text[i..];
        if let Some(tag) = ["<L>", "<C>", "<R>"]
            .into_iter()
            .find(|t| tail.starts_with(t))
        {
            on_token("rendered", tag.to_owned(), tag.to_owned());
            i += tag.len();
            continue;
        }
        if bytes[i] != b'\\' {
            i += tail.chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        if bytes[i + 1] == b'\\' {
            i += 2;
            continue;
        }
        // Check indexed variable escapes `\v1[`..`\v9[` and `\s1[`..`\s9[` (`world.rs:expand_text`)
        if i + 3 < bytes.len()
            && matches!(bytes[i + 1], b'v' | b's')
            && (b'1'..=b'9').contains(&bytes[i + 2])
            && bytes[i + 3] == b'['
        {
            let tok = format!("\\{}{}[]", bytes[i + 1] as char, bytes[i + 2] as char);
            let snip_end = text.floor_char_boundary((i + 16).min(text.len()));
            on_token("expanded", tok, text[i..snip_end].to_owned());
            i += 4;
            continue;
        }
        // Check known bracketed tokens
        if let Some(&(prefix, status, tok, skip_to_close)) = BRACKET_TOKENS
            .iter()
            .find(|(prefix, _, _, _)| tail.starts_with(prefix))
        {
            let snip_end = text.floor_char_boundary((i + 24).min(text.len()));
            on_token(status, tok.to_owned(), text[i..snip_end].to_owned());
            if skip_to_close && let Some(rel_close) = tail[prefix.len()..].find(']') {
                i += prefix.len() + rel_close + 1;
            } else {
                i += prefix.len();
            }
            continue;
        }
        // Check exact multi-char non-bracketed controls (`\A+`, `\A-`, `\sh+`, `\sh-`)
        if let Some((pat, status)) = [
            ("\\A+", "rendered"),
            ("\\A-", "rendered"),
            ("\\sh+", "rendered"),
            ("\\sh-", "rendered"),
        ]
        .into_iter()
        .find(|(p, _)| tail.starts_with(p))
        {
            on_token(status, pat.to_owned(), pat.to_owned());
            i += pat.len();
            continue;
        }
        // Check exact single-char rendered controls (`\E`, `\e`, `\N`, `\n`, `\>`, `\<`, `\|`, `\.`, `\!`, `\^`)
        if let Some(pat) = [
            "\\E", "\\e", "\\N", "\\n", "\\>", "\\<", "\\|", "\\.", "\\!", "\\^",
        ]
        .into_iter()
        .find(|p| tail.starts_with(p))
        {
            on_token("rendered", pat.to_owned(), pat.to_owned());
            i += 2;
            continue;
        }
        // Unknown bracketed identifier `\<ascii-alnum>[`
        let next = bytes[i + 1];
        if next.is_ascii_alphabetic() {
            let mut j = i + 1;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                && j - i <= 10
            {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                let tok = format!("\\{}[]", &text[i + 1..j]);
                let snip_end = text.floor_char_boundary((j + 12).min(text.len()));
                on_token("unrecognized_skipped", tok, text[i..snip_end].to_owned());
                i = j + 1;
                continue;
            }
        }
        // Non-ASCII character immediately after `\` is a Windows Japanese path separator (e.g. `\アイテム`), never a WOLF control escape.
        let ch = tail[1..].chars().next().unwrap_or('?');
        if !ch.is_ascii() {
            i += 1 + ch.len_utf8();
            continue;
        }
        // Unknown ASCII single-char `\X` (skip if clearly a Windows subpath segment `\dir\...` or `\dir/...`)
        let rest_after = &tail[1..];
        let seg_end = rest_after
            .find(['\\', '/', ' ', '\n', '['])
            .unwrap_or(rest_after.len());
        if seg_end >= 2
            && rest_after[..seg_end]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && rest_after
                .as_bytes()
                .get(seg_end)
                .is_some_and(|&b| b == b'\\' || b == b'/')
        {
            i += 1 + seg_end;
            continue;
        }
        let tok = format!("\\{ch}");
        let snip_end = text.floor_char_boundary((i + 12).min(text.len()));
        on_token("unrecognized_skipped", tok, text[i..snip_end].to_owned());
        i += 1 + ch.len_utf8();
    }
}

/// Extracts the argument of every unescaped `\img[...]` / `\imgS[...]` token in `text`,
/// tracking nested `[...]` brackets so embedded variable escapes (e.g. `\img[<DIV/X3/Y4/\v[0]>a.png]`)
/// stay intact.
fn for_each_inline_img_arg(text: &str, mut on_arg: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 5 < bytes.len() {
        if bytes[i] == b'\\' {
            if bytes[i + 1] == b'\\' {
                i += 2;
                continue;
            }
            let tail = &text[i..];
            let prefix_len = if tail.starts_with("\\imgS[") {
                Some(6)
            } else if tail.starts_with("\\img[") {
                Some(5)
            } else {
                None
            };
            if let Some(plen) = prefix_len {
                let start = i + plen;
                let mut depth = 1usize;
                let mut j = start;
                let mut found_end = None;
                while j < bytes.len() {
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                found_end = Some(j);
                                break;
                            }
                        }
                        b'\n' | b'\r' => break,
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(end) = found_end {
                    on_arg(&text[start..end]);
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
}

/// Extracts the argument of every unescaped `\se[...]` inline sound token in `text`.
fn for_each_inline_se_arg(text: &str, mut on_arg: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i] == b'\\' {
            if bytes[i + 1] == b'\\' {
                i += 2;
                continue;
            }
            if text[i..].starts_with("\\se[") {
                let start = i + 4;
                let mut depth = 1usize;
                let mut j = start;
                let mut found_end = None;
                while j < bytes.len() {
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                found_end = Some(j);
                                break;
                            }
                        }
                        b'\n' | b'\r' => break,
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(end) = found_end {
                    on_arg(&text[start..end]);
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn has_non_positive_div_anime_param(body: &str) -> bool {
    let upper = body.to_ascii_uppercase();
    let Some(slash_y) = upper.find("/Y") else {
        return true;
    };
    let after_y = &body[slash_y + 2..];
    let Some(slash_third) = after_y.find('/') else {
        return true;
    };
    let Ok(x) = body[..slash_y].trim().parse::<i32>() else {
        return true;
    };
    let Ok(y) = after_y[..slash_third].trim().parse::<i32>() else {
        return true;
    };
    let Ok(z) = after_y[slash_third + 1..].trim().parse::<i32>() else {
        return true;
    };
    x <= 0 || y <= 0 || z <= 0
}

/// Classifies a `<...>` prefix inside `\img[...]` / `\imgS[...]`:
/// - `None` when `raw` does not start with `<` (plain image path).
/// - `Some((true, key))` for valid `<CUT/...>`, `<DIV/...>`, `<ANIME/...>` (including variable-parameterized forms).
/// - `Some((false, key))` for malformed known tags or unknown `<...>` prefixes.
fn classify_inline_image_tag(raw: &str) -> Option<(bool, String)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('<') {
        return None;
    }
    let Some(gt) = trimmed.find('>') else {
        return Some((false, "malformed:unclosed_tag".to_owned()));
    };
    let tag = &trimmed[..=gt];
    let upper = tag.to_ascii_uppercase();
    if upper.starts_with("<CUT/X") {
        if contains_wolf_var_escape(tag) {
            return Some((true, "inline_img:dynamic:<CUT>".to_owned()));
        }
        return match parse_inline_image_spec(trimmed).kind {
            InlineImageSlice::Cut { x0, x1, y0, y1 } => {
                if x1 <= x0 || y1 <= y0 {
                    Some((false, "malformed:<CUT>:non_positive_extent".to_owned()))
                } else {
                    Some((true, "inline_img:<CUT/X..-../Y..-..>".to_owned()))
                }
            }
            _ => Some((false, "malformed:<CUT>:invalid_syntax".to_owned())),
        };
    }
    if upper.starts_with("<ANIME/X") {
        if contains_wolf_var_escape(tag) {
            return Some((true, "inline_img:dynamic:<ANIME>".to_owned()));
        }
        return match parse_inline_image_spec(trimmed).kind {
            InlineImageSlice::Anime { .. } => {
                if gt <= 8 || has_non_positive_div_anime_param(&trimmed[8..gt]) {
                    Some((false, "malformed:<ANIME>:non_positive_param".to_owned()))
                } else {
                    Some((true, "inline_img:<ANIME/X../Y../..>".to_owned()))
                }
            }
            _ => Some((false, "malformed:<ANIME>:invalid_syntax".to_owned())),
        };
    }
    if upper.starts_with("<DIV/X") {
        if contains_wolf_var_escape(tag) {
            return Some((true, "inline_img:dynamic:<DIV>".to_owned()));
        }
        return match parse_inline_image_spec(trimmed).kind {
            InlineImageSlice::Div { cols, rows, cell } => {
                if gt <= 6 || has_non_positive_div_anime_param(&trimmed[6..gt]) {
                    Some((false, "malformed:<DIV>:non_positive_param".to_owned()))
                } else if cell > cols.saturating_mul(rows) {
                    Some((false, "malformed:<DIV>:cell_out_of_range".to_owned()))
                } else {
                    Some((true, "inline_img:<DIV/X../Y../..>".to_owned()))
                }
            }
            _ => Some((false, "malformed:<DIV>:invalid_syntax".to_owned())),
        };
    }
    if upper.starts_with("<CUT") {
        return Some((false, "malformed:<CUT>:missing_X".to_owned()));
    }
    if upper.starts_with("<ANIME") {
        return Some((false, "malformed:<ANIME>:missing_X".to_owned()));
    }
    if upper.starts_with("<DIV") {
        return Some((false, "malformed:<DIV>:missing_X".to_owned()));
    }
    let body = &upper[1..gt];
    let head = body.split('/').next().unwrap_or(body);
    let end = head.floor_char_boundary(head.len().min(20));
    Some((false, format!("unknown:<{}>", &head[..end])))
}

/// Strips a recognized `<CUT/...>`, `<ANIME/...>`, or `<DIV/...>` prefix (including dynamic
/// variable-parameterized forms) from an inline image argument before checking VFS reachability.
///
/// Returns `None` when the argument starts with an unrecognized or unclosed `<...>` tag so
/// malformed tags are reported under `malformed_inline_image_tags` rather than as bogus filenames.
fn strip_inline_image_tag_for_reachability(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('<') {
        return Some(trimmed);
    }
    let gt = trimmed.find('>')?;
    let spec = parse_inline_image_spec(trimmed);
    if spec.kind != InlineImageSlice::Full {
        return Some(trimmed[gt + 1..].trim());
    }
    let tag = &trimmed[..=gt];
    let upper = tag.to_ascii_uppercase();
    if (upper.starts_with("<CUT/X") || upper.starts_with("<ANIME/X") || upper.starts_with("<DIV/X"))
        && contains_wolf_var_escape(tag)
    {
        return Some(trimmed[gt + 1..].trim());
    }
    None
}

fn audit_inline_image_tags_in_text(
    audit: &mut RichTextAudit,
    game_label: &str,
    text: &str,
    source_fn: impl Fn(&str) -> String,
) {
    if !text.contains("\\img[") && !text.contains("\\imgS[") {
        return;
    }
    for_each_inline_img_arg(text, |arg| {
        if let Some((valid, key)) = classify_inline_image_tag(arg) {
            let map = if valid {
                &mut audit.inline_image_tags
            } else {
                &mut audit.malformed_inline_image_tags
            };
            map.entry(key)
                .or_default()
                .record(game_label, || source_fn(arg));
        }
    });
}

fn audit_command_rich_text(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let op = cmd.opcode;
    let is_display_text = match op {
        101 | 102 => true,
        150 => {
            let flags = cmd.args.first().copied().unwrap_or(0) as u32;
            (flags & 0x0F) == 0 && ((flags >> 4) & 0x0F) == 2
        }
        122 => {
            let flags = cmd.args.get(1).copied().unwrap_or(0) as u32;
            let subop = flags & 0x0F00;
            let src_mode = flags & 0x0F;
            src_mode == 0
                && !matches!(subop, 0x500 | 0x600 | 0x700)
                && !((flags & 0x40000) != 0 && subop == 0x200)
        }
        _ => false,
    };
    if !is_display_text {
        return;
    }

    let scale = game_ctx.effective_scale();
    let cfg14 = game_ctx.cfg14;
    for s in &cmd.strings {
        if op == 122 && looks_like_windows_file_path(&s.text) {
            continue;
        }
        tokenize_wolf_rich_text(&s.text, |status, tok, snip| {
            if tok == "\\f+[]" {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("rich_text:font_size_delta".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}](op={op}):{snip:?}")
                    });
            }
            report
                .rich_text_audit
                .controls_by_status
                .entry(format!("{status}:{tok}"))
                .or_default()
                .record(game_label, || {
                    format!("{loc_prefix}[{ci}](op={op}):{snip:?}")
                });
            if is_layout_sensitive_rich_text_token(&tok) {
                report
                    .rich_text_audit
                    .scale_cfg14_matrix
                    .entry(format!("scale={scale},cfg14={cfg14}:{tok}"))
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}](op={op}):{snip:?}")
                    });
            }
        });
        audit_inline_image_tags_in_text(&mut report.rich_text_audit, game_label, &s.text, |arg| {
            format!("{loc_prefix}[{ci}](op={op}):{arg:?}")
        });
    }
}

fn audit_database_rich_text(
    audit: &mut RichTextAudit,
    game_label: &str,
    db_kind: &str,
    db: &Database,
) {
    for (ti, ty) in db.types.iter().enumerate() {
        for (ri, row) in ty.rows.iter().enumerate() {
            for (fi, st) in row.strings.iter().enumerate() {
                let text = st.as_str();
                if (!text.contains('\\') && !text.contains('<'))
                    || looks_like_windows_file_path(text)
                {
                    continue;
                }
                tokenize_wolf_rich_text(text, |status, tok, snip| {
                    audit
                        .db_controls_by_status
                        .entry(format!("{status}:{tok}"))
                        .or_default()
                        .record(game_label, || {
                            format!("{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{snip:?}")
                        });
                });
                audit_inline_image_tags_in_text(audit, game_label, text, |arg| {
                    format!("{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{arg:?}")
                });
            }
        }
    }
}

/// Extracts a normalized lowercase file extension from a static asset path, stripping any
/// trailing `.wolfx` encryption wrapper (e.g. `BGM/theme.ogg.wolfx` -> `"ogg"`).
fn extract_media_extension(raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('<')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || contains_wolf_var_escape(trimmed)
    {
        return None;
    }
    let norm = trimmed.replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or(&norm);
    let lower = base.to_ascii_lowercase();
    let inner = lower.strip_suffix(".wolfx").unwrap_or(&lower);
    let (_, ext) = inner.rsplit_once('.')?;
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext.to_owned())
    } else {
        None
    }
}

/// Returns `true` when a VFS path resides inside a standard audio directory (`BGM/`, `BGS/`, `SE/`,
/// `ME/`, `Sound/`, `Audio/`, `Music/`, `Voice/`, `SFX/`), used to disambiguate `.mp4`/`.webm`
/// containers between audio-only assets and video pictures during VFS scans.
fn is_vfs_audio_dir(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let stripped = lower.strip_prefix("data/").unwrap_or(&lower);
    let Some((dir, _)) = stripped.split_once('/') else {
        return false;
    };
    matches!(
        dir,
        "bgm" | "bgs" | "se" | "me" | "sound" | "audio" | "music" | "voice" | "sfx"
    )
}

/// Supported pure-Rust `wasm32`-clean `wolf-media` audio extensions (synced with `wolf-media`):
/// `ogg`, `oga`, `opus`, `flac`, `m4a`, `aac`, `mp3`, `wav`, `mid`/`midi` (`MidiSynth`),
/// plus `mp4` when referenced in an audio context (`allow_mp4_audio`).
pub fn is_supported_audio_extension(ext: &str, allow_mp4_audio: bool) -> bool {
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ogg" | "oga" | "opus" | "flac" | "m4a" | "aac" | "mp3" | "wav" | "mid" | "midi"
    ) || (allow_mp4_audio && lower == "mp4")
}

/// Known unsupported or exotic audio extensions detected during VFS scans.
pub fn is_known_unsupported_audio_extension(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "wma"
            | "aif"
            | "aiff"
            | "aifc"
            | "ape"
            | "wv"
            | "mpc"
            | "amr"
            | "ac3"
            | "dts"
            | "ra"
            | "ram"
            | "au"
            | "snd"
            | "caf"
            | "spx"
            | "mod"
            | "s3m"
            | "xm"
            | "it"
            | "rmi"
            | "kar"
            | "m4b"
            | "m4r"
            | "mka"
            | "alac"
    )
}

/// Browser-playable video container extensions: HTML `<video>` (`mp4`, `webm`, `m4v`) plus
/// Ogg Theora/Vorbis (`ogv`) decoded via the lazy-loaded `wolf-ogv.wasm` worker.
pub fn is_browser_native_video_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "webm" | "m4v" | "ogv"
    )
}

/// Windows/desktop video container extensions that are incompatible with browser playback
/// (`avi`, `wmv`, `mpg`, `mpeg`, `mkv`, `mov`, etc.).
pub fn is_browser_incompatible_video_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "avi"
            | "wmv"
            | "mpg"
            | "mpeg"
            | "mkv"
            | "mov"
            | "asf"
            | "flv"
            | "rm"
            | "rmvb"
            | "vob"
            | "divx"
    )
}

fn record_audio_ref(
    audit: &mut AudioCodecAudit,
    game_label: &str,
    source_tag: &str,
    raw_path: &str,
    explicit_audio_context: bool,
    detail_fn: impl FnOnce() -> String,
) {
    let Some(ext) = extract_media_extension(raw_path) else {
        return;
    };
    let allow_mp4 = explicit_audio_context || is_vfs_audio_dir(raw_path);
    if is_supported_audio_extension(&ext, allow_mp4) {
        let detail = detail_fn();
        audit
            .supported_extensions
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .supported_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    } else if explicit_audio_context || is_known_unsupported_audio_extension(&ext) {
        let detail = detail_fn();
        audit
            .unsupported_extensions
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .unsupported_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    }
}

fn record_video_ref(
    audit: &mut VideoCompatAudit,
    game_label: &str,
    source_tag: &str,
    raw_path: &str,
    detail_fn: impl FnOnce() -> String,
) {
    let Some(ext) = extract_media_extension(raw_path) else {
        return;
    };
    if is_browser_native_video_extension(&ext) {
        let detail = detail_fn();
        audit
            .browser_native
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .browser_native_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    } else if is_browser_incompatible_video_extension(&ext) {
        let detail = detail_fn();
        audit
            .browser_incompatible
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .browser_incompatible_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    }
}

fn audit_vfs_media_codecs(report: &mut AuditReport, game_label: &str, vfs: &WolfVfs) {
    for entry in vfs.entries() {
        let path = &entry.path;
        let Some(ext) = extract_media_extension(path) else {
            continue;
        };
        let in_audio_dir = is_vfs_audio_dir(path);
        if is_supported_audio_extension(&ext, in_audio_dir)
            || is_known_unsupported_audio_extension(&ext)
        {
            record_audio_ref(
                &mut report.audio_codec_audit,
                game_label,
                "vfs",
                path,
                false,
                || format!("{game_label}:vfs:{path}"),
            );
        }
        if is_browser_incompatible_video_extension(&ext)
            || (is_browser_native_video_extension(&ext) && !in_audio_dir)
        {
            record_video_ref(
                &mut report.video_compat_audit,
                game_label,
                "vfs",
                path,
                || format!("{game_label}:vfs:{path}"),
            );
        }
    }
}

fn db_get_int_field(
    ty: &wolf_data::DatabaseType,
    row: &wolf_data::DatabaseRow,
    field_idx: usize,
) -> Option<i32> {
    if let Some(&code) = ty.fields.get(field_idx) {
        if (1000..2000).contains(&code) {
            return row.integers.get((code - 1000) as usize).copied();
        }
        return None;
    }
    row.integers.get(field_idx).copied()
}

fn db_get_str_field<'a>(
    ty: &wolf_data::DatabaseType,
    row: &'a wolf_data::DatabaseRow,
    field_idx: usize,
) -> Option<&'a str> {
    if let Some(&code) = ty.fields.get(field_idx) {
        if code >= 2000 {
            return row
                .strings
                .get((code - 2000) as usize)
                .map(|s| s.text.as_str());
        }
        return None;
    }
    row.strings.get(field_idx).map(|s| s.text.as_str())
}

fn audit_sysdb_cmp3x_features(
    report: &mut AuditReport,
    asset_ctx: &mut AssetAuditContext<'_>,
    game_label: &str,
    sys_db: &Database,
) {
    // 1. SysDB[0] (`マップ設定`): field 3 (`ﾙｰﾌﾟ:1横2縦3両方`) non-zero map loop axes (#57).
    if let Some(map_ty) = sys_db.types.first() {
        for (map_id, row) in map_ty.rows.iter().enumerate() {
            if let Some(loop_mode) = db_get_int_field(map_ty, row, 3)
                && matches!(loop_mode, 1..=3)
            {
                let map_file = db_get_str_field(map_ty, row, 0)
                    .or_else(|| row.strings.first().map(|s| s.text.as_str()))
                    .unwrap_or("")
                    .trim();
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry(format!("sysdb0:looping_map:mode={loop_mode}"))
                    .or_default()
                    .record(game_label, || {
                        format!("{game_label}:SysDB[0][{map_id}]({map_file}) loop={loop_mode}")
                    });
            }
        }
    }

    // 2. SysDB[9] (`影グラフィック`): non-empty shadow sheet paths (0-based lookup + VFS reachability).
    if let Some(shadow_ty) = sys_db.types.get(9) {
        for (row_id, row) in shadow_ty.rows.iter().enumerate() {
            let path = db_get_str_field(shadow_ty, row, 0)
                .or_else(|| row.strings.first().map(|s| s.text.as_str()))
                .unwrap_or("")
                .trim();
            if !path.is_empty() {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("sysdb9:shadow_sheet".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{game_label}:SysDB[9][{row_id}]={path}")
                    });
                asset_ctx.check_static_path_allow_backslash(
                    &mut report.asset_audit,
                    "sysdb_shadow",
                    path,
                    || format!("{game_label}:SysDB[9][{row_id}]"),
                );
            }
        }
    }
}

fn record_cmp3x_game_signals(
    report: &mut AuditReport,
    game_label: &str,
    game_ctx: GameAuditContext,
) {
    // Sys[52..=57] key/pad binding writes & SysS[1..=6] label reads (`ハトに逃げられました。`).
    for idx in 52..=57 {
        if let Some(wr) = report.sys_vars_write.get(&idx)
            && wr.games.contains(game_label)
        {
            let sample = wr.sample.clone();
            report
                .wolf3x_compat_audit
                .signals
                .entry("sys52_57:binding_write".to_owned())
                .or_default()
                .record(game_label, || sample);
            break;
        }
    }
    for raw_addr in 9_900_001..=9_900_006 {
        if let Some(rd) = report.high_sys_vars_read.get(&raw_addr)
            && rd.games.contains(game_label)
        {
            let sample = rd.sample.clone();
            report
                .wolf3x_compat_audit
                .signals
                .entry("syss1_6:label_read".to_owned())
                .or_default()
                .record(game_label, || sample);
            break;
        }
    }
    // Sys[84] reads on non-standard HD resolutions (`wolf_screen_size_class == -1`, `Rewot 16`).
    if game_ctx.is_nonstandard_screen_class
        && let Some(rd) = report.sys_vars_read.get(&84)
        && rd.games.contains(game_label)
    {
        let sample = rd.sample.clone();
        report
            .wolf3x_compat_audit
            .signals
            .entry("sys84:nonstandard_screen_class".to_owned())
            .or_default()
            .record(game_label, || sample);
    }
}

fn audit_sysdb_audio(audit: &mut AudioCodecAudit, game_label: &str, sys_db: &Database) {
    // 1. SysDB[1] (BGM), SysDB[2] (BGS), SysDB[3] (SE): field 0 holds the audio path.
    for (type_id, src_tag) in [(1usize, "sysdb_bgm"), (2, "sysdb_bgs"), (3, "sysdb_se")] {
        let Some(ty) = sys_db.types.get(type_id) else {
            continue;
        };
        for (ri, row) in ty.rows.iter().enumerate() {
            let path = db_get_str_field(ty, row, 0)
                .or_else(|| row.strings.first().map(|s| s.text.as_str()))
                .unwrap_or("")
                .trim();
            if !path.is_empty() {
                record_audio_ref(audit, game_label, src_tag, path, true, || {
                    format!("{game_label}:SysDB[{type_id}][{ri}]={path}")
                });
            }
        }
    }

    // 2. SysDB[0] (Map Settings): fields 1/2 hold BGM/BGS selectors (-3 = explicit file in
    //    fields 5/6, >= 0 = SysDB[1]/SysDB[2] row index, matching `audio.rs::resolve_map_audio`).
    let Some(map_ty) = sys_db.types.first() else {
        return;
    };
    for (map_id, row) in map_ty.rows.iter().enumerate() {
        for (sel_field, path_field, table_id, src_tag) in [
            (1usize, 5usize, 1usize, "map_bgm"),
            (2usize, 6usize, 2usize, "map_bgs"),
        ] {
            let Some(sel) = db_get_int_field(map_ty, row, sel_field) else {
                continue;
            };
            let resolved_path: Option<&str> = if sel == -3 {
                db_get_str_field(map_ty, row, path_field)
                    .and_then(|s| s.lines().next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            } else if sel >= 0 {
                sys_db.types.get(table_id).and_then(|audio_ty| {
                    let audio_row = audio_ty.rows.get(sel as usize)?;
                    db_get_str_field(audio_ty, audio_row, 0)
                        .or_else(|| audio_row.strings.first().map(|s| s.text.as_str()))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
            } else {
                None
            };
            if let Some(path) = resolved_path {
                record_audio_ref(audit, game_label, src_tag, path, true, || {
                    format!("{game_label}:SysDB[0]:map#{map_id}({src_tag},sel={sel})={path}")
                });
            }
        }
    }
}

fn audit_command_media_codecs(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
) {
    match cmd.opcode {
        140 => {
            let flags = cmd.args.first().copied().unwrap_or(0) as u32;
            let source = flags & 0x0F00_0000;
            let action = flags & 0x0F;
            let kind = (flags >> 4) & 0x0F;
            let bus = match kind {
                0 => "bgm",
                1 => "bgs",
                2 => "se",
                _ => "other",
            };
            if action != 3
                && source == 0x0200_0000
                && let Some(s) = cmd.strings.first()
            {
                let raw = s.text.trim();
                if !raw.is_empty() {
                    record_audio_ref(
                        &mut report.audio_codec_audit,
                        game_label,
                        "op140",
                        raw,
                        true,
                        || format!("{loc_prefix}[{ci}]:op=140({bus})={raw}"),
                    );
                }
            }
        }
        150 => {
            let flags = cmd.args.first().copied().unwrap_or(0) as u32;
            let operation = flags & 0x0F;
            let variant = (flags >> 4) & 0x0F;
            if operation == 0
                && matches!(variant, 0 | 3)
                && let Some(s) = cmd.strings.first()
            {
                let raw = s.text.trim();
                let stripped = strip_150_cut_prefix(raw).unwrap_or(raw).trim();
                if !stripped.is_empty() {
                    record_video_ref(
                        &mut report.video_compat_audit,
                        game_label,
                        "op150",
                        stripped,
                        || format!("{loc_prefix}[{ci}]:op=150={stripped}"),
                    );
                }
            }
        }
        _ => {}
    }

    // Inline rich-text `\se[<VOL=.../FREQ=...>SE/foo.ogg]` sound references (WOLF 3.5+).
    if matches!(cmd.opcode, 101 | 102 | 122 | 150) {
        for s in &cmd.strings {
            if !s.text.contains("\\se[") {
                continue;
            }
            for_each_inline_se_arg(&s.text, |arg| {
                let trimmed = arg.trim();
                let path = if trimmed.starts_with('<') {
                    trimmed
                        .find('>')
                        .map(|gt| trimmed[gt + 1..].trim())
                        .unwrap_or("")
                } else {
                    trimmed
                };
                if !path.is_empty() {
                    record_audio_ref(
                        &mut report.audio_codec_audit,
                        game_label,
                        "rt_se",
                        path,
                        true,
                        || format!("{loc_prefix}[{ci}](op={}):\\se[{arg}]", cmd.opcode),
                    );
                }
            });
        }
    }
}

fn audit_database_expansion_templates(
    audit: &mut ParamDomainAudit,
    game_label: &str,
    db_kind: &str,
    db: &Database,
) {
    const EXPANSION_TOKENS: &[(&str, &str)] = &[
        ("\\cself[", "\\cself[]"),
        ("\\self[", "\\self[]"),
        ("\\udb[", "\\udb[]"),
        ("\\cdb[", "\\cdb[]"),
        ("\\sdb[", "\\sdb[]"),
        ("\\sysS[", "\\sysS[]"),
        ("\\syss[", "\\sysS[]"),
        ("\\sys[", "\\sys[]"),
        ("\\ev[", "\\ev[]"),
        ("\\slot[", "\\slot[]"),
        ("\\s[", "\\s[]"),
        ("\\v[", "\\v[]"),
    ];
    for (ti, ty) in db.types.iter().enumerate() {
        for (ri, row) in ty.rows.iter().enumerate() {
            for (fi, st) in row.strings.iter().enumerate() {
                let text = st.as_str();
                if !text.contains('\\') {
                    continue;
                }
                for &(needle, label) in EXPANSION_TOKENS {
                    if text.contains(needle) {
                        let key = format!("{db_kind}:{label}");
                        audit.db_expansion_templates.entry(key).or_default().record(
                            game_label,
                            || {
                                let preview_end = text.floor_char_boundary(text.len().min(36));
                                format!(
                                    "{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{:?}",
                                    &text[..preview_end]
                                )
                            },
                        );
                    }
                }
            }
        }
    }
}

fn scan_text_control_codes(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    op: u32,
    text: &str,
    game_ctx: GameAuditContext,
) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let start = i;
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let tok = "@N".to_owned();
            report
                .text_control_codes
                .entry(tok)
                .or_default()
                .record(game_label, || {
                    format!("{loc_prefix}[{ci}](op={op}):{}", &text[start..j])
                });
            i = j;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'\\' {
                i += 2;
                continue;
            }
            if next.is_ascii_alphabetic() {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() && j - i <= 8 {
                    j += 1;
                }
                let has_bracket = j < bytes.len() && bytes[j] == b'[';
                let code = if has_bracket {
                    format!("\\{}[]", &text[i + 1..j])
                } else {
                    format!("\\{}", &text[i + 1..j])
                };
                // Also capture \sys[N], \sysS[N] (system strings 9_900_000+N), and \s[N] references
                if has_bracket
                    && (code.eq_ignore_ascii_case("\\sys[]")
                        || code.eq_ignore_ascii_case("\\syss[]")
                        || code.eq_ignore_ascii_case("\\s[]"))
                    && let Some(close) = text[j + 1..].find(']')
                    && let Ok(num) = text[j + 1..j + 1 + close].trim().parse::<i32>()
                {
                    if code.eq_ignore_ascii_case("\\syss[]") && (0..=99_999).contains(&num) {
                        record_var_ref(report, game_label, 9_900_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\sysS[{num}]")
                        });
                    } else if code.eq_ignore_ascii_case("\\sys[]") && (0..=99_999).contains(&num) {
                        record_var_ref(report, game_label, 9_000_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\sys[{num}]")
                        });
                    } else if code.eq_ignore_ascii_case("\\s[]") && (0..=99_999).contains(&num) {
                        record_var_ref(report, game_label, 3_000_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\s[{num}]")
                        });
                    }
                }
                if game_ctx.has_scaled_cursor
                    && matches!(code.as_str(), "\\ax[]" | "\\ay[]" | "\\mx[]" | "\\my[]")
                {
                    report
                        .param_domain_audit
                        .scaled_320x240_cursor_controls
                        .entry(code.clone())
                        .or_default()
                        .record(game_label, || {
                            let end = (j + 12).min(text.len());
                            let end = text.floor_char_boundary(end);
                            format!("{loc_prefix}[{ci}](op={op}):{:?}", &text[i..end])
                        });
                }
                report
                    .text_control_codes
                    .entry(code)
                    .or_default()
                    .record(game_label, || {
                        let end = (j + 12).min(text.len());
                        let end = text.floor_char_boundary(end);
                        format!("{loc_prefix}[{ci}](op={op}):{:?}", &text[i..end])
                    });
                i = j;
                continue;
            } else {
                let ch = next as char;
                let code = format!("\\{ch}");
                report
                    .text_control_codes
                    .entry(code)
                    .or_default()
                    .record(game_label, || format!("{loc_prefix}[{ci}](op={op})"));
                i += 2;
                continue;
            }
        }
        i += 1;
    }
}

/// Formats a compact, readable human summary of an [`AuditReport`].
/// Formats up to 8 game labels (`.zip` suffix stripped) for human audit report lines.
fn format_game_list(games: &BTreeSet<String>) -> String {
    const MAX_LISTED: usize = 8;
    let mut names: Vec<&str> = games
        .iter()
        .take(MAX_LISTED)
        .map(|g| g.strip_suffix(".zip").unwrap_or(g))
        .collect();
    if games.len() > MAX_LISTED {
        names.push("...");
    }
    names.join(", ")
}

pub fn format_audit_report_human(r: &AuditReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "=== WOLF Deep Static Audit: {} (games={}, maps={}, CEs={}, cmds={}, routes={}, failures={}) ===\n",
        r.root,
        r.games_scanned.len(),
        r.maps_scanned,
        r.common_events_scanned,
        r.commands_scanned,
        r.routes_scanned,
        r.failures.len()
    ));

    if !r.failures.is_empty() {
        out.push_str("\n--- Failures ---\n");
        for f in &r.failures {
            out.push_str(&format!("  ! {f}\n"));
        }
    }

    out.push_str("\n--- Opcode Submodes ---\n");
    for (&op, submodes) in &r.opcode_submodes {
        let total_hits: u64 = submodes.values().map(|u| u.hits).sum();
        let name = audit_opcode_name(op).unwrap_or("Unknown");
        out.push_str(&format!(
            "op={op} ({name}) [submodes={}, hits={total_hits}]:\n",
            submodes.len()
        ));
        let mut sorted: Vec<(&String, &UsageEntry)> = submodes.iter().collect();
        sorted.sort_by(|a, b| {
            b.1.games
                .len()
                .cmp(&a.1.games.len())
                .then(b.1.hits.cmp(&a.1.hits))
        });
        for (k, u) in sorted {
            out.push_str(&format!(
                "  {k} | games={} hits={} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }

    out.push_str("\n--- Route Sub-Opcodes (MapPage + op=201) ---\n");
    for (&rc, modes) in &r.route_opcodes {
        for (k, u) in modes {
            out.push_str(&format!(
                "  route={rc:3} ({k}) | games={} hits={} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }

    out.push_str("\n--- System Numeric Variables (Sys[N] = 9_000_000+N) ---\n");
    let mut all_sys: BTreeSet<i32> = BTreeSet::new();
    all_sys.extend(r.sys_vars_read.keys().copied());
    all_sys.extend(r.sys_vars_write.keys().copied());
    for idx in all_sys {
        let rd = r.sys_vars_read.get(&idx);
        let wr = r.sys_vars_write.get(&idx);
        out.push_str(&format!(
            "  Sys[{idx:3}] R(g={},h={}) W(g={},h={}) | sample: {}\n",
            rd.map_or(0, |u| u.games.len()),
            rd.map_or(0, |u| u.hits),
            wr.map_or(0, |u| u.games.len()),
            wr.map_or(0, |u| u.hits),
            wr.or(rd).map_or("", |u| u.sample.as_str())
        ));
    }

    out.push_str("\n--- Global String Variables (S[N] = 3_000_000+N) ---\n");
    let mut all_syss: BTreeSet<i32> = BTreeSet::new();
    all_syss.extend(r.sys_strs_read.keys().copied());
    all_syss.extend(r.sys_strs_write.keys().copied());
    for idx in all_syss {
        let rd = r.sys_strs_read.get(&idx);
        let wr = r.sys_strs_write.get(&idx);
        out.push_str(&format!(
            "  S[{idx:3}] R(g={},h={}) W(g={},h={}) | sample: {}\n",
            rd.map_or(0, |u| u.games.len()),
            rd.map_or(0, |u| u.hits),
            wr.map_or(0, |u| u.games.len()),
            wr.map_or(0, |u| u.hits),
            wr.or(rd).map_or("", |u| u.sample.as_str())
        ));
    }

    out.push_str("\n--- Actor Property Variables (9_1xx_xxP) ---\n");
    let mut all_ap: BTreeSet<i32> = BTreeSet::new();
    all_ap.extend(r.actor_props_read.keys().copied());
    all_ap.extend(r.actor_props_write.keys().copied());
    for prop in all_ap {
        let rd = r.actor_props_read.get(&prop);
        let wr = r.actor_props_write.get(&prop);
        out.push_str(&format!(
            "  ActorProp[{prop}] R(g={},h={}) W(g={},h={}) | sample: {}\n",
            rd.map_or(0, |u| u.games.len()),
            rd.map_or(0, |u| u.hits),
            wr.map_or(0, |u| u.games.len()),
            wr.map_or(0, |u| u.hits),
            wr.or(rd).map_or("", |u| u.sample.as_str())
        ));
    }

    if !r.high_sys_vars_read.is_empty() || !r.high_sys_vars_write.is_empty() {
        out.push_str("\n--- High System Variables (9_200_000..=9_999_999) ---\n");
        let mut all_hi: BTreeSet<i32> = BTreeSet::new();
        all_hi.extend(r.high_sys_vars_read.keys().copied());
        all_hi.extend(r.high_sys_vars_write.keys().copied());
        for id in all_hi {
            let rd = r.high_sys_vars_read.get(&id);
            let wr = r.high_sys_vars_write.get(&id);
            out.push_str(&format!(
                "  Var[{id}] R(g={},h={}) W(g={},h={}) | sample: {}\n",
                rd.map_or(0, |u| u.games.len()),
                rd.map_or(0, |u| u.hits),
                wr.map_or(0, |u| u.games.len()),
                wr.map_or(0, |u| u.hits),
                wr.or(rd).map_or("", |u| u.sample.as_str())
            ));
        }
    }

    out.push_str("\n--- Text Control Codes ---\n");
    for (tok, u) in &r.text_control_codes {
        out.push_str(&format!(
            "  {tok:<14} | games={} hits={} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }

    out.push_str("\n--- MapEventPage Flags / Triggers / Conditions / Movement / Extras ---\n");
    for (&bit, u) in &r.page_flag_bits {
        out.push_str(&format!(
            "  page.flags bit {bit} (0x{:02x}) | games={} hits={}\n",
            1u8 << bit,
            u.games.len(),
            u.hits
        ));
    }
    for (&t, u) in &r.page_triggers {
        out.push_str(&format!(
            "  page.trigger={t} | games={} hits={}\n",
            u.games.len(),
            u.hits
        ));
    }
    for (&op, u) in &r.page_cond_ops {
        out.push_str(&format!(
            "  page.cond.op=0x{op:02x} | games={} hits={} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }
    for (&mt, u) in &r.page_move_types {
        out.push_str(&format!(
            "  page.move_type={mt} | games={} hits={}\n",
            u.games.len(),
            u.hits
        ));
    }
    for (&rf, u) in &r.page_route_flags {
        out.push_str(&format!(
            "  page.route_flags=0x{rf:02x} | games={} hits={}\n",
            u.games.len(),
            u.hits
        ));
    }
    for (k, u) in &r.page_extras {
        out.push_str(&format!(
            "  page.extra {k} | games={} hits={} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }
    for (&cf, u) in &r.common_cond_flags {
        out.push_str(&format!(
            "  common.cond.flags=0x{cf:02x} | games={} hits={} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }

    out.push_str("\n--- TileSet Flag Bits ---\n");
    let mut all_tb: BTreeSet<u8> = BTreeSet::new();
    all_tb.extend(r.tile_flag_bits_defined.keys().copied());
    all_tb.extend(r.tile_flag_bits_placed.keys().copied());
    for bit in all_tb {
        let d = r.tile_flag_bits_defined.get(&bit);
        let p = r.tile_flag_bits_placed.get(&bit);
        out.push_str(&format!(
            "  tile.flag bit {bit:2} (0x{:08x}) defined(g={},h={}) placed(g={},h={})\n",
            1u32 << bit,
            d.map_or(0, |u| u.games.len()),
            d.map_or(0, |u| u.hits),
            p.map_or(0, |u| u.games.len()),
            p.map_or(0, |u| u.hits)
        ));
    }

    out.push_str("\n--- Game.dat Words ---\n");
    for (&idx, vals) in &r.game_dat_words {
        let summary: Vec<String> = vals
            .iter()
            .map(|(v, gs)| format!("{v}({})", gs.len()))
            .collect();
        out.push_str(&format!("  word[{idx:2}]: {}\n", summary.join(", ")));
    }

    out.push_str("\n--- Game.dat Configuration Bytes ---\n");
    for (&idx, vals) in &r.game_dat_config {
        let summary: Vec<String> = vals
            .iter()
            .map(|(v, gs)| format!("{v}({})", gs.len()))
            .collect();
        out.push_str(&format!("  cfg[{idx:2}]: {}\n", summary.join(", ")));
    }

    out.push_str("\n--- Database Profiles ---\n");
    for (k, u) in &r.database_profiles {
        out.push_str(&format!(
            "  {k} | games={} hits={} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }

    // Permanent Audit Rule 1 summary
    let fa = &r.font_audit;
    out.push_str(&format!(
        "\n--- Font Vertical Metrics Audit (Rule 1: files={}, faces={}, healthy={}, clipped={}, unbalanced={}, load_errs={}) ---\n",
        fa.font_files_scanned,
        fa.faces_scanned,
        fa.healthy_faces,
        fa.clipped_faces.len(),
        fa.unbalanced_faces.len(),
        fa.load_errors.len(),
    ));
    for err in &fa.load_errors {
        out.push_str(&format!("  ! [font_load] {err}\n"));
    }
    for entry in &fa.clipped_faces {
        out.push_str(&format!(
            "  ! [font_clipped] {}:{} face={} {:?} @{}px asc={:.2} desc={:.2} cell={} min_y={} (char={:?}) ratio={:.2} | {}\n",
            entry.game,
            entry.path,
            entry.face_index,
            entry.family_names,
            entry.size_px,
            entry.ascent,
            entry.descent,
            entry.cell_height,
            entry.min_glyph_y,
            entry.worst_top_char,
            entry.ascent_ratio,
            entry.issues.join("; "),
        ));
    }
    for entry in &fa.unbalanced_faces {
        out.push_str(&format!(
            "  ~ [font_balance] {}:{} face={} {:?} @{}px asc={:.2} desc={:.2} cell={} min_y={} bot_ovf={} ratio={:.2} | {}\n",
            entry.game,
            entry.path,
            entry.face_index,
            entry.family_names,
            entry.size_px,
            entry.ascent,
            entry.descent,
            entry.cell_height,
            entry.min_glyph_y,
            entry.max_bottom_overflow,
            entry.ascent_ratio,
            entry.issues.join("; "),
        ));
    }

    // Permanent Audit Rule 2 summary
    let aa = &r.asset_audit;
    out.push_str(&format!(
        "\n--- Static Asset VFS Reachability Audit (Rule 2: tilesets={}/{}miss, parallax={}/{}miss, icons={}/{}miss, static_files={}/{}miss) ---\n",
        aa.tileset_refs_checked,
        aa.missing_tilesets.len(),
        aa.parallax_refs_checked,
        aa.missing_parallaxes.len(),
        aa.inline_icon_refs_checked,
        aa.missing_inline_icons.len(),
        aa.static_file_refs_checked,
        aa.missing_static_files.len(),
    ));
    for (tag, list) in [
        ("missing_tileset", &aa.missing_tilesets),
        ("missing_parallax", &aa.missing_parallaxes),
        ("missing_icon", &aa.missing_inline_icons),
        ("missing_static_file", &aa.missing_static_files),
    ] {
        for issue in list.iter().take(32) {
            out.push_str(&format!(
                "  ! [{tag}] {}: {:?} (ref: {})\n",
                issue.game, issue.asset_path, issue.source
            ));
        }
        if list.len() > 32 {
            out.push_str(&format!(
                "  ... and {} more {tag} entries\n",
                list.len() - 32
            ));
        }
    }

    // Permanent Audit Rule 4: op=150 / op=290 Parameter Domain Audit + op=121 real_math & op=174
    let pa = &r.param_domain_audit;
    out.push_str(&format!(
        "\n--- op=150 / op=290 Parameter Domain Audit (Rule 4: domains={}, hard_violations={}, 121_real_math_forms={}, 174_return_to_title_games={}) ---\n",
        pa.domains.len(),
        pa.violations.len(),
        pa.real_math_121.len(),
        pa.return_to_title_174.games.len(),
    ));
    for v in pa.violations.iter().take(32) {
        out.push_str(&format!(
            "  ! [param_violation] {} op={} ({}) {}={} expected {} | {}\n",
            v.game, v.opcode, v.submode, v.param, v.value, v.expected, v.source
        ));
    }
    if pa.violations.len() > 32 {
        out.push_str(&format!(
            "  ... and {} more param violations\n",
            pa.violations.len() - 32
        ));
    }
    for (k, st) in &pa.domains {
        out.push_str(&format!(
            "  {k:<26} | games={:2} hits={:6} range=[{}..={}] zero={} neg={} out_typ={} | min_s: {} | max_s: {}\n",
            st.games.len(),
            st.hits,
            st.min,
            st.max,
            st.zero_hits,
            st.negative_hits,
            st.outside_typical_hits,
            st.min_sample,
            st.max_sample,
        ));
    }
    if !pa.real_math_121.is_empty() {
        out.push_str("  [op=121 real_math (flags & 0x02)]:\n");
        for (k, u) in &pa.real_math_121 {
            out.push_str(&format!(
                "    {k:<18} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if pa.return_to_title_174.hits > 0 {
        out.push_str(&format!(
            "  [op=174 ReturnToTitle]: games={} hits={} | sample: {}\n",
            pa.return_to_title_174.games.len(),
            pa.return_to_title_174.hits,
            pa.return_to_title_174.sample
        ));
    }
    if pa.attached_choice_101_102.hits > 0 {
        out.push_str(&format!(
            "  [101->102 attached choice]: games={} hits={} | sample: {}\n",
            pa.attached_choice_101_102.games.len(),
            pa.attached_choice_101_102.hits,
            pa.attached_choice_101_102.sample
        ));
    }
    if pa.indirect_str_122_mode2.hits > 0 {
        out.push_str(&format!(
            "  [op=122 mode=2 indirect str]: games={} hits={} | sample: {}\n",
            pa.indirect_str_122_mode2.games.len(),
            pa.indirect_str_122_mode2.hits,
            pa.indirect_str_122_mode2.sample
        ));
    }
    if !pa.suppressed_pic_rotation_150.is_empty() {
        out.push_str("  [op=150 suppressed rotation (window / pre-230 string)]:\n");
        for (k, u) in &pa.suppressed_pic_rotation_150 {
            out.push_str(&format!(
                "    {k:<18} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !pa.scaled_320x240_cursor_controls.is_empty() {
        out.push_str(
            "  [scaled cursor controls (base_draw_scale>=2: 320x240 / cfg[32]>=2 / cfg[21]>=2)]:\n",
        );
        for (k, u) in &pa.scaled_320x240_cursor_controls {
            out.push_str(&format!(
                "    {k:<18} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !pa.db_expansion_templates.is_empty() {
        out.push_str("  [DB deferred expansion templates (e.g. UDB \\cself[]/\\cdb[]/\\udb[])]:\n");
        for (k, u) in &pa.db_expansion_templates {
            out.push_str(&format!(
                "    {k:<22} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if pa.map_zoom_out_290.hits > 0 {
        out.push_str(&format!(
            "  [op=290 0x02 map zoom-out (< 100%)]: games={} hits={} | sample: {}\n",
            pa.map_zoom_out_290.games.len(),
            pa.map_zoom_out_290.hits,
            pa.map_zoom_out_290.sample
        ));
    }
    if !pa.generated_window_tags_150.is_empty() {
        out.push_str("  [op=150 b0=0x30 generated <...> window/shape tags]:\n");
        for (k, u) in &pa.generated_window_tags_150 {
            out.push_str(&format!(
                "    {k:<22} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !pa.picture_tags_150.is_empty() {
        out.push_str(
            "  [op=150 file-picture <...> tags (<SCREENSHOT>/<MAP_SCREENSHOT>/<CUT/...>)]:\n",
        );
        for (k, u) in &pa.picture_tags_150 {
            out.push_str(&format!(
                "    {k:<28} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !pa.string_operand_db_refs.is_empty() {
        out.push_str("  [op=112 / op=210 / op=300 string-operand DatabaseAddress refs]:\n");
        for (k, u) in &pa.string_operand_db_refs {
            out.push_str(&format!(
                "    {k:<22} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !pa.map_event_cself_calls.is_empty() {
        out.push_str("  [MapEvent op=210 / op=300 / op=112 cself (1_600_000..=1_699_999) refs]:\n");
        for (k, u) in &pa.map_event_cself_calls {
            out.push_str(&format!(
                "    {k:<22} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !pa.gamepad_button_checks.is_empty() {
        out.push_str("  [op=123 / op=124 gamepad button checks (301..=315)]:\n");
        for (k, u) in &pa.gamepad_button_checks {
            out.push_str(&format!(
                "    {k:<22} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !pa.silent_fallbacks.is_empty() {
        out.push_str("  [Wave 13 Surface 1: silent fallbacks / unhandled submodes]:\n");
        for (k, u) in &pa.silent_fallbacks {
            out.push_str(&format!(
                "    ~ {k:<36} | games={:2} hits={:5} | sample: {} | in: {}\n",
                u.games.len(),
                u.hits,
                u.sample,
                format_game_list(&u.games)
            ));
        }
    }

    // Permanent Audit Rule 5: Sys[N] & SysS[N] Uninitialized-Read & Unconsumed-Write Audit
    let sa = &r.system_var_audit;
    out.push_str(&format!(
        "\n--- Sys[N] & SysS[N] Uninitialized-Read & Unconsumed-Write Audit (Rule 5: sys_read_slots={}, syss_read_slots={}, uninit_sys_reads={}, uninit_syss_reads={}, unconsumed_sys_writes={}, unconsumed_syss_writes={}) ---\n",
        sa.sys_var_reads.len(),
        sa.sys_str_reads.len(),
        sa.uninitialized_sys_var_reads.len(),
        sa.uninitialized_sys_str_reads.len(),
        sa.unconsumed_sys_var_writes.len(),
        sa.unconsumed_sys_str_writes.len(),
    ));
    for slot in &sa.uninitialized_sys_var_reads {
        out.push_str(&format!(
            "  ~ [uninit_sys]  Sys[{:3}] read_no_write_games={} (read_g={}, write_g={}, read_h={}) | sample: {}\n",
            slot.index,
            slot.read_without_write_games.len(),
            slot.read_games.len(),
            slot.write_games.len(),
            slot.read_hits,
            slot.sample_read,
        ));
    }
    for slot in &sa.uninitialized_sys_str_reads {
        out.push_str(&format!(
            "  ~ [uninit_syss] SysS[{:3}] read_no_write_games={} (read_g={}, write_g={}, read_h={}) | sample: {}\n",
            slot.index,
            slot.read_without_write_games.len(),
            slot.read_games.len(),
            slot.write_games.len(),
            slot.read_hits,
            slot.sample_read,
        ));
    }
    for slot in &sa.unconsumed_sys_var_writes {
        out.push_str(&format!(
            "  ~ [unconsumed_sys_w]  Sys[{:3}] write_games={} (write_h={}, read_g={}, read_h={}) | sample: {}\n",
            slot.index,
            slot.write_games.len(),
            slot.write_hits,
            slot.read_games.len(),
            slot.read_hits,
            slot.sample_write,
        ));
    }
    for slot in &sa.unconsumed_sys_str_writes {
        out.push_str(&format!(
            "  ~ [unconsumed_syss_w] SysS[{:3}] write_games={} (write_h={}, read_g={}, read_h={}) | sample: {}\n",
            slot.index,
            slot.write_games.len(),
            slot.write_hits,
            slot.read_games.len(),
            slot.read_hits,
            slot.sample_write,
        ));
    }
    for slot in &sa.readonly_sys_var_writes {
        out.push_str(&format!(
            "  ~ [readonly_sys_w:{}] Sys[{:3}] write_games={} (write_h={}, read_g={}, read_h={}) | sample: {} | in: {}\n",
            slot.wolf_core_status,
            slot.index,
            slot.write_games.len(),
            slot.write_hits,
            slot.read_games.len(),
            slot.read_hits,
            slot.sample_write,
            format_game_list(&slot.write_games),
        ));
    }

    // Permanent Audit Rule 6: Game.dat configuration[0..], Negative Picture Layers & DatabaseType.tag
    let ca = &r.config_layer_audit;
    out.push_str(&format!(
        "\n--- Game.dat Config[0..], Negative Picture Layers & DB Tags Audit (Rule 6: consumed_cfg={}, unconsumed_nonzero_cfg={}, pic_buckets={}, db_tags={}) ---\n",
        ca.consumed_config_slots.len(),
        ca.unconsumed_config_slots.len(),
        ca.picture_layer_buckets.len(),
        ca.database_type_tags.len(),
    ));
    for slot in &ca.unconsumed_config_slots {
        let vals: Vec<String> = slot
            .distinct_values
            .iter()
            .map(|(v, gs)| format!("{v}({})", gs.len()))
            .collect();
        let tag = if is_known_noop_game_dat_config(slot.index) {
            "unconsumed_cfg:known_noop"
        } else {
            "unconsumed_cfg:UNKNOWN"
        };
        out.push_str(&format!(
            "  ~ [{tag}] cfg[{:2}]: {}\n",
            slot.index,
            vals.join(", ")
        ));
    }
    for (bucket, st) in &ca.picture_layer_buckets {
        out.push_str(&format!(
            "  [pic_layer] {bucket:<28} | games={:2} hits={:6} id=[{}..={}] | sample: {}\n",
            st.games.len(),
            st.hits,
            st.min_id,
            st.max_id,
            st.sample,
        ));
    }
    if !ca.database_type_tags.is_empty() {
        out.push_str("  [DatabaseType.tag]:\n");
        for (k, u) in &ca.database_type_tags {
            out.push_str(&format!(
                "    {k:<24} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }

    // Wave 13 Surface 2: Operand Address-Domain Matrix & Type-Mismatch Anomalies
    let oa = &r.operand_domain_audit;
    out.push_str(&format!(
        "\n--- Operand Domain Audit (Wave 13 Surface 2: matrix_keys={}, anomalies={}) ---\n",
        oa.matrix.len(),
        oa.anomalies.len(),
    ));
    for (k, u) in &oa.anomalies {
        out.push_str(&format!(
            "  ~ [operand_anomaly] {k:<44} | games={:2} hits={:5} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }
    for (k, u) in &oa.high_address_operands {
        out.push_str(&format!(
            "  ~ [high_addr] {k:<44} | games={:2} hits={:5} | sample: {} | in: {}\n",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games)
        ));
    }

    // Wave 13 Surface 3: Rich-Text & Inline-Escape Coverage Matrix
    let ra = &r.rich_text_audit;
    out.push_str(&format!(
        "\n--- Rich-Text & Escape Matrix (Wave 13 Surface 3: script_codes={}, db_codes={}, scale_cfg14_keys={}, inline_img_tags={}, malformed_inline_img_tags={}) ---\n",
        ra.controls_by_status.len(),
        ra.db_controls_by_status.len(),
        ra.scale_cfg14_matrix.len(),
        ra.inline_image_tags.len(),
        ra.malformed_inline_image_tags.len(),
    ));
    for (k, u) in &ra.controls_by_status {
        if k.starts_with("unrecognized_skipped:") || k.starts_with("noop_parsed:") {
            out.push_str(&format!(
                "  ~ [rt_script] {k:<34} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    for (k, u) in &ra.db_controls_by_status {
        if k.starts_with("unrecognized_skipped:") || k.starts_with("noop_parsed:") {
            out.push_str(&format!(
                "  ~ [rt_db]     {k:<34} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    if !ra.inline_image_tags.is_empty() {
        out.push_str("  [inline \\img[] / \\imgS[] <CUT>/<DIV>/<ANIME> tags]:\n");
        for (k, u) in &ra.inline_image_tags {
            out.push_str(&format!(
                "    {k:<34} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }
    for (k, u) in &ra.malformed_inline_image_tags {
        out.push_str(&format!(
            "  ! [rt_inline_img_malformed] {k:<34} | games={:2} hits={:5} | sample: {} | in: {}\n",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games),
        ));
    }
    if !ra.scale_cfg14_matrix.is_empty() {
        out.push_str("  [scale x cfg14 layout-control matrix]:\n");
        for (k, u) in &ra.scale_cfg14_matrix {
            out.push_str(&format!(
                "    {k:<32} | games={:2} hits={:5} | sample: {}\n",
                u.games.len(),
                u.hits,
                u.sample
            ));
        }
    }

    // Wave 13 Surface 4: Save Target & Trigger-Context Audit
    let sva = &r.save_target_audit;
    out.push_str(&format!(
        "\n--- Save Target & Trigger Audit (Wave 13 Surface 4: entries={}, review_flags={}, prebundled_vfs_saves={}) ---\n",
        sva.entries.len(),
        sva.review_flags.len(),
        sva.prebundled_save_files.len(),
    ));
    for (k, u) in &sva.prebundled_save_files {
        out.push_str(&format!(
            "  [prebundled_save] {k:<44} | games={:2} hits={:5} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }
    for (k, u) in &sva.entries {
        out.push_str(&format!(
            "  [save_target] {k:<48} | games={:2} hits={:5} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }
    for (k, u) in &sva.review_flags {
        out.push_str(&format!(
            "  ~ [save_flag] {k:<48} | games={:2} hits={:5} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample
        ));
    }

    // Proactive Audio Codec/Container Coverage Audit
    let aca = &r.audio_codec_audit;
    out.push_str(&format!(
        "\n--- Audio Codec/Container Coverage Audit (supported_exts={}, unsupported_exts={}) ---\n",
        aca.supported_extensions.len(),
        aca.unsupported_extensions.len(),
    ));
    for (ext, u) in &aca.supported_extensions {
        out.push_str(&format!(
            "  [audio_supported]   .{ext:<10} | games={:2} hits={:6} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample,
        ));
    }
    for (ext, u) in &aca.unsupported_extensions {
        out.push_str(&format!(
            "  ! [unsupported_audio] .{ext:<10} | games={:2} hits={:6} | sample: {} | in: {}\n",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games),
        ));
    }

    // Proactive Video Container Browser-Compatibility Audit
    let vca = &r.video_compat_audit;
    out.push_str(&format!(
        "\n--- Video Container Browser-Compatibility Audit (browser_native_exts={}, browser_incompatible_exts={}) ---\n",
        vca.browser_native.len(),
        vca.browser_incompatible.len(),
    ));
    for (ext, u) in &vca.browser_native {
        out.push_str(&format!(
            "  [video_browser_native] .{ext:<10} | games={:2} hits={:6} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample,
        ));
    }
    for (ext, u) in &vca.browser_incompatible {
        out.push_str(&format!(
            "  ! [browser_incompatible_video] .{ext:<10} | games={:2} hits={:6} | sample: {} | in: {}\n",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games),
        ));
    }

    // Permanent WOLF 3.x Differential Compatibility Audit (`cmp-3x`)
    let w3x = &r.wolf3x_compat_audit;
    out.push_str(&format!(
        "\n--- WOLF 3.x Differential Compatibility Signals (cmp-3x: signal_classes={}) ---\n",
        w3x.signals.len(),
    ));
    for (k, u) in &w3x.signals {
        out.push_str(&format!(
            "  [cmp3x_signal] {k:<44} | games={:2} hits={:5} | sample: {}\n",
            u.games.len(),
            u.hits,
            u.sample,
        ));
    }

    out
}

/// Representative ASCII + CJK glyphs audited for vertical metrics & top clipping (Rule 1).
const FONT_AUDIT_SAMPLE_CHARS: &[char] = &[
    'A', 'E', 'H', 'M', 'W', '0', '8', 'g', 'j', 'p', 'y', 'あ', 'ア', '漢', '字', '開', '始',
    '永', '遊', '戲', '！',
];
const FONT_AUDIT_SIZES: &[u32] = &[16, 20, 32];

fn is_vfs_font_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".ttc")
        || lower.ends_with(".ttf.wolfx")
        || lower.ends_with(".otf.wolfx")
        || lower.ends_with(".ttc.wolfx")
}

/// Audits all `.ttf`/`.otf`/`.ttc`/`.wolfx` font faces inside `vfs` for vertical metrics integrity
/// (Permanent Audit Rule 1: `y_max <= ascender` no top clipping + balanced top/bottom padding).
pub fn audit_vfs_fonts(summary: &mut FontAuditSummary, game_label: &str, vfs: &WolfVfs) {
    for entry in vfs.entries() {
        if !is_vfs_font_path(&entry.path) {
            continue;
        }
        summary.font_files_scanned += 1;
        let bytes = match vfs.read_wolfx(&entry.path, &[]) {
            Ok(b) => b,
            Err(err) => {
                summary.load_errors.push(format!(
                    "{game_label}:{}: read/decrypt failed: {err}",
                    entry.path
                ));
                continue;
            }
        };
        audit_font_bytes(summary, game_label, &entry.path, bytes);
    }
}

/// Audits a single raw font file blob (`.ttf`/`.otf`/`.ttc`) across all contained faces.
pub fn audit_font_bytes(
    summary: &mut FontAuditSummary,
    game_label: &str,
    path: &str,
    bytes: Vec<u8>,
) {
    let mut bank = FontBank::new();
    let ids = match bank.register_font_bytes(bytes) {
        Ok(ids) => ids,
        Err(err) => {
            summary
                .load_errors
                .push(format!("{game_label}:{path}: font register failed: {err}"));
            return;
        }
    };

    for (face_index, id) in ids.into_iter().enumerate() {
        summary.faces_scanned += 1;
        let families = bank.family_names(id).to_vec();
        let selector = FontSelector::Id(id);

        let mut worst_min_y = i32::MAX;
        let mut worst_top_char: Option<String> = None;
        let mut worst_bottom_overflow = 0i32;
        let mut worst_size_px = 20u32;
        let mut ref_ascent = 0.0f32;
        let mut ref_descent = 0.0f32;
        let mut ref_cell_height = 0u32;
        let mut sample_chars_tested = 0usize;
        let mut clipped_issues = Vec::new();
        let mut balance_issues = Vec::new();

        for &size_px in FONT_AUDIT_SIZES {
            let Ok(metrics) = bank.measure_text("A", selector, size_px, 0.0) else {
                continue;
            };
            if size_px == 20 || ref_cell_height == 0 {
                ref_ascent = metrics.ascent;
                ref_descent = metrics.descent;
                ref_cell_height = metrics.cell_height;
            }
            let baseline_y = metrics.ascent.round() as i32;
            let logical_h = (metrics.ascent - metrics.descent)
                .round()
                .max(size_px as f32)
                .max(1.0) as i32;

            // Capture `.notdef` signature using U+FFFE so absent glyphs (e.g. CJK in a Latin-only
            // font) are never confused with supported glyphs.
            let notdef = bank.rasterize_glyph('\u{FFFE}', selector, size_px).ok();

            let mut size_min_y = i32::MAX;
            let mut size_worst_ch: Option<char> = None;
            let mut size_bot_ovf = 0i32;

            for &ch in FONT_AUDIT_SAMPLE_CHARS {
                let Ok(glyph) = bank.rasterize_glyph(ch, selector, size_px) else {
                    continue;
                };
                if glyph.width == 0 || glyph.height == 0 {
                    continue;
                }
                if let Some(ref nd) = notdef
                    && nd.width == glyph.width
                    && nd.height == glyph.height
                    && nd.left == glyph.left
                    && nd.top == glyph.top
                    && nd.coverage == glyph.coverage
                {
                    continue;
                }
                if size_px == 20 {
                    sample_chars_tested += 1;
                }
                let glyph_top_y = baseline_y.saturating_add(glyph.top);
                let glyph_bot_y = glyph_top_y.saturating_add(glyph.height as i32);
                if glyph_top_y < size_min_y {
                    size_min_y = glyph_top_y;
                    size_worst_ch = Some(ch);
                }
                let bot_ovf = glyph_bot_y.saturating_sub(logical_h).max(0);
                if bot_ovf > size_bot_ovf {
                    size_bot_ovf = bot_ovf;
                }
            }

            if size_min_y < worst_min_y {
                worst_min_y = size_min_y;
                worst_top_char = size_worst_ch.map(|c| c.to_string());
                worst_size_px = size_px;
            }
            if size_bot_ovf > worst_bottom_overflow {
                worst_bottom_overflow = size_bot_ovf;
            }

            // Allow 1px subpixel anti-aliasing floor tolerance (`min_y == -1`), flag `<= -2` as
            // genuine top clipping (`y_max > ascender`).
            if size_min_y <= -2 {
                clipped_issues.push(format!(
                    "@{size_px}px top_clip min_y={size_min_y} (char={size_worst_ch:?}, baseline_y={baseline_y})"
                ));
            }
        }

        if worst_min_y == i32::MAX {
            worst_min_y = 0;
        }
        let total_h = ref_ascent - ref_descent;
        let ascent_ratio = if total_h > 0.0 {
            ref_ascent / total_h
        } else {
            0.0
        };
        if ref_ascent <= 0.0 || total_h <= 0.0 {
            clipped_issues.push(format!(
                "invalid vertical metrics ascent={ref_ascent:.2} descent={ref_descent:.2}"
            ));
        } else {
            if !(0.50..=0.98).contains(&ascent_ratio) {
                balance_issues.push(format!(
                    "imbalanced ascent_ratio={ascent_ratio:.2} (expected 0.50..=0.98)"
                ));
            }
            if !(20.0 * 0.70..=20.0 * 1.60).contains(&total_h) {
                balance_issues.push(format!(
                    "unusual vertical span @20px total_h={total_h:.2} (cell={ref_cell_height})"
                ));
            }
            if worst_bottom_overflow > 6 {
                balance_issues.push(format!(
                    "descender overflow max_bottom_overflow={worst_bottom_overflow}px"
                ));
            }
        }

        if !clipped_issues.is_empty() {
            let mut issues = clipped_issues;
            issues.extend(balance_issues);
            summary.clipped_faces.push(FontMetricsAuditEntry {
                game: game_label.to_owned(),
                path: path.to_owned(),
                face_index,
                family_names: families,
                size_px: worst_size_px,
                ascent: ref_ascent,
                descent: ref_descent,
                cell_height: ref_cell_height,
                sample_chars_tested,
                min_glyph_y: worst_min_y,
                max_bottom_overflow: worst_bottom_overflow,
                worst_top_char,
                ascent_ratio,
                issues,
            });
        } else if !balance_issues.is_empty() {
            summary.unbalanced_faces.push(FontMetricsAuditEntry {
                game: game_label.to_owned(),
                path: path.to_owned(),
                face_index,
                family_names: families,
                size_px: 20,
                ascent: ref_ascent,
                descent: ref_descent,
                cell_height: ref_cell_height,
                sample_chars_tested,
                min_glyph_y: worst_min_y,
                max_bottom_overflow: worst_bottom_overflow,
                worst_top_char,
                ascent_ratio,
                issues: balance_issues,
            });
        } else {
            summary.healthy_faces += 1;
        }
    }
}

/// Checks whether a normalized WOLF asset path (or its `.wolfx` encrypted counterpart) exists in VFS.
fn vfs_asset_exists(vfs: &WolfVfs, raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return true;
    }
    let norm = trimmed.replace('\\', "/");
    let norm = norm.trim_start_matches("./").trim_start_matches('/');
    if norm.is_empty() {
        return true;
    }
    if vfs.exists(norm) {
        return true;
    }
    if !norm.to_ascii_lowercase().ends_with(".wolfx") && vfs.exists(&format!("{norm}.wolfx")) {
        return true;
    }
    false
}

/// Parses `BasicData/EncodedIconList.*` if present in `vfs`, returning `icon_id -> BasicData/<file>`.
fn load_encoded_icon_list(vfs: &WolfVfs, encoding: TextEncoding) -> BTreeMap<u32, String> {
    let mut map = BTreeMap::new();
    let list_entry = vfs.entries().into_iter().find(|e| {
        let lower = e.path.replace('\\', "/").to_ascii_lowercase();
        let stripped = lower.strip_prefix("data/").unwrap_or(&lower);
        stripped.starts_with("basicdata/encodediconlist")
    });
    let Some(entry) = list_entry else {
        return map;
    };
    let Ok(bytes) = vfs.read_basic_data_auto(&entry.path) else {
        return map;
    };
    let text = decode_text_lossy(&bytes, encoding);
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() {
            continue;
        }
        let norm = line.replace('\\', "/");
        let base = norm.rsplit('/').next().unwrap_or(&norm);
        // Native WOLF Game.exe (`0x41B912`): `icon<digits>.*` -> atoi(name[4..])
        let lower_base = base.to_ascii_lowercase();
        let Some(rest) = lower_base.strip_prefix("icon") else {
            continue;
        };
        let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            continue;
        }
        let Ok(icon_id) = rest[..digit_len].parse::<u32>() else {
            continue;
        };
        let path = if norm.contains('/') {
            norm
        } else {
            format!("BasicData/{norm}")
        };
        map.entry(icon_id).or_insert(path);
    }
    map
}

fn decode_text_lossy(bytes: &[u8], encoding: TextEncoding) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    WolfString::from_raw(bytes.to_vec(), Span::new(0, bytes.len()), encoding, false).text
}

struct AssetAuditContext<'a> {
    game_label: &'a str,
    vfs: &'a WolfVfs,
    encoded_icons: BTreeMap<u32, String>,
    /// `true` when the game ships any `BasicData/icon*` file or `EncodedIconList.*` entry.
    /// Games with zero icon assets in `BasicData/` often retain unused default WOLF BasicSystem
    /// RPG item templates (`UserDB[2..=4]`) referencing `\i[N]`.
    has_any_icon_assets: bool,
    seen_tilesets: BTreeSet<String>,
    seen_parallaxes: BTreeSet<String>,
    seen_icons: BTreeSet<u32>,
    seen_inline_images: BTreeSet<String>,
    seen_static_files: BTreeSet<String>,
}

impl<'a> AssetAuditContext<'a> {
    fn new(game_label: &'a str, vfs: &'a WolfVfs, encoding: TextEncoding) -> Self {
        let encoded_icons = load_encoded_icon_list(vfs, encoding);
        let has_any_icon_assets = !encoded_icons.is_empty()
            || vfs.entries().iter().any(|e| {
                let lower = e.path.replace('\\', "/").to_ascii_lowercase();
                let stripped = lower.strip_prefix("data/").unwrap_or(&lower);
                stripped.starts_with("basicdata/icon")
            });
        Self {
            game_label,
            vfs,
            encoded_icons,
            has_any_icon_assets,
            seen_tilesets: BTreeSet::new(),
            seen_parallaxes: BTreeSet::new(),
            seen_icons: BTreeSet::new(),
            seen_inline_images: BTreeSet::new(),
            seen_static_files: BTreeSet::new(),
        }
    }

    fn verify_encoded_icon_list(&mut self, audit: &mut AssetReachabilityAudit) {
        for (&icon_id, path) in &self.encoded_icons {
            let check_path = strip_inline_image_tag_for_reachability(path).unwrap_or(path);
            audit.inline_icon_refs_checked += 1;
            if !vfs_asset_exists(self.vfs, check_path) {
                audit.missing_inline_icons.push(AssetReachabilityIssue {
                    game: self.game_label.to_owned(),
                    category: "encoded_icon_list".to_owned(),
                    asset_path: path.clone(),
                    source: format!("BasicData/EncodedIconList (icon_id={icon_id})"),
                });
            }
        }
    }

    fn check_tileset_image(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        raw_path: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = trimmed.replace('\\', "/").to_ascii_lowercase();
        if !self.seen_tilesets.insert(key) {
            return;
        }
        audit.tileset_refs_checked += 1;
        let exists = vfs_asset_exists(self.vfs, trimmed)
            || (!trimmed.contains('/')
                && !trimmed.contains('\\')
                && vfs_asset_exists(self.vfs, &format!("MapChip/{trimmed}")));
        if !exists {
            audit.missing_tilesets.push(AssetReachabilityIssue {
                game: self.game_label.to_owned(),
                category: "tileset".to_owned(),
                asset_path: trimmed.to_owned(),
                source: source_fn(),
            });
        }
    }

    fn audit_sysdb_parallax(&mut self, audit: &mut AssetReachabilityAudit, sys_db: &Database) {
        let Some(map_type) = sys_db.types.first() else {
            return;
        };
        let bg_type = sys_db.types.get(13);

        for (map_id, row) in map_type.rows.iter().enumerate() {
            let map_file = row.strings.first().map(|s| s.text.trim()).unwrap_or("");
            if map_file.is_empty() || !vfs_asset_exists(self.vfs, map_file) {
                continue;
            }
            let bg_id = row.integers.get(3).copied().unwrap_or(-1);
            let bg_path: Option<String> = if bg_id == -3 {
                row.strings
                    .get(3)
                    .and_then(|s| s.text.lines().next())
                    .map(|l| l.trim().to_owned())
                    .filter(|l| !l.is_empty())
            } else if bg_id >= 0 {
                bg_type
                    .and_then(|t| t.rows.get(bg_id as usize))
                    .and_then(|r| r.strings.first())
                    .map(|s| s.text.trim().to_owned())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            let Some(path) = bg_path else {
                continue;
            };
            let key = path.replace('\\', "/").to_ascii_lowercase();
            if !self.seen_parallaxes.insert(key) {
                continue;
            }
            audit.parallax_refs_checked += 1;
            let exists = vfs_asset_exists(self.vfs, &path)
                || (!path.contains('/')
                    && !path.contains('\\')
                    && vfs_asset_exists(self.vfs, &format!("Picture/{path}")));
            if !exists {
                audit.missing_parallaxes.push(AssetReachabilityIssue {
                    game: self.game_label.to_owned(),
                    category: "parallax".to_owned(),
                    asset_path: path,
                    source: format!("SysDB[0] map#{map_id} ({map_file}) bg_id={bg_id}"),
                });
            }
        }
    }

    fn check_inline_icon_id(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        icon_id: u32,
        source_fn: impl FnOnce() -> String,
    ) {
        if !self.seen_icons.insert(icon_id) {
            return;
        }
        audit.inline_icon_refs_checked += 1;
        if let Some(mapped) = self.encoded_icons.get(&icon_id) {
            let check_path = strip_inline_image_tag_for_reachability(mapped).unwrap_or(mapped);
            if vfs_asset_exists(self.vfs, check_path) {
                return;
            }
        }
        let candidates = [
            format!("BasicData/icon{icon_id}.png"),
            format!("BasicData/icon{icon_id:03}.png"),
            format!("BasicData/icon{icon_id:04}.png"),
            format!("BasicData/icon{icon_id}.bmp"),
            format!("BasicData/icon{icon_id:03}.bmp"),
        ];
        if candidates.iter().any(|c| vfs_asset_exists(self.vfs, c)) {
            return;
        }
        audit.missing_inline_icons.push(AssetReachabilityIssue {
            game: self.game_label.to_owned(),
            category: "inline_icon".to_owned(),
            asset_path: format!("\\i[{icon_id}]"),
            source: source_fn(),
        });
    }

    fn check_inline_image_path(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        raw_arg: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let Some(stripped) = strip_inline_image_tag_for_reachability(raw_arg) else {
            return;
        };
        if stripped.is_empty()
            || stripped.starts_with('<')
            || stripped.contains('\n')
            || stripped.contains('\r')
            || contains_wolf_var_escape(stripped)
        {
            return;
        }
        let norm = stripped.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        if lower.starts_with("save/") || lower.starts_with("data/save/") || !lower.contains('.') {
            return;
        }
        if !self.seen_inline_images.insert(lower) {
            return;
        }
        audit.inline_icon_refs_checked += 1;
        if !vfs_asset_exists(self.vfs, &norm) {
            audit.missing_inline_icons.push(AssetReachabilityIssue {
                game: self.game_label.to_owned(),
                category: "inline_image".to_owned(),
                asset_path: norm,
                source: source_fn(),
            });
        }
    }

    fn scan_text_for_static_icons(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        text: &str,
        source: &str,
        check_icon_ids: bool,
    ) {
        if check_icon_ids {
            let bytes = text.as_bytes();
            let mut i = 0;
            while i + 3 < bytes.len() {
                if bytes[i] == b'\\' {
                    if bytes[i + 1] == b'\\' {
                        i += 2;
                        continue;
                    }
                    let icon_prefix =
                        if (bytes[i + 1] == b'i' || bytes[i + 1] == b'I') && bytes[i + 2] == b'[' {
                            Some((3usize, "\\i"))
                        } else if i + 4 < bytes.len()
                            && (bytes[i + 1] == b'i' || bytes[i + 1] == b'I')
                            && bytes[i + 2] == b'S'
                            && bytes[i + 3] == b'['
                        {
                            Some((4usize, "\\iS"))
                        } else {
                            None
                        };
                    if let Some((plen, label)) = icon_prefix {
                        let start = i + plen;
                        if let Some(rel_end) = text[start..].find(']') {
                            let inner = text[start..start + rel_end].trim();
                            if !inner.is_empty()
                                && inner.bytes().all(|b| b.is_ascii_digit())
                                && let Ok(icon_id) = inner.parse::<u32>()
                            {
                                self.check_inline_icon_id(audit, icon_id, || {
                                    format!("{source}:{label}[{icon_id}]")
                                });
                            }
                            i = start + rel_end + 1;
                            continue;
                        }
                    }
                }
                i += 1;
            }
        }
        if text.contains("\\img[") || text.contains("\\imgS[") {
            for_each_inline_img_arg(text, |arg| {
                self.check_inline_image_path(audit, arg, || format!("{source}:\\img[{arg}]"));
            });
        }
    }

    fn scan_database_inline_icons(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        kind: &str,
        db: &Database,
    ) {
        // Gate DB-table `\i[N]`/`\iS[N]` checks on `has_any_icon_assets` (games without any
        // `BasicData/icon*` often retain unused WOLF BasicSystem RPG template rows); explicit
        // `\img[...]` / `\imgS[...]` paths are always checked with `<CUT>`/`<DIV>`/`<ANIME>` stripped.
        let check_icon_ids = self.has_any_icon_assets;
        for (ti, ty) in db.types.iter().enumerate() {
            for (ri, row) in ty.rows.iter().enumerate() {
                for (si, s) in row.strings.iter().enumerate() {
                    let has_icon = check_icon_ids
                        && (s.text.contains("\\i[")
                            || s.text.contains("\\I[")
                            || s.text.contains("\\iS[")
                            || s.text.contains("\\IS["));
                    let has_img = s.text.contains("\\img[") || s.text.contains("\\imgS[");
                    if has_icon || has_img {
                        let src = format!("{kind}[{ti}][{ri}].s{si}");
                        self.scan_text_for_static_icons(audit, &s.text, &src, check_icon_ids);
                    }
                }
            }
        }
    }

    fn check_static_file(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        category: &str,
        raw_path: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let trimmed = raw_path.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('<')
            || trimmed.contains('\n')
            || trimmed.contains('\r')
            || trimmed.contains('\\')
        {
            return;
        }
        let norm = trimmed.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        // Skip runtime-generated Save/ files and bare strings without file extensions.
        if lower.starts_with("save/") || lower.starts_with("data/save/") || !lower.contains('.') {
            return;
        }
        let key = format!("{category}:{lower}");
        if !self.seen_static_files.insert(key) {
            return;
        }
        audit.static_file_refs_checked += 1;
        if !vfs_asset_exists(self.vfs, &norm) {
            audit.missing_static_files.push(AssetReachabilityIssue {
                game: self.game_label.to_owned(),
                category: category.to_owned(),
                asset_path: trimmed.to_owned(),
                source: source_fn(),
            });
        }
    }

    fn audit_command_assets(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        loc_prefix: &str,
        ci: usize,
        cmd: &RawCommand,
    ) {
        let op = cmd.opcode;
        // Scan static literal `\i[N]`/`\iS[N]` and `\img[...]`/`\imgS[...]` (with `<CUT>`/`<DIV>`/`<ANIME>` stripped).
        if matches!(op, 101 | 102 | 122 | 150) {
            let src = format!("{loc_prefix}[{ci}](op={op})");
            for s in &cmd.strings {
                if s.text.contains("\\i[")
                    || s.text.contains("\\I[")
                    || s.text.contains("\\iS[")
                    || s.text.contains("\\IS[")
                    || s.text.contains("\\img[")
                    || s.text.contains("\\imgS[")
                {
                    self.scan_text_for_static_icons(audit, &s.text, &src, true);
                }
            }
        }

        // Static file references:
        // - op=150: Show Picture (operation == 0) from File (variant == 0) or Window skin (variant == 3)
        // - op=122: Read File into String (flags & 0x0F00 == 0x0500, excluding <<GET_FILE_EXIST>> probes)
        // - op=290: Screen Mask from Image (mode 5 or 6)
        match op {
            150 => {
                let flags = cmd.args.first().copied().unwrap_or(0) as u32;
                let operation = flags & 0x0F;
                let variant = (flags >> 4) & 0x0F;
                if operation == 0
                    && matches!(variant, 0 | 3)
                    && let Some(s) = cmd.strings.first()
                {
                    let raw = s.text.trim();
                    let path_candidate = strip_150_cut_prefix(raw).unwrap_or(raw).trim();
                    // Note: Windows relative paths in WOLF may use backslashes as path separators
                    // (`Picture\foo.png`) vs WOLF escapes (`\s[0]`, `\cself[0]`). Only skip when
                    // the string contains a WOLF variable/text escape pattern (`\...[`).
                    if !contains_wolf_var_escape(path_candidate) {
                        self.check_static_path_allow_backslash(
                            audit,
                            "picture_150",
                            path_candidate,
                            || format!("{loc_prefix}[{ci}]:op=150"),
                        );
                    }
                }
            }
            122 => {
                let flags = cmd.args.get(1).copied().unwrap_or(0) as u32;
                // Only plain file-read `0x0500` (`(flags & 0xF0F00) == 0x0500`) reads a path;
                // `0x40500` (`flags & 0xF0000 == 0x40000`) is regex capture-group extraction!
                if (flags & 0xF0F00) == 0x0500
                    && let Some(s) = cmd.strings.first()
                {
                    let raw = s.text.trim();
                    if !raw.starts_with("<<") && !contains_wolf_var_escape(raw) {
                        self.check_static_path_allow_backslash(audit, "file_read_122", raw, || {
                            format!("{loc_prefix}[{ci}]:op=122(0x500)")
                        });
                    }
                }
            }
            290 => {
                let flags = cmd.args.first().copied().unwrap_or(0) as u32;
                let mode = (flags >> 4) & 0xFF;
                if matches!(mode, 5 | 6)
                    && let Some(s) = cmd.strings.first()
                {
                    let raw = s.text.trim();
                    if !contains_wolf_var_escape(raw) {
                        self.check_static_path_allow_backslash(
                            audit,
                            "screen_mask_290",
                            raw,
                            || format!("{loc_prefix}[{ci}]:op=290"),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn check_static_path_allow_backslash(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        category: &str,
        raw_path: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let norm = raw_path.trim().replace('\\', "/");
        self.check_static_file(audit, category, &norm, source_fn);
    }
}

fn contains_wolf_var_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_alphanumeric() && j - i <= 8 {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'[' {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use wolf_data::{MoveData, Span, WolfString};

    fn ws(s: &str) -> WolfString {
        WolfString::from_raw(
            s.as_bytes().to_vec(),
            Span::new(0, s.len()),
            TextEncoding::Utf8,
            true,
        )
    }

    fn cmd(
        opcode: u32,
        args: Vec<i32>,
        strings: Vec<&str>,
        movement: Option<MoveData>,
    ) -> RawCommand {
        RawCommand {
            span: Span::new(0, 0),
            opcode,
            indent: 0,
            args,
            strings: strings.into_iter().map(ws).collect(),
            extension: None,
            movement: movement.map(Box::new),
            terminator: 0,
        }
    }

    #[test]
    fn scans_opcodes_routes_sysvars_actor_props_and_text_codes() {
        let mut r = AuditReport::default();
        let cmds = [
            // op=121: Sys[13] -> ActorProp[0], plus Sys[28] read
            cmd(121, vec![9_180_000, 9_000_013, 9_000_028, 0], vec![], None),
            // op=122: write HighSysVar 9_900_062 with text codes
            cmd(
                122,
                vec![9_900_062, 0],
                vec!["\\wE[3]\\c[1]\\r[漢字,かんじ]"],
                None,
            ),
            // op=130: player transfer with transition flags=32
            cmd(130, vec![-1, 10, 12, 5, 32], vec![], None),
            // op=201: route with rc=53 (approach event) and rc=54 (approach coord)
            cmd(
                201,
                vec![-2],
                vec![],
                Some(MoveData {
                    unknown: [0; 5],
                    flags: 2,
                    routes: vec![
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 53,
                            args: vec![4],
                        },
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 54,
                            args: vec![8, 9],
                        },
                    ],
                }),
            ),
        ];

        for (idx, c) in cmds.iter().enumerate() {
            audit_command(&mut r, "Synthetic.zip", "CE#0", idx, c);
        }

        assert_eq!(r.commands_scanned, 4);
        assert_eq!(r.routes_scanned, 2);
        assert!(r.sys_vars_read.contains_key(&13));
        assert!(r.sys_vars_read.contains_key(&28));
        assert!(r.actor_props_write.contains_key(&0));
        assert!(r.high_sys_vars_write.contains_key(&9_900_062));
        assert!(r.route_opcodes.contains_key(&53));
        assert!(r.route_opcodes.contains_key(&54));
        assert!(r.text_control_codes.contains_key("\\wE[]"));
        assert!(r.text_control_codes.contains_key("\\c[]"));
        assert!(r.text_control_codes.contains_key("\\r[]"));
        let sub130 = r.opcode_submodes.get(&130).unwrap();
        assert!(sub130.contains_key("target=player(-1),a4=Some(32),argc=5"));
    }

    #[test]
    fn rule2_asset_reachability_checks_tilesets_parallax_icons_and_static_files() {
        use std::sync::Arc;
        use wolf_data::{DatabaseRow, DatabaseType, TileSet};
        use wolf_vfs::{MemorySource, RandomAccessSource};

        let mut vfs = WolfVfs::new();
        let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![
            (
                "Data/MapData/Map001.mps".to_owned(),
                Arc::new(MemorySource::new(vec![0; 16])),
            ),
            (
                "Data/MapChip/base_ok.png".to_owned(),
                Arc::new(MemorySource::new(vec![1; 8])),
            ),
            (
                "Data/Picture/bg_ok.png".to_owned(),
                Arc::new(MemorySource::new(vec![1; 8])),
            ),
            (
                "Data/Picture/pic_ok.png".to_owned(),
                Arc::new(MemorySource::new(vec![1; 8])),
            ),
            (
                "Data/BasicData/EncodedIconList.txt".to_owned(),
                Arc::new(MemorySource::new(b"icon5.png\r\nicon77.png\r\n".to_vec())),
            ),
            (
                "Data/BasicData/icon5.png".to_owned(),
                Arc::new(MemorySource::new(vec![1; 8])),
            ),
            (
                "Data/txt/0001.txt".to_owned(),
                Arc::new(MemorySource::new(b"hello".to_vec())),
            ),
        ];
        vfs.mount_package_sources(sources).expect("mount sources");

        let mut audit = AssetReachabilityAudit::default();
        let mut ctx = AssetAuditContext::new("Synthetic.zip", &vfs, TextEncoding::Utf8);
        ctx.verify_encoded_icon_list(&mut audit);
        // icon5.png exists, icon77.png is missing from EncodedIconList
        assert_eq!(audit.missing_inline_icons.len(), 1);
        assert_eq!(
            audit.missing_inline_icons[0].asset_path,
            "BasicData/icon77.png"
        );

        // Tileset checks: base_ok exists, autotile missing
        ctx.check_tileset_image(&mut audit, "MapChip/base_ok.png", || "m1:base".into());
        ctx.check_tileset_image(&mut audit, "MapChip/auto_missing.png", || "m1:auto".into());
        assert_eq!(audit.missing_tilesets.len(), 1);
        assert_eq!(
            audit.missing_tilesets[0].asset_path,
            "MapChip/auto_missing.png"
        );

        // SysDB parallax: map0 uses SysDB[13][0] = Picture/bg_ok.png (ok),
        // map1 uses bg_id=-3 custom strings[3] = Picture/bg_missing.png (missing)
        let mut sys_types = Vec::new();
        for _ in 0..14 {
            sys_types.push(DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: Vec::new(),
                rows: Vec::new(),
            });
        }
        sys_types[0].rows.push(DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![0, 0, 0, 0],
            strings: vec![ws("MapData/Map001.mps")],
        });
        sys_types[0].rows.push(DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![0, 0, 0, -3],
            strings: vec![
                ws("MapData/Map001.mps"),
                ws(""),
                ws(""),
                ws("Picture/bg_missing.png\nignored_line2"),
            ],
        });
        sys_types[13].rows.push(DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![],
            strings: vec![ws("Picture/bg_ok.png")],
        });
        let sys_db = Database {
            version: 0xC3,
            compressed: false,
            is_utf8: true,
            had_guidelines_notice: false,
            types: sys_types,
            terminator: 0xC3,
        };
        ctx.audit_sysdb_parallax(&mut audit, &sys_db);
        assert_eq!(audit.parallax_refs_checked, 2);
        assert_eq!(audit.missing_parallaxes.len(), 1);
        assert_eq!(
            audit.missing_parallaxes[0].asset_path,
            "Picture/bg_missing.png"
        );

        // Commands: \i[5] ok via EncodedIconList, \i[99] missing;
        // op=150 static file ok/missing + dynamic \s[0] skipped;
        // op=122 0x500 static file ok/missing + <<GET_FILE_EXIST>> & Save/ skipped.
        let cmds = [
            cmd(101, vec![], vec!["\\i[5] ok and \\i[99] missing"], None),
            cmd(150, vec![0], vec!["Picture\\pic_ok.png"], None),
            cmd(150, vec![0], vec!["Picture\\pic_missing.png"], None),
            cmd(150, vec![0], vec!["Picture\\dyn_\\s[0].png"], None),
            cmd(122, vec![3_000_000, 0x500], vec!["Data/txt/0001.txt"], None),
            cmd(
                122,
                vec![3_000_000, 0x500],
                vec!["Data/txt/absent.txt"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x500],
                vec!["<<GET_FILE_EXIST>>Data/txt/probe.txt"],
                None,
            ),
            cmd(122, vec![3_000_000, 0x500], vec!["Save/runtime.sav"], None),
        ];
        for (i, c) in cmds.iter().enumerate() {
            ctx.audit_command_assets(&mut audit, "CE#0", i, c);
        }
        assert!(
            audit
                .missing_inline_icons
                .iter()
                .any(|x| x.asset_path == "\\i[99]")
        );
        assert_eq!(audit.missing_static_files.len(), 2);
        assert!(
            audit
                .missing_static_files
                .iter()
                .any(|x| x.asset_path == "Picture/pic_missing.png")
        );
        assert!(
            audit
                .missing_static_files
                .iter()
                .any(|x| x.asset_path == "Data/txt/absent.txt")
        );
        let _ = TileSet {
            span: Span::new(0, 0),
            name: ws(""),
            images: Vec::new(),
            tags: Vec::new(),
            flags_marker: 0,
            flags: Vec::new(),
        };
    }

    #[test]
    fn rule1_font_audit_detects_invalid_and_valid_fonts() {
        let mut summary = FontAuditSummary::default();
        audit_font_bytes(
            &mut summary,
            "TestGame.zip",
            "Font/corrupt.ttf",
            vec![0, 1, 2, 3],
        );
        assert_eq!(summary.load_errors.len(), 1);
        assert!(summary.has_failures());

        let healthy_ttf = crate::boot::synthetic_test_ttf_for_tests("AuditHealthyFont", 'A');
        let mut ok_summary = FontAuditSummary::default();
        audit_font_bytes(&mut ok_summary, "TestGame.zip", "Font/ok.ttf", healthy_ttf);
        assert_eq!(ok_summary.faces_scanned, 1);
        assert_eq!(ok_summary.healthy_faces, 1);
        assert!(ok_summary.clipped_faces.is_empty());
        assert!(!ok_summary.has_failures());
    }

    #[test]
    fn rule4_param_domain_audit_tracks_bounds_real_math_and_return_to_title() {
        let mut r = AuditReport::default();
        let cmds = [
            // op=290 0xC0 scale effect with 0% and negative -100% flip (accepted in wolf-core)
            cmd(290, vec![0xc0, 10, 5, 5, 0, -100, 0], vec![], None),
            // op=290 0x02 map zoom 0% (accepted in wolf-core)
            cmd(290, vec![0x02, 20, 0, 0, 320, 240, 0], vec![], None),
            // op=290 0x1c0 draw priority (accepted in WOLF 3.50 & wolf-core)
            cmd(290, vec![0x1c0, 0, 10, 10, 1, 0, 0, 0], vec![], None),
            // op=290 0x1d0 beyond WOLF 3.50 max effect -> hard violation
            cmd(290, vec![0x1d0, 0, 10, 10, 1, 0, 0, 0], vec![], None),
            // op=290 invalid screen mask mode 99 -> hard violation
            cmd(290, vec![(99 << 4) | 3, 0, 0, 0, 0, 0, 0], vec![], None),
            // op=150 invalid blend 9 -> hard violation
            cmd(
                150,
                vec![9 << 8, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["Picture/a.png"],
                None,
            ),
            // op=121 flags=0x3302 (real-number mode bin=3 Div, upd=3 Mul)
            cmd(121, vec![1_600_034, 1_600_080, 100, 0x3302], vec![], None),
            // op=174 ReturnToTitle
            cmd(174, vec![], vec![], None),
        ];
        for (i, c) in cmds.iter().enumerate() {
            audit_command(&mut r, "Synthetic.zip", "CE#165", i, c);
        }
        r.finalize_derived_audits();

        let pa = &r.param_domain_audit;
        let sx = pa.domains.get("290[0xc0]:scale_x").unwrap();
        assert_eq!(sx.zero_hits, 1);
        let sy = pa.domains.get("290[0xc0]:scale_y").unwrap();
        assert_eq!(sy.negative_hits, 1);
        assert_eq!(sy.min, -100);
        let mz = pa.domains.get("290[0x02]:map_zoom_pct").unwrap();
        assert_eq!(mz.zero_hits, 1);
        let dp = pa.domains.get("290[0x1c0]:draw_priority").unwrap();
        assert_eq!(dp.max, 1);
        assert_eq!(pa.violations.len(), 3);
        assert!(pa.has_violations());
        assert!(!r.passed_invariants());
        assert!(pa.real_math_121.contains_key("bin=0x3,upd=0x3"));
        assert_eq!(pa.return_to_title_174.hits, 1);
    }

    #[test]
    fn rule5_sys_and_syss_uninitialized_read_audit_and_121_literal_masks() {
        let mut r = AuditReport::default();
        let cmds = [
            // Populated Sys[3] read (no write) -> NOT flagged as uninitialized
            cmd(121, vec![2_000_000, 9_000_003, 0, 0], vec![], None),
            // Unpopulated Sys[199] read WITHOUT write -> FLAGGED!
            cmd(121, vec![2_000_001, 9_000_199, 0, 0x02], vec![], None),
            // Unpopulated Sys[188] written AND read in same game -> NOT flagged as read-without-write!
            cmd(121, vec![9_000_188, 1, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![2_000_002, 9_000_188, 0, 0], vec![], None),
            // Literal LHS (0x04) holding 9_000_077 must NOT be treated as a Sys[77] read
            cmd(
                121,
                vec![2_000_003, 9_000_077, 0, 0x04 | 0x08],
                vec![],
                None,
            ),
            // Populated SysS[40] read + unpopulated SysS[99] read via op=122 & \sysS[98] escape
            cmd(122, vec![3_000_000, 0x0100, 9_900_040], vec![], None),
            cmd(122, vec![3_000_001, 0x0100, 9_900_099], vec![], None),
            cmd(101, vec![], vec!["val=\\sysS[98]"], None),
        ];
        for (i, c) in cmds.iter().enumerate() {
            audit_command(&mut r, "Synthetic.zip", "CE#0", i, c);
        }
        r.finalize_derived_audits();

        assert!(!r.sys_vars_read.contains_key(&77));
        assert_eq!(classify_wolf_core_sys_var(7), "populated");
        assert_eq!(classify_wolf_core_sys_var(8), "populated");
        assert_eq!(classify_wolf_core_sys_var(17), "populated");
        assert_eq!(classify_wolf_core_sys_var(22), "populated");
        assert_eq!(classify_wolf_core_sys_var(30), "populated");
        assert_eq!(classify_wolf_core_sys_var(37), "populated");
        assert_eq!(classify_wolf_core_sys_var(59), "populated");
        for fog_slot in 61..=65 {
            assert_eq!(classify_wolf_core_sys_var(fog_slot), "populated");
        }
        assert_eq!(classify_wolf_core_sys_var(71), "populated");
        assert_eq!(classify_wolf_core_sys_var(87), "populated");
        assert_eq!(classify_wolf_core_sys_var(97), "populated");
        assert_eq!(classify_wolf_core_sys_var(110), "populated");
        assert_eq!(classify_wolf_core_sys_var(120), "populated");
        assert_eq!(classify_wolf_core_sys_var(131), "populated");
        assert_eq!(classify_wolf_core_sys_var(140), "populated");
        assert_eq!(classify_wolf_core_sys_var(141), "populated");
        assert_eq!(classify_wolf_core_sys_var(143), "populated");
        assert_eq!(classify_wolf_core_sys_var(150), "populated");
        assert_eq!(classify_wolf_core_sys_var(155), "populated");
        assert_eq!(classify_wolf_core_sys_var(163), "populated");
        assert_eq!(classify_wolf_core_sys_var(99), "zero_default_handled");
        assert_eq!(classify_wolf_core_sys_var(112), "zero_default_handled");
        assert_eq!(classify_wolf_core_sys_var(123), "zero_default_handled");
        assert_eq!(classify_wolf_core_sys_str(10), "populated");
        assert_eq!(classify_wolf_core_sys_str(26), "zero_default_handled");
        assert_eq!(classify_wolf_core_sys_str(27), "zero_default_handled");
        assert_eq!(classify_wolf_core_sys_str(31), "populated");
        assert_eq!(classify_wolf_core_sys_str(67), "zero_default_handled");
        assert_eq!(classify_wolf_core_sys_str(70), "populated");
        assert_eq!(classify_wolf_core_sys_str(80), "populated");
        let sa = &r.system_var_audit;
        assert_eq!(
            sa.uninitialized_sys_var_reads
                .iter()
                .map(|s| s.index)
                .collect::<Vec<_>>(),
            vec![199]
        );
        assert_eq!(
            sa.uninitialized_sys_str_reads
                .iter()
                .map(|s| s.index)
                .collect::<Vec<_>>(),
            vec![98, 99]
        );
    }

    #[test]
    fn rule6_game_dat_config_and_negative_picture_layer_audit() {
        let mut r = AuditReport::default();
        // Record a GameConfig with consumed cfg[0,4,14,17,18,34,37,38,39,40], known no-op cfg[19]=1,
        // and unknown future cfg[43]=1 (verifying idx >= 42 is NOT silently skipped!).
        let mut cfg = vec![0u8; 44];
        cfg[0] = 32;
        cfg[4] = 30;
        cfg[14] = 1;
        cfg[17] = 5;
        cfg[18] = 1;
        cfg[19] = 1;
        cfg[34] = 1;
        cfg[37] = 1;
        cfg[38] = 1;
        cfg[39] = 1;
        cfg[40] = 1;
        cfg[43] = 1;
        let game = GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: cfg,
            string_count: 8,
            title: ws("Test"),
            decrypt_key_len: 0,
            font: ws(""),
            fallback_fonts: vec![],
            default_character_graphic: ws(""),
            extra_strings: vec![],
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words: vec![],
            internal_offsets: [0, 0],
            opaque_tail: vec![],
            opaque_tail_span: Span::new(0, 0),
        };
        record_game_dat(&mut r, "Synthetic.zip", &game);

        // Negative picture layers: <= -100_000 (BackgroundPicture) & -99_999..=-1 (MapFloorPicture)
        let cmds = [
            cmd(
                150,
                vec![0, -100_005, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["Picture/bg.png"],
                None,
            ),
            cmd(
                150,
                vec![0, -2, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["Picture/rug.png"],
                None,
            ),
            cmd(
                150,
                vec![0, 50, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["Picture/map.png"],
                None,
            ),
            cmd(
                150,
                vec![0, 100_001, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["Picture/ui.png"],
                None,
            ),
        ];
        for (i, c) in cmds.iter().enumerate() {
            audit_command(&mut r, "Synthetic.zip", "CE#0", i, c);
        }
        r.finalize_derived_audits();

        let ca = &r.config_layer_audit;
        for idx in [0, 4, 14, 17, 18, 34, 37, 38, 39, 40] {
            assert!(
                ca.consumed_config_slots.iter().any(|s| s.index == idx),
                "expected cfg[{idx}] to be consumed"
            );
        }
        assert!(!is_wolf_core_consumed_game_dat_config(20));
        assert!(is_known_noop_game_dat_config(19));
        assert!(is_known_noop_game_dat_config(20));
        assert!(!is_known_noop_game_dat_config(43));
        assert_eq!(
            ca.unconsumed_config_slots
                .iter()
                .map(|s| s.index)
                .collect::<Vec<_>>(),
            vec![19, 43]
        );
        let summary = format_audit_report_human(&r);
        assert!(summary.contains("[unconsumed_cfg:known_noop] cfg[19]"));
        assert!(summary.contains("[unconsumed_cfg:UNKNOWN] cfg[43]"));
        assert_eq!(
            ca.picture_layer_buckets["background_le_neg100k"].min_id,
            -100_005
        );
        assert_eq!(
            ca.picture_layer_buckets["map_floor_neg99999_to_neg1"].min_id,
            -2
        );
        assert_eq!(ca.picture_layer_buckets["map_0_to_99999"].min_id, 50);
        assert_eq!(ca.picture_layer_buckets["ui_ge_100k"].min_id, 100_001);
        assert!(r.passed_invariants());
    }

    #[test]
    fn wave11_static_bug_class_counters_track_all_four_patterns() {
        let mut r = AuditReport::default();
        let pre230_320 = GameAuditContext {
            is_pre230: true,
            has_scaled_cursor: true,
            base_draw_scale: 2,
            ..GameAuditContext::default()
        };
        let cmds_2x = [
            // 101 immediately followed by 102 (attached choice)
            cmd(101, vec![], vec!["Question?"], None),
            cmd(102, vec![0x02], vec!["Yes", "No"], None),
            // 122 source_mode=2 indirect string-var pointer read
            cmd(122, vec![1_600_009, 2, 1_600_019], vec![], None),
            // 150 Create String (variant 2 = 0x20) with non-zero angle 450 in pre-230 game
            cmd(
                150,
                vec![0x4020, 100, 0, 1, 1, 1, 255, 10, 10, 100, 450],
                vec!["\\ax[84]\\ay[0]\\my[-2]HP"],
                None,
            ),
            // 150 Create Window (variant 3 = 0x30) with non-zero angle
            cmd(
                150,
                vec![0x0030, 101, 0, 100, 40, 1, 255, 10, 10, 100, 900],
                vec!["Window"],
                None,
            ),
            // 290 0x02 map zoom-out (< 100%)
            cmd(290, vec![0x02, 30, 0, 0, 640, 360, 50], vec![], None),
        ];
        audit_command_list(&mut r, "Pre230.zip", "CE#0", &cmds_2x, pre230_320, None);

        // Synthetic UserDB with deferred expansion template (Drago Noka UDB[32] class)
        let db = Database {
            version: 0xC2,
            is_utf8: false,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![wolf_data::DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000],
                rows: vec![wolf_data::DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws("\\cself[5]离我们很近了！")],
                }],
            }],
            terminator: 0xC1,
        };
        audit_database_expansion_templates(&mut r.param_domain_audit, "Pre230.zip", "UserDB", &db);

        // WOLF 3.x (post-230, 640x480, 1x scale): String rotation is NOT suppressed, Window still IS, \ax NOT scaled
        let post230_640 = GameAuditContext {
            is_pre230: false,
            has_scaled_cursor: false,
            base_draw_scale: 1,
            ..GameAuditContext::default()
        };
        let cmds_3x = [
            cmd(
                150,
                vec![0x0020, 102, 0, 1, 1, 1, 255, 10, 10, 100, 450],
                vec!["\\ax[84]Rotated3x"],
                None,
            ),
            cmd(
                150,
                vec![0x0040, 103, 0, 100, 40, 1, 255, 10, 10, 100, 450],
                vec!["Picture/win.png"],
                None,
            ),
        ];
        audit_command_list(&mut r, "Post230.zip", "CE#1", &cmds_3x, post230_640, None);

        let pa = &r.param_domain_audit;
        assert_eq!(pa.attached_choice_101_102.hits, 1);
        assert_eq!(pa.indirect_str_122_mode2.hits, 1);
        assert_eq!(pa.suppressed_pic_rotation_150["string_pre230"].hits, 1);
        assert_eq!(
            pa.suppressed_pic_rotation_150["string_pre230"].games.len(),
            1
        );
        assert_eq!(pa.suppressed_pic_rotation_150["window"].hits, 2);
        assert_eq!(pa.suppressed_pic_rotation_150["window"].games.len(), 2);
        assert_eq!(pa.scaled_320x240_cursor_controls["\\ax[]"].hits, 1);
        assert_eq!(pa.scaled_320x240_cursor_controls["\\ay[]"].hits, 1);
        assert_eq!(pa.scaled_320x240_cursor_controls["\\my[]"].hits, 1);
        assert!(!pa.scaled_320x240_cursor_controls.contains_key("\\mx[]"));
        assert_eq!(pa.db_expansion_templates["UserDB:\\cself[]"].hits, 1);
        assert_eq!(pa.map_zoom_out_290.hits, 1);
        assert!(r.passed_invariants());

        // Verify GameAuditContext::from_game flags base_draw_scale >= 2 for 320x240, cfg[32]>=2, and cfg[21]>=2
        let make_game_cfg = |cfg: Vec<u8>, words: Vec<u8>| GameConfig {
            is_utf8: true,
            had_guidelines_notice: false,
            configuration: cfg,
            string_count: 8,
            title: ws("Test"),
            decrypt_key_len: 0,
            font: ws(""),
            fallback_fonts: vec![],
            default_character_graphic: ws(""),
            extra_strings: vec![],
            declared_size: 0,
            stored_size: 0,
            unknown_size: 0,
            unknown_words: words,
            internal_offsets: [0, 0],
            opaque_tail: vec![],
            opaque_tail_span: Span::new(0, 0),
        };
        // 640x360 with cfg[32]=2 (Misao HD / Askgear class) -> has_scaled_cursor = true
        let mut cfg_3x_2x = vec![0u8; 40];
        cfg_3x_2x[0] = 32;
        cfg_3x_2x[32] = 2;
        assert!(GameAuditContext::from_game(&make_game_cfg(cfg_3x_2x, vec![])).has_scaled_cursor);
        // WOLF 2.20+ with cfg[21]=2 (no cfg[32]) -> has_scaled_cursor = true
        let mut cfg_2x_2x = vec![0u8; 22];
        cfg_2x_2x[0] = 32;
        cfg_2x_2x[21] = 2;
        assert!(GameAuditContext::from_game(&make_game_cfg(cfg_2x_2x, vec![])).has_scaled_cursor);
        // 640x480 with cfg[32]=1 -> has_scaled_cursor = false
        let mut cfg_1x = vec![0u8; 40];
        cfg_1x[0] = 32;
        cfg_1x[32] = 1;
        assert!(!GameAuditContext::from_game(&make_game_cfg(cfg_1x, vec![])).has_scaled_cursor);
        // 320x240 (tile_size cfg[0]=16 -> 320x240) with cfg[32]=1 -> has_scaled_cursor = true
        let mut cfg_320 = vec![0u8; 40];
        cfg_320[0] = 16;
        cfg_320[32] = 1;
        assert!(GameAuditContext::from_game(&make_game_cfg(cfg_320, vec![])).has_scaled_cursor);
    }

    #[test]
    fn wave12_rule4_generated_window_tags_string_db_addrs_and_gamepad_codes() {
        let mut r = AuditReport::default();
        let valid_cmds = [
            // 1. op=150 b0=0x30 supported <...> window/shape tags (including <CIRCLE>FRAME & <TRI-*>FRAME)
            cmd(
                150,
                vec![0x1030, 1, 3, 20, 20, 1, 15, 0, 0, 50, 0],
                vec!["<CIRCLE>FRAME"],
                None,
            ),
            cmd(
                150,
                vec![0x0030, 2, 0, 20, 20, 1, 255, 0, 0, 100, 0],
                vec!["<circle><frame>"],
                None,
            ),
            cmd(
                150,
                vec![0x0030, 3, 0, 20, 20, 1, 255, 0, 0, 100, 0],
                vec!["<TRI-UP>FRAME"],
                None,
            ),
            cmd(
                150,
                vec![0x0030, 4, 0, 20, 20, 1, 255, 0, 0, 100, 0],
                vec!["<TRI-DOWN><FRAME>"],
                None,
            ),
            cmd(
                150,
                vec![0x0030, 5, 0, 20, 20, 1, 255, 0, 0, 100, 0],
                vec!["<GRADY-000-999>"],
                None,
            ),
            cmd(
                150,
                vec![0x0030, 6, 0, 20, 20, 1, 255, 0, 0, 100, 0],
                vec!["<GRADX-\\v[0]-999>"],
                None,
            ),
            // 2. op=112 DB string addresses (PEDESTAL Remake UserDB & Hifuu Fragment ChangeDB) + valid StringVar
            cmd(112, vec![1, 0x0118_6a06, 1_022_001_000], vec![], None),
            cmd(112, vec![1, 0x0118_6a05, 1_102_000_401], vec![], None),
            cmd(112, vec![1, 0x012d_c6c0, 9_900_031], vec![], None),
            // 3. op=210 / op=300 non-literal string-arg referencing SysDB & StringVar + literal skipped + map call skipped
            cmd(
                210,
                vec![500_010, 0x20, 1_300_000_000, 3_000_005],
                vec![""],
                None,
            ),
            cmd(300, vec![0, 0x1010, 0], vec!["Callee", "literal_str"], None),
            cmd(210, vec![5, 0], vec![], None),
            // 4. op=123 / op=124 gamepad button checks (direct 0x1200, var_ref, pad_any -> op=111 -> overwrite)
            cmd(123, vec![1_600_010, 0x1200, 307], vec![], None),
            cmd(123, vec![1_600_010, 0x1200, 312], vec![], None),
            cmd(123, vec![1_600_010, 0x1200, 1_600_013], vec![], None),
            cmd(123, vec![1_600_041, 0x0200, 100], vec![], None),
            cmd(
                111,
                vec![2, 1_600_041, 307, 2, 1_600_041, 308, 2],
                vec![],
                None,
            ),
            // Overwrite 1_600_041 via op=121 so subsequent 111 comparison against 309 is NOT attributed to 123
            cmd(121, vec![1_600_041, 0, 0, 0x04], vec![], None),
            cmd(111, vec![1, 1_600_041, 309, 2], vec![], None),
            cmd(124, vec![1_600_011, 0x3000, 311], vec![], None),
        ];
        audit_command_list(
            &mut r,
            "Wave12Valid.zip",
            "CE#1",
            &valid_cmds,
            GameAuditContext::default(),
            None,
        );
        r.finalize_derived_audits();

        let pa = &r.param_domain_audit;
        assert!(
            pa.violations.is_empty(),
            "unexpected violations: {:?}",
            pa.violations
        );
        assert!(r.passed_invariants());
        assert_eq!(pa.generated_window_tags_150["<CIRCLE>FRAME"].hits, 1);
        assert_eq!(pa.generated_window_tags_150["<CIRCLE><FRAME>"].hits, 1);
        assert_eq!(pa.generated_window_tags_150["<TRI-UP>FRAME"].hits, 1);
        assert_eq!(pa.generated_window_tags_150["<TRI-DOWN><FRAME>"].hits, 1);
        assert_eq!(pa.generated_window_tags_150["<GRADY-000-999>"].hits, 1);
        assert_eq!(pa.generated_window_tags_150["<dynamic_var_escape>"].hits, 1);
        assert_eq!(pa.string_operand_db_refs["112:rhs:UserDB"].hits, 1);
        assert_eq!(pa.string_operand_db_refs["112:rhs:ChangeDB"].hits, 1);
        assert_eq!(pa.string_operand_db_refs["210:str_arg:SysDB"].hits, 1);
        assert_eq!(pa.gamepad_button_checks["123:pad_307"].hits, 1);
        assert_eq!(pa.gamepad_button_checks["123:pad_312"].hits, 1);
        assert_eq!(pa.gamepad_button_checks["123:pad_var_ref"].hits, 1);
        assert_eq!(pa.gamepad_button_checks["123:pad_any"].hits, 1);
        assert_eq!(pa.gamepad_button_checks["111(from_123):pad_307"].hits, 1);
        assert_eq!(pa.gamepad_button_checks["111(from_123):pad_308"].hits, 1);
        assert!(
            !pa.gamepad_button_checks
                .contains_key("111(from_123):pad_309")
        );
        assert_eq!(pa.gamepad_button_checks["124:pad_311"].hits, 1);
        // CommonEvent context (in_map_event=false) must NOT populate map_event_cself_calls
        assert!(pa.map_event_cself_calls.is_empty());

        // 5. MapEvent op=210/op=300/op=112 cself (1_600_000..=1_699_999) tracking (Misao HD Map#17 Ev#1 p2[83] class)
        let mut map_r = AuditReport::default();
        let map_cmds = [
            // Exact Misao HD Map#17 Ev#1 p2[83]: op=300 flags=0x6043 (3 num, 4 str, literals=0b0110, str[3]=1_600_005)
            cmd(
                300,
                vec![0, 0x6043, 2, 2, 0, 3_000_010, 0, 0, 1_600_005],
                vec!["選択肢", "", "是", "否", ""],
                None,
            ),
            // MapEvent op=210 passing cself numeric arg (1_600_000) and cself string arg (1_600_005)
            cmd(
                210,
                vec![500_010, 0x11, 1_600_000, 1_600_005],
                vec![""],
                None,
            ),
        ];
        audit_command_list(
            &mut map_r,
            "MapCself.zip",
            "MapData/library.mps:Ev#1p2",
            &map_cmds,
            GameAuditContext {
                in_map_event: true,
                ..GameAuditContext::default()
            },
            None,
        );
        assert!(map_r.passed_invariants());
        let mpa = &map_r.param_domain_audit;
        assert_eq!(mpa.map_event_cself_calls["300:str_arg:cself"].hits, 1);
        assert_eq!(mpa.map_event_cself_calls["210:num_arg:cself"].hits, 1);
        assert_eq!(mpa.map_event_cself_calls["210:str_arg:cself"].hits, 1);

        // Hard violations: unsupported <HEXAGON> shape, malformed <GRADX-12-345>, invalid 112 lhs/rhs & 210 string arg
        let mut bad = AuditReport::default();
        let bad_cmds = [
            cmd(
                150,
                vec![0x0030, 1, 0, 20, 20, 1, 255, 0, 0, 100, 0],
                vec!["<HEXAGON>"],
                None,
            ),
            cmd(
                150,
                vec![0x0030, 2, 0, 20, 20, 1, 255, 0, 0, 100, 0],
                vec!["<GRADX-12-345>"],
                None,
            ),
            // 112 lhs = 1_600_004 (numeric cself[4], not string!) and rhs = 2_000_000 (numeric V[0], not string/DB!)
            cmd(112, vec![1, 0x0118_6a04, 2_000_000], vec![], None),
            // 210 non-literal string arg = 2_000_001 (numeric V[1], not string/DB!)
            cmd(210, vec![500_010, 0x10, 2_000_001], vec![""], None),
        ];
        audit_command_list(
            &mut bad,
            "Wave12Bad.zip",
            "CE#2",
            &bad_cmds,
            GameAuditContext::default(),
            None,
        );
        assert_eq!(bad.param_domain_audit.violations.len(), 5);
        assert!(bad.param_domain_audit.has_violations());
        assert!(!bad.passed_invariants());
        let params: Vec<&str> = bad
            .param_domain_audit
            .violations
            .iter()
            .map(|v| v.param.as_str())
            .collect();
        assert_eq!(
            params,
            vec![
                "generated_window_tag",
                "generated_window_tag",
                "lhs_string_addr",
                "rhs_string_addr",
                "string_arg_addr",
            ]
        );
    }

    #[test]
    fn wave12_rule5_unconsumed_sys_and_syss_writes_are_reported_non_fatally() {
        let mut r = AuditReport::default();
        let cmds = [
            // Consumed Sys[7, 8, 17] / Sys[61..=65] (Map Fog) & Sys[112] (zero_default_handled) writes -> NOT unconsumed
            cmd(121, vec![9_000_007, 1, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_008, 22, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_017, 100, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_061, 0, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_065, 180, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_112, 0, 0, 0x04 | 0x08], vec![], None),
            // Unconsumed Sys[145] (written only) & Sys[198] (written and read) -> BOTH surfaced!
            cmd(121, vec![9_000_145, 12, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_198, 1, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![2_000_000, 9_000_198, 0, 0], vec![], None),
            // Consumed SysS[26, 27, 30, 31, 62, 67, 70] writes -> NOT unconsumed
            cmd(122, vec![9_900_026, 0], vec!["\\c[1]"], None),
            cmd(122, vec![9_900_027, 0], vec!["\\c[0]"], None),
            cmd(122, vec![9_900_030, 0], vec!["Picture/bg.png"], None),
            cmd(122, vec![9_900_031, 0], vec!["Picture/fog.png"], None),
            cmd(122, vec![9_900_062, 0], vec!["CustomFont"], None),
            cmd(122, vec![9_900_067, 0], vec!["SubFont4"], None),
            // Unconsumed SysS[95] write (written only, never read) -> surfaced!
            cmd(122, vec![9_900_095, 0], vec!["UnusedSlot"], None),
        ];
        for (i, c) in cmds.iter().enumerate() {
            audit_command(&mut r, "UnconsumedWrites.zip", "CE#5", i, c);
        }
        r.finalize_derived_audits();

        let sa = &r.system_var_audit;
        assert_eq!(
            sa.unconsumed_sys_var_writes
                .iter()
                .map(|s| s.index)
                .collect::<Vec<_>>(),
            vec![145, 198]
        );
        assert_eq!(sa.unconsumed_sys_var_writes[0].write_hits, 1);
        assert_eq!(sa.unconsumed_sys_var_writes[0].read_hits, 0);
        assert!(
            sa.unconsumed_sys_var_writes[0]
                .sample_write
                .contains("CE#5[6]")
        );
        assert_eq!(
            sa.unconsumed_sys_str_writes
                .iter()
                .map(|s| s.index)
                .collect::<Vec<_>>(),
            vec![95]
        );
        assert_eq!(sa.unconsumed_sys_str_writes[0].write_hits, 1);
        assert!(
            sa.unconsumed_sys_str_writes[0]
                .sample_write
                .contains("CE#5[15]")
        );
        // Informational only: does NOT fail passed_invariants()
        assert!(r.passed_invariants());
        let summary = format_audit_report_human(&r);
        assert!(summary.contains("[unconsumed_sys_w]  Sys[145]"));
        assert!(summary.contains("[unconsumed_syss_w] SysS[ 95]"));
    }

    #[test]
    fn wave13_op250_bugfix_and_surface1_silent_fallbacks() {
        let mut r = AuditReport::default();
        let valid_and_fallback_cmds = [
            // op=250 READ (mode=0x1000 in args[3]!) from UserDB (0x200) into Sys[7] (write!), reading Sys[8] as row_sel
            cmd(250, vec![0, 9_000_008, 1, 0x1200, 9_000_007], vec![], None),
            // op=250 WRITE (mode=0x0000 in args[3]!) to MutableDB (0x000) reading Sys[9] as type_sel and Sys[10] as src
            cmd(250, vec![9_000_009, 0, 0, 0x0000, 9_000_010], vec![], None),
            // op=250 READ indirect (src_mode=1): args[4] is pointer READ, not direct write
            cmd(250, vec![0, 0, 0, 0x1201, 9_000_011], vec![], None),
            // op=251 CSV import with Sys[12] as type_sel (args[0] must be scanned; args[3] flags skipped!)
            cmd(
                251,
                vec![9_000_012, 0, 0, 0x0200, 1],
                vec!["Data/test.csv"],
                None,
            ),
            // Wave 13 + 13B newly handled opcodes/submodes (must NOT appear in silent_fallbacks or violations):
            cmd(252, vec![0, 1], vec![], None),
            cmd(255, vec![100, 0, 0, 0x300, 1_600_010], vec![], None),
            cmd(112, vec![1, 0x602d_c6c0], vec!["^abc$"], None),
            cmd(122, vec![3_000_000, 0x40400], vec!["^a$", "b"], None),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<GET_MAPEV_FILENAME>>1"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x0500, 0, 1],
                vec!["<<GET_MAPEVENT_NAME_FROM_ID>>1"],
                None,
            ),
            cmd(210, vec![500_700, 0x1011, 0], vec!["(", "literal_ep"], None),
            cmd(140, vec![0x3201], vec![], None),
            cmd(124, vec![2_000_000, 0x1000, -2, 29], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 25], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, 15], vec![], None),
            cmd(290, vec![0x41, 10, -2, 0, -255, 0, 0], vec![], None),
            cmd(
                121,
                vec![1_600_013, 1_600_011, 1_600_012, 0xf900],
                vec![],
                None,
            ),
            cmd(121, vec![1_600_034, 1_600_033, 0, 0x0c00], vec![], None),
            // Surface 1 genuine silent fallbacks:
            // - unsupported top-level op=999 & optional ext op=1000
            cmd(999, vec![0, 1], vec![], None),
            cmd(1000, vec![], vec![], None),
            // - op=111 short clauses (Compat warning, NOT hard violation)
            cmd(111, vec![2, 1_600_034, 1, 2], vec![], None),
            // - op=112 cmp=7 (beyond Wave 13 regex cmp=6)
            cmd(112, vec![1, 0x702d_c6c0], vec!["abc"], None),
            // - op=122 unhandled 0x40800 & 0x500 unknown <<GET_FUTURE>> & unknown encoding 9
            cmd(122, vec![3_000_000, 0x40800], vec!["x"], None),
            cmd(
                122,
                vec![3_000_000, 0x0500, 0, 9],
                vec!["<<GET_FUTURE>>1"],
                None,
            ),
            // - op=124 unknown selectors beyond Wave 13B (0x1000 sel=99, 0x3000 sel=99, 0x4000 sel=99)
            cmd(124, vec![2_000_000, 0x1000, -2, 99], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 99], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, 99], vec![], None),
            // - op=201 with handled route sub-opcodes 0 & 59 (Wave 13), plus unhandled 99
            cmd(
                201,
                vec![-2],
                vec![],
                Some(wolf_data::MoveData {
                    unknown: [0; 5],
                    flags: 0,
                    routes: vec![
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 0,
                            args: vec![],
                        },
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 59,
                            args: vec![1],
                        },
                        RouteCommand {
                            span: Span::new(0, 0),
                            opcode: 99,
                            args: vec![],
                        },
                    ],
                }),
            ),
            // - op=280 unknown mode 4
            cmd(280, vec![0x411, 10], vec![], None),
            // - op=290 Target=1 unhandled 0x201 & Target=3 unhandled mode 12
            cmd(290, vec![0x201, 10, -2, 0, 0, 0, 0], vec![], None),
            cmd(290, vec![(12 << 4) | 3, 10, 0, 0, 0, 0, 0], vec![], None),
        ];
        audit_command_list(
            &mut r,
            "Wave13S1.zip",
            "CE#10",
            &valid_and_fallback_cmds,
            GameAuditContext::default(),
            None,
        );
        r.finalize_derived_audits();

        // op=250 & op=251 var-ref accuracy:
        assert!(
            r.sys_vars_write.contains_key(&7),
            "250 READ must write args[4]"
        );
        assert!(r.sys_vars_read.contains_key(&8), "250 must read row_sel");
        assert!(
            r.sys_vars_read.contains_key(&9),
            "250 must read type_sel (args[0])"
        );
        assert!(
            r.sys_vars_read.contains_key(&10),
            "250 WRITE must read args[4]"
        );
        assert!(
            !r.sys_vars_write.contains_key(&10),
            "250 WRITE must NOT write args[4]"
        );
        assert!(
            r.sys_vars_read.contains_key(&11),
            "250 indirect READ must read ptr args[4]"
        );
        assert!(!r.sys_vars_write.contains_key(&11));
        assert!(
            r.sys_vars_read.contains_key(&12),
            "251 must read type_sel args[0]"
        );
        assert!(
            r.opcode_submodes[&250]
                .keys()
                .any(|k| k.contains("bank=0x200,mode=0x1000")),
            "250 submode must decode args[3]"
        );
        assert!(
            r.passed_invariants(),
            "silent fallbacks must not fail invariants: {:?}",
            r.param_domain_audit.violations
        );

        let sf = &r.param_domain_audit.silent_fallbacks;
        // Wave 13 + 13B newly handled items must NOT be flagged:
        assert!(!sf.contains_key("vm:unsupported_op=252"));
        assert!(!sf.contains_key("vm:unsupported_op=255"));
        assert!(!sf.contains_key("112:cmp=6"));
        assert!(!sf.contains_key("122:high_flag_0x40400"));
        assert!(!sf.contains_key("122:0x500_unsupported_query=<<GET_MAPEVENT_NAME_FROM_ID>>"));
        assert!(!sf.contains_key("124:0x1000_unknown_sel=29"));
        assert!(!sf.contains_key("124:0x3000_unknown_sel=25"));
        assert!(!sf.contains_key("124:0x4000_unknown_sel=15"));
        assert!(!sf.contains_key("route:unhandled_op=59"));
        assert!(!sf.contains_key("290[chara]:unhandled_flags=0x41"));
        // Remaining genuine silent fallbacks MUST be captured:
        assert_eq!(sf["vm:unsupported_op=999"].hits, 1);
        assert_eq!(sf["vm:optional_ext_op=1000"].hits, 1);
        assert_eq!(sf["111:short_clauses_compat(1_of_2)"].hits, 1);
        assert_eq!(sf["112:cmp=7"].hits, 1);
        assert_eq!(sf["122:high_flag_0x40800"].hits, 1);
        assert_eq!(sf["122:0x500_unsupported_query=<<GET_FUTURE>>"].hits, 1);
        assert_eq!(sf["122:0x500_unknown_encoding=9"].hits, 1);
        assert_eq!(sf["124:0x1000_unknown_sel=99"].hits, 1);
        assert_eq!(sf["124:0x3000_unknown_sel=99"].hits, 1);
        assert_eq!(sf["124:0x4000_unknown_sel=99"].hits, 1);
        assert_eq!(sf["route:unhandled_op=99"].hits, 1);
        assert!(!sf.contains_key("route:unhandled_op=0"));
        assert_eq!(sf["280:unknown_mode=4"].hits, 1);
        assert_eq!(sf["290[chara]:unhandled_flags=0x201"].hits, 1);
        assert_eq!(sf["290[mask]:unhandled_mode=12"].hits, 1);

        // Hard violations: 250 System DB write, 122 0x40200 unknown <<GET_FUTURE>>, 140 bad kind, 220 bad mode
        let mut bad = AuditReport::default();
        let bad_cmds = [
            cmd(250, vec![0, 0, 0, 0x0100, 5], vec![], None),
            cmd(122, vec![3_000_000, 0x40200], vec!["<<GET_FUTURE>>1"], None),
            cmd(140, vec![0x50, 0, 0], vec![], None),
            cmd(220, vec![2, 1], vec![], None),
        ];
        audit_command_list(
            &mut bad,
            "Wave13Bad.zip",
            "CE#11",
            &bad_cmds,
            GameAuditContext::default(),
            None,
        );
        let params: Vec<&str> = bad
            .param_domain_audit
            .violations
            .iter()
            .map(|v| v.param.as_str())
            .collect();
        assert_eq!(
            params,
            vec![
                "write_system_db",
                "special_query",
                "audio_kind",
                "save_mode"
            ]
        );
        assert!(!bad.passed_invariants());
    }

    #[test]
    fn wave13_surface2_operand_domain_matrix_and_anomalies() {
        let mut r = AuditReport::default();
        let map_ctx = GameAuditContext {
            in_map_event: true,
            trigger_kind: "map_decide",
            ..GameAuditContext::default()
        };
        let cmds = [
            // MapEvent writing to cself_num (1_600_000) -> map_event_cself_write anomaly
            cmd(121, vec![1_600_000, 1, 0, 0x04 | 0x08], vec![], None),
            // MapEvent reading cself_num in 111 -> map_event_cself_read anomaly
            cmd(111, vec![1, 1_600_000, 0, 0x12], vec![], None),
            // Writing to a string var (3_000_000) in numeric 121 dst -> str_in_numeric_dst anomaly
            cmd(121, vec![3_000_000, 1, 0, 0x04 | 0x08], vec![], None),
            // Normal numeric write (2_000_000) -> clean matrix entry, zero anomaly
            cmd(121, vec![2_000_000, 42, 0, 0x04 | 0x08], vec![], None),
        ];
        audit_command_list(&mut r, "Wave13S2.zip", "Map0:Ev#1p0", &cmds, map_ctx, None);

        let oa = &r.operand_domain_audit;
        assert_eq!(oa.matrix["121:dst:map:normal_var"].hits, 1);
        assert_eq!(
            oa.anomalies["121:dst:map:cself_num:map_event_cself_write"].hits,
            1
        );
        assert_eq!(
            oa.anomalies["111:lhs:map:cself_num:map_event_cself_read"].hits,
            1
        );
        assert_eq!(
            oa.anomalies["121:dst:map:str_var:str_in_numeric_dst"].hits,
            1
        );
        assert_eq!(oa.anomalies.len(), 3);
    }

    #[test]
    fn wave13_surface3_rich_text_tokenizer_status_and_db_scanning() {
        let mut r = AuditReport::default();
        let ctx = GameAuditContext {
            base_draw_scale: 2,
            has_scaled_cursor: true,
            cfg14: 2,
            ..GameAuditContext::default()
        };
        let cmds = [
            // Display text: \ELV must parse \E (not \ELV), \img[Picture\ui\hp.png] must NOT scan \u / \h,
            // Wave 13 rendered \iS[5], \cS[2], \cR[3], \sh+, plus \r[漢字,かんじ], \A+, \v[1], \ax[84], <C>,
            // and genuinely unrecognized \ev[1]
            cmd(
                101,
                vec![],
                vec![
                    "<C>\\ELV\\img[Picture\\ui\\hp.png]\\iS[5]\\cS[2]\\cR[3]\\sh+\\ev[1]\\r[漢字,かんじ]\\A+\\v[1]\\ax[84]",
                ],
                None,
            ),
            // File paths & partial Windows subdir fragments must NOT pollute RichTextAudit
            cmd(
                150,
                vec![0x0000, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["Picture\\chara\\hero.png"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x0500],
                vec!["Data\\text\\intro.txt"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x0000],
                vec!["Picture\\raw_path.png"],
                None,
            ),
            cmd(
                122,
                vec![3_000_001, 0x0000],
                vec!["\\itemSet\\アイテム"],
                None,
            ),
        ];
        audit_command_list(&mut r, "Wave13S3.zip", "CE#20", &cmds, ctx, None);

        // Database scanning: rich text cell scanned, Windows asset path & subdir fragment cells skipped
        let db = Database {
            version: 0xC3,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![wolf_data::DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000, 2000, 2000],
                rows: vec![wolf_data::DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![
                        ws("Picture\\icon\\sword.png"),
                        ws("\\Chapter00\\"),
                        ws("\\iS[12]\\c[3]\\cself[5]\\slot[2]"),
                    ],
                }],
            }],
            terminator: 0xC3,
        };
        audit_database_rich_text(&mut r.rich_text_audit, "Wave13S3.zip", "UserDB", &db);

        let ra = &r.rich_text_audit;
        assert_eq!(ra.controls_by_status["rendered:<C>"].hits, 1);
        assert_eq!(ra.controls_by_status["rendered:\\E"].hits, 1);
        assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\ELV")));
        assert_eq!(ra.controls_by_status["rendered:\\img[]"].hits, 1);
        assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\ui")));
        assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\hp")));
        assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\chara")));
        assert!(
            !ra.controls_by_status
                .keys()
                .any(|k| k.contains("\\raw_path"))
        );
        assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\item")));
        assert_eq!(ra.controls_by_status["rendered:\\iS[]"].hits, 1);
        assert_eq!(ra.controls_by_status["rendered:\\cS[]"].hits, 1);
        assert_eq!(ra.controls_by_status["rendered:\\cR[]"].hits, 1);
        assert_eq!(ra.controls_by_status["rendered:\\sh+"].hits, 1);
        assert_eq!(ra.controls_by_status["unrecognized_skipped:\\ev[]"].hits, 1);
        assert_eq!(ra.controls_by_status["rendered:\\r[]"].hits, 1);
        assert_eq!(ra.controls_by_status["rendered:\\A+"].hits, 1);
        assert_eq!(ra.controls_by_status["expanded:\\v[]"].hits, 1);
        assert_eq!(ra.scale_cfg14_matrix["scale=2,cfg14=2:\\ax[]"].hits, 1);
        assert_eq!(ra.scale_cfg14_matrix["scale=2,cfg14=2:\\iS[]"].hits, 1);
        assert_eq!(ra.db_controls_by_status["rendered:\\iS[]"].hits, 1);
        assert_eq!(ra.db_controls_by_status["rendered:\\c[]"].hits, 1);
        assert_eq!(ra.db_controls_by_status["expanded:\\cself[]"].hits, 1);
        assert_eq!(
            ra.db_controls_by_status["unrecognized_skipped:\\slot[]"].hits,
            1
        );
        assert!(
            !ra.db_controls_by_status
                .keys()
                .any(|k| k.contains("\\icon"))
        );
        assert!(!ra.db_controls_by_status.keys().any(|k| k.contains("\\C")));
    }

    #[test]
    fn wave13_surface4_save_target_tracing_and_trigger_flags() {
        let mut r = AuditReport::default();
        let ce_call = GameAuditContext {
            trigger_kind: "ce_call",
            ..GameAuditContext::default()
        };
        let cmds_call = [
            // Intraprocedural 122 -> 222 on System.sav (clean system_snapshot_basename, NOT flagged!)
            cmd(122, vec![3_000_005, 0x0000], vec!["Save/System.sav"], None),
            cmd(222, vec![2_000_000, 3_000_005, 2_000_000, 0], vec![], None),
            // 222 on literal slot 100 (Drago Noka class) -> high_slot_non_settings review flag!
            cmd(222, vec![2_000_000, 100, 2_000_000, 0], vec![], None),
            // 220 save on numbered slot 1 in ce_call -> normal entry, no review flag
            cmd(220, vec![0, 1], vec![], None),
            // 122 0x600 write to Save/config.dat -> settings_basename
            cmd(122, vec![3_000_001, 0x0600], vec!["Save/config.dat"], None),
        ];
        audit_command_list(&mut r, "Wave13S4.zip", "CE#30", &cmds_call, ce_call, None);

        // Parallel trigger writing to SaveData01.sav -> auto_parallel_write review flag!
        let ce_par = GameAuditContext {
            trigger_kind: "ce_parallel_always",
            ..GameAuditContext::default()
        };
        let cmds_par = [
            cmd(
                122,
                vec![3_000_006, 0x0000],
                vec!["Save/SaveData01.sav"],
                None,
            ),
            cmd(220, vec![0, 3_000_006], vec![], None),
            cmd(251, vec![0, 0, 0, 0x1200, 5], vec!["Save/export.csv"], None),
        ];
        audit_command_list(&mut r, "Wave13S4.zip", "CE#31", &cmds_par, ce_par, None);

        let sva = &r.save_target_audit;
        assert_eq!(
            sva.entries["222:patch:ce_call:system_snapshot_basename"].hits,
            1
        );
        assert_eq!(
            sva.entries["222:patch:ce_call:high_slot_non_settings"].hits,
            1
        );
        assert_eq!(sva.entries["220:save:ce_call:numbered_slot"].hits, 1);
        assert_eq!(sva.entries["122:write:ce_call:settings_basename"].hits, 1);
        assert_eq!(
            sva.entries["220:save:ce_parallel_always:custom_sav_progress"].hits,
            1
        );
        assert_eq!(
            sva.entries["251:export:ce_parallel_always:non_progress_file"].hits,
            1
        );
        assert_eq!(
            sva.review_flags["222:non_system_snapshot:high_slot_non_settings"].hits,
            1
        );
        assert!(
            !sva.review_flags
                .contains_key("222:non_system_snapshot:system_snapshot_basename")
        );
        assert_eq!(
            sva.review_flags["auto_parallel_write:220:save:ce_parallel_always:custom_sav_progress"]
                .hits,
            1
        );
        assert_eq!(
            sva.review_flags["auto_parallel_write:251:export:ce_parallel_always:non_progress_file"]
                .hits,
            1
        );
        // Verify Wave 13B `.save` progress vs `ver.save` settings parity with `save_store.rs`
        assert_eq!(
            classify_save_store_path("save/quick.save"),
            "custom_sav_progress"
        );
        assert_eq!(
            classify_save_store_path("save/ver.save"),
            "settings_basename"
        );
        let summary = format_audit_report_human(&r);
        assert!(summary.contains("Operand Domain Audit (Wave 13 Surface 2"));
        assert!(summary.contains("Rich-Text & Escape Matrix (Wave 13 Surface 3"));
        assert!(summary.contains("Save Target & Trigger Audit (Wave 13 Surface 4"));
    }

    #[test]
    fn wolf35_permanent_static_audit_rules_cover_issues_16_to_45() {
        let mut r = AuditReport::default();
        let cmds = [
            // #32: op=104 ForceStopChoice, 290[chara] 0x341 attach, 150 80_000% scale
            cmd(104, vec![], vec![], None),
            cmd(290, vec![0x341, 0, -2, 0, 10, 1, 0], vec![], None),
            cmd(
                150,
                vec![
                    0x0030_0000,
                    1,
                    0,
                    1,
                    1,
                    1,
                    255,
                    0,
                    0,
                    80_000,
                    0,
                    0,
                    0,
                    0,
                    0,
                    100,
                    100,
                    100,
                    60_000,
                ],
                vec!["Picture/black1x1.png"],
                None,
            ),
            // #34, #40: `<LINE-2>` & composite `<SQUARE>FRAME<GRADX-000-999>`
            cmd(
                150,
                vec![0x30, 2, 0, 100, 0, 1, 255, 0, 0, 100, 0],
                vec!["<LINE-2>"],
                None,
            ),
            cmd(
                150,
                vec![0x30, 3, 0, 200, 100, 1, 255, 0, 0, 100, 0],
                vec!["<SQUARE>FRAME<GRADX-000-999>"],
                None,
            ),
            // #36, #39, #45: op=122 0x40000 strip + 0x40200 WOLF 3.72 queries
            cmd(122, vec![3_000_000, 0x40001, 3_000_001], vec![], None),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<GET_IMAGE_SIZE>>Picture/a.png"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<GET_IMAGE_ARGB_X=1/Y=2>>Picture/a.png"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<LOAD_IMAGE_TO_XY/A=1/R=2/G=3/B=4>>Picture/a.png"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<SAVE_PNG_FROM_XY/A=1/R=2/G=3/B=4>>Save/out.png"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<GET_FILENAME_FROM_PICTURE>>5"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<GET_STRING_WIDTH_COUNT>>abc"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<MAKE_EVENT_X=1/Y=0//COPY=2>>"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<DELETE_EVENT_ID>>0"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<FIND_PATH_DIR4/SX=0/SY=0/EX=3/EY=3>>"],
                None,
            ),
            // #42: op=256, op=257, 124:0x3000 sel=13/22/23/29/30, 124:0x4000 sel=21/22/24/33
            cmd(256, vec![1, 0, 0, 0, 10], vec!["Save/a.csv"], None),
            cmd(257, vec![1, 0, 0, 0x3000, 5], vec![], None),
            cmd(260, vec![], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 13], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 29], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, 21], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, 33], vec![], None),
            // #24, #25, #42: `\m[]`, `\A+`, `\xy[]`, `\xyN[]` rich text & expansion
            cmd(
                101,
                vec![],
                vec!["\\m[20]\\A+\\xy[1:0:0]\\xyN[grid:1:2]"],
                None,
            ),
        ];
        audit_command_list(
            &mut r,
            "Wolf35Suite.zip",
            "CE#1",
            &cmds,
            GameAuditContext::default(),
            None,
        );
        r.finalize_derived_audits();

        assert!(
            r.passed_invariants(),
            "all newly supported WOLF 3.5+ features must pass invariants cleanly: {:?}",
            r.param_domain_audit.violations
        );
        assert!(
            r.param_domain_audit.silent_fallbacks.is_empty(),
            "no newly supported WOLF 3.5+ feature should remain in silent_fallbacks: {:?}",
            r.param_domain_audit
                .silent_fallbacks
                .keys()
                .collect::<Vec<_>>()
        );
        assert_eq!(
            r.rich_text_audit.controls_by_status["rendered:\\m[]"].hits,
            1
        );
        assert_eq!(
            r.rich_text_audit.controls_by_status["rendered:\\A+"].hits,
            1
        );
        assert_eq!(
            r.rich_text_audit.controls_by_status["expanded:\\xy[]"].hits,
            1
        );
        assert_eq!(
            r.rich_text_audit.controls_by_status["expanded:\\xyN[]"].hits,
            1
        );
    }

    fn pic150(variant: i32, text: &str) -> RawCommand {
        cmd(
            150,
            vec![variant << 4, 10, 0, 1, 1, 0, 255, 0, 0, 100, 0],
            vec![text],
            None,
        )
    }

    #[test]
    fn phase1_check_a_op124_selector_coverage_across_all_categories() {
        let mut r = AuditReport::default();
        let cmds = [
            // Handled boundaries (must NOT be flagged)
            cmd(124, vec![2_000_000, 0x1000, -2, 30], vec![], None),
            cmd(
                124,
                vec![2_000_000, 0x2000 | (10 << 16), 1, 1],
                vec![],
                None,
            ),
            cmd(
                124,
                vec![2_000_000, 0x2000 | (30 << 16), 1, 1],
                vec![],
                None,
            ),
            cmd(
                124,
                vec![2_000_000, 0x2000 | (150 << 16), 1, 1],
                vec![],
                None,
            ),
            cmd(
                124,
                vec![2_000_000, 0x2000 | (162 << 16), 1, 1],
                vec![],
                None,
            ),
            cmd(124, vec![2_000_000, 0x2000, 1, 1, 7], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 5], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 6], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 28], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 35], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, 37], vec![], None),
            // Variable selectors are dynamic (never flagged statically)
            cmd(124, vec![2_000_000, 0x3000, 2_000_010], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, 2_000_010], vec![], None),
            // Unhandled literal selectors
            cmd(124, vec![2_000_000, 0x1000, -2, 31], vec![], None),
            cmd(
                124,
                vec![2_000_000, 0x2000 | (31 << 16), 1, 1],
                vec![],
                None,
            ),
            cmd(
                124,
                vec![2_000_000, 0x2000 | (149 << 16), 1, 1],
                vec![],
                None,
            ),
            cmd(
                124,
                vec![2_000_000, 0x2000 | (163 << 16), 1, 1],
                vec![],
                None,
            ),
            cmd(124, vec![2_000_000, 0x2000, 1, 1, 8], vec![], None),
            cmd(124, vec![2_000_000, 0x3000, 36], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, 38], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 1, -1], vec![], None),
            // Unknown category
            cmd(124, vec![2_000_000, 0x5000, 0, 0], vec![], None),
        ];
        audit_command_list(
            &mut r,
            "Sel124.zip",
            "CE#1",
            &cmds,
            GameAuditContext::default(),
            None,
        );
        let sf = &r.param_domain_audit.silent_fallbacks;
        let mut keys: Vec<&str> = sf.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "124:0x1000_unknown_sel=31",
                "124:0x2000_legacy_unknown_sel=8",
                "124:0x2000_unknown_sel=149",
                "124:0x2000_unknown_sel=163",
                "124:0x2000_unknown_sel=31",
                "124:0x3000_unknown_sel=36",
                "124:0x4000_unknown_sel=-1",
                "124:0x4000_unknown_sel=38",
                "124:unknown_category=0x5000",
            ]
        );
        assert!(sf["124:0x2000_unknown_sel=31"].sample.contains("CE#1[14]"));
        assert!(sf["124:0x2000_unknown_sel=31"].games.contains("Sel124.zip"));
        // Unknown category remains a hard violation as well.
        assert_eq!(r.param_domain_audit.violations.len(), 1);
        assert_eq!(r.param_domain_audit.violations[0].param, "category");
        assert!(is_wolf_core_handled_124_selector(0x2000, 160));
        assert!(is_wolf_core_handled_124_selector(0x3000, 5));
        assert!(is_wolf_core_handled_124_selector(0x3000, 28));
        assert!(is_wolf_core_handled_124_selector(0x3000, 35));
        assert!(is_wolf_core_handled_124_selector(0x4000, 37));
        assert!(!is_wolf_core_handled_124_selector(0x3000, 36));
        assert!(!is_wolf_core_handled_124_selector(0x5000, 0));
    }

    #[test]
    fn phase1_check_b_op290_pic_modes_and_op150_tag_coverage() {
        for mode in 0u32..=28 {
            assert!(is_wolf_core_handled_290_pic_flags(mode << 4), "mode={mode}");
        }
        assert!(!is_wolf_core_handled_290_pic_flags(0x1d0));
        assert!(!is_wolf_core_handled_290_pic_flags(0x01));
        for mode in 0u32..=10 {
            assert!(is_wolf_core_handled_290_mask_mode(mode), "mask mode={mode}");
        }
        assert!(!is_wolf_core_handled_290_mask_mode(11));
        assert!(is_supported_122_special_query(
            "<<MS_VOICE_PLAY/SPEED=1/VOL=100>>hi"
        ));
        assert!(is_supported_122_special_query(
            "<<XY_MAKE_COSTMAP_DIR4/SX=0/SY=0/OX_XY=1>>"
        ));

        let mut r = AuditReport::default();
        let cmds = [
            // 290[pic]: all Phase 2 newly implemented modes (0xb0, 0xf0, 0x100, 0x120..0x140, 0x180, 0x1a0, 0x1c0)
            cmd(290, vec![0x1c0, 0, 1, 1, 5, 0, 0], vec![""], None),
            cmd(290, vec![0xb0, 0, 1, 1, 0, 0, 0], vec![""], None),
            cmd(290, vec![0xf0, 0, 1, 1, 2, 0, 0], vec![""], None),
            cmd(290, vec![0x120, 0, 1, 1, 100, 0, 0], vec![""], None),
            cmd(290, vec![0x130, 0, 1, 1, 500, 0, 0], vec![""], None),
            cmd(290, vec![0x140, 0, 1, 1, 80, 0, 0], vec![""], None),
            cmd(290, vec![0x180, 0, 1, 1, 0, 0, 0], vec![""], None),
            // 290[mask]: modes 9 (0x93) & 10 (0xA3) handled; mode 11 flagged
            cmd(290, vec![0x93, 0, 0, 0, 0, 0, 0], vec![""], None),
            cmd(290, vec![0xa3, 0, 0, 0, 0, 0, 0], vec![""], None),
            cmd(290, vec![0xb3, 0, 0, 0, 0, 0, 0], vec![""], None),
            // 122 0x40200: newly implemented <<MS_VOICE_PLAY>> & <<XY_MAKE_COSTMAP_DIR>>
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<MS_VOICE_PLAY/VOL=100>>hello"],
                None,
            ),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                vec!["<<XY_MAKE_COSTMAP_DIR4/SX=0/SY=0>>"],
                None,
            ),
            // 150 file pictures: recognized tags (<SCREENSHOT>, <MAP_SCREENSHOT>, <XY_IMAGE>, <XYN_IMAGE>, <CUT>)
            pic150(0, "<SCREENSHOT>"),
            pic150(0, "<MAP_SCREENSHOT>"),
            pic150(0, "<CUT/X0-960/Y0-720><SCREENSHOT>"),
            pic150(0, "<CUT/X10-50/Y20-80>Picture/bg.png"),
            pic150(0, "<XY_IMAGE/A=1/R=2/G=3/B=4>"),
            pic150(0, "<CUT/X0-8/Y0-8><XYN_IMAGE/R=red>"),
            pic150(1, "Picture/plain.png"),
            // 150 file pictures: unrecognized / malformed
            pic150(0, "<CUT/X0-10/Y0-10><WINDOW_SHOT>"),
            pic150(1, "<CUT/Xbad>Picture/bg.png"),
            // Text pictures (variant 2) are rich text, never tag-checked
            pic150(2, "<C>centered"),
            // 150 generated (variant 3/4): supported composites vs unknown tags
            pic150(3, "<SQUARE>FRAME<GRADX-000-999>"),
            pic150(3, "<LINE-4>"),
            pic150(3, "<CIRCLE><FRAME>"),
            pic150(3, "<SQUARE><BLUR>"),
            pic150(4, "<HEXAGON>"),
        ];
        audit_command_list(
            &mut r,
            "Tags.zip",
            "CE#2",
            &cmds,
            GameAuditContext::default(),
            None,
        );
        let sf = &r.param_domain_audit.silent_fallbacks;
        let mut keys: Vec<&str> = sf.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "150[file]:malformed_cut_prefix",
                "150[file]:unhandled_tag=<CUT/XBAD>",
                "150[file]:unhandled_tag=<WINDOW_SHOT>",
                "150[generated]:unhandled_tag=<BLUR>",
                "150[generated]:unhandled_tag=<HEXAGON>",
                "290[mask]:unhandled_mode=11",
            ]
        );
        let pt = &r.param_domain_audit.picture_tags_150;
        assert_eq!(pt["file:<SCREENSHOT>"].hits, 2);
        assert_eq!(pt["file:<MAP_SCREENSHOT>"].hits, 1);
        assert_eq!(pt["file:<CUT/X..-../Y..-..>"].hits, 4);
        assert_eq!(pt["file:<XY_IMAGE/...>"].hits, 1);
        assert_eq!(pt["file:<XYN_IMAGE/...>"].hits, 1);
        // `<HEXAGON>` (variant 4) is covered by the generated-tag hard violation.
        let tags: Vec<&str> = r
            .param_domain_audit
            .violations
            .iter()
            .filter(|v| v.param == "generated_window_tag")
            .map(|v| v.source.as_str())
            .collect();
        assert_eq!(tags.len(), 1);
        assert!(tags[0].contains("HEXAGON"));
        let summary = format_audit_report_human(&r);
        assert!(summary.contains("290[mask]:unhandled_mode=11"));
        assert!(summary.contains("in: Tags"));
    }

    #[test]
    fn phase1_check_c_readonly_sys_var_writes_match_wolf_core_consumers() {
        // Write-consumed across `dfb9212`: includes newly wired 28, 34, 38, 71, 72, 75, 83,
        // 93, 94, 122, 125, 127, 134, 135, 140, 150.
        for idx in [
            1, 7, 8, 17, 18, 19, 21, 28, 29, 30, 34, 36, 38, 61, 65, 71, 72, 75, 83, 93, 94, 95,
            99, 100, 104, 105, 110, 122, 123, 125, 127, 129, 132, 134, 135, 140, 150,
        ] {
            assert_eq!(
                classify_wolf_core_sys_var_write(idx),
                "write_consumed",
                "Sys[{idx}]"
            );
            assert!(is_wolf_core_sys_var_write_consumed(idx));
        }
        // Native read-only slots explicitly ignored in `world.rs::write_system_number`.
        for idx in [
            12, 13, 20, 24, 31, 32, 35, 39, 43, 51, 77, 82, 84, 85, 108, 111, 113, 114, 116, 119,
            143, 155, 160,
        ] {
            assert_eq!(
                classify_wolf_core_sys_var_write(idx),
                "native_readonly",
                "Sys[{idx}]"
            );
            assert!(!is_wolf_core_sys_var_write_consumed(idx));
        }
        // Script-persistent writable slots (0 native engine readers).
        for idx in [0, 25, 120] {
            assert_eq!(
                classify_wolf_core_sys_var_write(idx),
                "script_persistent",
                "Sys[{idx}]"
            );
        }
        // Desktop/OS-only or host-layer echo slots.
        for idx in [136, 137, 138, 146, 148, 163] {
            assert_eq!(
                classify_wolf_core_sys_var_write(idx),
                "desktop_noop",
                "Sys[{idx}]"
            );
        }
        // Newly boot-initialized slots on read (including Pro multi-language Sys[141]).
        for idx in [85, 93, 94, 113, 114, 134, 135, 136, 140, 141, 143, 150, 163] {
            assert_eq!(classify_wolf_core_sys_var(idx), "populated", "Sys[{idx}]");
        }
        for idx in [34, 38, 75, 122, 127, 146] {
            assert_eq!(
                classify_wolf_core_sys_var(idx),
                "zero_default_handled",
                "Sys[{idx}]"
            );
        }
        assert_eq!(classify_wolf_core_sys_var(142), "uninitialized");

        let mut r = AuditReport::default();
        let cmds = [
            // Writable & consumed / script-persistent / desktop-noop -> NOT in readonly_sys_var_writes
            cmd(121, vec![9_000_104, 160, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_028, 0, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_071, 50, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_125, 7, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_025, 2, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_136, 1000, 0, 0x04 | 0x08], vec![], None),
            // Native read-only writes -> recorded with `native_readonly`
            cmd(121, vec![9_000_013, 0, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![9_000_114, 350, 0, 0x04 | 0x08], vec![], None),
            cmd(121, vec![2_000_000, 9_000_114, 0, 0x08], vec![], None),
        ];
        audit_command_list(
            &mut r,
            "SysW.zip",
            "CE#3",
            &cmds,
            GameAuditContext::default(),
            None,
        );
        r.finalize_derived_audits();
        let ro: Vec<(i32, &str)> = r
            .system_var_audit
            .readonly_sys_var_writes
            .iter()
            .map(|s| (s.index, s.wolf_core_status.as_str()))
            .collect();
        assert_eq!(ro, vec![(13, "native_readonly"), (114, "native_readonly")]);
        let s114 = &r.system_var_audit.readonly_sys_var_writes[1];
        assert_eq!((s114.write_hits, s114.read_hits), (1, 1));
        assert!(s114.sample_write.contains("CE#3[7]"));
        assert!(r.system_var_audit.unconsumed_sys_var_writes.is_empty());
        // Informational only.
        assert!(r.passed_invariants());
        let summary = format_audit_report_human(&r);
        assert!(summary.contains("[readonly_sys_w:native_readonly] Sys[ 13]"));
        assert!(summary.contains("[readonly_sys_w:native_readonly] Sys[114]"));
    }

    #[test]
    fn phase1_check_d_high_address_buckets_and_obsolete_op141() {
        assert_eq!(classify_wolf_operand_domain(16_000_000), "high_16m");
        assert_eq!(classify_wolf_operand_domain(16_999_999), "high_16m");
        assert_eq!(classify_wolf_operand_domain(17_000_000), "other_high");
        assert_eq!(classify_wolf_operand_domain(9_500_000), "high_sys_other");
        assert_eq!(audit_opcode_name(141), Some("ObsoleteVoice1x"));
        assert_eq!(audit_opcode_name(121), Some("SetVariable"));
        assert!(is_wolf_core_handled_opcode(141));

        let mut r = AuditReport::default();
        let cmds = [
            cmd(121, vec![2_000_000, 16_000_005, 0, 0x08], vec![], None),
            cmd(122, vec![3_000_000, 0x0002, 16_000_100], vec![], None),
            cmd(124, vec![2_000_000, 0x4000, 16_500_000, 0], vec![], None),
            cmd(250, vec![17_000_001, 0, 0, 0x1000, 2_000_001], vec![], None),
            cmd(121, vec![2_000_000, 2_000_001, 0, 0x08], vec![], None),
            cmd(141, vec![0, 1], vec!["Voice/a.wav"], None),
        ];
        audit_command_list(
            &mut r,
            "High.zip",
            "Map#4 Ev#2 p0",
            &cmds,
            GameAuditContext::default(),
            None,
        );
        let ha = &r.operand_domain_audit.high_address_operands;
        let keys: Vec<&str> = ha.keys().map(String::as_str).collect();
        assert!(keys.contains(&"high_16m:121:rhs1:16000005"), "{keys:?}");
        assert!(keys.contains(&"high_16m:124:arg2:16500000"), "{keys:?}");
        assert!(
            keys.iter().any(|k| k.starts_with("high_16m:122:")),
            "{keys:?}"
        );
        assert!(
            keys.iter()
                .any(|k| k.starts_with("other_high:250:") && k.ends_with(":17000001")),
            "{keys:?}"
        );
        assert!(!keys.iter().any(|k| k.contains("2000001")), "{keys:?}");
        let e = &ha["high_16m:121:rhs1:16000005"];
        assert!(e.games.contains("High.zip"));
        assert!(e.sample.contains("Map#4 Ev#2 p0[0]"));
        assert!(
            r.operand_domain_audit
                .anomalies
                .keys()
                .any(|k| k.starts_with("121:rhs1:ce:high_16m:")),
            "{:?}",
            r.operand_domain_audit.anomalies.keys().collect::<Vec<_>>()
        );
        // `op=141` (`ObsoleteVoice1x`) is now an explicit clean no-op in `vm.rs`.
        let sf = &r.param_domain_audit.silent_fallbacks;
        assert!(!sf.contains_key("vm:unsupported_op=141"));
        assert!(!sf.contains_key("vm:obsolete_op=141(ObsoleteVoice1x)"));
        let summary = format_audit_report_human(&r);
        assert!(summary.contains("[high_addr] high_16m:121:rhs1:16000005"));
    }

    #[test]
    fn proactive_inline_image_tag_stripping_and_malformed_detection() {
        let mut vfs = WolfVfs::new();
        for (path, bytes) in [
            ("Data/Pic/Test.jpg", vec![0xFF, 0xD8, 0xFF]),
            ("Data/Pic/Sheet.png", vec![0x89, b'P', b'N', b'G']),
            ("Data/Pic/Anim.png", vec![0x89, b'P', b'N', b'G']),
        ] {
            vfs.mount_loose_bytes(path, bytes, "test", wolf_vfs::MountPriority::Loose)
                .expect("mount loose file");
        }

        let mut report = AuditReport::default();
        let mut asset_ctx = AssetAuditContext::new("InlineTags.zip", &vfs, TextEncoding::Utf8);
        let cmds = [
            // Valid `<CUT>`, `<DIV>`, `<ANIME>` pointing to existing VFS assets -> ZERO false missing!
            cmd(
                101,
                vec![],
                vec![concat!(
                    r"\img[<CUT/X10-50/Y20-80>Pic/Test.jpg]",
                    r"\imgS[<DIV/X3/Y4/5>Pic/Sheet.png]",
                    r"\img[<ANIME/X3/Y5/12>Pic/Anim.png]",
                    r"\img[<DIV/X3/Y4/\v[0]>Pic/Sheet.png]",
                )],
                None,
            ),
            // Valid `<DIV>` pointing to a genuinely missing asset -> caught with stripped path!
            cmd(
                101,
                vec![],
                vec![r"\img[<DIV/X2/Y2/1>Pic/Missing.png]"],
                None,
            ),
            // Malformed and unknown `<...>` tags -> flagged in `malformed_inline_image_tags`, NOT false missing files
            cmd(
                101,
                vec![],
                vec![concat!(
                    r"\img[<ANIME/X3/Y5/S12>Pic/Anim.png]",
                    r"\img[<DIV/X3/Y4/99>Pic/Sheet.png]",
                    r"\img[<CUT/X50-10/Y0-20>Pic/Test.jpg]",
                    r"\img[<UNKNOWN/X1>Pic/Test.jpg]",
                    r"\img[<DIV/X3/Y4/1",
                )],
                None,
            ),
        ];
        audit_command_list(
            &mut report,
            "InlineTags.zip",
            "CE#1",
            &cmds,
            GameAuditContext::default(),
            Some(&mut asset_ctx),
        );

        // Existing assets behind `<CUT>`/`<DIV>`/`<ANIME>` (including dynamic `\v[0]`) resolved cleanly!
        assert_eq!(report.asset_audit.missing_inline_icons.len(), 1);
        assert_eq!(
            report.asset_audit.missing_inline_icons[0].asset_path,
            "Pic/Missing.png"
        );
        assert_eq!(
            report.asset_audit.missing_inline_icons[0].category,
            "inline_image"
        );

        // Valid tags recorded in `inline_image_tags`
        let valid_tags = &report.rich_text_audit.inline_image_tags;
        assert_eq!(valid_tags["inline_img:<CUT/X..-../Y..-..>"].hits, 1);
        assert_eq!(valid_tags["inline_img:<DIV/X../Y../..>"].hits, 2);
        assert_eq!(valid_tags["inline_img:<ANIME/X../Y../..>"].hits, 1);
        assert_eq!(valid_tags["inline_img:dynamic:<DIV>"].hits, 1);

        // Malformed / unknown tags flagged cleanly
        let bad_tags = &report.rich_text_audit.malformed_inline_image_tags;
        assert!(
            bad_tags.contains_key("malformed:<ANIME>:invalid_syntax"),
            "{bad_tags:?}"
        );
        assert!(
            bad_tags.contains_key("malformed:<DIV>:cell_out_of_range"),
            "{bad_tags:?}"
        );
        assert!(
            bad_tags.contains_key("malformed:<CUT>:non_positive_extent"),
            "{bad_tags:?}"
        );
        assert!(bad_tags.contains_key("unknown:<UNKNOWN>"), "{bad_tags:?}");

        let summary = format_audit_report_human(&report);
        assert!(summary.contains("inline_img:<ANIME/X../Y../..>"));
        assert!(summary.contains("[rt_inline_img_malformed] unknown:<UNKNOWN>"));
    }

    #[test]
    fn proactive_audio_codec_and_video_container_compat_audit() {
        let mut vfs = WolfVfs::new();
        for path in [
            "Data/BGM/theme.ogg",
            "Data/BGM/hq.flac.wolfx",
            "Data/BGM/modern.opus",
            "Data/BGM/aac_track.m4a",
            "Data/BGM/audio_mp4.mp4",
            "Data/BGM/legacy.wma",
            "Data/SE/retro.aiff",
            "Data/Movie/intro.mp4",
            "Data/Movie/ending.webm.wolfx",
            "Data/Movie/win_cutscene.wmv",
            "Data/Movie/old_op.avi",
        ] {
            vfs.mount_loose_bytes(path, vec![0], "test", wolf_vfs::MountPriority::Loose)
                .expect("mount loose file");
        }

        let mut report = AuditReport::default();
        audit_vfs_media_codecs(&mut report, "MediaGame.zip", &vfs);

        // SysDB with Map BGM (-3 explicit .mp3, row 0 .mid) and SysDB BGM/BGS/SE (.mid, .wav, .ape)
        let sys_db = Database {
            version: 0xC3,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            types: vec![
                // Type 0: Map settings (fields: 0=str, 1=bgm_sel, 2=bgs_sel, 3=int, 4=int, 5=bgm_file, 6=bgs_file)
                wolf_data::DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![2000, 1000, 1001, 1002, 1003, 2001, 2002],
                    rows: vec![wolf_data::DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![-3, 0, 0, 0],
                        strings: vec![ws("MapData/Map000.mps"), ws("BGM/explicit.mp3"), ws("")],
                    }],
                },
                // Type 1: BGM
                wolf_data::DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![2000],
                    rows: vec![wolf_data::DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("BGM/town.mid")],
                    }],
                },
                // Type 2: BGS
                wolf_data::DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![2000],
                    rows: vec![wolf_data::DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("BGS/rain.wav")],
                    }],
                },
                // Type 3: SE
                wolf_data::DatabaseType {
                    span: Span::new(0, 0),
                    tag: 0,
                    extra: None,
                    fields: vec![2000],
                    rows: vec![wolf_data::DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("SE/exotic.ape")],
                    }],
                },
            ],
            terminator: 0xC3,
        };
        audit_sysdb_audio(&mut report.audio_codec_audit, "MediaGame.zip", &sys_db);

        // Script commands: op=140 explicit file (.aac & .wma), op=150 video (.m4v & .ogv), inline \se
        let cmds = [
            cmd(
                140,
                vec![0x0200_0000, 0, 0, 0, 100, 100],
                vec!["BGM/adts.aac"],
                None,
            ),
            cmd(
                140,
                vec![0x0200_0020, 0, 0, 0, 100, 100],
                vec!["SE/legacy.wma"],
                None,
            ),
            cmd(
                101,
                vec![],
                vec![r"\se[<VOL=80/FREQ=100>SE/voice.ogg]Hello"],
                None,
            ),
            cmd(
                150,
                vec![0x0000, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["Movie/cut.m4v"],
                None,
            ),
            cmd(
                150,
                vec![0x0000, 2, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                vec!["<CUT/X0-320/Y0-240>Movie/theora.ogv"],
                None,
            ),
        ];
        audit_command_list(
            &mut report,
            "MediaGame.zip",
            "CE#5",
            &cmds,
            GameAuditContext::default(),
            None,
        );

        let aca = &report.audio_codec_audit;
        for ext in [
            "ogg", "flac", "opus", "m4a", "mp4", "mp3", "mid", "wav", "aac",
        ] {
            assert!(
                aca.supported_extensions.contains_key(ext),
                "missing supported audio ext {ext}: {:?}",
                aca.supported_extensions.keys().collect::<Vec<_>>()
            );
        }
        assert!(aca.has_unsupported());
        for ext in ["wma", "aiff", "ape"] {
            assert!(
                aca.unsupported_extensions.contains_key(ext),
                "missing unsupported audio ext {ext}"
            );
        }
        assert!(aca.supported_by_source.contains_key("map_bgm:mp3"));
        assert!(aca.supported_by_source.contains_key("map_bgs:wav"));
        assert!(aca.supported_by_source.contains_key("sysdb_bgm:mid"));
        assert!(aca.supported_by_source.contains_key("op140:aac"));
        assert!(aca.supported_by_source.contains_key("rt_se:ogg"));
        assert!(aca.unsupported_by_source.contains_key("op140:wma"));
        assert!(aca.unsupported_by_source.contains_key("sysdb_se:ape"));

        let vca = &report.video_compat_audit;
        for ext in ["mp4", "webm", "m4v", "ogv"] {
            assert!(
                vca.browser_native.contains_key(ext),
                "missing supported video ext {ext}"
            );
        }
        assert!(vca.browser_native_by_source.contains_key("op150:ogv"));
        // `Data/BGM/audio_mp4.mp4` must NOT be counted as video!
        assert_eq!(vca.browser_native["mp4"].hits, 1);
        assert!(vca.has_incompatible());
        for ext in ["wmv", "avi"] {
            assert!(
                vca.browser_incompatible.contains_key(ext),
                "missing incompatible video ext {ext}"
            );
        }
        assert!(!vca.browser_incompatible.contains_key("ogv"));

        let summary = format_audit_report_human(&report);
        assert!(summary.contains("[unsupported_audio] .wma"));
        assert!(summary.contains("[browser_incompatible_video] .wmv"));
        assert!(summary.contains("[browser_incompatible_video] .avi"));
        assert!(summary.contains("[video_browser_native] .ogv"));
    }

    #[test]
    fn cmp3x_permanent_static_audit_rules_cover_differential_classes() {
        use wolf_data::{DatabaseRow, DatabaseType};
        use wolf_vfs::MountPriority;

        let mut report = AuditReport::default();
        let game = "Cmp3xSuite.zip";

        // 1. Pre-bundled `Save/*` COW files & `common.sav`/`common.save` classification parity
        assert_eq!(
            classify_save_store_path("Save/common.sav"),
            "system_snapshot_basename"
        );
        assert_eq!(
            classify_save_store_path("Save/common.save"),
            "settings_basename"
        );
        let mut vfs = WolfVfs::new();
        vfs.mount_loose_bytes(
            "Save/SaveData99.sav",
            b"cfg".to_vec(),
            "test",
            MountPriority::Loose,
        )
        .unwrap();
        vfs.mount_loose_bytes(
            "CharaChip/shadow.png",
            b"png".to_vec(),
            "test",
            MountPriority::Loose,
        )
        .unwrap();
        for entry in vfs.entries() {
            let norm = entry.path.replace('\\', "/");
            if norm.to_ascii_lowercase().starts_with("save/") {
                let cls = classify_save_store_path(&norm);
                report
                    .save_target_audit
                    .prebundled_save_files
                    .entry(cls.to_owned())
                    .or_default()
                    .record(game, || format!("{game}:vfs:{norm}"));
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry(format!("vfs:prebundled_save:{cls}"))
                    .or_default()
                    .record(game, || format!("{game}:vfs:{norm}"));
            }
        }

        // 2. SysDB[0] looping map (`field 3 = 3`) & SysDB[9] shadow sheet
        let empty_ty = || DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![],
            rows: vec![],
        };
        let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_ty()).collect();
        types[0] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000, 1000, 1001, 1002],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![-1, -1, 3],
                strings: vec![ws("MapData/Map000.mps")],
            }],
        };
        types[9] = DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("CharaChip/shadow.png")],
            }],
        };
        let sys_db = Database {
            version: 0x05,
            compressed: false,
            is_utf8: true,
            had_guidelines_notice: false,
            types,
            terminator: 0xC3,
        };
        let mut asset_ctx = AssetAuditContext::new(game, &vfs, TextEncoding::Utf8);
        audit_sysdb_cmp3x_features(&mut report, &mut asset_ctx, game, &sys_db);

        // 3. Commands exercising all cmp-3x universal classes:
        //    - op=123 mode=4 hold-tick polling + extended pad 318
        //    - op=150 Move (`operation=1`) with non-zero pattern (`args[5]=3`)
        //    - op=250 dynamic `\udb[...]` name selector
        //    - op=300 dynamic name call
        //    - op=121 write Sys[52] & read Sys[84] on non-standard HD screen
        //    - op=112 read SysS[19] (third-party runtime ID = "" in Game.exe) & SysS[1]
        //    - op=101 `\f+[-2]` relative font size delta
        let cmds = [
            cmd(123, vec![2_000_000, 0x0004_1200, 318], vec![], None),
            cmd(
                150,
                vec![0x0001, 10, 0, 1, 1, 3, 255, 0, 0, 100, 0],
                vec![],
                None,
            ),
            cmd(
                250,
                vec![0, 0, 0, 0x0001_1200, 2_000_001],
                vec!["", r"\udb[0:0:0]"],
                None,
            ),
            cmd(300, vec![0, 0], vec![r"\s[1]"], None),
            cmd(121, vec![9_000_052, 130, 0, 0], vec![], None),
            cmd(121, vec![2_000_002, 9_000_084, 0, 0], vec![], None),
            cmd(112, vec![1, 9_900_019, 0], vec![""], None),
            cmd(112, vec![1, 9_900_001, 0], vec!["Z"], None),
            cmd(101, vec![], vec![r"\f+[-2]Small text\f+[2]Normal"], None),
            cmd(124, vec![2_000_003, 0x3000, 28], vec![], None),
        ];
        let game_ctx = GameAuditContext {
            is_nonstandard_screen_class: true,
            ..GameAuditContext::default()
        };
        audit_command_list(&mut report, game, "CE#1", &cmds, game_ctx, None);
        record_cmp3x_game_signals(&mut report, game, game_ctx);
        report.finalize_derived_audits();

        assert!(
            report.passed_invariants(),
            "{:?}",
            report.param_domain_audit.violations
        );
        assert!(report.param_domain_audit.silent_fallbacks.is_empty());
        // SysS[19] is zero_default_handled & Sys[5..=6, 26..=27] are populated/write_consumed
        assert_eq!(classify_wolf_core_sys_str(19), "zero_default_handled");
        assert_eq!(classify_wolf_core_sys_var(5), "populated");
        assert_eq!(classify_wolf_core_sys_var(26), "populated");
        assert_eq!(classify_wolf_core_sys_var_write(6), "write_consumed");
        assert_eq!(classify_wolf_core_sys_var_write(27), "write_consumed");
        assert!(
            report
                .system_var_audit
                .uninitialized_sys_str_reads
                .is_empty(),
            "SysS[19] must not trigger uninit_syss warning: {:?}",
            report.system_var_audit.uninitialized_sys_str_reads
        );
        assert_eq!(
            report.rich_text_audit.controls_by_status["rendered:\\f+[]"].hits,
            2
        );
        assert!(
            report
                .param_domain_audit
                .gamepad_button_checks
                .contains_key("123:pad_318")
        );
        for sig in [
            "vfs:prebundled_save:settings_basename",
            "sysdb0:looping_map:mode=3",
            "sysdb9:shadow_sheet",
            "op123:mode4_hold_ticks:pad",
            "op123:pad_ext_317_320",
            "op150:move_pattern_div",
            "op250:dynamic_name_selector_escape",
            "op300:dynamic_name_call",
            "sys52_57:binding_write",
            "syss1_6:label_read",
            "sys84:nonstandard_screen_class",
            "rich_text:font_size_delta",
            "op124:0x3000_sel28_triggered_event",
        ] {
            assert!(
                report.wolf3x_compat_audit.signals.contains_key(sig),
                "missing expected cmp3x signal {sig}: {:?}",
                report
                    .wolf3x_compat_audit
                    .signals
                    .keys()
                    .collect::<Vec<_>>()
            );
        }
        let summary = format_audit_report_human(&report);
        assert!(summary.contains("WOLF 3.x Differential Compatibility Signals (cmp-3x:"));
        assert!(summary.contains("[cmp3x_signal] sysdb0:looping_map:mode=3"));
        assert!(summary.contains("[prebundled_save] settings_basename"));
    }
}
