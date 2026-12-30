mod choice102;
mod commands;
mod domains;
mod domains_fx290;
mod domains_pic150;
mod domains_system;
mod fonts_assets;
mod format;
mod format_rules;
mod media;
mod operands;
mod report;
mod rich_text;
mod save_targets;
mod slice_text_hook;
mod tables;
mod types;
mod var_refs;

use std::collections::BTreeSet;
use std::path::Path;

use wolf_data::{
    Database, GameConfig, Map, Page, ParseOptions, TextEncoding, TileSetData,
    detect_legacy_encoding, parse_common_events, parse_database, parse_game, parse_game_ini,
    parse_map, parse_tilesets,
};
use wolf_vfs::WolfVfs;

#[cfg(test)]
use wolf_data::{RawCommand, RouteCommand};

use crate::mount::{discover_corpus_targets, mount_game_with_dxa_keys};

use commands::{GameAuditContext, audit_command_list, audit_route};
use fonts_assets::{AssetAuditContext, audit_sub_atlas_charachips, contains_wolf_var_escape};
use media::{
    audit_sysdb_audio, audit_sysdb_cmp3x_features, audit_vfs_media_codecs,
    record_cmp3x_game_signals,
};
use rich_text::{audit_database_expansion_templates, audit_database_rich_text};
use save_targets::has_suffix_ci;
use var_refs::record_var_ref;

#[cfg(test)]
use commands::audit_command;

pub use fonts_assets::{audit_font_bytes, audit_vfs_fonts};
pub use format::format_audit_report_human;
pub use media::{
    is_browser_incompatible_video_extension, is_browser_native_video_extension,
    is_known_unsupported_audio_extension, is_supported_audio_extension,
};
pub use operands::classify_wolf_operand_domain;
pub use report::{AuditReport, SystemVarAudit, SystemVarSlotAudit};
pub use save_targets::classify_save_store_path;
pub use tables::{
    audit_opcode_name, classify_wolf_core_sys_str, classify_wolf_core_sys_var,
    classify_wolf_core_sys_var_write, is_known_noop_game_dat_config,
    is_supported_122_special_query, is_supported_generated_window_tag,
    is_wolf_core_consumed_game_dat_config, is_wolf_core_handled_124_selector,
    is_wolf_core_handled_290_chara_submode, is_wolf_core_handled_290_map_flags,
    is_wolf_core_handled_290_mask_mode, is_wolf_core_handled_290_pic_flags,
    is_wolf_core_handled_opcode, is_wolf_core_handled_route_opcode,
    is_wolf_core_optional_ext_opcode, is_wolf_core_sys_var_write_consumed,
};
pub use types::{
    AssetReachabilityAudit, AssetReachabilityIssue, AudioCodecAudit, FontAuditSummary,
    FontMetricsAuditEntry, GameConfigAndLayerAudit, GameConfigSlotAudit, OperandDomainAudit,
    ParamDomainAudit, ParamDomainStat, ParamDomainViolation, PictureLayerBucketStat, RichTextAudit,
    SaveTargetAudit, UsageEntry, VideoCompatAudit, Wolf3xCompatAudit,
};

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

    let (icon_list_encoding, game_ctx) =
        audit_game_dat(&mut report, &game_label, vfs, options, ini_bytes.as_deref());

    // Preserve `TextEncoding::Auto` per-file harmonization (matching `WolfEngine::boot`) so
    // localized games with mixed GBK UI text + CP932 archive asset filenames resolve cleanly.
    let parse_opts = *options;

    // Permanent Audit Rule 1: Static all-font vertical metrics audit across all VFS fonts.
    audit_vfs_fonts(&mut report.font_audit, &game_label, vfs);

    // Proactive static media audits: VFS audio codec/container & browser video container coverage.
    audit_vfs_media_codecs(&mut report, &game_label, vfs);

    // Permanent cmp-3x Rule: audit pre-bundled `Save/*` files shipped in VFS (COW save fallback).
    audit_prebundled_saves(&mut report, &game_label, vfs);

    // Permanent static scan for sub-atlas `CharaChip/*` sprites (`width < columns || height < 4`).
    audit_sub_atlas_charachips(
        &mut report,
        &game_label,
        vfs,
        game_ctx.actor_directions,
        game_ctx.actor_patterns,
    );

    // Permanent Audit Rule 2: Track VFS asset reachability across databases, tilesets, CEs, and maps.
    let mut asset_ctx = AssetAuditContext::new(&game_label, vfs, icon_list_encoding);
    asset_ctx.verify_encoded_icon_list(&mut report.asset_audit);

    audit_game_databases(&mut report, &mut asset_ctx, &game_label, vfs, &parse_opts);
    let tilesets_opt = audit_game_tilesets(&mut report, &game_label, vfs, &parse_opts);
    audit_game_common_events(
        &mut report,
        &mut asset_ctx,
        &game_label,
        vfs,
        &parse_opts,
        game_ctx,
    );
    audit_game_maps(
        &mut report,
        &mut asset_ctx,
        &game_label,
        vfs,
        &parse_opts,
        tilesets_opt.as_ref(),
        game_ctx,
    );
    audit_vfs_txt_rich_text_collisions(&mut report, &game_label, vfs, parse_opts.encoding);

    record_cmp3x_game_signals(&mut report, &game_label, game_ctx);
    report.finalize_derived_audits();
    Ok(report)
}

