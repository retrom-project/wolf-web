use super::*;

fn wave13_surface1_commands() -> Vec<RawCommand> {
    vec![
        // op=250 READ (mode=0x1000 in args[3]!) from UserDB (0x200) into Sys[7] (write!), reading Sys[8] as row_sel
        cmd(250, vec![0, 9_000_008, 1, 0x1200, 9_000_007], vec![], None),
        // op=250 WRITE (mode=0x0000 in args[3]!) to MutableDB (0x000) reading Sys[9] as type_sel and Sys[10] as src
        cmd(250, vec![9_000_009, 0, 0, 0x0000, 9_000_010], vec![], None),
        // op=250 READ indirect (src_mode=1): args[4] is pointer READ, not direct write
        cmd(250, vec![0, 0, 0, 0x1201, 9_000_011], vec![], None),
        // op=251 CSV import with Sys[12] as type_sel (args[0] must be scanned; args[3] flags skipped!)
        cmd(
            251,
            vec![9_000_012, 0, 0, 0x0200, 1],
            vec!["Data/test.csv"],
            None,
        ),
        // Wave 13 + 13B newly handled opcodes/submodes (must NOT appear in silent_fallbacks or violations):
        cmd(252, vec![0, 0, 0, 0, 1], vec![], None),
        cmd(255, vec![100, 0, 0, 0x300, 1_600_010], vec![], None),
        cmd(112, vec![1, 0x602d_c6c0], vec!["^abc$"], None),
        cmd(122, vec![3_000_000, 0x40400], vec!["^a$", "b"], None),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<GET_MAPEV_FILENAME>>1"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x0500, 0, 1],
            vec!["<<GET_MAPEVENT_NAME_FROM_ID>>1"],
            None,
        ),
        cmd(210, vec![500_700, 0x1011, 0], vec!["(", "literal_ep"], None),
        cmd(140, vec![0x3201], vec![], None),
        cmd(124, vec![2_000_000, 0x1000, -2, 29], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 25], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, 15], vec![], None),
        cmd(290, vec![0x41, 10, -2, 0, -255, 0, 0], vec![], None),
        cmd(
            121,
            vec![1_600_013, 1_600_011, 1_600_012, 0xf900],
            vec![],
            None,
        ),
        cmd(121, vec![1_600_034, 1_600_033, 0, 0x0c00], vec![], None),
        // Surface 1 genuine silent fallbacks:
        // - unsupported top-level op=999 & optional ext op=1000
        cmd(999, vec![0, 1], vec![], None),
        cmd(1000, vec![], vec![], None),
        // - op=111 short clauses (Compat warning, NOT hard violation)
        cmd(111, vec![2, 1_600_034, 1, 2], vec![], None),
        // - op=112 cmp=7 (beyond Wave 13 regex cmp=6)
        cmd(112, vec![1, 0x702d_c6c0], vec!["abc"], None),
        // - op=122 unhandled 0x40800 & 0x500 unknown <<GET_FUTURE>> & unknown encoding 9
        cmd(122, vec![3_000_000, 0x40800], vec!["x"], None),
        cmd(
            122,
            vec![3_000_000, 0x0500, 0, 9],
            vec!["<<GET_FUTURE>>1"],
            None,
        ),
        // - op=124 unknown selectors beyond Wave 13B (0x1000 sel=99, 0x3000 sel=99, 0x4000 sel=99)
        cmd(124, vec![2_000_000, 0x1000, -2, 99], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 99], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, 99], vec![], None),
        // - op=201 with handled route sub-opcodes 0 & 59 (Wave 13), plus unhandled 99
        cmd(
            201,
            vec![-2],
            vec![],
            Some(MoveData {
                unknown: [0; 5],
                flags: 0,
                routes: vec![
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 0,
                        args: vec![],
                    },
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 59,
                        args: vec![1],
                    },
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 99,
                        args: vec![],
                    },
                ],
            }),
        ),
        // - op=280 unknown mode 4
        cmd(280, vec![0x411, 10], vec![], None),
        // - op=290 Target=1 unhandled 0x201 & Target=3 unhandled mode 12
        cmd(290, vec![0x201, 10, -2, 0, 0, 0, 0], vec![], None),
        cmd(290, vec![(12 << 4) | 3, 10, 0, 0, 0, 0, 0], vec![], None),
    ]
}

