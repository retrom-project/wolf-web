use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::tracker::InvariantReport;
use super::{BlockerSummary, BootCorpusReport, BootReport};

struct BlockerAccum {
    kind: String,
    code: String,
    sample_message: String,
    games: BTreeSet<String>,
    total: usize,
}

pub(super) fn aggregate_blockers(games: &[BootReport]) -> Vec<BlockerSummary> {
    let mut map: BTreeMap<(String, String), BlockerAccum> = BTreeMap::new();

    for g in games {
        if let Some(ref err) = g.boot_error {
            let (code, norm) = classify_error(err);
            let entry = map
                .entry(("boot_error".into(), code.clone()))
                .or_insert_with(|| BlockerAccum {
                    kind: "boot_error".into(),
                    code,
                    sample_message: norm,
                    games: BTreeSet::new(),
                    total: 0,
                });
            entry.games.insert(g.label.clone());
            entry.total += 1;
        }
        if let Some(ref err) = g.step_error {
            let (code, norm) = classify_error(err);
            let entry = map
                .entry(("step_error".into(), code.clone()))
                .or_insert_with(|| BlockerAccum {
                    kind: "step_error".into(),
                    code,
                    sample_message: norm,
                    games: BTreeSet::new(),
                    total: 0,
                });
            entry.games.insert(g.label.clone());
            entry.total += 1;
        }
        for (diag_key, &count) in &g.diagnostic_counts {
            let (code, msg) = split_diag_key(diag_key);
            let entry = map
                .entry(("diagnostic".into(), format!("{code}:{msg}")))
                .or_insert_with(|| BlockerAccum {
                    kind: "diagnostic".into(),
                    code,
                    sample_message: msg,
                    games: BTreeSet::new(),
                    total: 0,
                });
            entry.games.insert(g.label.clone());
            entry.total += count;
        }
    }

    let mut items: Vec<BlockerSummary> = map
        .into_values()
        .map(|a| BlockerSummary {
            kind: a.kind,
            code: a.code,
            sample_message: a.sample_message,
            games_affected: a.games.len(),
            total_occurrences: a.total,
            affected_games: a.games.into_iter().collect(),
        })
        .collect();
    items.sort_by(|a, b| {
        b.games_affected
            .cmp(&a.games_affected)
            .then_with(|| b.total_occurrences.cmp(&a.total_occurrences))
            .then_with(|| a.code.cmp(&b.code))
    });
    items
}

fn classify_error(err: &str) -> (String, String) {
    let trimmed = err.trim();
    if let Some(idx) = trimmed.find("opcode ") {
        let rest = &trimmed[idx + 7..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            return (format!("opcode_{digits}"), trimmed.to_owned());
        }
    }
    if trimmed.contains("150 unexpected argument count") {
        return ("pic_150_arg_count".into(), trimmed.to_owned());
    }
    if trimmed.contains("unsupported generated gradient spec") {
        return ("pic_150_shape_spec".into(), trimmed.to_owned());
    }
    if trimmed.contains("asset dimension lookup failed") {
        return ("pic_150_asset_path".into(), trimmed.to_owned());
    }
    if trimmed.contains("save slot ") && trimmed.contains("is missing") {
        return ("save_missing_slot".into(), trimmed.to_owned());
    }
    if trimmed.contains("actor ") && trimmed.contains("not found") {
        return ("scene_actor_not_found".into(), trimmed.to_owned());
    }
    if trimmed.contains("unresolved variable address") {
        return ("var_unresolved_addr".into(), trimmed.to_owned());
    }
    if let Some(start) = trimmed.find('(')
        && let Some(end) = trimmed[start + 1..].find(')')
    {
        let code = &trimmed[start + 1..start + 1 + end];
        if !code.is_empty()
            && code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            return (code.to_owned(), trimmed.to_owned());
        }
    }
    let prefix = trimmed.split(':').take(2).collect::<Vec<_>>().join(":");
    (prefix, trimmed.to_owned())
}

fn split_diag_key(key: &str) -> (String, String) {
    if let Some(rest) = key.strip_prefix('[')
        && let Some((code, msg)) = rest.split_once("] ")
    {
        return (code.to_owned(), msg.to_owned());
    }
    ("diag".into(), key.to_owned())
}

