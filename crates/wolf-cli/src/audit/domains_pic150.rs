use wolf_data::RawCommand;

use super::commands::GameAuditContext;
use super::domains::MAX_WOLF_DURATION;
use super::fonts_assets::contains_wolf_var_escape;
use super::report::AuditReport;
use super::tables::{
    extract_angle_tags, is_known_generated_window_tag, is_supported_generated_window_tag,
    strip_150_cut_prefix,
};
use super::types::ParamDomainViolation;
use super::var_refs::{
    CmdAuditLoc, is_literal_wolf_operand, record_param_domain, record_picture_layer_id,
};

fn audit_op150_erase(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    submode: String,
    range: bool,
) {
    let min_argc = if range { 3 } else { 2 };
    if args.len() < min_argc {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode,
                param: "argc".to_owned(),
                value: args.len() as i32,
                expected: format!(">= {min_argc}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
    }
}

fn audit_op150_delay_move(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    submode: String,
) {
    let audit = &mut report.param_domain_audit;
    if args.len() > 6 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 150,
            submode: submode.clone(),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: "3..=6".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
    if let Some(&delay) = args.get(3)
        && is_literal_wolf_operand(delay)
    {
        record_param_domain(
            audit,
            loc.game_label,
            "150:delay",
            delay,
            Some((0, MAX_WOLF_DURATION)),
            || format!("{}[{}] del_delay={delay}", loc.loc_prefix, loc.ci),
        );
        if delay > MAX_WOLF_DURATION {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode,
                param: "delay".to_owned(),
                value: delay,
                expected: format!("<= {MAX_WOLF_DURATION}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        }
    }
}

fn audit_op150_file_tags(report: &mut AuditReport, loc: CmdAuditLoc<'_>, cmd: &RawCommand) {
    let Some(raw_str) = cmd.strings.first() else {
        return;
    };
    if !raw_str.text.trim_start().starts_with('<') || contains_wolf_var_escape(&raw_str.text) {
        return;
    }
    let audit = &mut report.param_domain_audit;
    let args = &cmd.args;
    // Mirrors `picture.rs::execute_picture_inner` + `world.rs::build_xy_image_rgba`:
    // strip `<CUT/X..-../Y..-..>`, then `<SCREENSHOT>`, `<MAP_SCREENSHOT>` (pre-UI
    // `TextureRef::MapCapture`), `<XY_IMAGE/...>` and `<XYN_IMAGE/...>` are all supported.
    let text = raw_str.text.trim();
    let cut_rest = strip_150_cut_prefix(text);
    let effective = cut_rest.unwrap_or(text).trim();
    if cut_rest.is_some() {
        audit
            .picture_tags_150
            .entry("file:<CUT/X..-../Y..-..>".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!("{}[{}] text={text:?}", loc.loc_prefix, loc.ci)
            });
    } else if text
        .get(..6)
        .is_some_and(|h| h.eq_ignore_ascii_case("<CUT/X"))
    {
        audit
            .silent_fallbacks
            .entry("150[file]:malformed_cut_prefix".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!("{}[{}] text={text:?} args={args:?}", loc.loc_prefix, loc.ci)
            });
    }
    if effective.starts_with('<') {
        let is_xy_img = effective.starts_with("<XY_IMAGE/") && effective.contains('>');
        let is_xyn_img = effective.starts_with("<XYN_IMAGE/") && effective.contains('>');
        let first_tag = extract_angle_tags(effective)
            .into_iter()
            .next()
            .unwrap_or_default();
        let tag_bucket = if is_xy_img {
            "file:<XY_IMAGE/...>".to_owned()
        } else if is_xyn_img {
            "file:<XYN_IMAGE/...>".to_owned()
        } else {
            format!("file:{first_tag}")
        };
        audit
            .picture_tags_150
            .entry(tag_bucket)
            .or_default()
            .record(loc.game_label, || {
                format!("{}[{}] text={text:?}", loc.loc_prefix, loc.ci)
            });
        let supported = effective == "<SCREENSHOT>"
            || effective == "<MAP_SCREENSHOT>"
            || is_xy_img
            || is_xyn_img;
        if !supported {
            audit
                .silent_fallbacks
                .entry(format!("150[file]:unhandled_tag={first_tag}"))
                .or_default()
                .record(loc.game_label, || {
                    format!("{}[{}] text={text:?} args={args:?}", loc.loc_prefix, loc.ci)
                });
        }
    }
}

fn audit_op150_generated_window_tags(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
    variant: u32,
    submode: &str,
) {
    let Some(raw_str) = cmd.strings.first() else {
        return;
    };
    let trimmed = raw_str.text.trim();
    if !trimmed.starts_with('<') {
        return;
    }
    let audit = &mut report.param_domain_audit;
    let args = &cmd.args;
    if contains_wolf_var_escape(trimmed) {
        audit
            .generated_window_tags_150
            .entry("<dynamic_var_escape>".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] tag={trimmed:?} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
        return;
    }
    let upper = trimmed.to_ascii_uppercase();
    audit
        .generated_window_tags_150
        .entry(upper)
        .or_default()
        .record(loc.game_label, || {
            format!(
                "{}[{}] tag={trimmed:?} args={args:?}",
                loc.loc_prefix, loc.ci
            )
        });
    if !is_supported_generated_window_tag(trimmed) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 150,
            submode: submode.to_owned(),
            param: "generated_window_tag".to_owned(),
            value: variant as i32,
            expected:
                "supported <GRADX/Y-ddd-ddd> or ShapeKind (<SQUARE|CIRCLE|TRI-*>[FRAME|<FRAME>]|<LINE>)"
                    .to_owned(),
            source: format!("{}[{}] tag={trimmed:?}", loc.loc_prefix, loc.ci),
        });
    }
    // `parse_generated_window_spec` silently falls back to a plain `<SQUARE>`
    // for an unknown leading tag and ignores unknown trailing tags.
    for tag in extract_angle_tags(trimmed) {
        if !is_known_generated_window_tag(&tag) {
            audit
                .silent_fallbacks
                .entry(format!("150[generated]:unhandled_tag={tag}"))
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] variant={variant} tag={trimmed:?} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
    }
}