#[test]
fn wave13_op250_bugfix_and_surface1_silent_fallbacks() {
    let mut r = AuditReport::default();
    let valid_and_fallback_cmds = wave13_surface1_commands();
    audit_command_list(
        &mut r,
        "Wave13S1.zip",
        "CE#10",
        &valid_and_fallback_cmds,
        GameAuditContext::default(),
        None,
    );
    r.finalize_derived_audits();

    // op=250 & op=251 var-ref accuracy:
    assert!(
        r.sys_vars_write.contains_key(&7),
        "250 READ must write args[4]"
    );
    assert!(r.sys_vars_read.contains_key(&8), "250 must read row_sel");
    assert!(
        r.sys_vars_read.contains_key(&9),
        "250 must read type_sel (args[0])"
    );
    assert!(
        r.sys_vars_read.contains_key(&10),
        "250 WRITE must read args[4]"
    );
    assert!(
        !r.sys_vars_write.contains_key(&10),
        "250 WRITE must NOT write args[4]"
    );
    assert!(
        r.sys_vars_read.contains_key(&11),
        "250 indirect READ must read ptr args[4]"
    );
    assert!(!r.sys_vars_write.contains_key(&11));
    assert!(
        r.sys_vars_read.contains_key(&12),
        "251 must read type_sel args[0]"
    );
    assert!(
        r.opcode_submodes[&250]
            .keys()
            .any(|k| k.contains("bank=0x200,mode=0x1000")),
        "250 submode must decode args[3]"
    );
    assert!(
        r.passed_invariants(),
        "silent fallbacks must not fail invariants: {:?}",
        r.param_domain_audit.violations
    );

    let sf = &r.param_domain_audit.silent_fallbacks;
    // Wave 13 + 13B newly handled items must NOT be flagged:
    for absent in [
        "vm:unsupported_op=252",
        "vm:unsupported_op=255",
        "112:cmp=6",
        "122:high_flag_0x40400",
        "122:0x500_unsupported_query=<<GET_MAPEVENT_NAME_FROM_ID>>",
        "124:0x1000_unknown_sel=29",
        "124:0x3000_unknown_sel=25",
        "124:0x4000_unknown_sel=15",
        "route:unhandled_op=59",
        "290[chara]:unhandled_flags=0x41",
        "route:unhandled_op=0",
    ] {
        assert!(!sf.contains_key(absent), "unexpected fallback {absent}");
    }
    // Remaining genuine silent fallbacks MUST be captured:
    for expected in [
        "vm:unsupported_op=999",
        "vm:optional_ext_op=1000",
        "111:short_clauses_compat(1_of_2)",
        "112:cmp=7",
        "122:high_flag_0x40800",
        "122:0x500_unsupported_query=<<GET_FUTURE>>",
        "122:0x500_unknown_encoding=9",
        "124:0x1000_unknown_sel=99",
        "124:0x3000_unknown_sel=99",
        "124:0x4000_unknown_sel=99",
        "route:unhandled_op=99",
        "280:unknown_mode=4",
        "290[chara]:unhandled_flags=0x201",
        "290[mask]:unhandled_mode=12",
    ] {
        assert_eq!(sf[expected].hits, 1, "expected fallback {expected}");
    }

    // Hard violations: 250 System DB write, 122 0x40200 unknown <<GET_FUTURE>>, 140 bad kind, 220 bad mode
    let mut bad = AuditReport::default();
    let bad_cmds = [
        cmd(250, vec![0, 0, 0, 0x0100, 5], vec![], None),
        cmd(122, vec![3_000_000, 0x40200], vec!["<<GET_FUTURE>>1"], None),
        cmd(140, vec![0x50, 0, 0], vec![], None),
        cmd(220, vec![2, 1], vec![], None),
    ];
    audit_command_list(
        &mut bad,
        "Wave13Bad.zip",
        "CE#11",
        &bad_cmds,
        GameAuditContext::default(),
        None,
    );
    let params: Vec<&str> = bad
        .param_domain_audit
        .violations
        .iter()
        .map(|v| v.param.as_str())
        .collect();
    assert_eq!(
        params,
        vec![
            "write_system_db",
            "special_query",
            "audio_kind",
            "save_mode"
        ]
    );
    assert!(!bad.passed_invariants());
}

#[test]
fn wave13_surface2_operand_domain_matrix_and_anomalies() {
    let mut r = AuditReport::default();
    let map_ctx = GameAuditContext {
        in_map_event: true,
        trigger_kind: "map_decide",
        ..GameAuditContext::default()
    };
    let cmds = [
        // MapEvent writing to cself_num (1_600_000) -> map_event_cself_write anomaly
        cmd(121, vec![1_600_000, 1, 0, 0x04 | 0x08], vec![], None),
        // MapEvent reading cself_num in 111 -> map_event_cself_read anomaly
        cmd(111, vec![1, 1_600_000, 0, 0x12], vec![], None),
        // Writing to a string var (3_000_000) in numeric 121 dst -> str_in_numeric_dst anomaly
        cmd(121, vec![3_000_000, 1, 0, 0x04 | 0x08], vec![], None),
        // Normal numeric write (2_000_000) -> clean matrix entry, zero anomaly
        cmd(121, vec![2_000_000, 42, 0, 0x04 | 0x08], vec![], None),
    ];
    audit_command_list(&mut r, "Wave13S2.zip", "Map0:Ev#1p0", &cmds, map_ctx, None);

    let oa = &r.operand_domain_audit;
    assert_eq!(oa.matrix["121:dst:map:normal_var"].hits, 1);
    assert_eq!(
        oa.anomalies["121:dst:map:cself_num:map_event_cself_write"].hits,
        1
    );
    assert_eq!(
        oa.anomalies["111:lhs:map:cself_num:map_event_cself_read"].hits,
        1
    );
    assert_eq!(
        oa.anomalies["121:dst:map:str_var:str_in_numeric_dst"].hits,
        1
    );
    assert_eq!(oa.anomalies.len(), 3);
}

