use wolf_data::RawCommand;

use super::commands::GameAuditContext;
use super::domains_fx290::audit_domains_op290;
use super::domains_pic150::audit_domains_op150;
use super::domains_system::{
    audit_domains_op125, audit_domains_op140, audit_domains_op151, audit_domains_op160,
    audit_domains_op174, audit_domains_op201, audit_domains_op210_300, audit_domains_op220,
    audit_domains_op221_222, audit_domains_op240_242, audit_domains_op250, audit_domains_op251,
    audit_domains_op252, audit_domains_op255_257, audit_domains_op270, audit_domains_op280,
    audit_domains_op281,
};
use super::report::AuditReport;
use super::tables::{
    WolfStringOperandClass, classify_wolf_string_operand, extract_122_special_tag,
    is_compat_degraded_122_special_query, is_supported_122_special_query,
    is_wolf_core_handled_124_selector, is_wolf_core_handled_opcode,
    is_wolf_core_handled_pro_1000_submode, is_wolf_core_optional_ext_opcode,
};
use super::types::ParamDomainViolation;
use super::var_refs::{CmdAuditLoc, is_literal_wolf_operand};

pub(super) const MAX_WOLF_DURATION: i32 = 1_000_000;

pub(super) fn audit_command_domains_and_layers(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let op = cmd.opcode;
    let args = &cmd.args;

    // Wave 13 Surface 1: Top-level VM opcode dispatch coverage
    let is_handled_pro_1000 = op == 1000
        && args
            .first()
            .copied()
            .is_some_and(is_wolf_core_handled_pro_1000_submode);
    if !is_wolf_core_handled_opcode(op) && !is_handled_pro_1000 {
        let key = if op == 1000
            && let Some(&sub) = args.first()
        {
            format!("vm:optional_ext_op=1000:sub={sub}")
        } else if is_wolf_core_optional_ext_opcode(op) {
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

    let loc = CmdAuditLoc {
        game_label,
        loc_prefix,
        ci,
    };

    match op {
        105 => {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op105:force_stop_message".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    format!("{}[{}] op=105 args={args:?}", loc.loc_prefix, loc.ci)
                });
        }
        111 => audit_domains_op111(report, loc, args),
        112 => audit_domains_op112(report, loc, cmd, game_ctx),
        121 => audit_domains_op121(report, loc, args),
        122 => audit_domains_op122(report, loc, cmd),
        123 => audit_domains_op123(report, loc, args),
        124 => audit_domains_op124(report, loc, args),
        125 => audit_domains_op125(report, loc, args, game_ctx),
        140 => audit_domains_op140(report, loc, args),
        150 => audit_domains_op150(report, loc, cmd, game_ctx),
        151 => audit_domains_op151(report, loc, args),
        160 => audit_domains_op160(report, loc, args),
        174 => audit_domains_op174(report, loc),
        201 => audit_domains_op201(report, loc, cmd),
        210 | 300 => audit_domains_op210_300(report, loc, cmd, game_ctx),
        220 => audit_domains_op220(report, loc, cmd),
        221 | 222 => audit_domains_op221_222(report, loc, cmd),
        240..=242 => audit_domains_op240_242(report, loc, cmd),
        250 => audit_domains_op250(report, loc, cmd),
        251 => audit_domains_op251(report, loc, args),
        252 => audit_domains_op252(report, loc, args),
        255..=257 => audit_domains_op255_257(report, loc, cmd),
        270 => audit_domains_op270(report, loc, args),
        280 => audit_domains_op280(report, loc, args),
        281 => audit_domains_op281(report, loc, args),
        290 => audit_domains_op290(report, loc, cmd),
        1000 => {
            let signal = match args.first().copied() {
                Some(0) => Some("op1000:pro_screenshot"),
                Some(1) => Some("op1000:pro_mkdir"),
                Some(2) => Some("op1000:pro_file_copy"),
                Some(3) => Some("op1000:pro_file_delete"),
                Some(4) => Some("op1000:pro_screenshot_png"),
                Some(5) => Some("op1000:pro_freeze_ms"),
                Some(9) => Some("op1000:pro_gamepad_vibration"),
                _ => None,
            };
            if let Some(sig) = signal {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry(sig.to_owned())
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] op=1000 args={args:?} strs={}",
                            loc.loc_prefix,
                            loc.ci,
                            cmd.strings.len()
                        )
                    });
            }
        }
        1002 => {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op1002:pro_force_abort_main".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    format!("{}[{}] op=1002 args={args:?}", loc.loc_prefix, loc.ci)
                });
        }
        _ => {}
    }
}