pub(super) fn normalize_diag_msg(msg: &str) -> String {
    msg.trim().to_owned()
}

pub(super) fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn append_invariant_failures_human(out: &mut String, inv: &InvariantReport) {
    let _ = writeln!(
        out,
        "  invariants: FAIL (passive_saves={}, raw_tags={}, cam_bounds={}, npc_flicker={}, offscreen_ui={}, black_gp={}, no_file={}, aborts={}, miss_icons={}, text_overlap={})",
        inv.passive_boot_progress_saves.len(),
        inv.raw_control_code_leaks.len(),
        inv.camera_bounds_violations.len(),
        inv.stationary_npc_flickers.len(),
        inv.offscreen_builtin_ui_leaks.len(),
        inv.black_gameplay_frames.len(),
        inv.no_file_text_leaks.len(),
        inv.fatal_vm_aborts.len(),
        inv.missing_inline_icons.len(),
        inv.overlapping_text_collisions.len(),
    );
    for path in &inv.passive_boot_progress_saves {
        let _ = writeln!(out, "    - [passive_save] {path}");
    }
    for (tag, list) in [
        ("raw_tag", &inv.raw_control_code_leaks),
        ("cam_bounds", &inv.camera_bounds_violations),
        ("npc_flicker", &inv.stationary_npc_flickers),
        ("offscreen_ui", &inv.offscreen_builtin_ui_leaks),
        ("black_gameplay", &inv.black_gameplay_frames),
        ("no_file", &inv.no_file_text_leaks),
        ("fatal_abort", &inv.fatal_vm_aborts),
        ("missing_icon", &inv.missing_inline_icons),
        ("text_overlap", &inv.overlapping_text_collisions),
    ] {
        for v in list {
            let _ = writeln!(out, "    - [{tag} @t={}] {}", v.tick, v.detail);
        }
    }
}

pub fn format_boot_report_human(r: &BootReport) -> String {
    let mut out = String::new();
    let status = if r.completed_cleanly() {
        "OK"
    } else if r.boot_ok {
        "STEP_ERR"
    } else {
        "BOOT_ERR"
    };
    let vp = r
        .viewport
        .map_or_else(|| "-".into(), |[w, h]| format!("{w}x{h}"));
    let inv_status = if r.invariants.passed() {
        "OK".to_owned()
    } else {
        format!("FAIL({})", r.invariants.total_violations())
    };
    let diag_summary =
        if r.total_diagnostics > r.diagnostic_counts.len() && !r.diagnostic_counts.is_empty() {
            format!(
                "{} ({} hits)",
                r.diagnostic_counts.len(),
                r.total_diagnostics
            )
        } else {
            r.total_diagnostics.to_string()
        };
    let _ = writeln!(
        out,
        "Boot: {} [{}] mode={:?} vfs={} vp={} map={:?} tile={:?} ticks={}/{} quads={} (max={}) pics={} texts={} aud={} diags={} inv={}{} save_slots={:?} saved_files={:?}",
        r.label,
        status,
        r.mode,
        r.vfs_hint,
        vp,
        r.active_map_id,
        r.player_tile,
        r.ticks_completed,
        r.ticks_requested,
        r.final_quad_count,
        r.max_quad_count,
        r.final_picture_count,
        r.final_text_overlay_count,
        r.total_audio_commands,
        diag_summary,
        inv_status,
        if r.invariants.enter_gameplay_mode {
            format!(
                " gp_map={} gp_px={:?}",
                r.invariants.entered_gameplay_map, r.invariants.gameplay_sample_non_black_pixels
            )
        } else {
            String::new()
        },
        r.save_slots,
        r.saved_files,
    );
    if let Some(ref err) = r.boot_error {
        let _ = writeln!(out, "  boot_error: {err}");
    }
    if let Some(ref err) = r.step_error {
        let _ = writeln!(out, "  step_error: {err}");
    }
    for stuck in &r.stuck_reports {
        let _ = writeln!(out, "  {}", stuck.summary_line());
    }
    if !r.invariants.passed() {
        append_invariant_failures_human(&mut out, &r.invariants);
    }
    if let Some(ref frame) = r.dumped_frame {
        let _ = writeln!(
            out,
            "  frame: {} (non_black_px={:?}, fonts={}, warnings={})",
            frame,
            r.frame_non_black_pixels,
            r.fonts_loaded,
            r.frame_render_warnings.len()
        );
    }
    for tf in &r.tick_frames {
        let _ = writeln!(
            out,
            "  tick_frame[t={}]: map={:?} tile={:?} quads={} pics={} texts={} non_black_px={:?} path={:?} warnings={}",
            tf.tick,
            tf.active_map_id,
            tf.player_tile,
            tf.quad_count,
            tf.picture_count,
            tf.text_overlay_count,
            tf.non_black_pixels,
            tf.dumped_frame,
            tf.render_warnings.len()
        );
    }
    if !r.wait_summary.is_empty() {
        out.push_str("  wait_summary:\n");
        for w in r.wait_summary.iter().take(12) {
            let _ = writeln!(
                out,
                "    - [{}] {}@{} {} ({} ticks, t={}..={})",
                w.kind, w.program, w.pc, w.wait_reason, w.ticks, w.first_tick, w.last_tick
            );
        }
        if r.wait_summary.len() > 12 {
            let _ = writeln!(
                out,
                "    ... and {} more wait entries",
                r.wait_summary.len() - 12
            );
        }
    }
    if !r.diagnostic_counts.is_empty() {
        out.push_str("  diagnostics:\n");
        for (k, v) in r.diagnostic_counts.iter().take(10) {
            let _ = writeln!(out, "    - ({v}x) {k}");
        }
        if r.diagnostic_counts.len() > 10 {
            let _ = writeln!(
                out,
                "    ... and {} more unique diagnostics",
                r.diagnostic_counts.len() - 10
            );
        }
    }
    out
}