fn audit_game_dat(
    report: &mut AuditReport,
    game_label: &str,
    vfs: &WolfVfs,
    options: &ParseOptions,
    ini_bytes: Option<&[u8]>,
) -> (TextEncoding, GameAuditContext) {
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
                    icon_list_encoding = detect_game_encoding(&game, ini_bytes);
                }
                game_ctx = GameAuditContext::from_game(&game);
                record_game_dat(report, game_label, &game);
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
    (icon_list_encoding, game_ctx)
}

fn audit_prebundled_saves(report: &mut AuditReport, game_label: &str, vfs: &WolfVfs) {
    for entry in vfs.entries() {
        let norm = entry.path.replace('\\', "/");
        if norm.to_ascii_lowercase().starts_with("save/") {
            let cls = classify_save_store_path(&norm);
            report
                .save_target_audit
                .prebundled_save_files
                .entry(cls.to_owned())
                .or_default()
                .record(game_label, || format!("{game_label}:vfs:{norm}"));
            report
                .wolf3x_compat_audit
                .signals
                .entry(format!("vfs:prebundled_save:{cls}"))
                .or_default()
                .record(game_label, || format!("{game_label}:vfs:{norm}"));
        }
    }
}

fn audit_game_databases(
    report: &mut AuditReport,
    asset_ctx: &mut AssetAuditContext<'_>,
    game_label: &str,
    vfs: &WolfVfs,
    parse_opts: &ParseOptions,
) {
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
            .and_then(|b| parse_database(&b, parse_opts).map_err(|e| e.to_string()))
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
                    .record(game_label, || {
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
                        .record(game_label, || {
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
                    game_label,
                    kind,
                    &db,
                );
                audit_database_rich_text(report, game_label, kind, &db);
                asset_ctx.scan_database_inline_icons(&mut report.asset_audit, kind, &db);
                if kind == "SysDB" {
                    asset_ctx.audit_sysdb_parallax(&mut report.asset_audit, &db);
                    asset_ctx.load_sysdb_transition_masks(&db);
                    audit_sysdb_audio(&mut report.audio_codec_audit, game_label, &db);
                    audit_sysdb_cmp3x_features(report, asset_ctx, game_label, &db);
                    sys_db_opt = Some(db);
                }
            }
            Err(err) => report
                .failures
                .push(format!("{game_label}: {dat_path}: {err}")),
        }
    }
    let _ = sys_db_opt;
}

fn audit_game_tilesets(
    report: &mut AuditReport,
    game_label: &str,
    vfs: &WolfVfs,
    parse_opts: &ParseOptions,
) -> Option<TileSetData> {
    match vfs
        .read_basic_data_auto("BasicData/TileSetData.dat")
        .map_err(|e| e.to_string())
        .and_then(|b| parse_tilesets(&b, parse_opts).map_err(|e| e.to_string()))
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
                                .record(game_label, || {
                                    format!("{game_label}:ts#{tsi}[{fi}]=0x{bits:x}")
                                });
                        }
                    }
                }
            }
            Some(ts)
        }
        Err(err) => {
            report
                .failures
                .push(format!("{game_label}: BasicData/TileSetData.dat: {err}"));
            None
        }
    }
}