fn audit_domains_op111(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    let Some(&header) = args.first() else {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 111,
            submode: "missing_header".to_owned(),
            param: "argc".to_owned(),
            value: 0,
            expected: ">= 1".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
        return;
    };
    let count = (header & 0x0F) as usize;
    let available = args.len().saturating_sub(1) / 3;
    if !(1..=4).contains(&count) || available == 0 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 111,
            submode: format!("count={count}"),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: format!("count in 1..=4, >= {} args", 1 + count * 3),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    if available < count {
        // `wolf-core::vm::eval_numeric_branch_111` degrades short clauses in `Compat` (`SHORT_111_CLAUSES`).
        audit
            .silent_fallbacks
            .entry(format!("111:short_clauses_compat({available}_of_{count})"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] count={count} avail={available} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
    for i in 0..count.min(available) {
        let cmp = args[1 + i * 3 + 2] & 0x0F;
        if !(0..=6).contains(&cmp) {
            audit
                .silent_fallbacks
                .entry(format!("111:cmp={cmp}"))
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] c{i} cmp={cmp} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
    }
}

fn audit_op112_string_operand(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    game_ctx: GameAuditContext,
    clause_idx: usize,
    rhs_mode: u32,
    side: &str,
    addr: i32,
) {
    let audit = &mut report.param_domain_audit;
    if game_ctx.in_map_event && (1_600_000..=1_699_999).contains(&addr) {
        audit
            .map_event_cself_calls
            .entry(format!("112:{side}:cself"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] c{clause_idx} {side}={addr} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
    match classify_wolf_string_operand(addr) {
        WolfStringOperandClass::StringVar => {}
        WolfStringOperandClass::Database(kind) => {
            audit
                .string_operand_db_refs
                .entry(format!("112:{side}:{kind}"))
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] c{clause_idx} {side}={addr} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
        WolfStringOperandClass::Invalid => {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 112,
                submode: format!("clause={clause_idx},rhs_mode={rhs_mode}"),
                param: format!("{side}_string_addr"),
                value: addr,
                expected: "StringVarAddress or DatabaseAddress".to_owned(),
                source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
            });
        }
    }
}

fn audit_domains_op112(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let args = &cmd.args;
    let Some(&header) = args.first() else {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 112,
                submode: "missing_header".to_owned(),
                param: "argc".to_owned(),
                value: 0,
                expected: ">= 1".to_owned(),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        return;
    };
    let count = (header & 0x0F) as usize;
    for i in 0..count {
        let Some(&packed_raw) = args.get(1 + i) else {
            report
                .param_domain_audit
                .violations
                .push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: 112,
                    submode: format!("clause={i}"),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: format!(">= {}", 2 + i),
                    source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
                });
            continue;
        };
        let packed = packed_raw as u32;
        let cmp = packed >> 28;
        let rhs_mode = (packed >> 24) & 0x0F;
        let lhs_addr = (packed & 0x00FF_FFFF) as i32;
        if cmp > 6 {
            report
                .param_domain_audit
                .silent_fallbacks
                .entry(format!("112:cmp={cmp}"))
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] c{i} packed=0x{packed:08x} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
        if rhs_mode > 1 {
            report
                .param_domain_audit
                .violations
                .push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: 112,
                    submode: format!("clause={i},cmp={cmp}"),
                    param: "rhs_mode".to_owned(),
                    value: rhs_mode as i32,
                    expected: "0..=1".to_owned(),
                    source: format!("{}[{}] packed=0x{packed:08x}", loc.loc_prefix, loc.ci),
                });
        }
        audit_op112_string_operand(report, loc, args, game_ctx, i, rhs_mode, "lhs", lhs_addr);
        if cmp == 6 {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op112:regex_cmp6".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    let rhs_sample = if rhs_mode == 0 {
                        cmd.strings.get(i).map_or("", |s| s.text.as_str())
                    } else {
                        "<var>"
                    };
                    format!(
                        "{}[{}] c{i} rhs_mode={rhs_mode} rhs={rhs_sample:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
        if rhs_mode == 0 {
            let rhs_text = cmd.strings.get(i).map_or("", |s| s.text.as_str());
            if rhs_text.is_empty() && matches!(cmp, 2..=6) {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry(format!("op112:empty_rhs_cmp{cmp}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] c{i} cmp={cmp} packed=0x{packed:08x}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
        }
        if rhs_mode == 1 {
            let Some(&rhs_addr) = args.get(1 + count + i) else {
                report
                    .param_domain_audit
                    .violations
                    .push(ParamDomainViolation {
                        game: loc.game_label.to_owned(),
                        opcode: 112,
                        submode: format!("clause={i},rhs_mode=1"),
                        param: "argc".to_owned(),
                        value: args.len() as i32,
                        expected: format!(">= {}", 2 + count + i),
                        source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
                    });
                continue;
            };
            audit_op112_string_operand(report, loc, args, game_ctx, i, 1, "rhs", rhs_addr);
        }
    }
}

fn audit_domains_op121(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if args.len() < 4 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 121,
            submode: "short_args".to_owned(),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: ">= 4".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    let flags = args[3] as u32;
    let bin = (flags >> 12) & 0x0F;
    let upd = (flags >> 8) & 0x0F;
    // Matches `wolf-core::vm::exec_compute_121` (`(9, 15)` = Angle, `(_, 0..=9)` = standard bin ops; `upd` in `0..=12`).
    if !matches!((upd, bin), (9, 15) | (_, 0..=9)) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 121,
            submode: format!("flags=0x{flags:x}"),
            param: "binary_op".to_owned(),
            value: bin as i32,
            expected: "0..=9 or (upd=9,bin=15)".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    if upd > 12 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 121,
            submode: format!("flags=0x{flags:x}"),
            param: "update_op".to_owned(),
            value: upd as i32,
            expected: "0..=12".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    if (flags & 0x02) != 0 {
        let key = format!("bin=0x{bin:x},upd=0x{upd:x}");
        audit
            .real_math_121
            .entry(key)
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
}

fn audit_op122_high_and_file_queries(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
    flags: u32,
    subop: u32,
    src_mode: u32,
) {
    let args = &cmd.args;
    if (flags & 0x40000) != 0 {
        if subop == 0x200 {
            if src_mode == 0
                && let Some(raw_q) = cmd.strings.first()
                && raw_q.text.starts_with("<<LOAD_CHECK_WOLFX_FILE>>")
            {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("op122:load_check_wolfx_file".to_owned())
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} q={:?}",
                            loc.loc_prefix, loc.ci, raw_q.text
                        )
                    });
            }
            let audit = &mut report.param_domain_audit;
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
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} q={:?}",
                            loc.loc_prefix, loc.ci, raw_q.text
                        )
                    });
                if !is_compat_degraded_122_special_query(&raw_q.text) {
                    audit.violations.push(ParamDomainViolation {
                        game: loc.game_label.to_owned(),
                        opcode: 122,
                        submode: format!("flags=0x{flags:x}"),
                        param: "special_query".to_owned(),
                        value: flags as i32,
                        expected: "supported 122 <<...>> special query".to_owned(),
                        source: format!("{}[{}] query={:?}", loc.loc_prefix, loc.ci, raw_q.text),
                    });
                }
            }
        } else if !matches!(subop, 0x000 | 0x100 | 0x300 | 0x400 | 0x500 | 0x600) {
            report
                .param_domain_audit
                .silent_fallbacks
                .entry(format!("122:high_flag_0x{:x}", flags & 0x00FF_0F00))
                .or_default()
                .record(loc.game_label, || {
                    let sp: Vec<&str> = cmd
                        .strings
                        .iter()
                        .take(2)
                        .map(|s| s.text.as_str())
                        .collect();
                    format!(
                        "{}[{}] flags=0x{flags:x} args={args:?} strs={sp:?}",
                        loc.loc_prefix, loc.ci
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
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(format!("122:0x500_unsupported_query={tag}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} q={:?}",
                    loc.loc_prefix, loc.ci, raw_q.text
                )
            });
    }
    if (flags & 0x40000) == 0
        && matches!(subop, 0x500 | 0x600)
        && let Some(&extra_a3) = args.get(3)
        && is_literal_wolf_operand(extra_a3)
        && !(0..=2).contains(&extra_a3)
    {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(format!("122:0x{subop:x}_unknown_encoding={extra_a3}"))
            .or_default()
            .record(loc.game_label, || {
                let sp: Vec<&str> = cmd
                    .strings
                    .iter()
                    .take(2)
                    .map(|s| s.text.as_str())
                    .collect();
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?} strs={sp:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
}

fn audit_domains_op122(report: &mut AuditReport, loc: CmdAuditLoc<'_>, cmd: &RawCommand) {
    let args = &cmd.args;
    if args.len() < 2 {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 122,
                submode: "short_args".to_owned(),
                param: "argc".to_owned(),
                value: args.len() as i32,
                expected: ">= 2".to_owned(),
                source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
            });
        return;
    }
    let flags = args[1] as u32;
    let subop = flags & 0x0F00;
    let src_mode = flags & 0x0F;
    if src_mode == 2 {
        report
            .param_domain_audit
            .indirect_str_122_mode2
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
    if src_mode > 3 {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 122,
                submode: format!("flags=0x{flags:x}"),
                param: "source_mode".to_owned(),
                value: src_mode as i32,
                expected: "0..=3".to_owned(),
                source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
            });
        return;
    }
    if src_mode != 3 {
        audit_op122_high_and_file_queries(report, loc, cmd, flags, subop, src_mode);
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
            report
                .param_domain_audit
                .violations
                .push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: 122,
                    submode: format!("flags=0x{flags:x}"),
                    param: "subop".to_owned(),
                    value: subop as i32,
                    expected: "0x000..=0xB00 step 0x100".to_owned(),
                    source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
                });
        }
    }
}

