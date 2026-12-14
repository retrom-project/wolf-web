use wolf_data::RawCommand;

use super::commands::GameAuditContext;
use super::report::AuditReport;
use super::types::OperandDomainAudit;
use super::var_refs::CmdAuditLoc;

/// Classifies a static WOLF `i32` operand into its address-domain bucket (Wave 13 Surface 2).
pub fn classify_wolf_operand_domain(encoded: i32) -> &'static str {
    match encoded {
        i32::MIN..=999_999 => "literal",
        1_000_000..=1_099_999 => "self_var",
        1_100_000..=1_199_999 => "map_event_self",
        1_600_000..=1_699_999 => {
            if (5..=9).contains(&(encoded % 100)) {
                "cself_str"
            } else {
                "cself_num"
            }
        }
        15_000_000..=15_999_999 => {
            if (5..=9).contains(&(encoded % 100)) {
                "cself_other_str"
            } else {
                "cself_other_num"
            }
        }
        2_000_000..=2_099_999 => "normal_var",
        2_100_000..=2_999_999 => "extra_var",
        3_000_000..=3_999_999 => "str_var",
        8_000_000..=8_099_999 => "random",
        9_000_000..=9_099_999 => "sys_var",
        9_100_000..=9_199_999 => {
            if encoded % 10 == 9 {
                "actor_prop_str"
            } else {
                "actor_prop_num"
            }
        }
        9_200_000..=9_899_999 => "high_sys_other",
        9_900_000..=9_999_999 => "sys_str",
        16_000_000..=16_999_999 => "high_16m",
        1_000_000_000..=1_099_999_999 => "db_user",
        1_100_000_000..=1_199_999_999 => "db_change",
        1_300_000_000..=1_399_999_999 => "db_sys",
        _ => "other_high",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedOperandDomain {
    NumericDst,
    NumericRead,
    StringOrDbRead,
    StringOrNumOrDbDst,
    SaveSlotOrPath,
    AnyVarOrLiteral,
}

struct OperandRecorder<'a> {
    audit: &'a mut OperandDomainAudit,
    loc: CmdAuditLoc<'a>,
    op: u32,
    game_ctx: GameAuditContext,
}

impl OperandRecorder<'_> {
    fn record(&mut self, slot: &str, encoded: i32, expected: ExpectedOperandDomain) {
        let ctx_tag = if self.game_ctx.in_map_event {
            "map"
        } else {
            "ce"
        };
        let domain = classify_wolf_operand_domain(encoded);
        let op = self.op;
        let loc = self.loc;
        self.audit
            .matrix
            .entry(format!("{op}:{slot}:{ctx_tag}:{domain}"))
            .or_default()
            .record(loc.game_label, || {
                format!("{}[{}] {slot}={encoded}", loc.loc_prefix, loc.ci)
            });

        if matches!(domain, "high_16m" | "high_sys_other" | "other_high") {
            self.audit
                .high_address_operands
                .entry(format!("{domain}:{op}:{slot}:{encoded}"))
                .or_default()
                .record(loc.game_label, || {
                    format!("{}[{}] op={op} {slot}={encoded}", loc.loc_prefix, loc.ci)
                });
        }

        let is_cself = matches!(domain, "cself_num" | "cself_str");
        let anomaly_reason: Option<&'static str> = if self.game_ctx.in_map_event && is_cself {
            match expected {
                ExpectedOperandDomain::NumericDst | ExpectedOperandDomain::StringOrNumOrDbDst => {
                    Some("map_event_cself_write")
                }
                _ => Some("map_event_cself_read"),
            }
        } else {
            classify_operand_anomaly(domain, expected)
        };

        if let Some(reason) = anomaly_reason {
            self.audit
                .anomalies
                .entry(format!("{op}:{slot}:{ctx_tag}:{domain}:{reason}"))
                .or_default()
                .record(loc.game_label, || {
                    format!("{}[{}] {slot}={encoded}", loc.loc_prefix, loc.ci)
                });
        }
    }
}