#[test]
fn wave13_surface3_rich_text_tokenizer_status_and_db_scanning() {
    let mut r = AuditReport::default();
    let ctx = GameAuditContext {
        base_draw_scale: 2,
        has_scaled_cursor: true,
        cfg14: 2,
        ..GameAuditContext::default()
    };
    let cmds = [
        // Display text: \ELV must parse \E (not \ELV), \img[Picture\ui\hp.png] must NOT scan \u / \h,
        // Wave 13 rendered \iS[5], \cS[2], \cR[3], \sh+, plus \r[漢字,かんじ], \A+, \v[1], \ax[84], <C>,
        // and genuinely unrecognized \ev[1]
        cmd(
            101,
            vec![],
            vec![
                "<C>\\ELV\\img[Picture\\ui\\hp.png]\\iS[5]\\cS[2]\\cR[3]\\sh+\\ev[1]\\r[漢字,かんじ]\\A+\\v[1]\\ax[84]",
            ],
            None,
        ),
        // File paths & partial Windows subdir fragments must NOT pollute RichTextAudit
        cmd(
            150,
            vec![0x0000, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["Picture\\chara\\hero.png"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x0500],
            vec!["Data\\text\\intro.txt"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x0000],
            vec!["Picture\\raw_path.png"],
            None,
        ),
        cmd(
            122,
            vec![3_000_001, 0x0000],
            vec!["\\itemSet\\アイテム"],
            None,
        ),
    ];
    audit_command_list(&mut r, "Wave13S3.zip", "CE#20", &cmds, ctx, None);

    // Database scanning: rich text cell scanned, Windows asset path & subdir fragment cells skipped
    let db = Database {
        version: 0xC3,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![wolf_data::DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000, 2000, 2000],
            rows: vec![wolf_data::DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![
                    ws("Picture\\icon\\sword.png"),
                    ws("\\Chapter00\\"),
                    ws("\\iS[12]\\c[3]\\cself[5]\\slot[2]"),
                ],
            }],
        }],
        terminator: 0xC3,
    };
    audit_database_rich_text(&mut r, "Wave13S3.zip", "UserDB", &db);

    let ra = &r.rich_text_audit;
    assert_eq!(ra.controls_by_status["rendered:<C>"].hits, 1);
    assert_eq!(ra.controls_by_status["rendered:\\E"].hits, 1);
    assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\ELV")));
    assert_eq!(ra.controls_by_status["rendered:\\img[]"].hits, 1);
    assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\ui")));
    assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\hp")));
    assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\chara")));
    assert!(
        !ra.controls_by_status
            .keys()
            .any(|k| k.contains("\\raw_path"))
    );
    assert!(!ra.controls_by_status.keys().any(|k| k.contains("\\item")));
    assert_eq!(ra.controls_by_status["rendered:\\iS[]"].hits, 1);
    assert_eq!(ra.controls_by_status["rendered:\\cS[]"].hits, 1);
    assert_eq!(ra.controls_by_status["rendered:\\cR[]"].hits, 1);
    assert_eq!(ra.controls_by_status["rendered:\\sh+"].hits, 1);
    assert_eq!(ra.controls_by_status["unrecognized_skipped:\\ev[]"].hits, 1);
    assert_eq!(ra.controls_by_status["rendered:\\r[]"].hits, 1);
    assert_eq!(ra.controls_by_status["rendered:\\A+"].hits, 1);
    assert_eq!(ra.controls_by_status["expanded:\\v[]"].hits, 1);
    assert_eq!(ra.scale_cfg14_matrix["scale=2,cfg14=2:\\ax[]"].hits, 1);
    assert_eq!(ra.scale_cfg14_matrix["scale=2,cfg14=2:\\iS[]"].hits, 1);
    assert_eq!(ra.db_controls_by_status["rendered:\\iS[]"].hits, 1);
    assert_eq!(ra.db_controls_by_status["rendered:\\c[]"].hits, 1);
    assert_eq!(ra.db_controls_by_status["expanded:\\cself[]"].hits, 1);
    assert_eq!(
        ra.db_controls_by_status["unrecognized_skipped:\\slot[]"].hits,
        1
    );
    assert!(
        !ra.db_controls_by_status
            .keys()
            .any(|k| k.contains("\\icon"))
    );
    assert!(!ra.db_controls_by_status.keys().any(|k| k.contains("\\C")));
}