fn audit_game_common_events(
    report: &mut AuditReport,
    asset_ctx: &mut AssetAuditContext<'_>,
    game_label: &str,
    vfs: &WolfVfs,
    parse_opts: &ParseOptions,
    game_ctx: GameAuditContext,
) {
    match vfs
        .read_basic_data_auto("BasicData/CommonEvent.dat")
        .map_err(|e| e.to_string())
        .and_then(|b| parse_common_events(&b, parse_opts).map_err(|e| e.to_string()))
    {
        Ok(parsed) => {
            for ce in &parsed.value.events {
                report.common_events_scanned += 1;
                let loc_prefix = format!("{game_label}:CE#{}", ce.id);
                report
                    .common_cond_flags
                    .entry(ce.condition.flags)
                    .or_default()
                    .record(game_label, || {
                        format!(
                            "{loc_prefix}({:?}) lhs={} rhs={}",
                            ce.name.text, ce.condition.encoded_lhs, ce.condition.raw_rhs
                        )
                    });
                record_var_ref(report, game_label, ce.condition.encoded_lhs, false, || {
                    format!("{loc_prefix}:cond.lhs")
                });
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
                    report,
                    game_label,
                    &loc_prefix,
                    &ce.commands,
                    ce_ctx,
                    Some(asset_ctx),
                );
            }
        }
        Err(err) => report
            .failures
            .push(format!("{game_label}: BasicData/CommonEvent.dat: {err}")),
    }
}

fn audit_game_maps(
    report: &mut AuditReport,
    asset_ctx: &mut AssetAuditContext<'_>,
    game_label: &str,
    vfs: &WolfVfs,
    parse_opts: &ParseOptions,
    tilesets: Option<&TileSetData>,
    game_ctx: GameAuditContext,
) {
    // Maps (discover all `*.mps` across VFS so WOLF 1.x games using non-`MapData/` folders are covered)
    let mut map_paths: Vec<String> = vfs
        .list("")
        .into_iter()
        .filter(|p| has_suffix_ci(p, ".mps"))
        .collect();
    map_paths.sort();

    for map_path in map_paths {
        match vfs
            .read_bytes(&map_path)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                let b = wolf_vfs::unprotect_map_data(&raw);
                parse_map(&b, parse_opts).map_err(|e| e.to_string())
            }) {
            Ok(parsed) => {
                audit_map(
                    report,
                    game_label,
                    &map_path,
                    &parsed.value,
                    tilesets,
                    game_ctx,
                    asset_ctx,
                );
            }
            Err(err) => report
                .failures
                .push(format!("{game_label}: {map_path}: {err}")),
        }
    }
}

/// Deep static audit across every game archive or unpacked game directory under `corpus_dir`.
pub fn audit_corpus(corpus_dir: &Path, options: &ParseOptions) -> Result<AuditReport, String> {
    audit_corpus_with_options(corpus_dir, options, &[], false)
}

/// Deep static audit across every game archive or unpacked game directory under `corpus_dir`
/// with optional custom DXA v8 keys.
pub fn audit_corpus_with_dxa_keys(
    corpus_dir: &Path,
    options: &ParseOptions,
    dxa_keys: &[String],
) -> Result<AuditReport, String> {
    audit_corpus_with_options(corpus_dir, options, dxa_keys, false)
}

