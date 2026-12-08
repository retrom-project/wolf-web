use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wolf_data::{
    detect_legacy_encoding, opcode_name, parse_common_events, parse_database, parse_game,
    parse_game_ini, parse_map, parse_tilesets, Database, GameConfig, Map, ParseOptions, RawCommand,
    RouteCommand, Span, TextEncoding, TileSetData, WolfString,
};
use wolf_media::{FontBank, FontSelector};
use wolf_vfs::WolfVfs;

use crate::mount::mount_game;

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
}

impl AuditReport {
    /// Returns `true` when parsing succeeded with zero hard Rule 1 / Rule 2 invariant violations.
    pub fn passed_invariants(&self) -> bool {
        self.failures.is_empty()
            && !self.font_audit.has_failures()
            && !self.asset_audit.has_critical_missing()
    }

    pub fn merge(&mut self, other: &Self) {
        self.games_scanned.extend(other.games_scanned.iter().cloned());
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
        merge_usage_map(&mut self.tile_flag_bits_defined, &other.tile_flag_bits_defined);
        merge_usage_map(&mut self.tile_flag_bits_placed, &other.tile_flag_bits_placed);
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
    }
}

fn merge_usage_map<K: Ord + Clone>(dst: &mut BTreeMap<K, UsageEntry>, src: &BTreeMap<K, UsageEntry>) {
    for (k, v) in src {
        dst.entry(k.clone()).or_default().merge(v);
    }
}

/// Deep static audit of a single game directory or `.zip` package.
pub fn audit_game(path: &Path, options: &ParseOptions) -> Result<AuditReport, String> {
    let mounted = mount_game(path)?;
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
    if let Ok(bytes) = vfs.read_basic_data_auto("BasicData/Game.dat") {
        match parse_game(&bytes, options) {
            Ok(game) => {
                if options.encoding == TextEncoding::Auto {
                    icon_list_encoding = detect_game_encoding(&game, ini_bytes.as_deref());
                }
                record_game_dat(&mut report, &game_label, &game);
            }
            Err(err) => report
                .failures
                .push(format!("{game_label}: BasicData/Game.dat: {err}")),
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
                asset_ctx.scan_database_inline_icons(&mut report.asset_audit, kind, &db);
                if kind == "SysDB" {
                    asset_ctx.audit_sysdb_parallax(&mut report.asset_audit, &db);
                    sys_db_opt = Some(db);
                }
            }
            Err(err) => report.failures.push(format!("{game_label}: {dat_path}: {err}")),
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
                for (ci, cmd) in ce.commands.iter().enumerate() {
                    audit_command(&mut report, &game_label, &loc_prefix, ci, cmd);
                    asset_ctx.audit_command_assets(&mut report.asset_audit, &loc_prefix, ci, cmd);
                }
            }
        }
        Err(err) => report
            .failures
            .push(format!("{game_label}: BasicData/CommonEvent.dat: {err}")),
    }

    // Maps
    let mut map_paths: Vec<String> = vfs
        .list("MapData/")
        .into_iter()
        .filter(|p| p.to_ascii_lowercase().ends_with(".mps"))
        .collect();
    map_paths.sort();

    for map_path in map_paths {
        match vfs
            .read_bytes(&map_path)
            .map_err(|e| e.to_string())
            .and_then(|b| parse_map(&b, &parse_opts).map_err(|e| e.to_string()))
        {
            Ok(parsed) => {
                audit_map(
                    &mut report,
                    &game_label,
                    &map_path,
                    &parsed.value,
                    tilesets_opt.as_ref(),
                    &mut asset_ctx,
                );
            }
            Err(err) => report.failures.push(format!("{game_label}: {map_path}: {err}")),
        }
    }

    Ok(report)
}