fn audit_domains_op123(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    if args.len() < 2 {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 123,
                submode: "short_args".to_owned(),
                param: "argc".to_owned(),
                value: args.len() as i32,
                expected: ">= 2".to_owned(),
                source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
            });
        return;
    }
    let flags = args[1] as u32;
    let device = flags & 0x0F00;
    let poll_mode = (flags >> 16) & 0x0F;
    if device == 0x0400 {
        report
            .wolf3x_compat_audit
            .signals
            .entry("op123:analog_stick_device_0x400".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    } else if device == 0x0500 {
        report
            .wolf3x_compat_audit
            .signals
            .entry("op123:pov_dpad_device_0x500".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    } else if device == 0x0600 {
        report
            .wolf3x_compat_audit
            .signals
            .entry("op123:touch_device_0x600".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    } else if device > 0x0600 {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(format!("123:unknown_device=0x{device:04x}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
    if poll_mode > 4 {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(format!("123:unknown_mode={poll_mode}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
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
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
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
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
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
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
}

fn audit_op124_4arg_selector(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    flags: u32,
    category: u32,
) {
    let audit = &mut report.param_domain_audit;
    if args.len() < 4 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 124,
            submode: format!("cat=0x{category:x},flags=0x{flags:x}"),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: ">= 4".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    } else {
        if category == 0x1000 && args[3] == 8 {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op124:0x1000_sel8_shadow_graphic".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] flags=0x{flags:x} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
        if is_literal_wolf_operand(args[3]) && !is_wolf_core_handled_124_selector(category, args[3])
        {
            report
                .param_domain_audit
                .silent_fallbacks
                .entry(format!("124:0x{category:x}_unknown_sel={}", args[3]))
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] flags=0x{flags:x} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
    }
}

fn audit_domains_op124(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    if args.len() < 3 {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 124,
                submode: "short_args".to_owned(),
                param: "argc".to_owned(),
                value: args.len() as i32,
                expected: ">= 3".to_owned(),
                source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
            });
        return;
    }
    let flags = args[1] as u32;
    let category = flags & 0xF000;
    match category {
        0x1000 | 0x4000 => audit_op124_4arg_selector(report, loc, args, flags, category),
        0x2000 => {
            let audit = &mut report.param_domain_audit;
            if args.len() < 4 {
                audit.violations.push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: 124,
                    submode: format!("cat=0x2000,flags=0x{flags:x}"),
                    param: "argc".to_owned(),
                    value: args.len() as i32,
                    expected: ">= 4".to_owned(),
                    source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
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
                        .record(loc.game_label, || {
                            format!(
                                "{}[{}] flags=0x{flags:x} args={args:?}",
                                loc.loc_prefix, loc.ci
                            )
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
                        .record(loc.game_label, || {
                            format!(
                                "{}[{}] flags=0x{flags:x} args={args:?}",
                                loc.loc_prefix, loc.ci
                            )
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
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
            let audit = &mut report.param_domain_audit;
            if (301..=320).contains(&sel) {
                audit
                    .gamepad_button_checks
                    .entry(format!("124:pad_{sel}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
            if is_literal_wolf_operand(sel) && !is_wolf_core_handled_124_selector(0x3000, sel) {
                audit
                    .silent_fallbacks
                    .entry(format!("124:0x3000_unknown_sel={sel}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
        }
        _ => {
            let audit = &mut report.param_domain_audit;
            audit
                .silent_fallbacks
                .entry(format!("124:unknown_category=0x{category:x}"))
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] flags=0x{flags:x} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 124,
                submode: format!("flags=0x{flags:x}"),
                param: "category".to_owned(),
                value: category as i32,
                expected: "0x1000 | 0x2000 | 0x3000 | 0x4000".to_owned(),
                source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
            });
        }
    }
}
