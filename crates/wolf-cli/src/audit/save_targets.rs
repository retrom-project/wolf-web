use std::collections::BTreeMap;

use wolf_data::RawCommand;

use super::commands::GameAuditContext;
use super::fonts_assets::contains_wolf_var_escape;
use super::report::AuditReport;
use super::tables::{WolfStringOperandClass, classify_wolf_string_operand};
use super::var_refs::is_literal_wolf_operand;

pub(super) fn has_suffix_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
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
        && (has_suffix_ci(&base, ".sav")
            || has_suffix_ci(&base, ".save")
            || has_suffix_ci(&base, ".dat")))
    {
        return "settings_basename";
    }
    if base == "savedata"
        || has_suffix_ci(&base, ".sav")
        || has_suffix_ci(&base, ".save")
        || (has_suffix_ci(&base, ".dat")
            && (base.starts_with("save")
                || base.starts_with("qsave")
                || base.starts_with("quick")
                || base.starts_with("auto")))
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
        if has_suffix_ci(&lower, ".sav") || lower.contains("savedata") {
            "dynamic_sav_template"
        } else {
            "dynamic_file_template"
        }
    } else {
        classify_save_store_path(raw)
    }
}

pub(super) fn audit_command_save_targets(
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
            let raw_p = cmd.strings.first().map_or("", |s| s.text.as_str());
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