fn classify_operand_anomaly(domain: &str, expected: ExpectedOperandDomain) -> Option<&'static str> {
    match expected {
        ExpectedOperandDomain::NumericDst => match domain {
            "normal_var" | "extra_var" | "self_var" | "map_event_self" | "cself_num"
            | "cself_other_num" | "sys_var" | "actor_prop_num" | "db_change" | "db_user" => None,
            "db_sys" => Some("write_readonly_sys_db"),
            "str_var" | "sys_str" | "cself_str" | "cself_other_str" | "actor_prop_str" => {
                Some("str_in_numeric_dst")
            }
            _ => Some("non_numeric_dst"),
        },
        ExpectedOperandDomain::NumericRead => match domain {
            // `wolf-core::arithmetic::decode_address` + `world.read_number` natively converts
            // string variables via `atoi` (`parse_native_integer`), so string vars are valid reads.
            "literal" | "normal_var" | "extra_var" | "self_var" | "map_event_self"
            | "cself_num" | "cself_other_num" | "sys_var" | "actor_prop_num" | "random"
            | "db_user" | "db_change" | "db_sys" | "str_var" | "sys_str" | "cself_str"
            | "cself_other_str" | "actor_prop_str" => None,
            _ => Some("unexpected_numeric_read"),
        },
        ExpectedOperandDomain::StringOrDbRead => match domain {
            "str_var" | "sys_str" | "cself_str" | "cself_other_str" | "actor_prop_str"
            | "db_user" | "db_change" | "db_sys" => None,
            _ => Some("non_string_in_string_read"),
        },
        ExpectedOperandDomain::StringOrNumOrDbDst => match domain {
            "str_var" | "sys_str" | "cself_str" | "cself_other_str" | "actor_prop_str"
            | "normal_var" | "extra_var" | "self_var" | "map_event_self" | "cself_num"
            | "cself_other_num" | "sys_var" | "actor_prop_num" | "db_change" | "db_user" => None,
            "db_sys" => Some("write_readonly_sys_db"),
            _ => Some("non_writable_dst"),
        },
        ExpectedOperandDomain::SaveSlotOrPath => match domain {
            "random" | "high_sys_other" | "high_16m" | "other_high" => {
                Some("unexpected_save_target_domain")
            }
            _ => None,
        },
        ExpectedOperandDomain::AnyVarOrLiteral => match domain {
            "high_sys_other" | "high_16m" | "other_high" => Some("unexpected_operand_domain"),
            _ => None,
        },
    }
}

fn audit_operands_cond_111_112(rec: &mut OperandRecorder<'_>, op: u32, args: &[i32]) {
    if args.is_empty() {
        return;
    }
    let count = (args[0] & 0x0F) as usize;
    if op == 111 {
        for i in 0..count {
            if let Some(&lhs) = args.get(1 + i * 3) {
                rec.record("lhs", lhs, ExpectedOperandDomain::NumericRead);
            }
            if let Some(&rhs) = args.get(1 + i * 3 + 1) {
                let cop = args.get(1 + i * 3 + 2).copied().unwrap_or(0);
                if (cop & 0x10) == 0 {
                    rec.record("rhs", rhs, ExpectedOperandDomain::NumericRead);
                }
            }
        }
    } else {
        for i in 0..count {
            let Some(&packed_raw) = args.get(1 + i) else {
                continue;
            };
            let packed = packed_raw as u32;
            let rhs_mode = (packed >> 24) & 0x0F;
            let lhs_addr = (packed & 0x00FF_FFFF) as i32;
            rec.record("lhs", lhs_addr, ExpectedOperandDomain::StringOrDbRead);
            if rhs_mode == 1
                && let Some(&rhs_addr) = args.get(1 + count + i)
            {
                rec.record("rhs", rhs_addr, ExpectedOperandDomain::StringOrDbRead);
            }
        }
    }
}

fn audit_operands_vars_121_124(rec: &mut OperandRecorder<'_>, op: u32, args: &[i32]) {
    match op {
        121 if args.len() >= 4 => {
            let flags = args[3] as u32;
            let dst_exp = if (flags & 0x10) != 0 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::NumericDst
            };
            rec.record("dst", args[0], dst_exp);
            if (flags & 0x04) == 0 {
                rec.record("rhs1", args[1], ExpectedOperandDomain::NumericRead);
            }
            if (flags & 0x08) == 0 {
                rec.record("rhs2", args[2], ExpectedOperandDomain::NumericRead);
            }
            if args.len() == 7 {
                for (ai, &v) in args.iter().enumerate().skip(4) {
                    let slot = match ai {
                        4 => "db_type",
                        5 => "db_row",
                        _ => "db_field",
                    };
                    rec.record(slot, v, ExpectedOperandDomain::NumericRead);
                }
            }
        }
        122 if args.len() >= 2 => {
            let flags = args[1] as u32;
            let subop = flags & 0x0F00;
            let src_mode = flags & 0x0F;
            let dst_exp = if (flags & 0x10) != 0 {
                ExpectedOperandDomain::NumericRead
            } else if subop == 0x600 && src_mode != 3 {
                ExpectedOperandDomain::AnyVarOrLiteral
            } else {
                ExpectedOperandDomain::StringOrNumOrDbDst
            };
            rec.record("dst", args[0], dst_exp);
            if src_mode != 0
                && src_mode != 3
                && let Some(&src_val) = args.get(2)
            {
                let src_exp = if src_mode == 2 {
                    ExpectedOperandDomain::NumericRead
                } else {
                    ExpectedOperandDomain::AnyVarOrLiteral
                };
                rec.record("src", src_val, src_exp);
            }
        }
        123 if args.len() >= 2 => {
            rec.record("dst", args[0], ExpectedOperandDomain::NumericDst);
            if ((args[1] as u32) & 0x1000) != 0
                && let Some(&kf) = args.get(2)
            {
                rec.record("key_filter", kf, ExpectedOperandDomain::NumericRead);
            }
        }
        124 if args.len() >= 3 => {
            let flags = args[1] as u32;
            let dst_exp = if (flags & 0x10) != 0 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::NumericDst
            };
            rec.record("dst", args[0], dst_exp);
            rec.record("arg2", args[2], ExpectedOperandDomain::NumericRead);
            if let Some(&a3) = args.get(3) {
                rec.record("arg3", a3, ExpectedOperandDomain::NumericRead);
            }
        }
        _ => {}
    }
}