#[test]
fn wave13_surface4_save_target_tracing_and_trigger_flags() {
    let mut r = AuditReport::default();
    let ce_call = GameAuditContext {
        trigger_kind: "ce_call",
        ..GameAuditContext::default()
    };
    let cmds_call = [
        // Intraprocedural 122 -> 222 on System.sav (clean system_snapshot_basename, NOT flagged!)
        cmd(122, vec![3_000_005, 0x0000], vec!["Save/System.sav"], None),
        cmd(222, vec![2_000_000, 3_000_005, 2_000_000, 0], vec![], None),
        // 222 on literal slot 100 (Drago Noka class) -> high_slot_non_settings review flag!
        cmd(222, vec![2_000_000, 100, 2_000_000, 0], vec![], None),
        // 220 save on numbered slot 1 in ce_call -> normal entry, no review flag
        cmd(220, vec![0, 1], vec![], None),
        // 122 0x600 write to Save/config.dat -> settings_basename
        cmd(122, vec![3_000_001, 0x0600], vec!["Save/config.dat"], None),
    ];
    audit_command_list(&mut r, "Wave13S4.zip", "CE#30", &cmds_call, ce_call, None);

    // Parallel trigger writing to SaveData01.sav -> auto_parallel_write review flag!
    let ce_par = GameAuditContext {
        trigger_kind: "ce_parallel_always",
        ..GameAuditContext::default()
    };
    let cmds_par = [
        cmd(
            122,
            vec![3_000_006, 0x0000],
            vec!["Save/SaveData01.sav"],
            None,
        ),
        cmd(220, vec![0, 3_000_006], vec![], None),
        cmd(251, vec![0, 0, 0, 0x1200, 5], vec!["Save/export.csv"], None),
    ];
    audit_command_list(&mut r, "Wave13S4.zip", "CE#31", &cmds_par, ce_par, None);

    let sva = &r.save_target_audit;
    assert_eq!(
        sva.entries["222:patch:ce_call:system_snapshot_basename"].hits,
        1
    );
    assert_eq!(
        sva.entries["222:patch:ce_call:high_slot_non_settings"].hits,
        1
    );
    assert_eq!(sva.entries["220:save:ce_call:numbered_slot"].hits, 1);
    assert_eq!(sva.entries["122:write:ce_call:settings_basename"].hits, 1);
    assert_eq!(
        sva.entries["220:save:ce_parallel_always:custom_sav_progress"].hits,
        1
    );
    assert_eq!(
        sva.entries["251:export:ce_parallel_always:non_progress_file"].hits,
        1
    );
    assert_eq!(
        sva.review_flags["222:non_system_snapshot:high_slot_non_settings"].hits,
        1
    );
    assert!(
        !sva.review_flags
            .contains_key("222:non_system_snapshot:system_snapshot_basename")
    );
    assert_eq!(
        sva.review_flags["auto_parallel_write:220:save:ce_parallel_always:custom_sav_progress"]
            .hits,
        1
    );
    assert_eq!(
        sva.review_flags["auto_parallel_write:251:export:ce_parallel_always:non_progress_file"]
            .hits,
        1
    );
    // Verify Wave 13B `.save` progress vs `ver.save` settings parity with `save_store.rs`
    assert_eq!(
        classify_save_store_path("save/quick.save"),
        "custom_sav_progress"
    );
    assert_eq!(
        classify_save_store_path("save/ver.save"),
        "settings_basename"
    );
    let summary = format_audit_report_human(&r);
    assert!(summary.contains("Operand Domain Audit (Wave 13 Surface 2"));
    assert!(summary.contains("Rich-Text & Escape Matrix (Wave 13 Surface 3"));
    assert!(summary.contains("Save Target & Trigger Audit (Wave 13 Surface 4"));
}