pub fn format_boot_corpus_report_human(report: &BootCorpusReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== WOLF Boot Corpus Report: {} (mode={:?}, ticks={}, boot_ok={}/{}, full_ticks_ok={}/{}, invariants_ok={}/{}{}) ===\n",
        report.root,
        report.mode,
        report.ticks_requested,
        report.boot_ok_count,
        report.games.len(),
        report.full_ticks_ok_count,
        report.games.len(),
        report.invariants_ok_count,
        report.games.len(),
        if report.invariants_checked {
            ", gate=STRICT"
        } else {
            ""
        },
    );
    for g in &report.games {
        out.push_str(&format_boot_report_human(g));
    }
    let passive_saves_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.passive_boot_progress_saves.len())
        .sum();
    let raw_tags_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.raw_control_code_leaks.len())
        .sum();
    let cam_bounds_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.camera_bounds_violations.len())
        .sum();
    let npc_flicker_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.stationary_npc_flickers.len())
        .sum();
    let offscreen_ui_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.offscreen_builtin_ui_leaks.len())
        .sum();
    let black_gp_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.black_gameplay_frames.len())
        .sum();
    let no_file_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.no_file_text_leaks.len())
        .sum();
    let aborts_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.fatal_vm_aborts.len())
        .sum();
    let miss_icons_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.missing_inline_icons.len())
        .sum();
    let text_overlap_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.overlapping_text_collisions.len())
        .sum();
    let _ = writeln!(
        out,
        "\n=== Runtime Invariants Summary ({}/{} clean) ===\n  passive_saves={} raw_tags={} cam_bounds={} npc_flicker={} offscreen_ui={} black_gp={} no_file={} aborts={} miss_icons={} text_overlap={}",
        report.invariants_ok_count,
        report.games.len(),
        passive_saves_total,
        raw_tags_total,
        cam_bounds_total,
        npc_flicker_total,
        offscreen_ui_total,
        black_gp_total,
        no_file_total,
        aborts_total,
        miss_icons_total,
        text_overlap_total,
    );
    out.push_str("\n=== Ranked Blockers & Diagnostics (by games affected) ===\n");
    if report.blockers.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for b in &report.blockers {
            let _ = writeln!(
                out,
                "  {:>2} games ({:>6} hits) [{:<10}] {:<24} {}",
                b.games_affected, b.total_occurrences, b.kind, b.code, b.sample_message
            );
        }
    }
    out
}