fn audit_operands_call_210_300(rec: &mut OperandRecorder<'_>, op: u32, args: &[i32]) {
    if args.len() < 2 {
        return;
    }
    let selector = args[0];
    let flags = args[1] as u32;
    if !(op == 300 || (500_000..1_000_000).contains(&selector) || args.len() > 2) {
        return;
    }
    let rest = &args[2..];
    let numeric_count = (flags & 0x0F) as usize;
    let string_count = ((flags >> 4) & 0x0F) as usize;
    let literals = (flags >> 12) & 0x1F;
    let has_output = (flags & 0x0100_0000) != 0;
    let var_string_count = (0..string_count)
        .filter(|&i| (literals & (1 << i)) == 0)
        .count();
    let min_needed = numeric_count + var_string_count + usize::from(has_output);
    let padded = rest.len() >= numeric_count + string_count + usize::from(has_output);
    if !(numeric_count <= 5 && string_count <= 5 && rest.len() >= min_needed) {
        return;
    }
    for &v in &rest[..numeric_count] {
        rec.record("num_arg", v, ExpectedOperandDomain::NumericRead);
    }
    let mut var_slot = 0usize;
    for i in 0..string_count {
        if (literals & (1 << i)) == 0 {
            let str_raw = if padded {
                rest[numeric_count + i]
            } else {
                let v = rest[numeric_count + var_slot];
                var_slot += 1;
                v
            };
            rec.record("str_arg", str_raw, ExpectedOperandDomain::StringOrDbRead);
        }
    }
    if has_output {
        let out_idx = if padded {
            numeric_count + string_count
        } else {
            numeric_count + var_string_count
        };
        rec.record(
            "out_arg",
            rest[out_idx],
            ExpectedOperandDomain::StringOrNumOrDbDst,
        );
    }
}

fn audit_operands_save_and_db_220_250(rec: &mut OperandRecorder<'_>, op: u32, args: &[i32]) {
    match op {
        220 if args.len() == 2 => {
            rec.record("slot", args[1], ExpectedOperandDomain::SaveSlotOrPath);
        }
        221 if args.len() == 4 => {
            rec.record("dst", args[0], ExpectedOperandDomain::StringOrNumOrDbDst);
            rec.record("slot", args[1], ExpectedOperandDomain::SaveSlotOrPath);
            let sel_exp = if args[3] == 1 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::AnyVarOrLiteral
            };
            rec.record("src_sel", args[2], sel_exp);
        }
        222 if args.len() == 4 => {
            rec.record("val", args[0], ExpectedOperandDomain::AnyVarOrLiteral);
            rec.record("slot", args[1], ExpectedOperandDomain::SaveSlotOrPath);
            let sel_exp = if args[3] == 1 {
                ExpectedOperandDomain::NumericRead
            } else {
                ExpectedOperandDomain::StringOrNumOrDbDst
            };
            rec.record("dst_sel", args[2], sel_exp);
        }
        250 if matches!(args.len(), 4 | 5) => {
            let flags = args[3] as u32;
            let mode = flags & 0xF000;
            let src_mode = flags & 0x0F;
            for (i, slot) in ["type_sel", "row_sel", "field_sel"].into_iter().enumerate() {
                if (flags & (0x10000 << i)) == 0 {
                    rec.record(slot, args[i], ExpectedOperandDomain::NumericRead);
                }
            }
            if let Some(&slot4) = args.get(4) {
                if mode == 0x1000 {
                    let exp = if src_mode == 1 {
                        ExpectedOperandDomain::NumericRead
                    } else {
                        ExpectedOperandDomain::StringOrNumOrDbDst
                    };
                    rec.record("read_dst", slot4, exp);
                } else if mode == 0x0000 && src_mode != 2 {
                    let exp = if src_mode == 1 {
                        ExpectedOperandDomain::NumericRead
                    } else {
                        ExpectedOperandDomain::AnyVarOrLiteral
                    };
                    rec.record("write_src", slot4, exp);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn audit_command_operand_domains(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let op = cmd.opcode;
    let args = &cmd.args;
    let mut rec = OperandRecorder {
        audit: &mut report.operand_domain_audit,
        loc: CmdAuditLoc {
            game_label,
            loc_prefix,
            ci,
        },
        op,
        game_ctx,
    };

    match op {
        111 | 112 => audit_operands_cond_111_112(&mut rec, op, args),
        121..=124 => audit_operands_vars_121_124(&mut rec, op, args),
        210 | 300 => audit_operands_call_210_300(&mut rec, op, args),
        220..=222 | 250 => audit_operands_save_and_db_220_250(&mut rec, op, args),
        _ => {}
    }
}