#[test]
fn wolf35_permanent_static_audit_rules_cover_issues_16_to_45() {
    let mut r = AuditReport::default();
    let cmds = [
        // #32: op=104 ForceStopChoice, 290[chara] 0x341 attach, 150 80_000% scale
        cmd(104, vec![], vec![], None),
        cmd(290, vec![0x341, 0, -2, 0, 10, 1, 0], vec![], None),
        cmd(
            150,
            vec![
                0x0030_0000,
                1,
                0,
                1,
                1,
                1,
                255,
                0,
                0,
                80_000,
                0,
                0,
                0,
                0,
                0,
                100,
                100,
                100,
                60_000,
            ],
            vec!["Picture/black1x1.png"],
            None,
        ),
        // #34, #40: `<LINE-2>` & composite `<SQUARE>FRAME<GRADX-000-999>`
        cmd(
            150,
            vec![0x30, 2, 0, 100, 0, 1, 255, 0, 0, 100, 0],
            vec!["<LINE-2>"],
            None,
        ),
        cmd(
            150,
            vec![0x30, 3, 0, 200, 100, 1, 255, 0, 0, 100, 0],
            vec!["<SQUARE>FRAME<GRADX-000-999>"],
            None,
        ),
        // #36, #39, #45: op=122 0x40000 strip + 0x40200 WOLF 3.72 queries
        cmd(122, vec![3_000_000, 0x40001, 3_000_001], vec![], None),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<GET_IMAGE_SIZE>>Picture/a.png"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<GET_IMAGE_ARGB_X=1/Y=2>>Picture/a.png"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<LOAD_IMAGE_TO_XY/A=1/R=2/G=3/B=4>>Picture/a.png"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<SAVE_PNG_FROM_XY/A=1/R=2/G=3/B=4>>Save/out.png"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<GET_FILENAME_FROM_PICTURE>>5"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<GET_STRING_WIDTH_COUNT>>abc"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<MAKE_EVENT_X=1/Y=0//COPY=2>>"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<DELETE_EVENT_ID>>0"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<FIND_PATH_DIR4/SX=0/SY=0/EX=3/EY=3>>"],
            None,
        ),
        // #42: op=256, op=257, 124:0x3000 sel=13/22/23/29/30, 124:0x4000 sel=21/22/24/33
        cmd(256, vec![1, 0, 0, 0, 10], vec!["Save/a.csv"], None),
        cmd(257, vec![1, 0, 0, 0x3000, 5], vec![], None),
        cmd(260, vec![], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 13], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 29], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, 21], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, 33], vec![], None),
        // #24, #25, #42: `\m[]`, `\A+`, `\xy[]`, `\xyN[]` rich text & expansion
        cmd(
            101,
            vec![],
            vec!["\\m[20]\\A+\\xy[1:0:0]\\xyN[grid:1:2]"],
            None,
        ),
    ];
    audit_command_list(
        &mut r,
        "Wolf35Suite.zip",
        "CE#1",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    r.finalize_derived_audits();

    assert!(
        r.passed_invariants(),
        "all newly supported WOLF 3.5+ features must pass invariants cleanly: {:?}",
        r.param_domain_audit.violations
    );
    assert!(
        r.param_domain_audit.silent_fallbacks.is_empty(),
        "no newly supported WOLF 3.5+ feature should remain in silent_fallbacks: {:?}",
        r.param_domain_audit
            .silent_fallbacks
            .keys()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        r.rich_text_audit.controls_by_status["rendered:\\m[]"].hits,
        1
    );
    assert_eq!(
        r.rich_text_audit.controls_by_status["rendered:\\A+"].hits,
        1
    );
    assert_eq!(
        r.rich_text_audit.controls_by_status["expanded:\\xy[]"].hits,
        1
    );
    assert_eq!(
        r.rich_text_audit.controls_by_status["expanded:\\xyN[]"].hits,
        1
    );
}

#[test]
fn phase1_check_a_op124_selector_coverage_across_all_categories() {
    let mut r = AuditReport::default();
    let cmds = [
        // Handled boundaries (must NOT be flagged)
        cmd(124, vec![2_000_000, 0x1000, -2, 30], vec![], None),
        cmd(
            124,
            vec![2_000_000, 0x2000 | (10 << 16), 1, 1],
            vec![],
            None,
        ),
        cmd(
            124,
            vec![2_000_000, 0x2000 | (30 << 16), 1, 1],
            vec![],
            None,
        ),
        cmd(
            124,
            vec![2_000_000, 0x2000 | (150 << 16), 1, 1],
            vec![],
            None,
        ),
        cmd(
            124,
            vec![2_000_000, 0x2000 | (162 << 16), 1, 1],
            vec![],
            None,
        ),
        cmd(124, vec![2_000_000, 0x2000, 1, 1, 7], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 5], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 6], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 28], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 35], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, 37], vec![], None),
        // Variable selectors are dynamic (never flagged statically)
        cmd(124, vec![2_000_000, 0x3000, 2_000_010], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, 2_000_010], vec![], None),
        // Unhandled literal selectors
        cmd(124, vec![2_000_000, 0x1000, -2, 31], vec![], None),
        cmd(
            124,
            vec![2_000_000, 0x2000 | (31 << 16), 1, 1],
            vec![],
            None,
        ),
        cmd(
            124,
            vec![2_000_000, 0x2000 | (149 << 16), 1, 1],
            vec![],
            None,
        ),
        cmd(
            124,
            vec![2_000_000, 0x2000 | (163 << 16), 1, 1],
            vec![],
            None,
        ),
        cmd(124, vec![2_000_000, 0x2000, 1, 1, 8], vec![], None),
        cmd(124, vec![2_000_000, 0x3000, 36], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, 38], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 1, -1], vec![], None),
        // Unknown category
        cmd(124, vec![2_000_000, 0x5000, 0, 0], vec![], None),
    ];
    audit_command_list(
        &mut r,
        "Sel124.zip",
        "CE#1",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    let sf = &r.param_domain_audit.silent_fallbacks;
    let mut keys: Vec<&str> = sf.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "124:0x1000_unknown_sel=31",
            "124:0x2000_legacy_unknown_sel=8",
            "124:0x2000_unknown_sel=149",
            "124:0x2000_unknown_sel=163",
            "124:0x2000_unknown_sel=31",
            "124:0x3000_unknown_sel=36",
            "124:0x4000_unknown_sel=-1",
            "124:0x4000_unknown_sel=38",
            "124:unknown_category=0x5000",
        ]
    );
    assert!(sf["124:0x2000_unknown_sel=31"].sample.contains("CE#1[14]"));
    assert!(sf["124:0x2000_unknown_sel=31"].games.contains("Sel124.zip"));
    // Unknown category remains a hard violation as well.
    assert_eq!(r.param_domain_audit.violations.len(), 1);
    assert_eq!(r.param_domain_audit.violations[0].param, "category");
    assert!(is_wolf_core_handled_124_selector(0x2000, 160));
    assert!(is_wolf_core_handled_124_selector(0x3000, 5));
    assert!(is_wolf_core_handled_124_selector(0x3000, 28));
    assert!(is_wolf_core_handled_124_selector(0x3000, 35));
    assert!(is_wolf_core_handled_124_selector(0x4000, 37));
    assert!(!is_wolf_core_handled_124_selector(0x3000, 36));
    assert!(!is_wolf_core_handled_124_selector(0x5000, 0));
}

