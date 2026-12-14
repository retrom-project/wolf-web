use wolf_data::RawCommand;

use super::report::AuditReport;
use super::types::ParamDomainAudit;

#[derive(Clone, Copy)]
pub(super) struct CmdAuditLoc<'a> {
    pub(super) game_label: &'a str,
    pub(super) loc_prefix: &'a str,
    pub(super) ci: usize,
}

fn audit_var_refs_cond_111(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let count = (args.first().copied().unwrap_or(0) & 0x0F) as usize;
    for i in 0..count {
        if let Some(&lhs) = args.get(1 + i * 3) {
            record_var_ref(report, loc.game_label, lhs, false, || {
                format!("{}[{}]:111.c{i}.lhs", loc.loc_prefix, loc.ci)
            });
        }
        if let Some(&rhs) = args.get(1 + i * 3 + 1) {
            let cop = args.get(1 + i * 3 + 2).copied().unwrap_or(0);
            if (cop & 0x10) == 0 {
                record_var_ref(report, loc.game_label, rhs, false, || {
                    format!("{}[{}]:111.c{i}.rhs", loc.loc_prefix, loc.ci)
                });
            }
        }
    }
}

fn audit_var_refs_math_121(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let flags = args.get(3).copied().unwrap_or(0);
    let indirect_dst = (flags & 0x10) != 0;
    let literal_lhs = (flags & 0x04) != 0;
    let literal_rhs = (flags & 0x08) != 0;
    if let Some(&dst) = args.first() {
        // Indirect destination (`0x10`) reads `dst` as a pointer rather than writing directly to `dst`.
        record_var_ref(report, loc.game_label, dst, !indirect_dst, || {
            format!(
                "{}[{}]:121.dst(op=0x{:x})",
                loc.loc_prefix, loc.ci, flags as u32
            )
        });
    }
    if let Some(&rhs1) = args.get(1)
        && !literal_lhs
    {
        record_var_ref(report, loc.game_label, rhs1, false, || {
            format!("{}[{}]:121.rhs1", loc.loc_prefix, loc.ci)
        });
    }
    if let Some(&rhs2) = args.get(2)
        && !literal_rhs
    {
        record_var_ref(report, loc.game_label, rhs2, false, || {
            format!("{}[{}]:121.rhs2", loc.loc_prefix, loc.ci)
        });
    }
    // 7-arg dynamic DB write (`args[4..=6]` = type/row/field) can also reference variables.
    if args.len() == 7 {
        for (ai, &v) in args.iter().enumerate().skip(4) {
            record_var_ref(report, loc.game_label, v, false, || {
                format!("{}[{}]:121.db_a{ai}", loc.loc_prefix, loc.ci)
            });
        }
    }
}

fn audit_var_refs_save_221_222(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    op: u32,
    args: &[i32],
) {
    if op == 221 {
        // LoadVarFromSave: args[0] = dst, args[1] = slot/file, args[2] = src_var
        if let Some(&dst) = args.first() {
            record_var_ref(report, loc.game_label, dst, true, || {
                format!("{}[{}]:221.dst", loc.loc_prefix, loc.ci)
            });
        }
        if let Some(&slot) = args.get(1) {
            record_var_ref(report, loc.game_label, slot, false, || {
                format!("{}[{}]:221.slot", loc.loc_prefix, loc.ci)
            });
        }
        if let Some(&src) = args.get(2) {
            record_var_ref(report, loc.game_label, src, false, || {
                format!("{}[{}]:221.src", loc.loc_prefix, loc.ci)
            });
        }
    } else {
        // SaveVarToSave: args[0] = value/var, args[1] = slot/file, args[2] = target_var
        if let Some(&val) = args.first() {
            record_var_ref(report, loc.game_label, val, false, || {
                format!("{}[{}]:222.val", loc.loc_prefix, loc.ci)
            });
        }
        if let Some(&slot) = args.get(1) {
            record_var_ref(report, loc.game_label, slot, false, || {
                format!("{}[{}]:222.slot", loc.loc_prefix, loc.ci)
            });
        }
        if let Some(&dst) = args.get(2) {
            record_var_ref(report, loc.game_label, dst, true, || {
                format!("{}[{}]:222.dst", loc.loc_prefix, loc.ci)
            });
        }
    }
}

