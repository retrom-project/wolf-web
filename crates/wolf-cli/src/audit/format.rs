use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::format_rules::{
    format_param_domain_section, format_surface_and_media_sections,
    format_sysvar_and_config_sections,
};
use super::report::AuditReport;
use super::tables::audit_opcode_name;
use super::types::UsageEntry;

/// Formats up to 8 game labels (`.zip` suffix stripped) for human audit report lines.
pub(super) fn format_game_list(games: &BTreeSet<String>) -> String {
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

fn format_rw_var_section(
    out: &mut String,
    header: &str,
    prefix: &str,
    pad_width: usize,
    read_map: &BTreeMap<i32, UsageEntry>,
    write_map: &BTreeMap<i32, UsageEntry>,
) {
    let _ = writeln!(out, "\n--- {header} ---");
    let mut all_ids: BTreeSet<i32> = BTreeSet::new();
    all_ids.extend(read_map.keys().copied());
    all_ids.extend(write_map.keys().copied());
    for id in all_ids {
        let rd = read_map.get(&id);
        let wr = write_map.get(&id);
        let id_str = if pad_width > 0 {
            format!("{id:width$}", width = pad_width)
        } else {
            id.to_string()
        };
        let _ = writeln!(
            out,
            "  {prefix}[{id_str}] R(g={},h={}) W(g={},h={}) | sample: {}",
            rd.map_or(0, |u| u.games.len()),
            rd.map_or(0, |u| u.hits),
            wr.map_or(0, |u| u.games.len()),
            wr.map_or(0, |u| u.hits),
            wr.or(rd).map_or("", |u| u.sample.as_str())
        );
    }
}

fn format_opcodes_and_vars_section(out: &mut String, r: &AuditReport) {
    out.push_str("\n--- Opcode Submodes ---\n");
    for (&op, submodes) in &r.opcode_submodes {
        let total_hits: u64 = submodes.values().map(|u| u.hits).sum();
        let name = audit_opcode_name(op).unwrap_or("Unknown");
        let _ = writeln!(
            out,
            "op={op} ({name}) [submodes={}, hits={total_hits}]:",
            submodes.len()
        );
        let mut sorted: Vec<(&String, &UsageEntry)> = submodes.iter().collect();
        sorted.sort_by(|a, b| {
            b.1.games
                .len()
                .cmp(&a.1.games.len())
                .then(b.1.hits.cmp(&a.1.hits))
        });
        for (k, u) in sorted {
            let _ = writeln!(
                out,
                "  {k} | games={} hits={} | sample: {}",
                u.games.len(),
                u.hits,
                u.sample
            );
        }
    }

    out.push_str("\n--- Route Sub-Opcodes (MapPage + op=201) ---\n");
    for (&rc, modes) in &r.route_opcodes {
        for (k, u) in modes {
            let _ = writeln!(
                out,
                "  route={rc:3} ({k}) | games={} hits={} | sample: {}",
                u.games.len(),
                u.hits,
                u.sample
            );
        }
    }

    format_rw_var_section(
        out,
        "System Numeric Variables (Sys[N] = 9_000_000+N)",
        "Sys",
        3,
        &r.sys_vars_read,
        &r.sys_vars_write,
    );
    format_rw_var_section(
        out,
        "Global String Variables (S[N] = 3_000_000+N)",
        "S",
        3,
        &r.sys_strs_read,
        &r.sys_strs_write,
    );
    format_rw_var_section(
        out,
        "Actor Property Variables (9_1xx_xxP)",
        "ActorProp",
        0,
        &r.actor_props_read,
        &r.actor_props_write,
    );
    if !r.high_sys_vars_read.is_empty() || !r.high_sys_vars_write.is_empty() {
        format_rw_var_section(
            out,
            "High System Variables (9_200_000..=9_999_999)",
            "Var",
            0,
            &r.high_sys_vars_read,
            &r.high_sys_vars_write,
        );
    }
}

fn format_metadata_sections(out: &mut String, r: &AuditReport) {
    out.push_str("\n--- Text Control Codes ---\n");
    for (tok, u) in &r.text_control_codes {
        let _ = writeln!(
            out,
            "  {tok:<14} | games={} hits={} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }

    out.push_str("\n--- MapEventPage Flags / Triggers / Conditions / Movement / Extras ---\n");
    for (&bit, u) in &r.page_flag_bits {
        let _ = writeln!(
            out,
            "  page.flags bit {bit} (0x{:02x}) | games={} hits={}",
            1u8 << bit,
            u.games.len(),
            u.hits
        );
    }
    for (&t, u) in &r.page_triggers {
        let _ = writeln!(
            out,
            "  page.trigger={t} | games={} hits={}",
            u.games.len(),
            u.hits
        );
    }
    for (&op, u) in &r.page_cond_ops {
        let _ = writeln!(
            out,
            "  page.cond.op=0x{op:02x} | games={} hits={} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
    for (&mt, u) in &r.page_move_types {
        let _ = writeln!(
            out,
            "  page.move_type={mt} | games={} hits={}",
            u.games.len(),
            u.hits
        );
    }
    for (&rf, u) in &r.page_route_flags {
        let _ = writeln!(
            out,
            "  page.route_flags=0x{rf:02x} | games={} hits={}",
            u.games.len(),
            u.hits
        );
    }
    for (k, u) in &r.page_extras {
        let _ = writeln!(
            out,
            "  page.extra {k} | games={} hits={} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
    for (&cf, u) in &r.common_cond_flags {
        let _ = writeln!(
            out,
            "  common.cond.flags=0x{cf:02x} | games={} hits={} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }

    out.push_str("\n--- TileSet Flag Bits ---\n");
    let mut all_tb: BTreeSet<u8> = BTreeSet::new();
    all_tb.extend(r.tile_flag_bits_defined.keys().copied());
    all_tb.extend(r.tile_flag_bits_placed.keys().copied());
    for bit in all_tb {
        let d = r.tile_flag_bits_defined.get(&bit);
        let p = r.tile_flag_bits_placed.get(&bit);
        let _ = writeln!(
            out,
            "  tile.flag bit {bit:2} (0x{:08x}) defined(g={},h={}) placed(g={},h={})",
            1u32 << bit,
            d.map_or(0, |u| u.games.len()),
            d.map_or(0, |u| u.hits),
            p.map_or(0, |u| u.games.len()),
            p.map_or(0, |u| u.hits)
        );
    }

    out.push_str("\n--- Game.dat Words ---\n");
    for (&idx, vals) in &r.game_dat_words {
        let summary: Vec<String> = vals
            .iter()
            .map(|(v, gs)| format!("{v}({})", gs.len()))
            .collect();
        let _ = writeln!(out, "  word[{idx:2}]: {}", summary.join(", "));
    }

    out.push_str("\n--- Game.dat Configuration Bytes ---\n");
    for (&idx, vals) in &r.game_dat_config {
        let summary: Vec<String> = vals
            .iter()
            .map(|(v, gs)| format!("{v}({})", gs.len()))
            .collect();
        let _ = writeln!(out, "  cfg[{idx:2}]: {}", summary.join(", "));
    }

    out.push_str("\n--- Database Profiles ---\n");
    for (k, u) in &r.database_profiles {
        let _ = writeln!(
            out,
            "  {k} | games={} hits={} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
}

fn format_fonts_and_assets_section(out: &mut String, r: &AuditReport) {
    // Permanent Audit Rule 1 summary
    let fa = &r.font_audit;
    let _ = writeln!(
        out,
        "\n--- Font Vertical Metrics Audit (Rule 1: files={}, faces={}, healthy={}, clipped={}, unbalanced={}, load_errs={}) ---",
        fa.font_files_scanned,
        fa.faces_scanned,
        fa.healthy_faces,
        fa.clipped_faces.len(),
        fa.unbalanced_faces.len(),
        fa.load_errors.len(),
    );
    for err in &fa.load_errors {
        let _ = writeln!(out, "  ! [font_load] {err}");
    }
    for entry in &fa.clipped_faces {
        let _ = writeln!(
            out,
            "  ! [font_clipped] {}:{} face={} {:?} @{}px asc={:.2} desc={:.2} cell={} min_y={} (char={:?}) ratio={:.2} | {}",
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
        );
    }
    for entry in &fa.unbalanced_faces {
        let _ = writeln!(
            out,
            "  ~ [font_balance] {}:{} face={} {:?} @{}px asc={:.2} desc={:.2} cell={} min_y={} bot_ovf={} ratio={:.2} | {}",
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
        );
    }

    // Permanent Audit Rule 2 summary
    let aa = &r.asset_audit;
    let _ = writeln!(
        out,
        "\n--- Static Asset VFS Reachability Audit (Rule 2: tilesets={}/{}miss, parallax={}/{}miss, icons={}/{}miss, static_files={}/{}miss) ---",
        aa.tileset_refs_checked,
        aa.missing_tilesets.len(),
        aa.parallax_refs_checked,
        aa.missing_parallaxes.len(),
        aa.inline_icon_refs_checked,
        aa.missing_inline_icons.len(),
        aa.static_file_refs_checked,
        aa.missing_static_files.len(),
    );
    for (tag, list) in [
        ("missing_tileset", &aa.missing_tilesets),
        ("missing_parallax", &aa.missing_parallaxes),
        ("missing_icon", &aa.missing_inline_icons),
        ("missing_static_file", &aa.missing_static_files),
    ] {
        for issue in list.iter().take(32) {
            let _ = writeln!(
                out,
                "  ! [{tag}] {}: {:?} (ref: {})",
                issue.game, issue.asset_path, issue.source
            );
        }
        if list.len() > 32 {
            let _ = writeln!(out, "  ... and {} more {tag} entries", list.len() - 32);
        }
    }
}

/// Formats a compact, readable human summary of an [`AuditReport`].
pub fn format_audit_report_human(r: &AuditReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== WOLF Deep Static Audit: {} (games={}, maps={}, CEs={}, cmds={}, routes={}, failures={}) ===",
        r.root,
        r.games_scanned.len(),
        r.maps_scanned,
        r.common_events_scanned,
        r.commands_scanned,
        r.routes_scanned,
        r.failures.len()
    );

    if !r.failures.is_empty() {
        out.push_str("\n--- Failures ---\n");
        for f in &r.failures {
            let _ = writeln!(out, "  ! {f}");
        }
    }

    format_opcodes_and_vars_section(&mut out, r);
    format_metadata_sections(&mut out, r);
    format_fonts_and_assets_section(&mut out, r);
    format_param_domain_section(&mut out, r);
    format_sysvar_and_config_sections(&mut out, r);
    format_surface_and_media_sections(&mut out, r);

    out
}
