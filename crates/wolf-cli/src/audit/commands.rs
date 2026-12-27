use std::collections::{BTreeMap, BTreeSet};

use wolf_core::world::wolf_screen_size_class;
use wolf_data::{GameConfig, RawCommand, RouteCommand};

use super::domains::audit_command_domains_and_layers;
use super::fonts_assets::AssetAuditContext;
use super::media::audit_command_media_codecs;
use super::operands::audit_command_operand_domains;
use super::report::AuditReport;
use super::rich_text::{audit_command_rich_text, scan_text_control_codes};
use super::save_targets::audit_command_save_targets;
use super::slice_text_hook::SliceDataflowState;
use super::tables::is_wolf_core_handled_route_opcode;
use super::var_refs::{CmdAuditLoc, audit_command_var_refs, record_var_ref};

pub(super) fn audit_route(
    report: &mut AuditReport,
    game_label: &str,
    loc: &str,
    src: &str,
    rc: &RouteCommand,
) {
    report.routes_scanned += 1;
    let key = format!("argc={},src={src}", rc.args.len());
    report
        .route_opcodes
        .entry(rc.opcode)
        .or_default()
        .entry(key)
        .or_default()
        .record(game_label, || {
            format!("{loc} rc={} args={:?}", rc.opcode, rc.args)
        });

    // Route 28 (VarSet) / 27 (SelfSwitch?) / 42/43/etc. can reference system vars
    for (ai, &v) in rc.args.iter().enumerate() {
        let is_write = rc.opcode == 28 && ai == 0;
        record_var_ref(report, game_label, v, is_write, || {
            format!("{loc}:rc{}[a{ai}]={v}", rc.opcode)
        });
    }

    // Wave 13 Surface 1: verify route sub-opcode coverage against `wolf-core::scene`
    if !is_wolf_core_handled_route_opcode(rc.opcode) {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry(format!("route:unhandled_op={}", rc.opcode))
            .or_default()
            .record(game_label, || {
                format!("{loc} src={src} rc={} args={:?}", rc.opcode, rc.args)
            });
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct GameAuditContext {
    /// `true` when `Game.dat` `native_version_word().unwrap_or(0) < 230` (pre-2.30: String pictures suppress rotation).
    pub(super) is_pre230: bool,
    /// `true` when native `base_draw_scale >= 2` (`viewport == [320, 240]` OR `cfg[32] >= 2` OR `cfg[21] >= 2`,
    /// matching `wolf-core`'s `resolve_base_screen_scale` & `resolve_rich_text_cursor_scale`).
    pub(super) has_scaled_cursor: bool,
    /// Resolved native draw scale (`1..=3`: `2` for `320x240`, else `cfg[32]` / `cfg[21]`, default `1`).
    pub(super) base_draw_scale: u8,
    /// `Game.dat` `configuration[14]` (font render mode: `0`=AA, `1`=pixel/no-AA, `2`=2x supersampled).
    pub(super) cfg14: u8,
    /// `Game.dat` configured actor sheet directions (`4` or `8`).
    pub(super) actor_directions: u8,
    /// `Game.dat` configured actor sheet animation patterns (`3`..=`5`).
    pub(super) actor_patterns: u8,
    /// `true` when `wolf_screen_size_class(viewport) < 0` (non-standard resolution like `1024x576` / `1280x720`).
    pub(super) is_nonstandard_screen_class: bool,
    /// `true` when scanning commands inside a `MapEventPage` (`ctx.common_event == None`),
    /// `false` inside a `CommonEvent`.
    pub(super) in_map_event: bool,
    /// Enclosing trigger kind (`"ce_call"`, `"ce_auto"`, `"ce_parallel_if"`, `"ce_parallel_always"`,
    /// `"map_decide"`, `"map_auto"`, `"map_parallel"`, `"map_player_touch"`, `"map_event_touch"`).
    pub(super) trigger_kind: &'static str,
}

impl GameAuditContext {
    pub(super) fn from_game(game: &GameConfig) -> Self {
        let is_320x240 = game.logical_resolution() == Some((320, 240));
        let base_screen_scale = game
            .configuration
            .get(32)
            .copied()
            .filter(|&s| (1..=3).contains(&s))
            .or_else(|| {
                game.configuration
                    .get(21)
                    .copied()
                    .filter(|&s| (1..=3).contains(&s))
            })
            .unwrap_or(1);
        let base_draw_scale = if is_320x240 && base_screen_scale < 2 {
            2
        } else {
            base_screen_scale
        };
        let is_nonstandard_screen_class = game
            .logical_resolution()
            .is_some_and(|(w, h)| wolf_screen_size_class([w, h]) < 0);
        let actor_directions = match game.configuration.get(1).copied().unwrap_or(4) {
            8 => 8,
            _ => 4,
        };
        let actor_patterns = game
            .configuration
            .get(7)
            .copied()
            .filter(|&p| (1..=16).contains(&p))
            .unwrap_or(3);
        Self {
            is_pre230: game.native_version_word().unwrap_or(0) < 230,
            has_scaled_cursor: is_320x240 || base_screen_scale >= 2,
            base_draw_scale,
            cfg14: game.configuration.get(14).copied().unwrap_or(0),
            actor_directions,
            actor_patterns,
            is_nonstandard_screen_class,
            in_map_event: false,
            trigger_kind: "",
        }
    }

    pub(super) fn effective_trigger(self) -> &'static str {
        if !self.trigger_kind.is_empty() {
            self.trigger_kind
        } else if self.in_map_event {
            "map_unknown"
        } else {
            "ce_unknown"
        }
    }

    pub(super) fn effective_scale(self) -> u8 {
        if self.base_draw_scale > 0 {
            self.base_draw_scale
        } else if self.has_scaled_cursor {
            2
        } else {
            1
        }
    }
}

fn audit_command_sequence_state(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    cmds: &[RawCommand],
    ci: usize,
    transition_frozen_active: &mut bool,
    open_non_loop_blocks: &mut Vec<(u32, u8)>,
) {
    let cmd = &cmds[ci];
    if cmd.opcode == 101 && cmds.get(ci + 1).is_some_and(|next| next.opcode == 102) {
        report
            .param_domain_audit
            .attached_choice_101_102
            .record(game_label, || {
                format!("{loc_prefix}[{ci}..={}] 101->102", ci + 1)
            });
    }
    if open_non_loop_blocks.iter().any(|&(op, _)| op == 102)
        && !matches!(cmd.opcode, 401 | 402 | 420 | 421 | 499)
        && (cmd.args.contains(&9_000_020)
            || cmd
                .strings
                .iter()
                .any(|s| s.as_str().contains("\\sys[20]") || s.as_str().contains("\\SYS[20]")))
    {
        report
            .param_domain_audit
            .choice_sys20_in_branch
            .record(game_label, || {
                format!("{loc_prefix}[{ci}] op={} args={:?}", cmd.opcode, cmd.args)
            });
    }
    match cmd.opcode {
        102 | 111 | 112 => open_non_loop_blocks.push((cmd.opcode, cmd.indent)),
        499 => {
            if let Some(pos) = open_non_loop_blocks
                .iter()
                .rposition(|&(_, ind)| ind == cmd.indent)
            {
                open_non_loop_blocks.truncate(pos);
            }
        }
        161 => *transition_frozen_active = true,
        162 => *transition_frozen_active = false,
        220 if *transition_frozen_active && cmd.args.first().copied().unwrap_or(0) == 0 => {
            report
                .wolf3x_compat_audit
                .signals
                .entry("op220:save_under_op161_freeze".to_owned())
                .or_default()
                .record(game_label, || {
                    format!("{loc_prefix}[{ci}] op=220 args={:?}", cmd.args)
                });
        }
        _ => {}
    }
}

pub(super) fn audit_command_list(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    cmds: &[RawCommand],
    game_ctx: GameAuditContext,
    mut asset_ctx: Option<&mut AssetAuditContext<'_>>,
) {
    // Track variables written by `op=123` gamepad-any (`(flags & 0x0F00) == 0x0200 && (flags & 0x1000) == 0`)
    // within this command list so subsequent `op=111` literal comparisons against `301..=315` are
    // captured alongside direct `op=123` `0x1200` specific-button queries.
    let mut pad_any_dsts: BTreeSet<i32> = BTreeSet::new();
    // Intraprocedural string-literal propagation for `op=122` -> `op=220/222/122(0x600)` save target classification.
    let mut local_str_literals: BTreeMap<i32, String> = BTreeMap::new();
    // Track picture ID expressions created with `op=150` `map_relative` (`0x0200_0000`) so
    // subsequent absolute `op=150` Move (`op=1`, `flags & 0x10000 == 0`) calls are surfaced.
    let mut map_relative_pics: BTreeSet<i32> = BTreeSet::new();
    // Track `op=161` screen transition freeze active across `op=220` Save (`#78`).
    let mut transition_frozen_active = false;
    // Track open non-loop control blocks (`102`/`111`/`112`) by indent to surface `Sys[20]`
    // reads inside `op=102` choice branch bodies (`#124`).
    let mut open_non_loop_blocks: Vec<(u32, u8)> = Vec::new();
    // Intraprocedural `op=122` slice source & downstream propagation audit (`#144` / `#145`).
    let mut slice_dataflow = SliceDataflowState::default();
    for (ci, cmd) in cmds.iter().enumerate() {
        let loc = CmdAuditLoc {
            game_label,
            loc_prefix,
            ci,
        };
        slice_dataflow.observe(report, loc, cmd);
        audit_command_sequence_state(
            report,
            game_label,
            loc_prefix,
            cmds,
            ci,
            &mut transition_frozen_active,
            &mut open_non_loop_blocks,
        );
        audit_op102_count_nibble_mismatch(report, loc, cmd);
        match cmd.opcode {
            123 => {
                if let (Some(&dst), Some(&raw_flags)) = (cmd.args.first(), cmd.args.get(1)) {
                    let flags = raw_flags as u32;
                    if (flags & 0x0F00) == 0x0200 && (flags & 0x1000) == 0 {
                        pad_any_dsts.insert(dst);
                    } else {
                        pad_any_dsts.remove(&dst);
                    }
                }
            }
            111 if !pad_any_dsts.is_empty() => {
                let count = (cmd.args.first().copied().unwrap_or(0) & 0x0F) as usize;
                for i in 0..count {
                    if let (Some(&lhs), Some(&rhs)) =
                        (cmd.args.get(1 + i * 3), cmd.args.get(1 + i * 3 + 1))
                        && pad_any_dsts.contains(&lhs)
                        && (301..=315).contains(&rhs)
                    {
                        report
                            .param_domain_audit
                            .gamepad_button_checks
                            .entry(format!("111(from_123):pad_{rhs}"))
                            .or_default()
                            .record(game_label, || {
                                format!(
                                    "{loc_prefix}[{ci}] c{i} lhs={lhs} rhs={rhs} args={:?}",
                                    cmd.args
                                )
                            });
                    }
                }
            }
            121 | 124 => {
                if let Some(&dst) = cmd.args.first() {
                    pad_any_dsts.remove(&dst);
                }
            }
            250 => {
                // Native WOLF `250`: `args[3]` is flags, `0x1000` = Read (writes `args[4]` when `src_mode != 1`).
                let f = cmd.args.get(3).copied().unwrap_or(0) as u32;
                if (f & 0x1000) != 0
                    && (f & 0x0F) != 1
                    && let Some(&dst) = cmd.args.get(4)
                {
                    pad_any_dsts.remove(&dst);
                }
            }
            150 => {
                if let (Some(&raw_flags), Some(&pic_id)) = (cmd.args.first(), cmd.args.get(1)) {
                    let flags = raw_flags as u32;
                    match flags & 0x0F {
                        0 => {
                            if (flags & 0x0200_0000) != 0 {
                                map_relative_pics.insert(pic_id);
                            } else {
                                map_relative_pics.remove(&pic_id);
                            }
                        }
                        1 if (flags & 0x10000) == 0 && map_relative_pics.contains(&pic_id) => {
                            report
                                .wolf3x_compat_audit
                                .signals
                                .entry("op150:map_relative_then_absolute_move".to_owned())
                                .or_default()
                                .record(game_label, || {
                                    format!(
                                        "{loc_prefix}[{ci}] pic={pic_id} flags=0x{flags:x} args={:?}",
                                        cmd.args
                                    )
                                });
                        }
                        2 => {
                            map_relative_pics.remove(&pic_id);
                        }
                        _ => {}
                    }
                }
            }
            211 => {
                if matches!(
                    game_ctx.trigger_kind,
                    "ce_parallel_if" | "ce_parallel_always" | "map_parallel"
                ) {
                    let target = cmd.args.first().copied().unwrap_or(0);
                    let kind = if target >= 500_000 { "common" } else { "map" };
                    report
                        .wolf3x_compat_audit
                        .signals
                        .entry("op211:parallel_reserve_event".to_owned())
                        .or_default()
                        .record(game_label, || {
                            format!(
                                "{loc_prefix}[{ci}] trigger={} kind={kind} target={target}",
                                game_ctx.trigger_kind
                            )
                        });
                }
            }
            _ => {}
        }
        audit_command_with_context(
            report,
            game_label,
            loc_prefix,
            ci,
            cmd,
            game_ctx,
            Some(&local_str_literals),
        );
        update_local_str_literals(&mut local_str_literals, cmd);
        if let Some(ctx) = asset_ctx.as_deref_mut() {
            ctx.audit_command_assets(&mut report.asset_audit, loc_prefix, ci, cmd);
        }
    }
}

fn audit_op102_count_nibble_mismatch(
    report: &mut AuditReport,
    loc: CmdAuditLoc<'_>,
    cmd: &RawCommand,
) {
    if cmd.opcode != 102 {
        return;
    }
    let flags = cmd.args.first().copied().unwrap_or(0) as u32;
    let count_nibble = (flags & 0x0F) as usize;
    if count_nibble > 0 && count_nibble != cmd.strings.len() {
        report
            .param_domain_audit
            .silent_fallbacks
            .entry("op102:count_nibble_strings_mismatch".to_owned())
            .or_default()
            .record(loc.game_label, || {
                format!(
                    "{}[{}] flags=0x{flags:x} count_nibble={count_nibble} strings={}",
                    loc.loc_prefix,
                    loc.ci,
                    cmd.strings.len()
                )
            });
    }
}

fn update_local_str_literals(literals: &mut BTreeMap<i32, String>, cmd: &RawCommand) {
    match cmd.opcode {
        122 => {
            if let (Some(&dst), Some(&raw_flags)) = (cmd.args.first(), cmd.args.get(1)) {
                let flags = raw_flags as u32;
                let subop = flags & 0x0F00;
                let src_mode = flags & 0x0F;
                if (flags & 0x10) != 0 {
                    literals.clear();
                } else if subop == 0x000 && src_mode == 0 && (flags & 0x40000) == 0 {
                    if let Some(s) = cmd.strings.first() {
                        literals.insert(dst, s.text.clone());
                    }
                } else if subop == 0x100 && src_mode == 0 && (flags & 0x40000) == 0 {
                    if let (Some(existing), Some(s)) = (literals.get_mut(&dst), cmd.strings.first())
                        && existing.len() + s.text.len() <= 256
                    {
                        existing.push_str(&s.text);
                    }
                } else if subop != 0x600 {
                    literals.remove(&dst);
                }
            }
        }
        221 => {
            if let Some(&dst) = cmd.args.first() {
                literals.remove(&dst);
            }
        }
        250 => {
            let f = cmd.args.get(3).copied().unwrap_or(0) as u32;
            if (f & 0x1000) != 0 {
                if (f & 0x0F) == 1 {
                    literals.clear();
                } else if let Some(&dst) = cmd.args.get(4) {
                    literals.remove(&dst);
                }
            }
        }
        210 | 300 => {
            let f = cmd.args.get(1).copied().unwrap_or(0) as u32;
            if (f & 0x0100_0000) != 0
                && let Some(&dst) = cmd.args.last()
            {
                literals.remove(&dst);
            }
        }
        212 => {
            // Label boundary: conservatively invalidate intraprocedural string-literal state.
            literals.clear();
        }
        _ => {}
    }
}

#[cfg(test)]
pub(super) fn audit_command(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
) {
    audit_command_with_context(
        report,
        game_label,
        loc_prefix,
        ci,
        cmd,
        GameAuditContext::default(),
        None,
    );
}

fn audit_command_with_context(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
    local_str_literals: Option<&BTreeMap<i32, String>>,
) {
    report.commands_scanned += 1;
    let op = cmd.opcode;
    let args = &cmd.args;
    let strs = &cmd.strings;

    let submode = classify_submode(cmd);
    report
        .opcode_submodes
        .entry(op)
        .or_default()
        .entry(submode)
        .or_default()
        .record(game_label, || {
            let s_preview: Vec<&str> = strs
                .iter()
                .take(2)
                .map(|s| {
                    let t = s.text.as_str();
                    if t.len() > 24 {
                        &t[..t.floor_char_boundary(24)]
                    } else {
                        t
                    }
                })
                .collect();
            format!("{loc_prefix}[{ci}] args={args:?} strs={s_preview:?}")
        });

    // Extra per-clause decomposition for 111 and 112
    if op == 111 && !args.is_empty() {
        let count = (args[0] & 0x0F) as usize;
        for i in 0..count {
            if let Some(&clause_op) = args.get(1 + i * 3 + 2) {
                let cmp = clause_op & 0x0F;
                let hi = clause_op & !0x0F;
                let key = format!("clause:op=0x{:x}(cmp={cmp},hi=0x{hi:x})", clause_op as u32);
                report
                    .opcode_submodes
                    .entry(111)
                    .or_default()
                    .entry(key)
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] c{i} args={args:?}")
                    });
            }
        }
    } else if op == 112 && !args.is_empty() {
        let count = (args[0] & 0x0F) as usize;
        for i in 0..count {
            if let Some(&packed_raw) = args.get(1 + i) {
                let packed = packed_raw as u32;
                let cmp = packed >> 28;
                let rhs_mode = (packed >> 24) & 0x0F;
                let lhs_addr = (packed & 0x00FF_FFFF) as i32;
                let key = format!("clause:cmp={cmp},rhs_mode={rhs_mode}");
                report
                    .opcode_submodes
                    .entry(112)
                    .or_default()
                    .entry(key)
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}] c{i} packed=0x{packed:08x}")
                    });
                record_var_ref(report, game_label, lhs_addr, false, || {
                    format!("{loc_prefix}[{ci}]:112.lhs={lhs_addr}")
                });
                if rhs_mode == 1
                    && let Some(&rhs_addr) = args.get(1 + count + i)
                {
                    record_var_ref(report, game_label, rhs_addr, false, || {
                        format!("{loc_prefix}[{ci}]:112.rhs={rhs_addr}")
                    });
                }
            }
        }
    }

    // Route commands inside op=201
    if let Some(mv) = &cmd.movement {
        let loc = format!("{loc_prefix}[{ci}]");
        for rc in &mv.routes {
            audit_route(report, game_label, &loc, "201", rc);
        }
    }

    // Inline control codes in text-bearing commands
    if matches!(op, 101 | 102 | 122 | 150) {
        for s in strs {
            scan_text_control_codes(report, game_label, loc_prefix, ci, op, &s.text, game_ctx);
        }
        // Wave 13 Surface 3: exact rich-text & escape coverage on display text only (excluding file paths)
        audit_command_rich_text(report, game_label, loc_prefix, ci, cmd, game_ctx);
    }

    // Variable read/write dataflow extraction
    let loc = CmdAuditLoc {
        game_label,
        loc_prefix,
        ci,
    };
    audit_command_var_refs(report, loc, cmd);

    // Permanent Audit Rule 4 & 6 + Wave 13 Surfaces 1, 2, 4 + Audio/Video codec coverage
    audit_command_domains_and_layers(report, game_label, loc_prefix, ci, cmd, game_ctx);
    audit_command_operand_domains(report, game_label, loc_prefix, ci, cmd, game_ctx);
    audit_command_save_targets(
        report,
        game_label,
        loc_prefix,
        ci,
        cmd,
        game_ctx,
        local_str_literals,
    );
    audit_command_media_codecs(report, game_label, loc_prefix, ci, cmd);
}