fn audit_op150_create_or_move_flags(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    operation: u32,
    flags: u32,
    submode: &str,
) {
    let audit = &mut report.param_domain_audit;
    let variant = (flags >> 4) & 0x0F;
    if operation == 0 && variant > 4 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 150,
            submode: submode.to_owned(),
            param: "variant".to_owned(),
            value: variant as i32,
            expected: "0..=4".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
    let blend = (flags >> 8) & 0x0F;
    if !matches!(blend, 0..=3 | 15) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 150,
            submode: submode.to_owned(),
            param: "blend".to_owned(),
            value: blend as i32,
            expected: "0..=3 | 15".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
    let anchor = (flags >> 12) & 0x0F;
    if anchor > 8 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 150,
            submode: submode.to_owned(),
            param: "anchor".to_owned(),
            value: anchor as i32,
            expected: "0..=8".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
    let scale_mode = (flags >> 20) & 0x0F;
    if scale_mode > 4 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 150,
            submode: submode.to_owned(),
            param: "scale_mode".to_owned(),
            value: scale_mode as i32,
            expected: "0..=4".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
}

fn audit_op150_pattern_signals(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    operation: u32,
    variant: u32,
    args: &[i32],
) {
    if operation == 1
        && let Some(&pat) = args.get(5)
        && pat != -1_000_000
    {
        let signal = if pat == 0 {
            "op150:move_pattern_zero"
        } else if pat < 0 {
            "op150:move_pattern_negative"
        } else {
            "op150:move_pattern_div"
        };
        report
            .wolf3x_compat_audit
            .signals
            .entry(signal.to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!("{}[{}] pat={pat} args={args:?}", loc.loc_prefix, loc.ci)
            });
    }
    if operation == 0
        && matches!(variant, 0 | 1)
        && let Some(&pat) = args.get(5)
        && pat <= 0
        && pat != -1_000_000
    {
        let signal = if pat < 0 {
            "op150:show_file_pattern_negative"
        } else if args[3] <= 1 && args[4] <= 1 {
            "op150:show_file_undivided_pattern_zero"
        } else {
            "op150:show_file_divided_pattern_zero"
        };
        report
            .wolf3x_compat_audit
            .signals
            .entry(signal.to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] div={}x{} pat={pat} args={args:?}",
                    loc.loc_prefix, loc.ci, args[3], args[4]
                )
            });
    }
}

