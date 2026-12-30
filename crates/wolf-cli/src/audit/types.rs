use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::tables::is_wolf_core_consumed_game_dat_config;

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageEntry {
    pub hits: u64,
    pub games: BTreeSet<String>,
    pub sample: String,
}

impl UsageEntry {
    pub(super) fn record(&mut self, game: &str, sample_fn: impl FnOnce() -> String) {
        self.hits += 1;
        self.games.insert(game.to_owned());
        if self.sample.is_empty() {
            self.sample = sample_fn();
        }
    }

    pub(super) fn merge(&mut self, other: &Self) {
        self.hits += other.hits;
        for g in &other.games {
            self.games.insert(g.clone());
        }
        if self.sample.is_empty() && !other.sample.is_empty() {
            self.sample.clone_from(&other.sample);
        }
    }
}

pub(super) fn merge_usage_map<K: Ord + Clone>(
    dst: &mut BTreeMap<K, UsageEntry>,
    src: &BTreeMap<K, UsageEntry>,
) {
    for (k, v) in src {
        dst.entry(k.clone()).or_default().merge(v);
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
    pub(super) fn record(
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
                self.min_sample.clone_from(s);
            }
        }
        if is_new_max {
            self.max = value;
            if let Some(ref s) = sample {
                self.max_sample.clone_from(s);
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

    pub(super) fn merge(&mut self, other: &Self) {
        if other.hits == 0 {
            return;
        }
        self.hits += other.hits;
        self.zero_hits += other.zero_hits;
        self.negative_hits += other.negative_hits;
        self.games.extend(other.games.iter().cloned());
        if other.min < self.min {
            self.min = other.min;
            self.min_sample.clone_from(&other.min_sample);
        }
        if other.max > self.max {
            self.max = other.max;
            self.max_sample.clone_from(&other.max_sample);
        }
        self.outside_typical_hits += other.outside_typical_hits;
        if self.outside_typical_sample.is_empty() && !other.outside_typical_sample.is_empty() {
            self.outside_typical_sample
                .clone_from(&other.outside_typical_sample);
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
    /// Commands inside an `op=102` choice branch (`401`/`421`/`402`..`499`) that read `Sys[20]`
    /// (`9_000_020` or `\sys[20]`), relying on native `Game.exe` (`0x6ac8c0..0x6ad108`) keeping
    /// the resolved choice cursor live until end-of-tick (#124).
    #[serde(default)]
    pub choice_sys20_in_branch: UsageEntry,
    /// `op=102` choice cancel-mode distribution decoded per native `Game.exe`
    /// (`cancel_cursor = ((flags >> 4) & 0x0F) - 2`: `0` = `421` branch, `1` = disallow,
    /// `2..=count+1` = select option `cancel_nibble - 2`, `> count+1` = out-of-range).
    #[serde(default)]
    pub choice_102_cancel_modes: BTreeMap<String, UsageEntry>,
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
        self.choice_sys20_in_branch
            .merge(&other.choice_sys20_in_branch);
        merge_usage_map(
            &mut self.choice_102_cancel_modes,
            &other.choice_102_cancel_modes,
        );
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
    pub(super) fn record(&mut self, game: &str, id: i32, sample_fn: impl FnOnce() -> String) {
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

    pub(super) fn merge(&mut self, other: &Self) {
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
            self.sample.clone_from(&other.sample);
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