fn target_kind_label(id: i32) -> &'static str {
    match id {
        -2 => "player(-2)",
        -1 => "this(-1)",
        -7..=-3 => "follower",
        v if v >= 1_000_000 => "var_ref",
        v if v >= 0 => "event",
        _ => "other_neg",
    }
}

fn classify_submode_low(cmd: &RawCommand) -> String {
    let op = cmd.opcode;
    let args = &cmd.args;
    let argc = args.len();
    let strc = cmd.strings.len();
    let a0 = args.first().copied();
    let a1 = args.get(1).copied();

    match op {
        0 | 99 | 103 => format!("argc={argc}"),
        101 => format!("argc={argc},strs={strc}"),
        102 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(cnt={},cancel=0x{:x},hi=0x{:x}),argc={argc}",
                f & 0x0F,
                (f >> 4) & 0x0F,
                f >> 8
            )
        }
        111 | 112 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "hdr=0x{f:x}(cnt={},else={},hi=0x{:x})",
                f & 0x0F,
                (f >> 4) & 1,
                f >> 5
            )
        }
        121 => {
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!(
                "op=0x{f:04x}(lo=0x{:02x},hi=0x{:x}),argc={argc}",
                f & 0xFF,
                f >> 8
            )
        }
        122 => {
            let f = a1.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        123 => {
            let f = a1.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc}")
        }
        124 => {
            let f = a1.unwrap_or(0) as u32;
            let cat = (f >> 12) & 0x0F;
            let sub = f & 0x0FFF;
            let sel = args.get(3).copied().map(|s| {
                if cat == 1 || cat == 4 || cat == 8 {
                    format!("{s}")
                } else if s >= 1_000_000 {
                    "var".to_owned()
                } else {
                    "val".to_owned()
                }
            });
            format!("cat=0x{cat:x},sub=0x{sub:03x},sel={sel:?},argc={argc}")
        }
        125 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc}")
        }
        126 => {
            let f = a0.unwrap_or(0) as u32;
            format!("mask=0x{f:x},argc={argc}")
        }
        130 => {
            let t = a0.unwrap_or(0);
            let tk = match t {
                -1 => "player(-1)",
                -2 => "this(-2)",
                v if v >= 1_000_000 => "var_ref",
                v if v >= 0 => "event",
                _ => "other_neg",
            };
            let f = args.get(4).copied();
            format!("target={tk},a4={f:?},argc={argc}")
        }
        140 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:08x}(b0=0x{:02x},b1=0x{:02x},hi=0x{:x}),argc={argc},strs={strc}",
                f & 0xFF,
                (f >> 8) & 0xFF,
                f >> 16
            )
        }
        150 => {
            let f = a0.unwrap_or(0) as u32;
            let mode = f & 0x0F;
            let b0 = f & 0xFF;
            let b1 = (f >> 8) & 0xFF;
            let b2 = (f >> 16) & 0xFF;
            let b3 = (f >> 24) & 0xFF;
            let extra = args.get(12).copied().map(|v| format!("0x{:x}", v as u32));
            format!(
                "mode={mode},b0=0x{b0:02x},b1=0x{b1:02x},b2=0x{b2:02x},b3=0x{b3:02x},a12={extra:?},argc={argc},strs={strc}"
            )
        }
        151 | 160 | 161 | 162 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        170..=178 => format!("a0={a0:?},argc={argc}"),
        179 | 180 => {
            let k = match a0 {
                Some(v) if v >= 1_000_000 => "var",
                Some(_) => "const",
                None => "none",
            };
            let label = if op == 179 { "count" } else { "wait" };
            format!("{label}={k},argc={argc}")
        }
        _ => format!("a0={a0:?},argc={argc},strs={strc}"),
    }
}