fn audit_op150_create_or_move_body(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
    flags: u32,
    submode: &str,
) {
    let args = &cmd.args;
    let operation = flags & 0x0F;
    let variant = (flags >> 4) & 0x0F;
    let scale_mode = (flags >> 20) & 0x0F;
    let range = (flags & 0x0100_0000) != 0;

    audit_op150_create_or_move_flags(report, loc, operation, flags, submode);

    let min_argc = if range { 15 } else { 11 };
    if args.len() < min_argc {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode: submode.to_owned(),
                param: "argc".to_owned(),
                value: args.len() as i32,
                expected: format!(">= {min_argc}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        return;
    }
    if let Some(&delay) = args.get(13)
        && is_literal_wolf_operand(delay)
    {
        let audit = &mut report.param_domain_audit;
        record_param_domain(
            audit,
            loc.game_label,
            "150:delay",
            delay,
            Some((0, MAX_WOLF_DURATION)),
            || format!("{}[{}] delay={delay}", loc.loc_prefix, loc.ci),
        );
        if delay > MAX_WOLF_DURATION {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode: submode.to_owned(),
                param: "delay".to_owned(),
                value: delay,
                expected: format!("<= {MAX_WOLF_DURATION}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        }
    }
    let opacity = args[6];
    if is_literal_wolf_operand(opacity) && opacity != -1_000_000 {
        record_param_domain(
            &mut report.param_domain_audit,
            loc.game_label,
            "150:opacity",
            opacity,
            Some((0, 255)),
            || format!("{}[{}] opacity={opacity}", loc.loc_prefix, loc.ci),
        );
    }
    audit_op150_pattern_signals(report, loc, operation, variant, args);
    let free_deform = (flags & 0x0400_0000) != 0 && args.len() >= 25;
    if !free_deform && scale_mode <= 3 {
        let audit = &mut report.param_domain_audit;
        let sx = args[9];
        if is_literal_wolf_operand(sx) && sx != -1_000_000 {
            record_param_domain(
                audit,
                loc.game_label,
                "150:scale_x",
                sx,
                Some((-999_999, 999_999)),
                || {
                    format!(
                        "{}[{}] scale_x={sx} (mode={scale_mode})",
                        loc.loc_prefix, loc.ci
                    )
                },
            );
        }
        if scale_mode == 3
            && let Some(&sy) = args.get(18)
            && is_literal_wolf_operand(sy)
            && sy != -1_000_000
        {
            record_param_domain(
                audit,
                loc.game_label,
                "150:scale_y",
                sy,
                Some((-999_999, 999_999)),
                || format!("{}[{}] scale_y={sy}", loc.loc_prefix, loc.ci),
            );
        }
    }
    if operation == 0 && matches!(variant, 0 | 1) {
        audit_op150_file_tags(report, loc, cmd);
    }
    if operation == 0 && matches!(variant, 3 | 4) {
        audit_op150_generated_window_tags(report, loc, cmd, variant, submode);
    }
    if operation == 0 && !free_deform {
        let rotation = args[10];
        if rotation != 0 && rotation != -1_000_000 {
            let suppressed_kind = match variant {
                3 | 4 => Some("window"),
                2 if game_ctx.is_pre230 => Some("string_pre230"),
                _ => None,
            };
            if let Some(kind) = suppressed_kind {
                report
                    .param_domain_audit
                    .suppressed_pic_rotation_150
                    .entry(kind.to_owned())
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] variant={variant} rot={rotation} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
        }
    }
    if operation == 0 && matches!(variant, 0 | 1) {
        let audit = &mut report.param_domain_audit;
        for (name, val) in [("150:div_x", args[3]), ("150:div_y", args[4])] {
            if is_literal_wolf_operand(val) && val != -1_000_000 {
                record_param_domain(audit, loc.game_label, name, val, Some((1, 4096)), || {
                    format!("{}[{}] {name}={val}", loc.loc_prefix, loc.ci)
                });
            }
        }
    }
}

fn record_op150_compat_signals(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    operation: u32,
    flags: u32,
    cmd: &RawCommand,
) {
    let args = &cmd.args;
    if operation == 0 {
        let variant = (flags >> 4) & 0x0F;
        if variant == 2
            && let Some(raw_text) = cmd.strings.first()
            && raw_text.text.contains("\\n")
        {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op150:textpic_literal_backslash_n".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] op=150(textpic) id={} text={:?}",
                        loc.loc_prefix, loc.ci, args[1], raw_text.text
                    )
                });
        }
        let anchor = (flags >> 12) & 15;
        if matches!(anchor, 1 | 5 | 6 | 7 | 8) {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op150:show_fractional_anchor".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] op=150(show) id={} anchor={anchor} flags=0x{flags:08x}",
                        loc.loc_prefix, loc.ci, args[1]
                    )
                });
        }
    } else if operation == 1 && (flags & 0x0401_0000) == 0x0401_0000 {
        report
            .wolf3x_compat_audit
            .signals
            .entry("op150:move_free_deform_relative".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] op=150(move,free_deform,relative) id={} flags=0x{flags:08x}",
                    loc.loc_prefix, loc.ci, args[1]
                )
            });
    } else if operation == 2 {
        let dur = args[2];
        if is_literal_wolf_operand(dur) && dur > 0 {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op150:delete_fade_duration".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] op=150(delete) id={} dur={dur}",
                        loc.loc_prefix, loc.ci, args[1]
                    )
                });
        }
    }
}

