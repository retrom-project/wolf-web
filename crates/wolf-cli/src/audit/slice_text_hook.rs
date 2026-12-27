//! Permanent static audit for `op=122` string-slice (`0x200`/`0x300`/`0x400`/`0x40100`/`0x40300`)
//! source forms (literal, direct var, DB cell, indirect mode-2) and downstream sliced-variable
//! propagation (append, copy, indirect dst, CE string args, `op=150` text pictures, `op=101`/`102`).

use std::collections::BTreeSet;

use wolf_core::arithmetic::DatabaseAddress;
use wolf_data::RawCommand;

use super::report::AuditReport;
use super::var_refs::CmdAuditLoc;

/// Per-command-list intraprocedural tracker for `op=122` slice outputs (`#144` / `#145`).
#[derive(Default)]
pub(super) struct SliceDataflowState {
    sliced_dst_vars: BTreeSet<i32>,
}

impl SliceDataflowState {
    pub(super) fn observe(
        &mut self,
        report: &mut AuditReport,
        loc: CmdAuditLoc<'_>,
        cmd: &RawCommand,
    ) {
        match cmd.opcode {
            122 => self.observe_op122(report, loc, cmd),
            101 | 102 => self.observe_msg_or_choice(report, loc, cmd),
            150 => self.observe_pic150(report, loc, cmd),
            210 | 300 => self.observe_ce_call(report, loc, cmd),
            212 => self.sliced_dst_vars.clear(),
            250 => {
                let f = cmd.args.get(3).copied().unwrap_or(0) as u32;
                if (f & 0x1000) != 0
                    && (f & 0x0F) != 1
                    && let Some(&dst) = cmd.args.get(4)
                {
                    self.sliced_dst_vars.remove(&dst);
                }
            }
            _ => {}
        }
    }

    fn observe_op122(&mut self, report: &mut AuditReport, loc: CmdAuditLoc<'_>, cmd: &RawCommand) {
        let (Some(&dst), Some(&raw_flags)) = (cmd.args.first(), cmd.args.get(1)) else {
            return;
        };
        let flags = raw_flags as u32;
        let ext = (flags & 0x40000) != 0;
        let subop = flags & 0x0F00;
        let src_mode = flags & 0x0F;
        if src_mode == 3 {
            self.sliced_dst_vars.remove(&dst);
            return;
        }

        // 1) Classify slice source forms (`#145`): 0x200 / 0x300 / 0x400 / 0x40100 / 0x40300.
        let slice_tag = match (ext, subop) {
            (false, 0x200) => Some("0x200"),
            (false, 0x300) => Some("0x300"),
            (false, 0x400) => Some("0x400"),
            (true, 0x100) => Some("0x40100"),
            (true, 0x300) => Some("0x40300"),
            _ => None,
        };
        if let Some(tag) = slice_tag {
            let src_kind = classify_src_kind(src_mode, cmd.args.get(2).copied());
            record_signal(
                report,
                &format!("op122:slice_{tag}_src_{src_kind}"),
                loc,
                || {
                    format!(
                        "{}[{}] flags=0x{flags:x} args={:?}",
                        loc.loc_prefix, loc.ci, cmd.args
                    )
                },
            );
            if (flags & 0x10) != 0 {
                record_signal(report, "op122:slice_indirect_dst", loc, || {
                    format!(
                        "{}[{}] flags=0x{flags:x} args={:?}",
                        loc.loc_prefix, loc.ci, cmd.args
                    )
                });
            }
            if (flags & 0x10) == 0 {
                self.sliced_dst_vars.insert(dst);
            }
            return;
        }

        // 2) Detect downstream consumers of sliced vars (`#144`): copy / append / indirect dst.
        let uses_sliced = self.op122_uses_sliced_source(cmd, src_mode);
        if uses_sliced && !ext && matches!(subop, 0x000 | 0x100) {
            let op_name = if subop == 0x100 { "append" } else { "copy" };
            let mode_name = match src_mode {
                0 => "literal_expand",
                1 => "var",
                2 => "indirect",
                _ => "other",
            };
            record_signal(
                report,
                &format!("op122:sliced_var_then_{op_name}_{mode_name}"),
                loc,
                || {
                    format!(
                        "{}[{}] flags=0x{flags:x} args={:?}",
                        loc.loc_prefix, loc.ci, cmd.args
                    )
                },
            );
            if (flags & 0x10) != 0 {
                record_signal(report, "op122:sliced_var_then_indirect_dst", loc, || {
                    format!(
                        "{}[{}] flags=0x{flags:x} args={:?}",
                        loc.loc_prefix, loc.ci, cmd.args
                    )
                });
            } else {
                self.sliced_dst_vars.insert(dst);
            }
            return;
        }

        if (flags & 0x10) != 0 {
            self.sliced_dst_vars.clear();
        } else if !ext && subop == 0x000 {
            self.sliced_dst_vars.remove(&dst);
        }
    }