/// Deep static audit across every game archive or unpacked game directory under `corpus_dir`
/// with optional custom DXA v8 keys and recursive directory discovery.
pub fn audit_corpus_with_options(
    corpus_dir: &Path,
    options: &ParseOptions,
    dxa_keys: &[String],
    recursive: bool,
) -> Result<AuditReport, String> {
    let paths = discover_corpus_targets(corpus_dir, recursive)?;
    if paths.is_empty() {
        return Err(format!(
            "no game archives or game directories found in '{}'",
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

fn audit_map_tiles(
    report: &mut AuditReport,
    game_label: &str,
    map_path: &str,
    map: &Map,
    tilesets: Option<&TileSetData>,
    asset_ctx: &mut AssetAuditContext<'_>,
) {
    // Placed tile flags & Permanent Audit Rule 2: TileSet / MapChip VFS reachability
    let Some(ts_data) = tilesets else {
        return;
    };
    let Some(tiles) = map.tiles.as_ref() else {
        return;
    };
    let Some(tset) = ts_data.tilesets.get(map.tileset as usize) else {
        return;
    };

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
                            format!(
                                "{game_label}:{map_path} ts={} word={word} flag=0x{bits:x}",
                                map.tileset
                            )
                        });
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

fn audit_map_event_page(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    page: &Page,
    game_ctx: GameAuditContext,
    asset_ctx: &mut AssetAuditContext<'_>,
) {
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
            audit_route(report, game_label, loc_prefix, "page", rc);
        }
    }

    if let Some(pt) = page.page_transfer
        && pt != 0
    {
        report
            .page_extras
            .entry(format!("page_transfer={pt}"))
            .or_default()
            .record(game_label, || loc_prefix.to_owned());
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
            .record(game_label, || loc_prefix.to_owned());
    }
    if page.collision_width != 0 || page.collision_height != 0 {
        report
            .page_extras
            .entry(format!(
                "trigger_expand=({},{})",
                page.collision_width, page.collision_height
            ))
            .or_default()
            .record(game_label, || loc_prefix.to_owned());
        // Solid (`flags & 0x08 == 0`) expanded `PlayerTouch` (`trigger == 3`) events rely on
        // native step-start `ex + 1` / `ey` touch expansion (`シュヴァリエ` talk prompt).
        if page.conditions.trigger == 3 && (page.flags & 0x08) == 0 {
            report
                .wolf3x_compat_audit
                .signals
                .entry("map_event:expanded_solid_player_touch".to_owned())
                .or_default()
                .record(game_label, || {
                    format!(
                        "{loc_prefix} exp=({},{}) flags=0x{:02x}",
                        page.collision_width, page.collision_height, page.flags
                    )
                });
        }
    }
    if page.graphic.render_mode != 0 {
        report
            .page_extras
            .entry(format!("render_mode={}", page.graphic.render_mode))
            .or_default()
            .record(game_label, || loc_prefix.to_owned());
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
        loc_prefix,
        &page.commands,
        map_ctx,
        Some(asset_ctx),
    );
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
    audit_map_tiles(report, game_label, map_path, map, tilesets, asset_ctx);

    let mut expanded_solid_touch: Vec<(u32, i32, i32, i32, i32)> = Vec::new();
    let mut half_shifted_solid: Vec<(u32, u32, u32)> = Vec::new();
    let mut unshifted_player_touch: Vec<(u32, u32, u32)> = Vec::new();
    let mut passable_decide: Vec<(u32, u32, u32)> = Vec::new();
    let mut solid_decide: Vec<(u32, u32, u32)> = Vec::new();
    for ev in &map.events {
        let p0_flags = ev.pages.first().map_or(0, |p| p.flags);
        let y_half_shifted = (p0_flags & 0x40) != 0;
        let mut best_exp: Option<(i32, i32)> = None;
        let mut has_solid_visual = false;
        let mut has_player_touch = false;
        let mut has_passable_decide = false;
        let mut has_solid_decide = false;
        for (pi, page) in ev.pages.iter().enumerate() {
            let loc_prefix = format!("{game_label}:{map_path}:Ev#{}p{pi}", ev.id);
            audit_map_event_page(report, game_label, &loc_prefix, page, game_ctx, asset_ctx);
            if page.conditions.trigger == 2
                && page.conditions.conditions.iter().any(|c| {
                    (c.op & 1) != 0
                        && matches!(c.op >> 4, 2 | 3)
                        && (1_000_000..=1_000_009).contains(&c.var)
                        && c.value == 0
                })
            {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("map_event:parallel_page_default_zero_self_cond".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!(
                            "{game_label}:{map_path}:Ev#{}p{pi}({:?})",
                            ev.id, ev.name.text
                        )
                    });
            }
            if page.conditions.trigger == 3 {
                has_player_touch = true;
            }
            let page_has_visual = page.graphic.tile_id >= 0 || !page.graphic.name.text.is_empty();
            let page_is_through = (page.flags & 0x08) != 0;
            if !page_is_through && (page.flags & 0x10) == 0 && page_has_visual {
                has_solid_visual = true;
            }
            if page.conditions.trigger == 0 {
                if page_is_through || !page_has_visual {
                    has_passable_decide = true;
                } else if page.commands.iter().any(|c| c.opcode != 0) {
                    has_solid_decide = true;
                }
            }
            if page.conditions.trigger == 3
                && !page_is_through
                && (page.collision_width != 0 || page.collision_height != 0)
            {
                let ex = i32::from(page.collision_width);
                let ey = i32::from(page.collision_height);
                best_exp = Some(match best_exp {
                    Some((bx, by)) => (bx.max(ex), by.max(ey)),
                    None => (ex, ey),
                });
            }
        }
        if let Some((ex, ey)) = best_exp {
            expanded_solid_touch.push((ev.id, ev.x as i32 * 2, ev.y as i32 * 2, ex, ey));
        }
        if y_half_shifted && has_solid_visual {
            half_shifted_solid.push((ev.id, ev.x, ev.y));
        }
        if !y_half_shifted && has_player_touch {
            unshifted_player_touch.push((ev.id, ev.x, ev.y));
        }
        if has_passable_decide {
            passable_decide.push((ev.id, ev.x, ev.y));
        }
        if has_solid_decide {
            solid_decide.push((ev.id, ev.x, ev.y));
        }
    }

    // Detect `0x40` Y-half-shifted solid events (`y*2 - 1`) stacked directly above an unshifted
    // `PlayerTouch` event (`y*2`) on the same tile: requires full-tile `can_step` (`step == 2`)
    // to match native `sub_445390` and skip `to[1] - 1` event collision.
    for &(solid_id, sx, sy) in &half_shifted_solid {
        for &(touch_id, tx, ty) in &unshifted_player_touch {
            if solid_id != touch_id && sx == tx && sy == ty {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("map_event:half_shifted_solid_above_player_touch".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!(
                            "{game_label}:{map_path}:Ev#{solid_id}(0x40)+Ev#{touch_id}@({sx},{sy})"
                        )
                    });
            }
        }
    }

    // Detect same-map pairs of expanded solid `PlayerTouch` events whose step-start trigger
    // footprints overlap (requiring the multi-event `pending_triggered_events` trigger queue).
    for (i, &(id_a, ax, ay, ex_a, ey_a)) in expanded_solid_touch.iter().enumerate() {
        for &(id_b, bx, by, ex_b, ey_b) in &expanded_solid_touch[i + 1..] {
            if (ax - bx).abs() <= ex_a + ex_b + 2 && (ay - by).abs() <= ey_a + ey_b + 2 {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("map_event:overlapping_expanded_player_touch".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!(
                            "{game_label}:{map_path}:Ev#{id_a}({},{})+Ev#{id_b}({},{})",
                            ax / 2,
                            ay / 2,
                            bx / 2,
                            by / 2
                        )
                    });
            }
        }
    }

    // Detect passable/invisible Decide (`trigger == 0`) events orthogonally adjacent to a solid
    // Decide event (requiring native `sub_449FA0` dual `sub_448F50` + `sub_4492B0` scanning).
    for &(pass_id, px, py) in &passable_decide {
        for &(solid_id, sx, sy) in &solid_decide {
            if pass_id != solid_id && px.abs_diff(sx) + py.abs_diff(sy) == 1 {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("map_event:passable_decide_adjacent_to_solid_decide".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{game_label}:{map_path}:Ev#{pass_id}({px},{py})+Ev#{solid_id}({sx},{sy})")
                    });
            }
        }
    }
}