pub(super) fn audit_domains_op150(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let args = &cmd.args;
    let Some(&raw_flags) = args.first() else {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode: "missing_flags".to_owned(),
                param: "argc".to_owned(),
                value: 0,
                expected: ">= 2".to_owned(),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        return;
    };
    let flags = raw_flags as u32;
    let operation = flags & 0x0F;
    let range = (flags & 0x0100_0000) != 0;
    let submode = format!("op={operation},flags=0x{flags:08x}");

    if let Some(&pic_id) = args.get(1) {
        record_picture_layer_id(report, loc.game_label, pic_id, || {
            format!(
                "{}[{}] op=150({operation}) id={pic_id}",
                loc.loc_prefix, loc.ci
            )
        });
    }
    if range {
        let end_arg = match operation {
            0 | 1 => args.get(14).copied(),
            2 => args.get(5).or_else(|| args.get(4)).copied(),
            3 => args.get(2).copied(),
            _ => None,
        };
        if let Some(end_id) = end_arg {
            record_picture_layer_id(report, loc.game_label, end_id, || {
                format!(
                    "{}[{}] op=150({operation}) range_end={end_id}",
                    loc.loc_prefix, loc.ci
                )
            });
        }
    }

    if operation == 3 {
        let sig = if range {
            "op150:queue_clear_range"
        } else {
            "op150:queue_clear"
        };
        report
            .wolf3x_compat_audit
            .signals
            .entry(sig.to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:08x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
        audit_op150_erase(report, loc, args, submode, range);
        return;
    }
    if operation > 3 {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode,
                param: "operation".to_owned(),
                value: operation as i32,
                expected: "0..=3".to_owned(),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        return;
    }
    if args.len() < 3 {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode,
                param: "argc".to_owned(),
                value: args.len() as i32,
                expected: ">= 3".to_owned(),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        return;
    }
    let audit = &mut report.param_domain_audit;
    if (flags & !0x0771_ff7f) != 0 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 150,
            submode: submode.clone(),
            param: "flags".to_owned(),
            value: raw_flags,
            expected: "mask 0x0771_ff7f".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
    let dur = args[2];
    if is_literal_wolf_operand(dur) {
        record_param_domain(
            audit,
            loc.game_label,
            "150:duration",
            dur,
            Some((0, MAX_WOLF_DURATION)),
            || format!("{}[{}] dur={dur} args={args:?}", loc.loc_prefix, loc.ci),
        );
        if dur > MAX_WOLF_DURATION {
            audit.violations.push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 150,
                submode: submode.clone(),
                param: "duration".to_owned(),
                value: dur,
                expected: format!("<= {MAX_WOLF_DURATION}"),
                source: format!("{}[{}]", loc.loc_prefix, loc.ci),
            });
        }
    }

    record_op150_compat_signals(report, loc, operation, flags, cmd);
    if operation == 2 {
        audit_op150_delay_move(report, loc, args, submode);
        return;
    }

    audit_op150_create_or_move_body(report, loc, cmd, game_ctx, flags, &submode);
}
