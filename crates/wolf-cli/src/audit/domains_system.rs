use wolf_data::RawCommand;

use super::commands::GameAuditContext;
use super::domains::MAX_WOLF_DURATION;
use super::fonts_assets::contains_wolf_var_escape;
use super::report::AuditReport;
use super::tables::{WolfStringOperandClass, classify_wolf_string_operand};
use super::types::ParamDomainViolation;
use super::var_refs::{CmdAuditLoc, is_literal_wolf_operand};

pub(super) fn audit_domains_op140(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    let Some(&raw_flags) = args.first() else {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 140,
            submode: "missing_flags".to_owned(),
            param: "argc".to_owned(),
            value: 0,
            expected: ">= 1".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
        return;
    };
    let flags = raw_flags as u32;
    let source = flags & 0x0F00_0000;
    let kind = (flags >> 4) & 0x0F;
    let action = flags & 0x0F;
    let submode = format!("flags=0x{flags:08x}");
    if kind > 2 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 140,
            submode: submode.clone(),
            param: "audio_kind".to_owned(),
            value: kind as i32,
            expected: "0..=2".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    if action > 3 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 140,
            submode: submode.clone(),
            param: "audio_action".to_owned(),
            value: action as i32,
            expected: "0..=3".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    if action == 3 {
        return;
    }
    if !matches!(source, 0 | 0x0100_0000 | 0x0200_0000 | 0x0F00_0000) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 140,
            submode,
            param: "audio_source".to_owned(),
            value: source as i32,
            expected: "0 | 0x01000000 | 0x02000000 | 0x0F000000".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    // Matches `audio.rs:parse_140_spec`: inline-row (`0`) and stop (`0x0F00_0000`) accept `1..=9`
    // args (e.g. 1-arg inline Preload `args=[0x3201]`); var-row requires `>= 3`, file requires `>= 6`.
    let min_argc = match source {
        0 | 0x0F00_0000 => 1,
        0x0200_0000 => 6,
        _ => 3,
    };
    if !(min_argc..=9).contains(&args.len()) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 140,
            submode,
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: format!("{min_argc}..=9"),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    if let Some(&dur) = args.get(1)
        && is_literal_wolf_operand(dur)
        && !(0..=MAX_WOLF_DURATION).contains(&dur)
    {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 140,
            submode: submode.clone(),
            param: "duration".to_owned(),
            value: dur,
            expected: format!("0..={MAX_WOLF_DURATION}"),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    let group_opt = match kind {
        2 => args.get(6).copied(),
        1 => args.get(8).copied(),
        _ => None,
    };
    if let Some(grp) = group_opt
        && is_literal_wolf_operand(grp)
        && grp < -1
    {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 140,
            submode,
            param: "group".to_owned(),
            value: grp,
            expected: ">= -1".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op174(report: &mut AuditReport, loc: CmdAuditLoc<'_>) {
    report
        .param_domain_audit
        .return_to_title_174
        .record(loc.game_label, || {
            format!("{}[{}] op=174", loc.loc_prefix, loc.ci)
        });
}

pub(super) fn audit_domains_op201(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    if cmd.movement.is_none() {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: 201,
                submode: "missing_movement".to_owned(),
                param: "movement".to_owned(),
                value: 0,
                expected: "Some(MoveData)".to_owned(),
                source: format!("{}[{}] args={:?}", loc.loc_prefix, loc.ci, cmd.args),
            });
    }
}

pub(super) fn audit_domains_op220(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    let args = &cmd.args;
    let audit = &mut report.param_domain_audit;
    if args.len() != 2 || !cmd.strings.is_empty() {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 220,
            submode: "invalid_shape".to_owned(),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: "argc==2, strs==0".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    } else if !matches!(args[0], 0 | 1) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 220,
            submode: format!("mode={}", args[0]),
            param: "save_mode".to_owned(),
            value: args[0],
            expected: "0 | 1".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op221_222(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    let args = &cmd.args;
    let audit = &mut report.param_domain_audit;
    // WOLF 1.x uses 3-arg `221`/`222` (omitting `args[3]` indirect flag, defaulting to `0`, #26);
    // WOLF 2.x/3.x uses 4-arg `221`/`222` with `args[3] in 0..=1`.
    let valid_len = matches!(args.len(), 3 | 4);
    let valid_indirect = args.get(3).copied().unwrap_or(0);
    if !valid_len || !matches!(valid_indirect, 0 | 1) || !cmd.strings.is_empty() {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: cmd.opcode,
            submode: "invalid_shape".to_owned(),
            param: "operands".to_owned(),
            value: args.len() as i32,
            expected: "argc in 3..=4, args[3] in 0..=1, strs==0".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op250(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    let args = &cmd.args;
    let audit = &mut report.param_domain_audit;
    if !matches!(args.len(), 4 | 5) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 250,
            submode: "invalid_argc".to_owned(),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: "4 | 5".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    let flags = args[3] as u32;
    let submode = format!("flags=0x{flags:08x}");
    if (flags & !0x7_1FFF) != 0 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 250,
            submode: submode.clone(),
            param: "flags".to_owned(),
            value: args[3],
            expected: "mask 0x7_1FFF".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    let bank = flags & 0x0F00;
    if !matches!(bank, 0x000 | 0x100 | 0x200) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 250,
            submode: submode.clone(),
            param: "db_bank".to_owned(),
            value: bank as i32,
            expected: "0x000 | 0x100 | 0x200".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    let mode = flags & 0xF000;
    if !matches!(mode, 0x0000 | 0x1000) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 250,
            submode: submode.clone(),
            param: "db_mode".to_owned(),
            value: mode as i32,
            expected: "0x0000 | 0x1000".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    let src_mode = flags & 0x0F;
    if src_mode > 2 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 250,
            submode: submode.clone(),
            param: "source_mode".to_owned(),
            value: src_mode as i32,
            expected: "0..=2".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    let operator = (flags >> 4) & 0x0F;
    if operator > 7 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 250,
            submode: submode.clone(),
            param: "operator".to_owned(),
            value: operator as i32,
            expected: "0..=7".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    if mode == 0x0000 && bank == 0x100 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 250,
            submode: submode.clone(),
            param: "write_system_db".to_owned(),
            value: bank as i32,
            expected: "Mutable (0x000) or User (0x200) bank on write".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
    for i in 0..3 {
        if (flags & (0x10000 << i)) != 0 {
            match cmd.strings.get(i + 1) {
                None => {
                    report
                        .param_domain_audit
                        .violations
                        .push(ParamDomainViolation {
                            game: loc.game_label.to_owned(),
                            opcode: 250,
                            submode: submode.clone(),
                            param: format!("name_selector_str_{}", i + 1),
                            value: cmd.strings.len() as i32,
                            expected: format!("> {}", i + 1),
                            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
                        });
                }
                Some(s) if contains_wolf_var_escape(&s.text) => {
                    report
                        .wolf3x_compat_audit
                        .signals
                        .entry("op250:dynamic_name_selector_escape".to_owned())
                        .or_default()
                        .record(loc.game_label, || {
                            format!(
                                "{}[{}] str[{}]={:?} flags=0x{flags:x}",
                                loc.loc_prefix,
                                loc.ci,
                                i + 1,
                                s.text
                            )
                        });
                }
                Some(_) => {}
            }
        }
    }
}

pub(super) fn audit_domains_op251(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if args.len() < 4 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 251,
            submode: "short_args".to_owned(),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: ">= 4".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    let bank = (args[3] as u32) & 0x0F00;
    if !matches!(bank, 0x000 | 0x100 | 0x200) {
        audit
            .silent_fallbacks
            .entry(format!("251:unknown_bank=0x{bank:x}"))
            .or_default()
            .record(loc.game_label, || {
                format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci)
            });
    }
}

pub(super) fn audit_domains_op280(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if let Some(&raw_flags) = args.first() {
        if is_literal_wolf_operand(raw_flags) {
            let mode = ((raw_flags as u32) >> 8) & 0x0F;
            if mode > 2 {
                audit
                    .silent_fallbacks
                    .entry(format!("280:unknown_mode={mode}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{:x} args={args:?}",
                            loc.loc_prefix, loc.ci, raw_flags as u32
                        )
                    });
            }
        }
    } else {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 280,
            submode: "missing_flags".to_owned(),
            param: "argc".to_owned(),
            value: 0,
            expected: ">= 1".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op281(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if let Some(&raw_flags) = args.first() {
        if is_literal_wolf_operand(raw_flags) {
            let mode = (raw_flags as u32) & 0x0F;
            if mode > 5 {
                audit
                    .silent_fallbacks
                    .entry(format!("281:unknown_mode={mode}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{:x} args={args:?}",
                            loc.loc_prefix, loc.ci, raw_flags as u32
                        )
                    });
            }
        }
    } else {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 281,
            submode: "missing_flags".to_owned(),
            param: "argc".to_owned(),
            value: 0,
            expected: ">= 1".to_owned(),
            source: format!("{}[{}]", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op210_300(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let op = cmd.opcode;
    let args = &cmd.args;
    if args.len() < 2 {
        report
            .param_domain_audit
            .violations
            .push(ParamDomainViolation {
                game: loc.game_label.to_owned(),
                opcode: op,
                submode: "short_args".to_owned(),
                param: "argc".to_owned(),
                value: args.len() as i32,
                expected: ">= 2".to_owned(),
                source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
            });
        return;
    }
    let selector = args[0];
    let flags = args[1] as u32;
    if op == 300
        && let Some(raw_name) = cmd.strings.first()
        && contains_wolf_var_escape(&raw_name.text)
    {
        report
            .wolf3x_compat_audit
            .signals
            .entry("op300:dynamic_name_call".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!("{}[{}] name={:?}", loc.loc_prefix, loc.ci, raw_name.text)
            });
    }
    let is_common_call = op == 300 || (500_000..1_000_000).contains(&selector) || args.len() > 2;
    if !(op == 300 || selector >= 500_000) {
        return;
    }
    let audit = &mut report.param_domain_audit;
    let rest = &args[2..];
    let numeric_count = (flags & 0x0F) as usize;
    let string_count = ((flags >> 4) & 0x0F) as usize;
    let literals = (flags >> 12) & 0x1F;
    let has_output = (flags & 0x0100_0000) != 0;
    // Matches `vm.rs:exec_common_call`: WOLF 2.x omits `rest` slots for literal string args
    // while WOLF 3.x pads them; accept `>= numeric_count + var_string_count + has_output`.
    let var_string_count = (0..string_count)
        .filter(|&i| (literals & (1 << i)) == 0)
        .count();
    let min_needed = numeric_count + var_string_count + usize::from(has_output);
    let padded = rest.len() >= numeric_count + string_count + usize::from(has_output);
    if is_common_call && (numeric_count > 5 || string_count > 5 || rest.len() < min_needed) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: op,
            submode: format!("flags=0x{flags:x}"),
            param: "common_call_args".to_owned(),
            value: rest.len() as i32,
            expected: format!("ints<=5, strs<=5, rest>={min_needed}"),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    if !(numeric_count <= 5 && string_count <= 5 && rest.len() >= min_needed) {
        return;
    }
    if game_ctx.in_map_event {
        for (i, &num_raw) in rest[..numeric_count].iter().enumerate() {
            if (1_600_000..=1_699_999).contains(&num_raw) {
                audit
                    .map_event_cself_calls
                    .entry(format!("{op}:num_arg:cself"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] num[{i}]={num_raw} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
        }
        if has_output {
            let out_idx = if padded {
                numeric_count + string_count
            } else {
                numeric_count + var_string_count
            };
            let out_raw = rest[out_idx];
            if (1_600_000..=1_699_999).contains(&out_raw) {
                audit
                    .map_event_cself_calls
                    .entry(format!("{op}:out_arg:cself"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!("{}[{}] out={out_raw} args={args:?}", loc.loc_prefix, loc.ci)
                    });
            }
        }
    }
    let mut var_slot = 0usize;
    for i in 0..string_count {
        if (literals & (1 << i)) != 0 {
            continue;
        }
        let str_raw = if padded {
            rest[numeric_count + i]
        } else {
            let v = rest[numeric_count + var_slot];
            var_slot += 1;
            v
        };
        if game_ctx.in_map_event && (1_600_000..=1_699_999).contains(&str_raw) {
            audit
                .map_event_cself_calls
                .entry(format!("{op}:str_arg:cself"))
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] str[{i}]={str_raw} args={args:?}",
                        loc.loc_prefix, loc.ci
                    )
                });
        }
        match classify_wolf_string_operand(str_raw) {
            WolfStringOperandClass::StringVar => {}
            WolfStringOperandClass::Database(kind) => {
                audit
                    .string_operand_db_refs
                    .entry(format!("{op}:str_arg:{kind}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] arg[{i}]={str_raw} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
            WolfStringOperandClass::Invalid => {
                audit.violations.push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: op,
                    submode: format!("flags=0x{flags:x},str_arg={i}"),
                    param: "string_arg_addr".to_owned(),
                    value: str_raw,
                    expected: "StringVarAddress or DatabaseAddress".to_owned(),
                    source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
                });
            }
        }
    }
}

pub(super) fn audit_domains_op151(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if args.len() != 2 && args.len() != 5 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 151,
            submode: format!("argc={}", args.len()),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: "2 or 5".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op160(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if !(2..=3).contains(&args.len()) {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 160,
            submode: format!("argc={}", args.len()),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: "2..=3".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    if let Some(&dur) = args.get(1)
        && is_literal_wolf_operand(dur)
        && !(0..=MAX_WOLF_DURATION).contains(&dur)
    {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 160,
            submode: format!("kind={}", args[0]),
            param: "duration".to_owned(),
            value: dur,
            expected: format!("0..={MAX_WOLF_DURATION}"),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op240_242(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    let audit = &mut report.param_domain_audit;
    let op = cmd.opcode;
    let args = &cmd.args;
    let ok = match op {
        240 => args.len() >= 2,
        241 => !args.is_empty(),
        242 => args.len() == 6 && cmd.strings.is_empty() && cmd.movement.is_none(),
        _ => true,
    };
    if !ok {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: op,
            submode: format!("argc={}", args.len()),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: match op {
                240 => ">= 2".to_owned(),
                241 => ">= 1".to_owned(),
                _ => "6 (no strings/movement)".to_owned(),
            },
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
    }
}

pub(super) fn audit_domains_op252(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if args.len() < 5 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 252,
            submode: format!("argc={}", args.len()),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: ">= 5".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    let flags = args[3] as u32;
    let bank = (flags >> 8) & 0x0F;
    let mode = (flags >> 12) & 0x0F;
    if bank != 0 {
        audit
            .silent_fallbacks
            .entry(format!("252:non_mutable_bank={bank}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
    if mode > 3 {
        audit
            .silent_fallbacks
            .entry(format!("252:unknown_mode={mode}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
}

pub(super) fn audit_domains_op255_257(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    let audit = &mut report.param_domain_audit;
    let op = cmd.opcode;
    let args = &cmd.args;
    if args.len() < 4 {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: op,
            submode: format!("argc={}", args.len()),
            param: "argc".to_owned(),
            value: args.len() as i32,
            expected: ">= 4".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    let flags = args[3] as u32;
    match op {
        255 => {
            let mode = flags & 0xF000;
            let src_mode = flags & 0x0F;
            let operator = (flags >> 4) & 0x0F;
            if !matches!(mode, 0x0000 | 0x1000) {
                audit
                    .silent_fallbacks
                    .entry(format!("255:unknown_mode=0x{mode:04x}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
            if src_mode > 2 || operator > 7 {
                audit
                    .silent_fallbacks
                    .entry(format!("255:unknown_src_op=src{src_mode}_op{operator}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
        }
        256 => {
            if let Some(&start_x) = args.get(1)
                && is_literal_wolf_operand(start_x)
                && start_x < 0
            {
                audit.violations.push(ParamDomainViolation {
                    game: loc.game_label.to_owned(),
                    opcode: 256,
                    submode: format!("flags=0x{flags:x}"),
                    param: "start_x".to_owned(),
                    value: start_x,
                    expected: ">= 0".to_owned(),
                    source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
                });
            }
        }
        257 => {
            let mode = (flags >> 12) & 0x0F;
            if mode > 3 {
                audit
                    .silent_fallbacks
                    .entry(format!("257:unknown_mode={mode}"))
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] flags=0x{flags:x} args={args:?}",
                            loc.loc_prefix, loc.ci
                        )
                    });
            }
        }
        _ => {}
    }
}

pub(super) fn audit_domains_op270(report: &mut AuditReport, loc: CmdAuditLoc<'_>, args: &[i32]) {
    let audit = &mut report.param_domain_audit;
    if args.is_empty() {
        audit.violations.push(ParamDomainViolation {
            game: loc.game_label.to_owned(),
            opcode: 270,
            submode: "argc=0".to_owned(),
            param: "argc".to_owned(),
            value: 0,
            expected: ">= 1".to_owned(),
            source: format!("{}[{}] args={args:?}", loc.loc_prefix, loc.ci),
        });
        return;
    }
    let flags = args[0] as u32;
    let mode = flags & 0x0F;
    if mode > 4 {
        audit
            .silent_fallbacks
            .entry(format!("270:unknown_mode={mode}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    } else if mode == 4 {
        let subop = flags >> 4;
        if subop > 0x0A {
            audit
                .silent_fallbacks
                .entry(format!("270:unknown_special_subop=0x{subop:x}"))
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

pub(super) fn audit_domains_op125(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    args: &[i32],
    game_ctx: GameAuditContext,
) {
    let Some(&raw_flags) = args.first() else {
        return;
    };
    let uflags = raw_flags as u32;
    let mode = uflags >> 28;
    if mode == 2 {
        report
            .wolf3x_compat_audit
            .signals
            .entry("op125:mouse_simulate_mode2".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{uflags:08x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
        if (uflags & 0x08) != 0 {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op125:mouse_pos_mode2".to_owned())
                .or_default()
                .record(loc.game_label, || {
                    format!(
                        "{}[{}] scale={} flags=0x{uflags:08x} args={args:?}",
                        loc.loc_prefix, loc.ci, game_ctx.base_draw_scale
                    )
                });
            if game_ctx.has_scaled_cursor {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("op125:mouse_pos_mode2_scaled".to_owned())
                    .or_default()
                    .record(loc.game_label, || {
                        format!(
                            "{}[{}] scale={} flags=0x{uflags:08x} args={args:?}",
                            loc.loc_prefix, loc.ci, game_ctx.base_draw_scale
                        )
                    });
            }
        }
    } else if mode > 2 {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(format!("125:unknown_mode={mode}"))
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{uflags:08x} args={args:?}",
                    loc.loc_prefix, loc.ci
                )
            });
    }
}