/// Deep static audit across every `.zip` game package in `corpus_dir`.
pub fn audit_corpus(corpus_dir: &Path, options: &ParseOptions) -> Result<AuditReport, String> {
    let entries = fs::read_dir(corpus_dir)
        .map_err(|e| format!("failed to read corpus directory '{}': {e}", corpus_dir.display()))?;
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
        match audit_game(&p, options) {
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
                        report
                            .tile_flag_bits_placed
                            .entry(bit)
                            .or_default()
                            .record(game_label, || {
                                format!("{game_label}:{map_path} ts={} word={word} flag=0x{bits:x}", map.tileset)
                            });
                    }
                }
            }
        }
        if let Some(base) = tset.base_image() {
            asset_ctx.check_tileset_image(
                &mut report.asset_audit,
                &base.text,
                || format!("{map_path} ts#{} base", map.tileset),
            );
        }
        for img_idx in used_autotile_indices {
            if let Some(img) = tset.images.get(img_idx) {
                asset_ctx.check_tileset_image(
                    &mut report.asset_audit,
                    &img.text,
                    || format!("{map_path} ts#{} autotile[{img_idx}]", map.tileset),
                );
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
                            format!("{loc_prefix}:c{ci} op=0x{:02x} var={} val={}", cond.op, cond.var, cond.value)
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

            for (ci, cmd) in page.commands.iter().enumerate() {
                audit_command(report, game_label, &loc_prefix, ci, cmd);
                asset_ctx.audit_command_assets(&mut report.asset_audit, &loc_prefix, ci, cmd);
            }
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
        .record(game_label, || format!("{loc} rc={} args={:?}", rc.opcode, rc.args));

    // Route 28 (VarSet) / 27 (SelfSwitch?) / 42/43/etc. can reference system vars
    for (ai, &v) in rc.args.iter().enumerate() {
        let is_write = rc.opcode == 28 && ai == 0;
        record_var_ref(report, game_label, v, is_write, || {
            format!("{loc}:rc{}[a{ai}]={v}", rc.opcode)
        });
    }
}

fn audit_command(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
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
                    .record(game_label, || format!("{loc_prefix}[{ci}] c{i} args={args:?}"));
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
                    .record(game_label, || format!("{loc_prefix}[{ci}] c{i} packed=0x{packed:08x}"));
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
            scan_text_control_codes(report, game_label, loc_prefix, ci, op, &s.text);
        }
    }

    // Variable read/write dataflow extraction
    audit_command_var_refs(report, game_label, loc_prefix, ci, op, args, argc, strc);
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
            format!("op=0x{f:04x}(lo=0x{:02x},hi=0x{:x}),argc={argc}", f & 0xFF, f >> 8)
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
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:08x}(b0=0x{:02x},b1=0x{:02x},b2=0x{:02x},b3=0x{:02x}),argc={argc},strs={strc}",
                f & 0xFF,
                (f >> 8) & 0xFF,
                (f >> 16) & 0xFF,
                (f >> 24) & 0xFF
            )
        }
        251 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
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
            if let Some(&dst) = args.first() {
                record_var_ref(report, game_label, dst, true, || {
                    format!("{loc_prefix}[{ci}]:121.dst(op=0x{:x})", flags as u32)
                });
            }
            if let Some(&rhs1) = args.get(1)
                && (flags & 0x01) == 0
            {
                record_var_ref(report, game_label, rhs1, false, || {
                    format!("{loc_prefix}[{ci}]:121.rhs1")
                });
            }
            if let Some(&rhs2) = args.get(2)
                && (flags & 0x02) == 0
            {
                record_var_ref(report, game_label, rhs2, false, || {
                    format!("{loc_prefix}[{ci}]:121.rhs2")
                });
            }
        }
        122 => {
            if let Some(&dst) = args.first() {
                record_var_ref(report, game_label, dst, true, || {
                    format!("{loc_prefix}[{ci}]:122.dst")
                });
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
            if let Some(&dst) = args.first() {
                record_var_ref(report, game_label, dst, true, || {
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
            // DB read/write: flags bit 0x1000 = write to DB, else read into args[4]
            let f = args.first().copied().unwrap_or(0) as u32;
            let db_write = (f & 0x1000) != 0;
            for (ai, &v) in args.iter().enumerate().skip(1) {
                let is_var_write = !db_write && ai == 4;
                record_var_ref(report, game_label, v, is_var_write, || {
                    format!("{loc_prefix}[{ci}]:250.a{ai}")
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
                if ai == 0 && matches!(op, 102 | 125 | 126 | 140 | 150 | 151 | 160..=162 | 220 | 240..=251 | 270 | 280 | 281 | 290) {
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

fn scan_text_control_codes(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    op: u32,
    text: &str,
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
                // Also capture \sys[N] / \s[N] references
                if has_bracket && (code.eq_ignore_ascii_case("\\sys[]") || code.eq_ignore_ascii_case("\\s[]"))
                    && let Some(close) = text[j + 1..].find(']')
                    && let Ok(num) = text[j + 1..j + 1 + close].trim().parse::<i32>()
                {
                    if code.eq_ignore_ascii_case("\\sys[]") {
                        record_var_ref(report, game_label, 9_000_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\sys[{num}]")
                        });
                    } else if (0..=99_999).contains(&num) {
                        record_var_ref(report, game_label, 3_000_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\s[{num}]")
                        });
                    }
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
        let name = opcode_name(op).unwrap_or("Unknown");
        out.push_str(&format!(
            "op={op} ({name}) [submodes={}, hits={total_hits}]:\n",
            submodes.len()
        ));
        let mut sorted: Vec<(&String, &UsageEntry)> = submodes.iter().collect();
        sorted.sort_by(|a, b| b.1.games.len().cmp(&a.1.games.len()).then(b.1.hits.cmp(&a.1.hits)));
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

    out.push_str("\n--- System String Variables (SysS[N] = 3_000_000+N) ---\n");
    let mut all_syss: BTreeSet<i32> = BTreeSet::new();
    all_syss.extend(r.sys_strs_read.keys().copied());
    all_syss.extend(r.sys_strs_write.keys().copied());
    for idx in all_syss {
        let rd = r.sys_strs_read.get(&idx);
        let wr = r.sys_strs_write.get(&idx);
        out.push_str(&format!(
            "  SysS[{idx:3}] R(g={},h={}) W(g={},h={}) | sample: {}\n",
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
            out.push_str(&format!("  ... and {} more {tag} entries\n", list.len() - 32));
        }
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
                summary
                    .load_errors
                    .push(format!("{game_label}:{}: read/decrypt failed: {err}", entry.path));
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
    WolfString::from_raw(
        bytes.to_vec(),
        Span::new(0, bytes.len()),
        encoding,
        false,
    )
    .text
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
            seen_static_files: BTreeSet::new(),
        }
    }

    fn verify_encoded_icon_list(&mut self, audit: &mut AssetReachabilityAudit) {
        for (&icon_id, path) in &self.encoded_icons {
            audit.inline_icon_refs_checked += 1;
            if !vfs_asset_exists(self.vfs, path) {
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
        if let Some(mapped) = self.encoded_icons.get(&icon_id)
            && vfs_asset_exists(self.vfs, mapped)
        {
            return;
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

    fn scan_text_for_static_icons(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        text: &str,
        source: &str,
    ) {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i + 3 < bytes.len() {
            if bytes[i] == b'\\' {
                if bytes[i + 1] == b'\\' {
                    i += 2;
                    continue;
                }
                if (bytes[i + 1] == b'i' || bytes[i + 1] == b'I') && bytes[i + 2] == b'[' {
                    let start = i + 3;
                    if let Some(rel_end) = text[start..].find(']') {
                        let inner = text[start..start + rel_end].trim();
                        if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit())
                            && let Ok(icon_id) = inner.parse::<u32>()
                        {
                            self.check_inline_icon_id(audit, icon_id, || {
                                format!("{source}:\\i[{icon_id}]")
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

    fn scan_database_inline_icons(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        kind: &str,
        db: &Database,
    ) {
        // Only audit DB-table `\i[N]` entries when the game ships icon assets in `BasicData/`;
        // games that strip all default `BasicData/icon*` files keep unused WOLF BasicSystem
        // RPG item/weapon/armor template rows in `DataBase.dat` that are never displayed.
        // Active script `\i[N]` references in CommonEvents and MapEvents are always checked.
        if !self.has_any_icon_assets {
            return;
        }
        for (ti, ty) in db.types.iter().enumerate() {
            for (ri, row) in ty.rows.iter().enumerate() {
                for (si, s) in row.strings.iter().enumerate() {
                    if s.text.contains("\\i[") || s.text.contains("\\I[") {
                        let src = format!("{kind}[{ti}][{ri}].s{si}");
                        self.scan_text_for_static_icons(audit, &s.text, &src);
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
        if lower.starts_with("save/")
            || lower.starts_with("data/save/")
            || !lower.contains('.')
        {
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
        // Scan static literal `\i[N]` across text-bearing commands.
        if matches!(op, 101 | 102 | 122 | 150) {
            let src = format!("{loc_prefix}[{ci}](op={op})");
            for s in &cmd.strings {
                if s.text.contains("\\i[") || s.text.contains("\\I[") {
                    self.scan_text_for_static_icons(audit, &s.text, &src);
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
                    // Note: Windows relative paths in WOLF may use backslashes as path separators
                    // (`Picture\foo.png`) vs WOLF escapes (`\s[0]`, `\cself[0]`). Only skip when
                    // the string contains a WOLF variable/text escape pattern (`\...[`).
                    if !contains_wolf_var_escape(raw) {
                        self.check_static_path_allow_backslash(
                            audit,
                            "picture_150",
                            raw,
                            || format!("{loc_prefix}[{ci}]:op=150"),
                        );
                    }
                }
            }
            122 => {
                let flags = cmd.args.get(1).copied().unwrap_or(0) as u32;
                if (flags & 0x0F00) == 0x0500
                    && let Some(s) = cmd.strings.first()
                {
                    let raw = s.text.trim();
                    if !raw.starts_with("<<") && !contains_wolf_var_escape(raw) {
                        self.check_static_path_allow_backslash(
                            audit,
                            "file_read_122",
                            raw,
                            || format!("{loc_prefix}[{ci}]:op=122(0x500)"),
                        );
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
        WolfString::from_raw(s.as_bytes().to_vec(), Span::new(0, s.len()), TextEncoding::Utf8, true)
    }

    fn cmd(opcode: u32, args: Vec<i32>, strings: Vec<&str>, movement: Option<MoveData>) -> RawCommand {
        RawCommand {
            span: Span::new(0, 0),
            opcode,
            indent: 0,
            args,
            strings: strings.into_iter().map(ws).collect(),
            extension: None,
            movement,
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
            cmd(122, vec![9_900_062, 0], vec!["\\wE[3]\\c[1]\\r[漢字,かんじ]"], None),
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
        assert_eq!(audit.missing_inline_icons[0].asset_path, "BasicData/icon77.png");

        // Tileset checks: base_ok exists, autotile missing
        ctx.check_tileset_image(&mut audit, "MapChip/base_ok.png", || "m1:base".into());
        ctx.check_tileset_image(&mut audit, "MapChip/auto_missing.png", || "m1:auto".into());
        assert_eq!(audit.missing_tilesets.len(), 1);
        assert_eq!(audit.missing_tilesets[0].asset_path, "MapChip/auto_missing.png");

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
        assert_eq!(audit.missing_parallaxes[0].asset_path, "Picture/bg_missing.png");

        // Commands: \i[5] ok via EncodedIconList, \i[99] missing;
        // op=150 static file ok/missing + dynamic \s[0] skipped;
        // op=122 0x500 static file ok/missing + <<GET_FILE_EXIST>> & Save/ skipped.
        let cmds = [
            cmd(101, vec![], vec!["\\i[5] ok and \\i[99] missing"], None),
            cmd(150, vec![0], vec!["Picture\\pic_ok.png"], None),
            cmd(150, vec![0], vec!["Picture\\pic_missing.png"], None),
            cmd(150, vec![0], vec!["Picture\\dyn_\\s[0].png"], None),
            cmd(122, vec![3_000_000, 0x500], vec!["Data/txt/0001.txt"], None),
            cmd(122, vec![3_000_000, 0x500], vec!["Data/txt/absent.txt"], None),
            cmd(122, vec![3_000_000, 0x500], vec!["<<GET_FILE_EXIST>>Data/txt/probe.txt"], None),
            cmd(122, vec![3_000_000, 0x500], vec!["Save/runtime.sav"], None),
        ];
        for (i, c) in cmds.iter().enumerate() {
            ctx.audit_command_assets(&mut audit, "CE#0", i, c);
        }
        assert!(audit.missing_inline_icons.iter().any(|x| x.asset_path == "\\i[99]"));
        assert_eq!(audit.missing_static_files.len(), 2);
        assert!(audit.missing_static_files.iter().any(|x| x.asset_path == "Picture/pic_missing.png"));
        assert!(audit.missing_static_files.iter().any(|x| x.asset_path == "Data/txt/absent.txt"));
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
        audit_font_bytes(&mut summary, "TestGame.zip", "Font/corrupt.ttf", vec![0, 1, 2, 3]);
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
}