fn classify_submode_high(cmd: &RawCommand) -> String {
    let op = cmd.opcode;
    let args = &cmd.args;
    let argc = args.len();
    let strc = cmd.strings.len();
    let a0 = args.first().copied();
    let a1 = args.get(1).copied();

    match op {
        230 | 231 | 401 | 420 | 498 | 499 => format!("argc={argc}"),
        202 | 402 => format!("a0={a0:?},argc={argc}"),
        201 => {
            let tk = target_kind_label(a0.unwrap_or(0));
            let mv_fl = cmd.movement.as_ref().map(|m| m.flags);
            format!("target={tk},mv_flags={mv_fl:?},argc={argc}")
        }
        210 => {
            let t = a0.unwrap_or(0);
            let tk = if t >= 1_000_000 {
                "var_ref"
            } else if t >= 500_000 {
                "common"
            } else if t < 0 {
                "neg"
            } else {
                "map_ev"
            };
            let f = a1.unwrap_or(0) as u32;
            format!(
                "target={tk},flags=0x{f:x}(ints={},strs={},ret={}),argc={argc},strs={strc}",
                f & 0x0F,
                (f >> 4) & 0x0F,
                (f >> 24) & 1
            )
        }
        211 => {
            let t = a0.unwrap_or(0);
            let tk = if t >= 1_000_000 { "var_ref" } else { "common" };
            let f = a1.unwrap_or(0) as u32;
            format!("target={tk},flags=0x{f:x},argc={argc}")
        }
        212..=214 => format!("argc={argc},strs={strc}"),
        220 | 240..=249 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        221 | 222 => {
            let f = args.get(3).copied().unwrap_or(0) as u32;
            let slot_kind = match a1.unwrap_or(0) {
                v if (3_000_000..=3_099_999).contains(&v) => "str_var",
                v if v >= 1_000_000 => "num_var",
                _ => "slot_lit",
            };
            format!("flags=0x{f:x},slot={slot_kind},argc={argc}")
        }
        250 => {
            // Native WOLF `250`: `args = [type_sel, row_sel, field_sel, flags, dst_or_src]` (`world.rs:1971`).
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!(
                "flags=0x{f:08x}(bank=0x{:x},mode=0x{:x},op={},src={},names=0x{:x}),argc={argc},strs={strc}",
                f & 0x0F00,
                f & 0xF000,
                (f >> 4) & 0x0F,
                f & 0x0F,
                (f >> 16) & 0x07
            )
        }
        251 => {
            // Native WOLF `251`: `args = [type_sel, start_row, reserved, flags, (row_limit)]` (`world.rs:2405`).
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(bank=0x{:x},export={},by_name={}),argc={argc},strs={strc}",
                f & 0x0F00,
                (f & 0x1000) != 0,
                (f & 0x10000) != 0
            )
        }
        252 => {
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(bank=0x{:x},mode={}),argc={argc},strs={strc}",
                (f >> 8) & 0x0F,
                (f >> 12) & 0x0F
            )
        }
        255..=257 => {
            let f = args.get(3).copied().unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc},strs={strc}")
        }
        270 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(mode={},sub=0x{:02x},hi=0x{:x}),argc={argc},strs={strc}",
                f & 0x0F,
                f & 0xF0,
                f >> 8
            )
        }
        280 | 281 => {
            let f = a0.unwrap_or(0) as u32;
            format!("flags=0x{f:x},argc={argc}")
        }
        290 => {
            let f = a0.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(target={},eff=0x{:x}),argc={argc},strs={strc}",
                f & 0x0F,
                f & !0x0F
            )
        }
        300 => {
            let f = a1.unwrap_or(0) as u32;
            format!(
                "flags=0x{f:x}(ints={},strs={},ret={}),argc={argc},strs={strc}",
                f & 0x0F,
                (f >> 4) & 0x0F,
                (f >> 24) & 1
            )
        }
        _ => format!("a0={a0:?},argc={argc},strs={strc}"),
    }
}

fn classify_submode(cmd: &RawCommand) -> String {
    if cmd.opcode < 200 {
        classify_submode_low(cmd)
    } else {
        classify_submode_high(cmd)
    }
}