#[test]
fn phase1_check_b_op290_pic_modes_and_op150_tag_coverage() {
    for mode in 0u32..=28 {
        assert!(is_wolf_core_handled_290_pic_flags(mode << 4), "mode={mode}");
    }
    assert!(!is_wolf_core_handled_290_pic_flags(0x1d0));
    assert!(!is_wolf_core_handled_290_pic_flags(0x01));
    for mode in 0u32..=10 {
        assert!(is_wolf_core_handled_290_mask_mode(mode), "mask mode={mode}");
    }
    assert!(!is_wolf_core_handled_290_mask_mode(11));
    assert!(is_supported_122_special_query(
        "<<MS_VOICE_PLAY/SPEED=1/VOL=100>>hi"
    ));
    assert!(is_supported_122_special_query(
        "<<XY_MAKE_COSTMAP_DIR4/SX=0/SY=0/OX_XY=1>>"
    ));

    let mut r = AuditReport::default();
    let cmds = [
        // 290[pic]: all Phase 2 newly implemented modes (0xb0, 0xf0, 0x100, 0x120..0x140, 0x180, 0x1a0, 0x1c0)
        cmd(290, vec![0x1c0, 0, 1, 1, 5, 0, 0], vec![""], None),
        cmd(290, vec![0xb0, 0, 1, 1, 0, 0, 0], vec![""], None),
        cmd(290, vec![0xf0, 0, 1, 1, 2, 0, 0], vec![""], None),
        cmd(290, vec![0x120, 0, 1, 1, 100, 0, 0], vec![""], None),
        cmd(290, vec![0x130, 0, 1, 1, 500, 0, 0], vec![""], None),
        cmd(290, vec![0x140, 0, 1, 1, 80, 0, 0], vec![""], None),
        cmd(290, vec![0x180, 0, 1, 1, 0, 0, 0], vec![""], None),
        // 290[mask]: modes 9 (0x93) & 10 (0xA3) handled; mode 11 flagged
        cmd(290, vec![0x93, 0, 0, 0, 0, 0, 0], vec![""], None),
        cmd(290, vec![0xa3, 0, 0, 0, 0, 0, 0], vec![""], None),
        cmd(290, vec![0xb3, 0, 0, 0, 0, 0, 0], vec![""], None),
        // 122 0x40200: newly implemented <<MS_VOICE_PLAY>> & <<XY_MAKE_COSTMAP_DIR>>
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<MS_VOICE_PLAY/VOL=100>>hello"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<XY_MAKE_COSTMAP_DIR4/SX=0/SY=0>>"],
            None,
        ),
        // 150 file pictures: recognized tags (<SCREENSHOT>, <MAP_SCREENSHOT>, <XY_IMAGE>, <XYN_IMAGE>, <CUT>)
        pic150(0, "<SCREENSHOT>"),
        pic150(0, "<MAP_SCREENSHOT>"),
        pic150(0, "<CUT/X0-960/Y0-720><SCREENSHOT>"),
        pic150(0, "<CUT/X10-50/Y20-80>Picture/bg.png"),
        pic150(0, "<XY_IMAGE/A=1/R=2/G=3/B=4>"),
        pic150(0, "<CUT/X0-8/Y0-8><XYN_IMAGE/R=red>"),
        pic150(1, "Picture/plain.png"),
        // 150 file pictures: unrecognized / malformed
        pic150(0, "<CUT/X0-10/Y0-10><WINDOW_SHOT>"),
        pic150(1, "<CUT/Xbad>Picture/bg.png"),
        // Text pictures (variant 2) are rich text, never tag-checked
        pic150(2, "<C>centered"),
        // 150 generated (variant 3/4): supported composites vs unknown tags
        pic150(3, "<SQUARE>FRAME<GRADX-000-999>"),
        pic150(3, "<LINE-4>"),
        pic150(3, "<CIRCLE><FRAME>"),
        pic150(3, "<SQUARE><BLUR>"),
        pic150(4, "<HEXAGON>"),
    ];
    audit_command_list(
        &mut r,
        "Tags.zip",
        "CE#2",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    let sf = &r.param_domain_audit.silent_fallbacks;
    let mut keys: Vec<&str> = sf.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "150[file]:malformed_cut_prefix",
            "150[file]:unhandled_tag=<CUT/XBAD>",
            "150[file]:unhandled_tag=<WINDOW_SHOT>",
            "150[generated]:unhandled_tag=<BLUR>",
            "150[generated]:unhandled_tag=<HEXAGON>",
            "290[mask]:unhandled_mode=11",
        ]
    );
    let pt = &r.param_domain_audit.picture_tags_150;
    assert_eq!(pt["file:<SCREENSHOT>"].hits, 2);
    assert_eq!(pt["file:<MAP_SCREENSHOT>"].hits, 1);
    assert_eq!(pt["file:<CUT/X..-../Y..-..>"].hits, 4);
    assert_eq!(pt["file:<XY_IMAGE/...>"].hits, 1);
    assert_eq!(pt["file:<XYN_IMAGE/...>"].hits, 1);
    // `<HEXAGON>` (variant 4) is covered by the generated-tag hard violation.
    let tags: Vec<&str> = r
        .param_domain_audit
        .violations
        .iter()
        .filter(|v| v.param == "generated_window_tag")
        .map(|v| v.source.as_str())
        .collect();
    assert_eq!(tags.len(), 1);
    assert!(tags[0].contains("HEXAGON"));
    let summary = format_audit_report_human(&r);
    assert!(summary.contains("290[mask]:unhandled_mode=11"));
    assert!(summary.contains("in: Tags"));
}