/// Scans VFS `.txt` script/data files for `[N]` section headers preceded by rich-text display
/// codes (`\c[N]`, `\f[N]`, `\i[N]`, `\m[N]`), which require native `sub_41A4C0` / `sub_4262D0`
/// rich-text-token-aware string slicing in `op=122` and `op=112`.
fn audit_vfs_txt_rich_text_collisions(
    report: &mut AuditReport,
    game_label: &str,
    vfs: &WolfVfs,
    encoding: TextEncoding,
) {
    for entry in vfs.entries() {
        let lower = entry.path.to_ascii_lowercase();
        let is_txt = Path::new(&entry.path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"));
        if !is_txt || lower.starts_with("save/") {
            continue;
        }
        let Ok(raw) = vfs.read_bytes(&entry.path) else {
            continue;
        };
        let decoded = wolf_data::decode_text_document(&raw, encoding).0;
        let mut seen_rich_num: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for (li, line) in decoded.split('\n').enumerate() {
            let mut rest = line;
            while let Some(pos) = rest.find('\\') {
                let tail = &rest[pos + 1..];
                let bytes = tail.as_bytes();
                if bytes.len() >= 3
                    && matches!(
                        bytes[0],
                        b'c' | b'C' | b'f' | b'F' | b'i' | b'I' | b'm' | b'M'
                    )
                    && bytes[1] == b'['
                    && let Some(end) = tail[2..].find(']')
                {
                    let inner = &tail[2..2 + end];
                    if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                        seen_rich_num.entry(inner.to_owned()).or_insert(li + 1);
                    }
                }
                rest = tail;
            }
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 3 {
                let inner = &trimmed[1..trimmed.len() - 1];
                if inner.bytes().all(|b| b.is_ascii_digit())
                    && let Some(&first_line) = seen_rich_num.get(inner)
                {
                    report
                        .wolf3x_compat_audit
                        .signals
                        .entry("vfs_txt:section_tag_collides_with_rich_text_code".to_owned())
                        .or_default()
                        .record(game_label, || {
                            format!(
                                "{game_label}:{}:\\*[{}]@L{first_line}->[{}]@L{}",
                                entry.path,
                                inner,
                                inner,
                                li + 1
                            )
                        });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
