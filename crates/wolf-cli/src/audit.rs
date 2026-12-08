use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wolf_data::{
    detect_legacy_encoding, opcode_name, parse_common_events, parse_database, parse_game,
    parse_game_ini, parse_map, parse_tilesets, GameConfig, Map, ParseOptions, RawCommand,
    RouteCommand, TextEncoding, TileSetData,
};

use crate::mount::mount_game;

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
}

impl AuditReport {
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

    let mut effective_encoding = options.encoding;
    if let Ok(bytes) = vfs.read_basic_data_auto("BasicData/Game.dat") {
        match parse_game(&bytes, options) {
            Ok(game) => {
                if options.encoding == TextEncoding::Auto {
                    effective_encoding = detect_game_encoding(&game, ini_bytes.as_deref());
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

    let parse_opts = ParseOptions {
        limits: options.limits,
        encoding: effective_encoding,
    };

    // Databases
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
                let db = &parsed.value;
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
                        format!("{game_label}:{dat_path} types={} rows={non_empty_rows}", db.types.len())
                    });
            }
            Err(err) => report.failures.push(format!("{game_label}: {dat_path}: {err}")),
        }
    }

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
) {
    report.maps_scanned += 1;

    // Placed tile flags
    if let (Some(ts_data), Some(tiles)) = (tilesets, map.tiles.as_ref())
        && let Some(tset) = ts_data.tilesets.get(map.tileset as usize)
    {
        for &word in tiles {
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
    }

    for ev in &map.events {
        for (pi, page) in ev.pages.iter().enumerate() {
            let loc_prefix = format!("{game_label}:{map_path}:Ev#{}p{pi}", ev.id);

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

    out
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
}
