use wolf_data::RawCommand;

use super::report::AuditReport;
use super::var_refs::CmdAuditLoc;

struct Op102MarkerScan {
    has_421: bool,
    closed: bool,
    case_args: Vec<Option<i32>>,
}

fn scan_op102_markers(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmds: &[RawCommand],
    base_indent: u8,
) -> Op102MarkerScan {
    let mut scan = Op102MarkerScan {
        has_421: false,
        closed: false,
        case_args: Vec::new(),
    };
    let mut same_indent_depth = 0usize;
    for (offset, next) in cmds[loc.ci + 1..].iter().enumerate() {
        let next_ci = loc.ci + 1 + offset;
        if next.indent < base_indent {
            break;
        }
        if next.indent > base_indent {
            continue;
        }
        match next.opcode {
            102 | 111 | 112 => same_indent_depth += 1,
            499 => {
                if same_indent_depth > 0 {
                    same_indent_depth -= 1;
                } else {
                    scan.closed = true;
                    break;
                }
            }
            401 if same_indent_depth == 0 => scan.case_args.push(next.args.first().copied()),
            402 if same_indent_depth == 0 => {
                let code = next.args.first().copied();
                if !matches!(code, Some(100..=102)) {
                    report
                        .param_domain_audit
                        .silent_fallbacks
                        .entry(format!("op102:unknown_402_code={code:?}"))
                        .or_default()
                        .record(loc.game_label, || {
                            format!("{}[{next_ci}] 402 args={:?}", loc.loc_prefix, next.args)
                        });
                }
            }
            421 if same_indent_depth == 0 => {
                scan.has_421 = true;
                if next.args.first().copied() != Some(0) {
                    report
                        .param_domain_audit
                        .silent_fallbacks
                        .entry("op102:421_nonzero_arg".to_owned())
                        .or_default()
                        .record(loc.game_label, || {
                            format!("{}[{next_ci}] 421 args={:?}", loc.loc_prefix, next.args)
                        });
                }
            }
            _ => {}
        }
    }
    scan
}

fn classify_op102_cancel_bucket(
    report: &mut AuditReport,
    game_label: &str,
    cancel_nibble: usize,
    eff_count: usize,
    has_421: bool,
    sample_hdr: impl Fn() -> String,
) -> &'static str {
    match cancel_nibble {
        0 if has_421 => "cancel=0:branch_421",
        0 => {
            report
                .param_domain_audit
                .silent_fallbacks
                .entry("op102:cancel0_without_421".to_owned())
                .or_default()
                .record(game_label, sample_hdr);
            "cancel=0:no_421"
        }
        1 => {
            if has_421 {
                report
                    .param_domain_audit
                    .silent_fallbacks
                    .entry("op102:disallow_with_orphan_421".to_owned())
                    .or_default()
                    .record(game_label, sample_hdr);
            }
            "cancel=1:disallow"
        }
        n if n <= eff_count + 1 => {
            if has_421 {
                report
                    .param_domain_audit
                    .silent_fallbacks
                    .entry("op102:select_option_with_orphan_421".to_owned())
                    .or_default()
                    .record(game_label, sample_hdr);
            }
            if n == eff_count + 1 {
                "cancel=cnt+1:select_last_option"
            } else {
                "cancel=2..=cnt:select_option"
            }
        }
        _ => {
            report
                .param_domain_audit
                .silent_fallbacks
                .entry("op102:cancel_nibble_gt_count_plus_1".to_owned())
                .or_default()
                .record(game_label, sample_hdr);
            "cancel>cnt+1:out_of_range"
        }
    }
}

pub(super) fn audit_op102_block(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmds: &[RawCommand],
) {
    let cmd = &cmds[loc.ci];
    if cmd.opcode != 102 {
        return;
    }
    let flags = cmd.args.first().copied().unwrap_or(0) as u32;
    let count_nibble = (flags & 0x0F) as usize;
    let cancel_nibble = ((flags >> 4) & 0x0F) as usize;
    let hi_nibble = (flags >> 8) & 0x0F;
    let eff_count = if count_nibble > 0 && count_nibble <= cmd.strings.len() {
        count_nibble
    } else {
        cmd.strings.len()
    };
    let sample_hdr = || {
        format!(
            "{}[{}] flags=0x{flags:x}(cnt={count_nibble},cancel={cancel_nibble},hi=0x{hi_nibble:x}) strs={}",
            loc.loc_prefix,
            loc.ci,
            cmd.strings.len()
        )
    };
    if count_nibble > 0 && count_nibble != cmd.strings.len() {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry("op102:count_nibble_strings_mismatch".to_owned())
            .or_default()
            .record(loc.game_label, sample_hdr);
    }
    if count_nibble == 0 || cmd.strings.iter().all(|s| s.text.is_empty()) {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry("op102:all_empty_options".to_owned())
            .or_default()
            .record(loc.game_label, sample_hdr);
    }
    if (flags & !0x0FFF) != 0 || (hi_nibble & 0x08) != 0 {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry("op102:unhandled_high_flags".to_owned())
            .or_default()
            .record(loc.game_label, sample_hdr);
    }

    let scan = scan_op102_markers(report, loc, cmds, cmd.indent);
    if !scan.closed {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry("op102:unclosed_block".to_owned())
            .or_default()
            .record(loc.game_label, sample_hdr);
    }
    let cancel_bucket = classify_op102_cancel_bucket(
        report,
        loc.game_label,
        cancel_nibble,
        eff_count,
        scan.has_421,
        sample_hdr,
    );
    report
        .param_domain_audit
        .choice_102_cancel_modes
        .entry(cancel_bucket.to_owned())
        .or_default()
        .record(loc.game_label, sample_hdr);

    let max_expected_401 = (eff_count as i32) + 1;
    if scan
        .case_args
        .iter()
        .any(|arg| !arg.is_some_and(|v| (2..=max_expected_401).contains(&v)))
    {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry("op102:nonstandard_401_arg".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} eff_count={eff_count} 401_args={:?}",
                    loc.loc_prefix, loc.ci, scan.case_args
                )
            });
    }
}