#[test]
fn phase1_check_c_readonly_sys_var_writes_match_wolf_core_consumers() {
    // Write-consumed across `dfb9212`: includes newly wired 28, 34, 38, 71, 72, 75, 83,
    // 93, 94, 122, 125, 127, 134, 135, 140, 150.
    for idx in [
        1, 7, 8, 17, 18, 19, 21, 28, 29, 30, 34, 36, 38, 61, 65, 71, 72, 75, 83, 93, 94, 95, 99,
        100, 104, 105, 110, 122, 123, 125, 127, 129, 132, 134, 135, 140, 150,
    ] {
        assert_eq!(
            classify_wolf_core_sys_var_write(idx),
            "write_consumed",
            "Sys[{idx}]"
        );
        assert!(is_wolf_core_sys_var_write_consumed(idx));
    }
    // Native read-only slots explicitly ignored in `world.rs::write_system_number`.
    for idx in [
        12, 13, 20, 24, 31, 32, 35, 39, 43, 51, 77, 82, 84, 85, 108, 111, 113, 114, 116, 119, 143,
        155, 160,
    ] {
        assert_eq!(
            classify_wolf_core_sys_var_write(idx),
            "native_readonly",
            "Sys[{idx}]"
        );
        assert!(!is_wolf_core_sys_var_write_consumed(idx));
    }
    // Script-persistent writable slots (0 native engine readers).
    for idx in [0, 25, 120] {
        assert_eq!(
            classify_wolf_core_sys_var_write(idx),
            "script_persistent",
            "Sys[{idx}]"
        );
    }
    // Desktop/OS-only or host-layer echo slots.
    for idx in [136, 137, 138, 146, 148, 163] {
        assert_eq!(
            classify_wolf_core_sys_var_write(idx),
            "desktop_noop",
            "Sys[{idx}]"
        );
    }
    // Newly boot-initialized slots on read (including Pro multi-language Sys[141] and #90 defaults).
    for idx in [
        40, 41, 42, 85, 93, 94, 113, 114, 134, 135, 136, 140, 141, 143, 146, 150, 163,
    ] {
        assert_eq!(classify_wolf_core_sys_var(idx), "populated", "Sys[{idx}]");
    }
    for idx in [34, 38, 75, 122, 127] {
        assert_eq!(
            classify_wolf_core_sys_var(idx),
            "zero_default_handled",
            "Sys[{idx}]"
        );
    }
    for idx in [11, 12, 13, 14, 15, 55, 73, 76] {
        assert_eq!(classify_wolf_core_sys_str(idx), "populated", "SysS[{idx}]");
    }
    assert_eq!(classify_wolf_core_sys_str(75), "zero_default_handled");
    assert_eq!(classify_wolf_core_sys_var(142), "uninitialized");

    let mut r = AuditReport::default();
    let cmds = [
        // Writable & consumed / script-persistent / desktop-noop -> NOT in readonly_sys_var_writes
        cmd(121, vec![9_000_104, 160, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_028, 0, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_071, 50, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_125, 7, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_025, 2, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_136, 1000, 0, 0x04 | 0x08], vec![], None),
        // Native read-only writes -> recorded with `native_readonly`
        cmd(121, vec![9_000_013, 0, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_114, 350, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![2_000_000, 9_000_114, 0, 0x08], vec![], None),
    ];
    audit_command_list(
        &mut r,
        "SysW.zip",
        "CE#3",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    r.finalize_derived_audits();
    let ro: Vec<(i32, &str)> = r
        .system_var_audit
        .readonly_sys_var_writes
        .iter()
        .map(|s| (s.index, s.wolf_core_status.as_str()))
        .collect();
    assert_eq!(ro, vec![(13, "native_readonly"), (114, "native_readonly")]);
    let s114 = &r.system_var_audit.readonly_sys_var_writes[1];
    assert_eq!((s114.write_hits, s114.read_hits), (1, 1));
    assert!(s114.sample_write.contains("CE#3[7]"));
    assert!(r.system_var_audit.unconsumed_sys_var_writes.is_empty());
    // Informational only.
    assert!(r.passed_invariants());
    let summary = format_audit_report_human(&r);
    assert!(summary.contains("[readonly_sys_w:native_readonly] Sys[ 13]"));
    assert!(summary.contains("[readonly_sys_w:native_readonly] Sys[114]"));
}

#[test]
fn phase1_check_d_high_address_buckets_and_obsolete_op141() {
    assert_eq!(classify_wolf_operand_domain(16_000_000), "high_16m");
    assert_eq!(classify_wolf_operand_domain(16_999_999), "high_16m");
    assert_eq!(classify_wolf_operand_domain(17_000_000), "other_high");
    assert_eq!(classify_wolf_operand_domain(9_500_000), "high_sys_other");
    assert_eq!(audit_opcode_name(141), Some("ObsoleteVoice1x"));
    assert_eq!(audit_opcode_name(121), Some("SetVariable"));
    assert!(is_wolf_core_handled_opcode(141));

    let mut r = AuditReport::default();
    let cmds = [
        cmd(121, vec![2_000_000, 16_000_005, 0, 0x08], vec![], None),
        cmd(122, vec![3_000_000, 0x0002, 16_000_100], vec![], None),
        cmd(124, vec![2_000_000, 0x4000, 16_500_000, 0], vec![], None),
        cmd(250, vec![17_000_001, 0, 0, 0x1000, 2_000_001], vec![], None),
        cmd(121, vec![2_000_000, 2_000_001, 0, 0x08], vec![], None),
        cmd(141, vec![0, 1], vec!["Voice/a.wav"], None),
    ];
    audit_command_list(
        &mut r,
        "High.zip",
        "Map#4 Ev#2 p0",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    let ha = &r.operand_domain_audit.high_address_operands;
    let keys: Vec<&str> = ha.keys().map(String::as_str).collect();
    assert!(keys.contains(&"high_16m:121:rhs1:16000005"), "{keys:?}");
    assert!(keys.contains(&"high_16m:124:arg2:16500000"), "{keys:?}");
    assert!(
        keys.iter().any(|k| k.starts_with("high_16m:122:")),
        "{keys:?}"
    );
    assert!(
        keys.iter()
            .any(|k| k.starts_with("other_high:250:") && k.ends_with(":17000001")),
        "{keys:?}"
    );
    assert!(!keys.iter().any(|k| k.contains("2000001")), "{keys:?}");
    let e = &ha["high_16m:121:rhs1:16000005"];
    assert!(e.games.contains("High.zip"));
    assert!(e.sample.contains("Map#4 Ev#2 p0[0]"));
    assert!(
        r.operand_domain_audit
            .anomalies
            .keys()
            .any(|k| k.starts_with("121:rhs1:ce:high_16m:")),
        "{:?}",
        r.operand_domain_audit.anomalies.keys().collect::<Vec<_>>()
    );
    // `op=141` (`ObsoleteVoice1x`) is now an explicit clean no-op in `vm.rs`.
    let sf = &r.param_domain_audit.silent_fallbacks;
    assert!(!sf.contains_key("vm:unsupported_op=141"));
    assert!(!sf.contains_key("vm:obsolete_op=141(ObsoleteVoice1x)"));
    let summary = format_audit_report_human(&r);
    assert!(summary.contains("[high_addr] high_16m:121:rhs1:16000005"));
}