    fn observe_pic150(&self, report: &mut AuditReport, loc: CmdAuditLoc<'_>, cmd: &RawCommand) {
        if self.sliced_dst_vars.is_empty() {
            return;
        }
        let flags = cmd.args.first().copied().unwrap_or(0) as u32;
        let op = flags & 0x0F;
        let variant = (flags >> 4) & 0x07;
        if op == 0
            && variant == 2
            && cmd
                .strings
                .first()
                .is_some_and(|s| self.text_refs_sliced_var(&s.text))
        {
            record_signal(report, "op122:sliced_var_then_pic150_text", loc, || {
                format!(
                    "{}[{}] text={:?}",
                    loc.loc_prefix,
                    loc.ci,
                    cmd.strings.first().map_or("", |s| s.text.as_str())
                )
            });
        }
    }

    fn observe_msg_or_choice(
        &self,
        report: &mut AuditReport,
        loc: CmdAuditLoc<'_>,
        cmd: &RawCommand,
    ) {
        if self.sliced_dst_vars.is_empty() {
            return;
        }
        if cmd
            .strings
            .iter()
            .any(|s| self.text_refs_sliced_var(&s.text))
        {
            record_signal(report, "op122:sliced_var_then_msg_or_choice", loc, || {
                format!("{}[{}] op={}", loc.loc_prefix, loc.ci, cmd.opcode)
            });
        }
    }

    fn observe_ce_call(
        &mut self,
        report: &mut AuditReport,
        loc: CmdAuditLoc<'_>,
        cmd: &RawCommand,
    ) {
        if !self.sliced_dst_vars.is_empty() {
            let arg_hit = cmd
                .args
                .iter()
                .skip(2)
                .any(|a| self.sliced_dst_vars.contains(a));
            let lit_hit = cmd
                .strings
                .iter()
                .skip(1)
                .any(|s| self.text_refs_sliced_var(&s.text));
            if arg_hit || lit_hit {
                record_signal(report, "op122:sliced_var_then_ce_arg", loc, || {
                    format!(
                        "{}[{}] op={} args={:?}",
                        loc.loc_prefix, loc.ci, cmd.opcode, cmd.args
                    )
                });
            }
        }
        let f = cmd.args.get(1).copied().unwrap_or(0) as u32;
        if (f & 0x0100_0000) != 0
            && let Some(&dst) = cmd.args.last()
        {
            self.sliced_dst_vars.remove(&dst);
        }
    }

    fn op122_uses_sliced_source(&self, cmd: &RawCommand, src_mode: u32) -> bool {
        if self.sliced_dst_vars.is_empty() {
            return false;
        }
        match src_mode {
            0 => cmd
                .strings
                .first()
                .is_some_and(|s| self.text_refs_sliced_var(&s.text)),
            1 => cmd
                .args
                .get(2)
                .is_some_and(|a| self.sliced_dst_vars.contains(a)),
            2 => true,
            _ => false,
        }
    }

    fn text_refs_sliced_var(&self, text: &str) -> bool {
        if !text.contains('\\') {
            return false;
        }
        let lower = text.to_ascii_lowercase();
        self.sliced_dst_vars.iter().any(|&addr| {
            if (3_000_000..=3_099_999).contains(&addr) {
                lower.contains(&format!("\\s[{}]", addr - 3_000_000))
            } else if (1_600_000..=1_600_099).contains(&addr) {
                lower.contains(&format!("\\cself[{}]", addr - 1_600_000))
            } else if (9_900_000..=9_999_999).contains(&addr) {
                lower.contains(&format!("\\syss[{}]", addr - 9_900_000))
            } else {
                false
            }
        })
    }
}

fn classify_src_kind(src_mode: u32, raw_src_arg: Option<i32>) -> &'static str {
    match src_mode {
        0 => "literal",
        1 => {
            if raw_src_arg.and_then(DatabaseAddress::decode).is_some() {
                "db"
            } else {
                "var"
            }
        }
        2 => "indirect",
        _ => "other",
    }
}

fn record_signal(
    report: &mut AuditReport,
    key: &str,
    loc: CmdAuditLoc<'_>,
    sample_fn: impl FnOnce() -> String,
) {
    report
        .wolf3x_compat_audit
        .signals
        .entry(key.to_owned())
        .or_default()
        .record(loc.game_label, sample_fn);
}