fn audit_var_refs_db_250_251(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    op: u32,
    args: &[i32],
) {
    let f = args.get(3).copied().unwrap_or(0) as u32;
    if op == 250 {
        // Native WOLF `250`: `args = [type_sel, row_sel, field_sel, flags, dst_or_src]` (`world.rs:1971`).
        // `mode = flags & 0xF000`: `0x1000` = Read (writes `args[4]` when `src_mode != 1`), `0x0000` = Write.
        let is_read = (f & 0xF000) == 0x1000;
        let indirect_slot4 = (f & 0x0F) == 1;
        for (ai, &v) in args.iter().enumerate() {
            if ai == 3 || (ai < 3 && (f & (0x10000 << ai)) != 0) {
                continue;
            }
            let is_var_write = is_read && !indirect_slot4 && ai == 4;
            record_var_ref(report, loc.game_label, v, is_var_write, || {
                format!("{}[{}]:250.a{ai}", loc.loc_prefix, loc.ci)
            });
        }
    } else {
        // Native WOLF `251`: `args = [type_sel, start_row, reserved, flags, (row_limit)]` (`world.rs:2405`).
        for (ai, &v) in args.iter().enumerate() {
            if ai == 3 || (ai == 0 && (f & 0x10000) != 0) {
                continue;
            }
            record_var_ref(report, loc.game_label, v, false, || {
                format!("{}[{}]:251.a{ai}", loc.loc_prefix, loc.ci)
            });
        }
    }
}

pub(super) fn audit_command_var_refs(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    let op = cmd.opcode;
    let args = &cmd.args;
    let argc = args.len();

    match op {
        111 => audit_var_refs_cond_111(report, loc, args),
        112 => {
            // Already handled in audit_command_with_context
        }
        121 => audit_var_refs_math_121(report, loc, args),
        122 => {
            let flags = args.get(1).copied().unwrap_or(0) as u32;
            let indirect_dst = (flags & 0x10) != 0;
            let is_file_write = (flags & 0x0F00) == 0x600 && (flags & 0x0F) != 3;
            if let Some(&dst) = args.first() {
                // `flags & 0x10` resolves `args[0]` as a pointer; `0x600` (file write) reads `args[0]` as payload.
                record_var_ref(
                    report,
                    loc.game_label,
                    dst,
                    !indirect_dst && !is_file_write,
                    || format!("{}[{}]:122.dst", loc.loc_prefix, loc.ci),
                );
            }
            for (ai, &v) in args.iter().enumerate().skip(2) {
                record_var_ref(report, loc.game_label, v, false, || {
                    format!("{}[{}]:122.a{ai}", loc.loc_prefix, loc.ci)
                });
            }
        }
        123 => {
            if let Some(&dst) = args.first() {
                record_var_ref(report, loc.game_label, dst, true, || {
                    format!("{}[{}]:123.dst", loc.loc_prefix, loc.ci)
                });
            }
            if let Some(&v) = args.get(2) {
                record_var_ref(report, loc.game_label, v, false, || {
                    format!("{}[{}]:123.a2", loc.loc_prefix, loc.ci)
                });
            }
        }
        124 => {
            let flags = args.get(1).copied().unwrap_or(0) as u32;
            let indirect_dst = (flags & 0x10) != 0;
            if let Some(&dst) = args.first() {
                record_var_ref(report, loc.game_label, dst, !indirect_dst, || {
                    format!("{}[{}]:124.dst", loc.loc_prefix, loc.ci)
                });
            }
            for (ai, &v) in args.iter().enumerate().skip(2) {
                record_var_ref(report, loc.game_label, v, false, || {
                    format!("{}[{}]:124.a{ai}", loc.loc_prefix, loc.ci)
                });
            }
        }
        221 | 222 => audit_var_refs_save_221_222(report, loc, op, args),
        250 | 251 => audit_var_refs_db_250_251(report, loc, op, args),
        210 | 300 => {
            // CallEvent / CallCommonByName: if return bit (flags & 0x1000000) set, last arg is dst
            let f = args.get(1).copied().unwrap_or(0) as u32;
            let has_ret = (f & 0x0100_0000) != 0;
            for (ai, &v) in args.iter().enumerate().skip(2) {
                let is_write = has_ret && ai + 1 == argc;
                record_var_ref(report, loc.game_label, v, is_write, || {
                    format!("{}[{}]:{op}.a{ai}", loc.loc_prefix, loc.ci)
                });
            }
        }
        _ => {
            for (ai, &v) in args.iter().enumerate() {
                // Skip flag/header args[0] for commands whose args[0] is a bitmask
                if ai == 0
                    && matches!(
                        op,
                        102 | 125
                            | 126
                            | 140
                            | 150
                            | 151
                            | 160..=162
                            | 220
                            | 240..=249
                            | 270
                            | 280
                            | 281
                            | 290
                    )
                {
                    continue;
                }
                record_var_ref(report, loc.game_label, v, false, || {
                    format!("{}[{}]:{op}.a{ai}", loc.loc_prefix, loc.ci)
                });
            }
        }
    }
}

pub(super) fn record_var_ref(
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

pub(super) fn is_literal_wolf_operand(v: i32) -> bool {
    v < 1_000_000
}

pub(super) fn record_picture_layer_id(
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

pub(super) fn record_param_domain(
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
