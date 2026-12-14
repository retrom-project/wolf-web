use wolf_data::RawCommand;

use super::domains::MAX_WOLF_DURATION;
use super::report::AuditReport;
use super::tables::{
    is_wolf_core_handled_290_chara_submode, is_wolf_core_handled_290_map_flags,
    is_wolf_core_handled_290_mask_mode, is_wolf_core_handled_290_pic_flags,
};
use super::types::ParamDomainViolation;
use super::var_refs::{
    CmdAuditLoc, is_literal_wolf_operand, record_param_domain, record_picture_layer_id,
};

fn audit_op290_pic_shake(
    audit: &mut super::types::ParamDomainAudit,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    submode: String,
) {
    for (name, val) in [
        ("290[0x70]:amount_x", args[4]),
        ("290[0x70]:amount_y", args[5]),
    ] {
        if is_literal_wolf_operand(val) {
            record_param_domain(
                audit,
                loc.game_label,
                name,
                val,
                Some((-999_999, 999_999)),
                || format!("{}[{}] {name}={val}", loc.loc_prefix, loc.ci),
            );
        }
    }
    if is_literal_wolf_operand(args[6]) {
        record_param_domain(
            audit,
            loc.game_label,
            "290[0x70]:pause",
            args[6],
            Some((0, MAX_WOLF_DURATION)),
            || format!("{}[{}] pause={}", loc.loc_prefix, loc.ci, args[6]),
        );
        if args[6] > MAX_WOLF_DURATION {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 290,
                submode,
                param: "pause".to_owned(),
                value: args[6],
                expected: format!("<= {MAX_WOLF_DURATION}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        }
    }
}

fn audit_op290_picture_effect_params(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    raw_flags: i32,
    flags: u32,
    submode: String,
) {
    let audit = &mut report.param_domain_audit;
    match raw_flags {
        0xc0 => {
            for (name, val) in [
                ("290[0xc0]:scale_x", args[4]),
                ("290[0xc0]:scale_y", args[5]),
            ] {
                if is_literal_wolf_operand(val) {
                    record_param_domain(
                        audit,
                        loc.game_label,
                        name,
                        val,
                        Some((-999_999, 999_999)),
                        || format!("{}[{}] {name}={val} args={args:?}", loc.loc_prefix, loc.ci),
                    );
                }
            }
        }
        0x70 => audit_op290_pic_shake(audit, loc, args, submode),
        0x20 | 0x30 => {
            let tag = if raw_flags == 0x20 { "0x20" } else { "0x30" };
            for (axis, val) in [("dx", args[4]), ("dy", args[5])] {
                if is_literal_wolf_operand(val) {
                    let key = format!("290[{tag}]:{axis}");
                    record_param_domain(
                        audit,
                        loc.game_label,
                        &key,
                        val,
                        Some((-32_768, 32_768)),
                        || format!("{}[{}] {key}={val}", loc.loc_prefix, loc.ci),
                    );
                }
            }
        }
        0x40 => {
            if is_literal_wolf_operand(args[6]) {
                record_param_domain(
                    audit,
                    loc.game_label,
                    "290[0x40]:zoom_pct",
                    args[6],
                    Some((0, 10_000)),
                    || format!("{}[{}] pic_zoom_pct={}", loc.loc_prefix, loc.ci, args[6]),
                );
            }
        }
        0x170 => {
            if is_literal_wolf_operand(args[4]) {
                record_param_domain(
                    audit,
                    loc.game_label,
                    "290[0x170]:blur_radius",
                    args[4],
                    Some((0, 16)),
                    || format!("{}[{}] blur={}", loc.loc_prefix, loc.ci, args[4]),
                );
            }
        }
        0x150 | 0x160 => {
            for (ch, val) in [("h", args[4]), ("s", args[5]), ("b", args[6])] {
                if is_literal_wolf_operand(val) {
                    let key = format!("290[hsb]:{ch}");
                    record_param_domain(
                        audit,
                        loc.game_label,
                        &key,
                        val,
                        Some((-200, 360)),
                        || {
                            format!(
                                "{}[{}] flags=0x{flags:x} {ch}={val}",
                                loc.loc_prefix, loc.ci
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
                        loc.game_label,
                        "290[color]:channel",
                        val,
                        Some((-200, 200)),
                        || {
                            format!(
                                "{}[{}] flags=0x{flags:x} rgb={:?}",
                                loc.loc_prefix,
                                loc.ci,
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
                loc.game_label,
                "290[0xe0]:opacity",
                args[4],
                Some((-255, 255)),
                || format!("{}[{}] opacity_delta={}", loc.loc_prefix, loc.ci, args[4]),
            );
        }
        0x1c0 if is_literal_wolf_operand(args[4]) => {
            record_param_domain(
                audit,
                loc.game_label,
                "290[0x1c0]:draw_priority",
                args[4],
                Some((-100, 100)),
                || format!("{}[{}] draw_priority={}", loc.loc_prefix, loc.ci, args[4]),
            );
        }
        _ => {}
    }
}

fn audit_op290_target_picture(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
    raw_flags: i32,
    flags: u32,
    submode: String,
) {
    let args = &cmd.args;
    let audit = &mut report.param_domain_audit;
    let known_pic_eff = raw_flags.trailing_zeros() >= 4 && (0..=0x1c0).contains(&raw_flags);
    let text_nonempty = cmd.strings.first().is_some_and(|s| !s.text.is_empty());
    if !known_pic_eff || !(7..=8).contains(&args.len()) || text_nonempty {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 290,
            submode,
            param: "picture_effect_form".to_owned(),
            value: raw_flags,
            expected: "flags in 0x00..=0x1c0 step 0x10, argc 7..=8, empty text".to_owned(),
            source: format!(
                "{}[{}] argc={} strs={}",
                loc.loc_prefix,
                loc.ci,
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
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
    if is_literal_wolf_operand(args[1]) {
        record_param_domain(
            audit,
            loc.game_label,
            "290[pic]:duration",
            args[1],
            Some((0, MAX_WOLF_DURATION)),
            || {
                format!(
                    "{}[{}] flags=0x{flags:x} dur={}",
                    loc.loc_prefix, loc.ci, args[1]
                )
            },
        );
        if args[1] > MAX_WOLF_DURATION {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 290,
                submode: submode.clone(),
                param: "duration".to_owned(),
                value: args[1],
                expected: format!("<= {MAX_WOLF_DURATION}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        }
    }
    if let Some(&delay) = args.get(7)
        && is_literal_wolf_operand(delay)
    {
        record_param_domain(
            audit,
            loc.game_label,
            "290[pic]:delay",
            delay,
            Some((0, MAX_WOLF_DURATION)),
            || {
                format!(
                    "{}[{}] flags=0x{flags:x} delay={delay}",
                    loc.loc_prefix, loc.ci
                )
            },
        );
        if delay > MAX_WOLF_DURATION {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 290,
                submode: submode.clone(),
                param: "delay".to_owned(),
                value: delay,
                expected: format!("<= {MAX_WOLF_DURATION}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        }
    }
    audit_op290_picture_effect_params(report, loc, args, raw_flags, flags, submode);
}

fn audit_op290_target_map(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    raw_flags: i32,
    flags: u32,
    submode: String,
) {
    let audit = &mut report.param_domain_audit;
    if !is_wolf_core_handled_290_map_flags(flags) {
        audit
            .silent_fallbacks
            .entry(format!("290[map]:unhandled_flags=0x{flags:x}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
    if !(7..=8).contains(&args.len()) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 290,
            submode,
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: "7..=8".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
        return;
    }
    if is_literal_wolf_operand(args[1]) {
        record_param_domain(
            audit,
            loc.game_label,
            "290[map]:duration",
            args[1],
            Some((0, MAX_WOLF_DURATION)),
            || {
                format!(
                    "{}[{}] flags=0x{flags:x} dur={}",
                    loc.loc_prefix, loc.ci, args[1]
                )
            },
        );
        if args[1] > MAX_WOLF_DURATION {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 290,
                submode,
                param: "duration".to_owned(),
                value: args[1],
                expected: format!("<= {MAX_WOLF_DURATION}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        }
    }
    if raw_flags == 0x02 && is_literal_wolf_operand(args[6]) {
        record_param_domain(
            audit,
            loc.game_label,
            "290[0x02]:map_zoom_pct",
            args[6],
            Some((0, 10_000)),
            || {
                format!(
                    "{}[{}] map_zoom_pct={} args={args:?}",
                    loc.loc_prefix, loc.ci, args[6]
                )
            },
        );
        if (1..100).contains(&args[6]) {
            audit.map_zoom_out_290.record(loc.game_label, || {
                format!(
                    "{}[{}] map_zoom_pct={} args={args:?}",
                    loc.loc_prefix, loc.ci, args[6]
                )
            });
        }
    } else if raw_flags == 0x122 && is_literal_wolf_operand(args[4]) {
        record_param_domain(
            audit,
            loc.game_label,
            "290[0x122]:screen_blur",
            args[4],
            Some((0, 16)),
            || format!("{}[{}] screen_blur={}", loc.loc_prefix, loc.ci, args[4]),
        );
    }
}

pub(super) fn audit_domains_op290(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    let args = &cmd.args;
    let Some(&raw_flags) = args.first() else {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 290,
                submode: "missing_flags".to_owned(),
                param: "argc".to_owned(),
                value: 0,
                expected: ">= 1".to_owned(),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        return;
    };
    let flags = raw_flags as u32;
    let target = flags & 0x0F;
    let submode = format!("target={target},flags=0x{flags:x}");

    if target == 0 {
        if let Some(&first_id) = args.get(2) {
            record_picture_layer_id(report, loc.game_label, first_id, || {
                format!(
                    "{}[{}] op=290(0x{flags:x}) first={first_id}",
                    loc.loc_prefix, loc.ci
                )
            });
        }
        if let Some(&last_id) = args.get(3) {
            record_picture_layer_id(report, loc.game_label, last_id, || {
                format!(
                    "{}[{}] op=290(0x{flags:x}) last={last_id}",
                    loc.loc_prefix, loc.ci
                )
            });
        }
    }

    match target {
        0 => audit_op290_target_picture(report, loc, cmd, raw_flags, flags, submode),
        1 => {
            let audit = &mut report.param_domain_audit;
            let submode_id = (flags >> 4) & 0xFFF;
            if !is_wolf_core_handled_290_chara_submode(submode_id) {
                audit
                    .silent_fallbacks
                    .entry(format!("290[chara]:unhandled_flags=0x{flags:x}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
            if let Some(&dur) = args.get(1)
                && is_literal_wolf_operand(dur)
            {
                record_param_domain(
                    audit,
                    loc.game_label,
                    "290[chara]:duration",
                    dur,
                    Some((0, MAX_WOLF_DURATION)),
                    || format!("{}[{}] flags=0x{flags:x} dur={dur}", loc.loc_prefix, loc.ci),
                );
            }
        }
        2 => audit_op290_target_map(report, loc, args, raw_flags, flags, submode),
        3 => {
            let audit = &mut report.param_domain_audit;
            let mode = (flags >> 4) & 0xFF;
            if mode > 15 {
                audit.violations.push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: 290,
                    submode,
                    param: "screen_mask_mode".to_owned(),
                    value: mode as i32,
                    expected: "0..=15".to_owned(),
                    source: format!("{}[{}]", loc.loc_prefix, loc.ci),
                });
            } else if !is_wolf_core_handled_290_mask_mode(mode) {
                audit
                    .silent_fallbacks
                    .entry(format!("290[mask]:unhandled_mode={mode}"))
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
            report
                .param_domain_audit
                .violations
                .push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: 290,
                    submode,
                    param: "target".to_owned(),
                    value: target as i32,
                    expected: "0..=3".to_owned(),
                    source: format!("{}[{}]", loc.loc_prefix, loc.ci),
                });
        }
    }
}
