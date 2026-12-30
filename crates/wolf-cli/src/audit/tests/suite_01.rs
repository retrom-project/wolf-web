use super::*;

#[test]
fn scans_opcodes_routes_sysvars_actor_props_and_text_codes() {
    let mut r = AuditReport::default();
    let cmds = [
        // op=121: Sys[13] -> ActorProp[0], plus Sys[28] read
        cmd(121, vec![9_180_000, 9_000_013, 9_000_028, 0], vec![], None),
        // op=122: write HighSysVar 9_900_062 with text codes
        cmd(
            122,
            vec![9_900_062, 0],
            vec!["\\wE[3]\\c[1]\\r[漢字,かんじ]"],
            None,
        ),
        // op=130: player transfer with transition flags=32
        cmd(130, vec![-1, 10, 12, 5, 32], vec![], None),
        // op=201: route with rc=53 (approach event) and rc=54 (approach coord)
        cmd(
            201,
            vec![-2],
            vec![],
            Some(MoveData {
                unknown: [0; 5],
                flags: 2,
                routes: vec![
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 53,
                        args: vec![4],
                    },
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 54,
                        args: vec![8, 9],
                    },
                ],
            }),
        ),
    ];

    for (idx, c) in cmds.iter().enumerate() {
        audit_command(&mut r, "Synthetic.zip", "CE#0", idx, c);
    }

    assert_eq!(r.commands_scanned, 4);
    assert_eq!(r.routes_scanned, 2);
    assert!(r.sys_vars_read.contains_key(&13));
    assert!(r.sys_vars_read.contains_key(&28));
    assert!(r.actor_props_write.contains_key(&0));
    assert!(r.high_sys_vars_write.contains_key(&9_900_062));
    assert!(r.route_opcodes.contains_key(&53));
    assert!(r.route_opcodes.contains_key(&54));
    assert!(r.text_control_codes.contains_key("\\wE[]"));
    assert!(r.text_control_codes.contains_key("\\c[]"));
    assert!(r.text_control_codes.contains_key("\\r[]"));
    let sub130 = r.opcode_submodes.get(&130).unwrap();
    assert!(sub130.contains_key("target=player(-1),a4=Some(32),argc=5"));
}

#[test]
fn rule2_asset_reachability_checks_tilesets_parallax_icons_and_static_files() {
    use std::sync::Arc;
    use wolf_data::{DatabaseRow, DatabaseType, TileSet};
    use wolf_vfs::{MemorySource, RandomAccessSource};

    let mut vfs = WolfVfs::new();
    let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![
        (
            "Data/MapData/Map001.mps".to_owned(),
            Arc::new(MemorySource::new(vec![0; 16])),
        ),
        (
            "Data/MapChip/base_ok.png".to_owned(),
            Arc::new(MemorySource::new(vec![1; 8])),
        ),
        (
            "Data/Picture/bg_ok.png".to_owned(),
            Arc::new(MemorySource::new(vec![1; 8])),
        ),
        (
            "Data/Picture/pic_ok.png".to_owned(),
            Arc::new(MemorySource::new(vec![1; 8])),
        ),
        (
            "Data/BasicData/EncodedIconList.txt".to_owned(),
            Arc::new(MemorySource::new(b"icon5.png\r\nicon77.png\r\n".to_vec())),
        ),
        (
            "Data/BasicData/icon5.png".to_owned(),
            Arc::new(MemorySource::new(vec![1; 8])),
        ),
        (
            "Data/txt/0001.txt".to_owned(),
            Arc::new(MemorySource::new(b"hello".to_vec())),
        ),
    ];
    vfs.mount_package_sources(sources).expect("mount sources");

    let mut audit = AssetReachabilityAudit::default();
    let mut ctx = AssetAuditContext::new("Synthetic.zip", &vfs, TextEncoding::Utf8);
    ctx.verify_encoded_icon_list(&mut audit);
    // icon5.png exists, icon77.png is missing from EncodedIconList
    assert_eq!(audit.missing_inline_icons.len(), 1);
    assert_eq!(
        audit.missing_inline_icons[0].asset_path,
        "BasicData/icon77.png"
    );

    // Tileset checks: base_ok exists, autotile missing
    ctx.check_tileset_image(&mut audit, "MapChip/base_ok.png", || "m1:base".into());
    ctx.check_tileset_image(&mut audit, "MapChip/auto_missing.png", || "m1:auto".into());
    assert_eq!(audit.missing_tilesets.len(), 1);
    assert_eq!(
        audit.missing_tilesets[0].asset_path,
        "MapChip/auto_missing.png"
    );

    // SysDB parallax: map0 uses SysDB[13][0] = Picture/bg_ok.png (ok),
    // map1 uses bg_id=-3 custom strings[3] = Picture/bg_missing.png (missing)
    let mut sys_types = Vec::new();
    for _ in 0..14 {
        sys_types.push(DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: Vec::new(),
            rows: Vec::new(),
        });
    }
    sys_types[0].rows.push(DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![0, 0, 0, 0],
        strings: vec![ws("MapData/Map001.mps")],
    });
    sys_types[0].rows.push(DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![0, 0, 0, -3],
        strings: vec![
            ws("MapData/Map001.mps"),
            ws(""),
            ws(""),
            ws("Picture/bg_missing.png\nignored_line2"),
        ],
    });
    sys_types[13].rows.push(DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![],
        strings: vec![ws("Picture/bg_ok.png")],
    });
    let sys_db = Database {
        version: 0xC3,
        compressed: false,
        is_utf8: true,
        had_guidelines_notice: false,
        types: sys_types,
        terminator: 0xC3,
    };
    ctx.audit_sysdb_parallax(&mut audit, &sys_db);
    assert_eq!(audit.parallax_refs_checked, 2);
    assert_eq!(audit.missing_parallaxes.len(), 1);
    assert_eq!(
        audit.missing_parallaxes[0].asset_path,
        "Picture/bg_missing.png"
    );

    // Commands: \i[5] ok via EncodedIconList, \i[99] missing;
    // op=150 static file ok/missing + dynamic \s[0] skipped;
    // op=122 0x500 static file ok/missing + <<GET_FILE_EXIST>> & Save/ skipped.
    let cmds = [
        cmd(101, vec![], vec!["\\i[5] ok and \\i[99] missing"], None),
        cmd(150, vec![0], vec!["Picture\\pic_ok.png"], None),
        cmd(150, vec![0], vec!["Picture\\pic_missing.png"], None),
        cmd(150, vec![0], vec!["Picture\\dyn_\\s[0].png"], None),
        cmd(122, vec![3_000_000, 0x500], vec!["Data/txt/0001.txt"], None),
        cmd(
            122,
            vec![3_000_000, 0x500],
            vec!["Data/txt/absent.txt"],
            None,
        ),
        cmd(
            122,
            vec![3_000_000, 0x500],
            vec!["<<GET_FILE_EXIST>>Data/txt/probe.txt"],
            None,
        ),
        cmd(122, vec![3_000_000, 0x500], vec!["Save/runtime.sav"], None),
    ];
    for (i, c) in cmds.iter().enumerate() {
        ctx.audit_command_assets(&mut audit, "CE#0", i, c);
    }
    assert!(
        audit
            .missing_inline_icons
            .iter()
            .any(|x| x.asset_path == "\\i[99]")
    );
    assert_eq!(audit.missing_static_files.len(), 2);
    assert!(
        audit
            .missing_static_files
            .iter()
            .any(|x| x.asset_path == "Picture/pic_missing.png")
    );
    assert!(
        audit
            .missing_static_files
            .iter()
            .any(|x| x.asset_path == "Data/txt/absent.txt")
    );
    let _ = TileSet {
        span: Span::new(0, 0),
        name: ws(""),
        images: Vec::new(),
        tags: Vec::new(),
        flags_marker: 0,
        flags: Vec::new(),
    };
}

#[test]
fn rule1_font_audit_detects_invalid_and_valid_fonts() {
    let mut summary = FontAuditSummary::default();
    audit_font_bytes(
        &mut summary,
        "TestGame.zip",
        "Font/corrupt.ttf",
        vec![0, 1, 2, 3],
    );
    assert_eq!(summary.load_errors.len(), 1);
    assert!(summary.has_failures());

    let healthy_ttf = crate::boot::synthetic_test_ttf_for_tests("AuditHealthyFont", 'A');
    let mut ok_summary = FontAuditSummary::default();
    audit_font_bytes(&mut ok_summary, "TestGame.zip", "Font/ok.ttf", healthy_ttf);
    assert_eq!(ok_summary.faces_scanned, 1);
    assert_eq!(ok_summary.healthy_faces, 1);
    assert!(ok_summary.clipped_faces.is_empty());
    assert!(!ok_summary.has_failures());
}

#[test]
fn rule4_param_domain_audit_tracks_bounds_real_math_and_return_to_title() {
    let mut r = AuditReport::default();
    let cmds = [
        // op=290 0xC0 scale effect with 0% and negative -100% flip (accepted in wolf-core)
        cmd(290, vec![0xc0, 10, 5, 5, 0, -100, 0], vec![], None),
        // op=290 0x02 map zoom 0% (accepted in wolf-core)
        cmd(290, vec![0x02, 20, 0, 0, 320, 240, 0], vec![], None),
        // op=290 0x1c0 draw priority (accepted in WOLF 3.50 & wolf-core)
        cmd(290, vec![0x1c0, 0, 10, 10, 1, 0, 0, 0], vec![], None),
        // op=290 0x1d0 beyond WOLF 3.50 max effect -> hard violation
        cmd(290, vec![0x1d0, 0, 10, 10, 1, 0, 0, 0], vec![], None),
        // op=290 invalid screen mask mode 99 -> hard violation
        cmd(290, vec![(99 << 4) | 3, 0, 0, 0, 0, 0, 0], vec![], None),
        // op=150 invalid blend 9 -> hard violation
        cmd(
            150,
            vec![9 << 8, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["Picture/a.png"],
            None,
        ),
        // op=121 flags=0x3302 (real-number mode bin=3 Div, upd=3 Mul)
        cmd(121, vec![1_600_034, 1_600_080, 100, 0x3302], vec![], None),
        // op=174 ReturnToTitle
        cmd(174, vec![], vec![], None),
    ];
    for (i, c) in cmds.iter().enumerate() {
        audit_command(&mut r, "Synthetic.zip", "CE#165", i, c);
    }
    r.finalize_derived_audits();

    let pa = &r.param_domain_audit;
    let sx = pa.domains.get("290[0xc0]:scale_x").unwrap();
    assert_eq!(sx.zero_hits, 1);
    let sy = pa.domains.get("290[0xc0]:scale_y").unwrap();
    assert_eq!(sy.negative_hits, 1);
    assert_eq!(sy.min, -100);
    let mz = pa.domains.get("290[0x02]:map_zoom_pct").unwrap();
    assert_eq!(mz.zero_hits, 1);
    let dp = pa.domains.get("290[0x1c0]:draw_priority").unwrap();
    assert_eq!(dp.max, 1);
    assert_eq!(pa.violations.len(), 3);
    assert!(pa.has_violations());
    assert!(!r.passed_invariants());
    assert!(pa.real_math_121.contains_key("bin=0x3,upd=0x3"));
    assert_eq!(pa.return_to_title_174.hits, 1);
}

#[test]
fn rule5_sys_and_syss_uninitialized_read_audit_and_121_literal_masks() {
    let mut r = AuditReport::default();
    let cmds = [
        // Populated Sys[3] read (no write) -> NOT flagged as uninitialized
        cmd(121, vec![2_000_000, 9_000_003, 0, 0], vec![], None),
        // Unpopulated Sys[199] read WITHOUT write -> FLAGGED!
        cmd(121, vec![2_000_001, 9_000_199, 0, 0x02], vec![], None),
        // Unpopulated Sys[188] written AND read in same game -> NOT flagged as read-without-write!
        cmd(121, vec![9_000_188, 1, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![2_000_002, 9_000_188, 0, 0], vec![], None),
        // Literal LHS (0x04) holding 9_000_077 must NOT be treated as a Sys[77] read
        cmd(
            121,
            vec![2_000_003, 9_000_077, 0, 0x04 | 0x08],
            vec![],
            None,
        ),
        // Populated SysS[40] read + unpopulated SysS[99] read via op=122 & \sysS[98] escape
        cmd(122, vec![3_000_000, 0x0100, 9_900_040], vec![], None),
        cmd(122, vec![3_000_001, 0x0100, 9_900_099], vec![], None),
        cmd(101, vec![], vec!["val=\\sysS[98]"], None),
    ];
    for (i, c) in cmds.iter().enumerate() {
        audit_command(&mut r, "Synthetic.zip", "CE#0", i, c);
    }
    r.finalize_derived_audits();

    assert!(!r.sys_vars_read.contains_key(&77));
    for slot in [
        7, 8, 17, 22, 30, 37, 59, 61, 62, 63, 64, 65, 71, 87, 97, 110, 120, 131, 140, 141, 143,
        150, 155, 163,
    ] {
        assert_eq!(classify_wolf_core_sys_var(slot), "populated");
    }
    for slot in [99, 112, 123] {
        assert_eq!(classify_wolf_core_sys_var(slot), "zero_default_handled");
    }
    for slot in [10, 31, 70, 80] {
        assert_eq!(classify_wolf_core_sys_str(slot), "populated");
    }
    for slot in [26, 27, 67] {
        assert_eq!(classify_wolf_core_sys_str(slot), "zero_default_handled");
    }
    let sa = &r.system_var_audit;
    assert_eq!(
        sa.uninitialized_sys_var_reads
            .iter()
            .map(|s| s.index)
            .collect::<Vec<_>>(),
        vec![199]
    );
    assert_eq!(
        sa.uninitialized_sys_str_reads
            .iter()
            .map(|s| s.index)
            .collect::<Vec<_>>(),
        vec![98, 99]
    );
}

#[test]
fn rule6_game_dat_config_and_negative_picture_layer_audit() {
    let mut r = AuditReport::default();
    // Record a GameConfig with consumed cfg[0,4,14,17,18,34,37,38,39,40], known no-op cfg[19]=1,
    // and unknown future cfg[43]=1 (verifying idx >= 42 is NOT silently skipped!).
    let mut cfg = vec![0u8; 44];
    cfg[0] = 32;
    cfg[4] = 30;
    cfg[14] = 1;
    cfg[17] = 5;
    cfg[18] = 1;
    cfg[19] = 1;
    cfg[34] = 1;
    cfg[37] = 1;
    cfg[38] = 1;
    cfg[39] = 1;
    cfg[40] = 1;
    cfg[43] = 1;
    let game = GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: cfg,
        string_count: 8,
        title: ws("Test"),
        decrypt_key_len: 0,
        font: ws(""),
        fallback_fonts: vec![],
        default_character_graphic: ws(""),
        extra_strings: vec![],
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words: vec![],
        internal_offsets: [0, 0],
        opaque_tail: vec![],
        opaque_tail_span: Span::new(0, 0),
    };
    record_game_dat(&mut r, "Synthetic.zip", &game);

    // Negative picture layers: <= -100_000 (BackgroundPicture) & -99_999..=-1 (MapFloorPicture)
    let cmds = [
        cmd(
            150,
            vec![0, -100_005, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["Picture/bg.png"],
            None,
        ),
        cmd(
            150,
            vec![0, -2, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["Picture/rug.png"],
            None,
        ),
        cmd(
            150,
            vec![0, 50, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["Picture/map.png"],
            None,
        ),
        cmd(
            150,
            vec![0, 100_001, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["Picture/ui.png"],
            None,
        ),
    ];
    for (i, c) in cmds.iter().enumerate() {
        audit_command(&mut r, "Synthetic.zip", "CE#0", i, c);
    }
    r.finalize_derived_audits();

    let ca = &r.config_layer_audit;
    for idx in [0, 4, 14, 17, 18, 34, 37, 38, 39, 40] {
        assert!(
            ca.consumed_config_slots.iter().any(|s| s.index == idx),
            "expected cfg[{idx}] to be consumed"
        );
    }
    assert!(!is_wolf_core_consumed_game_dat_config(20));
    assert!(is_known_noop_game_dat_config(19));
    assert!(is_known_noop_game_dat_config(20));
    assert!(!is_known_noop_game_dat_config(43));
    assert_eq!(
        ca.unconsumed_config_slots
            .iter()
            .map(|s| s.index)
            .collect::<Vec<_>>(),
        vec![19, 43]
    );
    let summary = format_audit_report_human(&r);
    assert!(summary.contains("[unconsumed_cfg:known_noop] cfg[19]"));
    assert!(summary.contains("[unconsumed_cfg:UNKNOWN] cfg[43]"));
    assert_eq!(
        ca.picture_layer_buckets["background_le_neg100k"].min_id,
        -100_005
    );
    assert_eq!(
        ca.picture_layer_buckets["map_floor_neg99999_to_neg1"].min_id,
        -2
    );
    assert_eq!(ca.picture_layer_buckets["map_0_to_99999"].min_id, 50);
    assert_eq!(ca.picture_layer_buckets["ui_ge_100k"].min_id, 100_001);
    assert!(r.passed_invariants());
}

#[test]
fn wave11_static_bug_class_counters_track_all_four_patterns() {
    let mut r = AuditReport::default();
    let pre230_320 = GameAuditContext {
        is_pre230: true,
        has_scaled_cursor: true,
        base_draw_scale: 2,
        ..GameAuditContext::default()
    };
    let cmds_2x = [
        // 101 immediately followed by 102 (attached choice) + Sys[20] read inside ChoiceCase (#124)
        cmd(101, vec![], vec!["Question?"], None),
        cmd(102, vec![0x12], vec!["Yes", "No"], None),
        cmd(401, vec![2], vec![], None),
        cmd(121, vec![1_600_023, 9_000_020, 0, 0], vec![], None),
        cmd(499, vec![], vec![], None),
        // Sys[20] read OUTSIDE 102 block must NOT be counted as choice_sys20_in_branch
        cmd(121, vec![1_600_024, 9_000_020, 0, 0], vec![], None),
        // 122 source_mode=2 indirect string-var pointer read
        cmd(122, vec![1_600_009, 2, 1_600_019], vec![], None),
        // 150 Create String (variant 2 = 0x20) with non-zero angle 450 in pre-230 game
        cmd(
            150,
            vec![0x4020, 100, 0, 1, 1, 1, 255, 10, 10, 100, 450],
            vec!["\\ax[84]\\ay[0]\\my[-2]HP"],
            None,
        ),
        // 150 Create Window (variant 3 = 0x30) with non-zero angle
        cmd(
            150,
            vec![0x0030, 101, 0, 100, 40, 1, 255, 10, 10, 100, 900],
            vec!["Window"],
            None,
        ),
        // 290 0x02 map zoom-out (< 100%)
        cmd(290, vec![0x02, 30, 0, 0, 640, 360, 50], vec![], None),
    ];
    audit_command_list(&mut r, "Pre230.zip", "CE#0", &cmds_2x, pre230_320, None);

    // Synthetic UserDB with deferred expansion template (Drago Noka UDB[32] class)
    let db = Database {
        version: 0xC2,
        is_utf8: false,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![wolf_data::DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: vec![wolf_data::DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("\\cself[5]离我们很近了！")],
            }],
        }],
        terminator: 0xC1,
    };
    audit_database_expansion_templates(&mut r.param_domain_audit, "Pre230.zip", "UserDB", &db);

    // WOLF 3.x (post-230, 640x480, 1x scale): String rotation is NOT suppressed, Window still IS, \ax NOT scaled
    let post230_640 = GameAuditContext {
        is_pre230: false,
        has_scaled_cursor: false,
        base_draw_scale: 1,
        ..GameAuditContext::default()
    };
    let cmds_3x = [
        cmd(
            150,
            vec![0x0020, 102, 0, 1, 1, 1, 255, 10, 10, 100, 450],
            vec!["\\ax[84]Rotated3x"],
            None,
        ),
        cmd(
            150,
            vec![0x0040, 103, 0, 100, 40, 1, 255, 10, 10, 100, 450],
            vec!["Picture/win.png"],
            None,
        ),
    ];
    audit_command_list(&mut r, "Post230.zip", "CE#1", &cmds_3x, post230_640, None);

    let pa = &r.param_domain_audit;
    assert_eq!(pa.attached_choice_101_102.hits, 1);
    assert_eq!(pa.choice_sys20_in_branch.hits, 1);
    assert_eq!(pa.indirect_str_122_mode2.hits, 1);
    assert_eq!(pa.suppressed_pic_rotation_150["string_pre230"].hits, 1);
    assert_eq!(
        pa.suppressed_pic_rotation_150["string_pre230"].games.len(),
        1
    );
    assert_eq!(pa.suppressed_pic_rotation_150["window"].hits, 2);
    assert_eq!(pa.suppressed_pic_rotation_150["window"].games.len(), 2);
    assert_eq!(pa.scaled_320x240_cursor_controls["\\ax[]"].hits, 1);
    assert_eq!(pa.scaled_320x240_cursor_controls["\\ay[]"].hits, 1);
    assert_eq!(pa.scaled_320x240_cursor_controls["\\my[]"].hits, 1);
    assert!(!pa.scaled_320x240_cursor_controls.contains_key("\\mx[]"));
    assert_eq!(pa.db_expansion_templates["UserDB:\\cself[]"].hits, 1);
    assert_eq!(pa.map_zoom_out_290.hits, 1);
    assert!(r.passed_invariants());

    // Verify GameAuditContext::from_game flags base_draw_scale >= 2 for 320x240, cfg[32]>=2, and cfg[21]>=2
    let make_game_cfg = |cfg: Vec<u8>, words: Vec<u8>| GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: cfg,
        string_count: 8,
        title: ws("Test"),
        decrypt_key_len: 0,
        font: ws(""),
        fallback_fonts: vec![],
        default_character_graphic: ws(""),
        extra_strings: vec![],
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words: words,
        internal_offsets: [0, 0],
        opaque_tail: vec![],
        opaque_tail_span: Span::new(0, 0),
    };
    // 640x360 with cfg[32]=2 (Misao HD / Askgear class) -> has_scaled_cursor = true
    let mut cfg_3x_2x = vec![0u8; 40];
    cfg_3x_2x[0] = 32;
    cfg_3x_2x[32] = 2;
    assert!(GameAuditContext::from_game(&make_game_cfg(cfg_3x_2x, vec![])).has_scaled_cursor);
    // WOLF 2.20+ with cfg[21]=2 (no cfg[32]) -> has_scaled_cursor = true
    let mut cfg_2x_2x = vec![0u8; 22];
    cfg_2x_2x[0] = 32;
    cfg_2x_2x[21] = 2;
    assert!(GameAuditContext::from_game(&make_game_cfg(cfg_2x_2x, vec![])).has_scaled_cursor);
    // 640x480 with cfg[32]=1 -> has_scaled_cursor = false
    let mut cfg_1x = vec![0u8; 40];
    cfg_1x[0] = 32;
    cfg_1x[32] = 1;
    assert!(!GameAuditContext::from_game(&make_game_cfg(cfg_1x, vec![])).has_scaled_cursor);
    // 320x240 (tile_size cfg[0]=16 -> 320x240) with cfg[32]=1 -> has_scaled_cursor = true
    let mut cfg_320 = vec![0u8; 40];
    cfg_320[0] = 16;
    cfg_320[32] = 1;
    assert!(GameAuditContext::from_game(&make_game_cfg(cfg_320, vec![])).has_scaled_cursor);
}

fn wave12_valid_commands() -> Vec<RawCommand> {
    vec![
        // 1. op=150 b0=0x30 supported <...> window/shape tags (including <CIRCLE>FRAME & <TRI-*>FRAME)
        cmd(
            150,
            vec![0x1030, 1, 3, 20, 20, 1, 15, 0, 0, 50, 0],
            vec!["<CIRCLE>FRAME"],
            None,
        ),
        cmd(
            150,
            vec![0x0030, 2, 0, 20, 20, 1, 255, 0, 0, 100, 0],
            vec!["<circle><frame>"],
            None,
        ),
        cmd(
            150,
            vec![0x0030, 3, 0, 20, 20, 1, 255, 0, 0, 100, 0],
            vec!["<TRI-UP>FRAME"],
            None,
        ),
        cmd(
            150,
            vec![0x0030, 4, 0, 20, 20, 1, 255, 0, 0, 100, 0],
            vec!["<TRI-DOWN><FRAME>"],
            None,
        ),
        cmd(
            150,
            vec![0x0030, 5, 0, 20, 20, 1, 255, 0, 0, 100, 0],
            vec!["<GRADY-000-999>"],
            None,
        ),
        cmd(
            150,
            vec![0x0030, 6, 0, 20, 20, 1, 255, 0, 0, 100, 0],
            vec!["<GRADX-\\v[0]-999>"],
            None,
        ),
        // 2. op=112 DB string addresses (PEDESTAL Remake UserDB & Hifuu Fragment ChangeDB) + valid StringVar
        cmd(112, vec![1, 0x0118_6a06, 1_022_001_000], vec![], None),
        cmd(112, vec![1, 0x0118_6a05, 1_102_000_401], vec![], None),
        cmd(112, vec![1, 0x012d_c6c0, 9_900_031], vec![], None),
        // 3. op=210 / op=300 non-literal string-arg referencing SysDB & StringVar + literal skipped + map call skipped
        cmd(
            210,
            vec![500_010, 0x20, 1_300_000_000, 3_000_005],
            vec![""],
            None,
        ),
        cmd(300, vec![0, 0x1010, 0], vec!["Callee", "literal_str"], None),
        cmd(210, vec![5, 0], vec![], None),
        // 4. op=123 / op=124 gamepad button checks (direct 0x1200, var_ref, pad_any -> op=111 -> overwrite)
        cmd(123, vec![1_600_010, 0x1200, 307], vec![], None),
        cmd(123, vec![1_600_010, 0x1200, 312], vec![], None),
        cmd(123, vec![1_600_010, 0x1200, 1_600_013], vec![], None),
        cmd(123, vec![1_600_041, 0x0200, 100], vec![], None),
        cmd(
            111,
            vec![2, 1_600_041, 307, 2, 1_600_041, 308, 2],
            vec![],
            None,
        ),
        // Overwrite 1_600_041 via op=121 so subsequent 111 comparison against 309 is NOT attributed to 123
        cmd(121, vec![1_600_041, 0, 0, 0x04], vec![], None),
        cmd(111, vec![1, 1_600_041, 309, 2], vec![], None),
        cmd(124, vec![1_600_011, 0x3000, 311], vec![], None),
    ]
}

#[test]
fn wave12_rule4_generated_window_tags_string_db_addrs_and_gamepad_codes() {
    let mut r = AuditReport::default();
    let valid_cmds = wave12_valid_commands();
    audit_command_list(
        &mut r,
        "Wave12Valid.zip",
        "CE#1",
        &valid_cmds,
        GameAuditContext::default(),
        None,
    );
    r.finalize_derived_audits();

    let pa = &r.param_domain_audit;
    assert!(
        pa.violations.is_empty(),
        "unexpected violations: {:?}",
        pa.violations
    );
    assert!(r.passed_invariants());
    assert_eq!(pa.generated_window_tags_150["<CIRCLE>FRAME"].hits, 1);
    assert_eq!(pa.generated_window_tags_150["<CIRCLE><FRAME>"].hits, 1);
    assert_eq!(pa.generated_window_tags_150["<TRI-UP>FRAME"].hits, 1);
    assert_eq!(pa.generated_window_tags_150["<TRI-DOWN><FRAME>"].hits, 1);
    assert_eq!(pa.generated_window_tags_150["<GRADY-000-999>"].hits, 1);
    assert_eq!(pa.generated_window_tags_150["<dynamic_var_escape>"].hits, 1);
    assert_eq!(pa.string_operand_db_refs["112:rhs:UserDB"].hits, 1);
    assert_eq!(pa.string_operand_db_refs["112:rhs:ChangeDB"].hits, 1);
    assert_eq!(pa.string_operand_db_refs["210:str_arg:SysDB"].hits, 1);
    assert_eq!(pa.gamepad_button_checks["123:pad_307"].hits, 1);
    assert_eq!(pa.gamepad_button_checks["123:pad_312"].hits, 1);
    assert_eq!(pa.gamepad_button_checks["123:pad_var_ref"].hits, 1);
    assert_eq!(pa.gamepad_button_checks["123:pad_any"].hits, 1);
    assert_eq!(pa.gamepad_button_checks["111(from_123):pad_307"].hits, 1);
    assert_eq!(pa.gamepad_button_checks["111(from_123):pad_308"].hits, 1);
    assert!(
        !pa.gamepad_button_checks
            .contains_key("111(from_123):pad_309")
    );
    assert_eq!(pa.gamepad_button_checks["124:pad_311"].hits, 1);
    // CommonEvent context (in_map_event=false) must NOT populate map_event_cself_calls
    assert!(pa.map_event_cself_calls.is_empty());

    // 5. MapEvent op=210/op=300/op=112 cself (1_600_000..=1_699_999) tracking (Misao HD Map#17 Ev#1 p2[83] class)
    let mut map_r = AuditReport::default();
    let map_cmds = [
        // Exact Misao HD Map#17 Ev#1 p2[83]: op=300 flags=0x6043 (3 num, 4 str, literals=0b0110, str[3]=1_600_005)
        cmd(
            300,
            vec![0, 0x6043, 2, 2, 0, 3_000_010, 0, 0, 1_600_005],
            vec!["選択肢", "", "是", "否", ""],
            None,
        ),
        // MapEvent op=210 passing cself numeric arg (1_600_000) and cself string arg (1_600_005)
        cmd(
            210,
            vec![500_010, 0x11, 1_600_000, 1_600_005],
            vec![""],
            None,
        ),
    ];
    audit_command_list(
        &mut map_r,
        "MapCself.zip",
        "MapData/library.mps:Ev#1p2",
        &map_cmds,
        GameAuditContext {
            in_map_event: true,
            ..GameAuditContext::default()
        },
        None,
    );
    assert!(map_r.passed_invariants());
    let mpa = &map_r.param_domain_audit;
    assert_eq!(mpa.map_event_cself_calls["300:str_arg:cself"].hits, 1);
    assert_eq!(mpa.map_event_cself_calls["210:num_arg:cself"].hits, 1);
    assert_eq!(mpa.map_event_cself_calls["210:str_arg:cself"].hits, 1);

    // Hard violations: unsupported <HEXAGON> shape, malformed <GRADX-12-345>, invalid 112 lhs/rhs & 210 string arg
    let mut bad = AuditReport::default();
    let bad_cmds = [
        cmd(
            150,
            vec![0x0030, 1, 0, 20, 20, 1, 255, 0, 0, 100, 0],
            vec!["<HEXAGON>"],
            None,
        ),
        cmd(
            150,
            vec![0x0030, 2, 0, 20, 20, 1, 255, 0, 0, 100, 0],
            vec!["<GRADX-12-345>"],
            None,
        ),
        // 112 lhs = 1_600_004 (numeric cself[4], not string!) and rhs = 2_000_000 (numeric V[0], not string/DB!)
        cmd(112, vec![1, 0x0118_6a04, 2_000_000], vec![], None),
        // 210 non-literal string arg = 2_000_001 (numeric V[1], not string/DB!)
        cmd(210, vec![500_010, 0x10, 2_000_001], vec![""], None),
    ];
    audit_command_list(
        &mut bad,
        "Wave12Bad.zip",
        "CE#2",
        &bad_cmds,
        GameAuditContext::default(),
        None,
    );
    assert_eq!(bad.param_domain_audit.violations.len(), 5);
    assert!(bad.param_domain_audit.has_violations());
    assert!(!bad.passed_invariants());
    let params: Vec<&str> = bad
        .param_domain_audit
        .violations
        .iter()
        .map(|v| v.param.as_str())
        .collect();
    assert_eq!(
        params,
        vec![
            "generated_window_tag",
            "generated_window_tag",
            "lhs_string_addr",
            "rhs_string_addr",
            "string_arg_addr",
        ]
    );
}

#[test]
fn wave12_rule5_unconsumed_sys_and_syss_writes_are_reported_non_fatally() {
    let mut r = AuditReport::default();
    let cmds = [
        // Consumed Sys[7, 8, 17] / Sys[61..=65] (Map Fog) & Sys[112] (zero_default_handled) writes -> NOT unconsumed
        cmd(121, vec![9_000_007, 1, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_008, 22, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_017, 100, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_061, 0, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_065, 180, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_112, 0, 0, 0x04 | 0x08], vec![], None),
        // Unconsumed Sys[145] (written only) & Sys[198] (written and read) -> BOTH surfaced!
        cmd(121, vec![9_000_145, 12, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![9_000_198, 1, 0, 0x04 | 0x08], vec![], None),
        cmd(121, vec![2_000_000, 9_000_198, 0, 0], vec![], None),
        // Consumed SysS[26, 27, 30, 31, 62, 67, 70] writes -> NOT unconsumed
        cmd(122, vec![9_900_026, 0], vec!["\\c[1]"], None),
        cmd(122, vec![9_900_027, 0], vec!["\\c[0]"], None),
        cmd(122, vec![9_900_030, 0], vec!["Picture/bg.png"], None),
        cmd(122, vec![9_900_031, 0], vec!["Picture/fog.png"], None),
        cmd(122, vec![9_900_062, 0], vec!["CustomFont"], None),
        cmd(122, vec![9_900_067, 0], vec!["SubFont4"], None),
        // Unconsumed SysS[95] write (written only, never read) -> surfaced!
        cmd(122, vec![9_900_095, 0], vec!["UnusedSlot"], None),
    ];
    for (i, c) in cmds.iter().enumerate() {
        audit_command(&mut r, "UnconsumedWrites.zip", "CE#5", i, c);
    }
    r.finalize_derived_audits();

    let sa = &r.system_var_audit;
    assert_eq!(
        sa.unconsumed_sys_var_writes
            .iter()
            .map(|s| s.index)
            .collect::<Vec<_>>(),
        vec![145, 198]
    );
    assert_eq!(sa.unconsumed_sys_var_writes[0].write_hits, 1);
    assert_eq!(sa.unconsumed_sys_var_writes[0].read_hits, 0);
    assert!(
        sa.unconsumed_sys_var_writes[0]
            .sample_write
            .contains("CE#5[6]")
    );
    assert_eq!(
        sa.unconsumed_sys_str_writes
            .iter()
            .map(|s| s.index)
            .collect::<Vec<_>>(),
        vec![95]
    );
    assert_eq!(sa.unconsumed_sys_str_writes[0].write_hits, 1);
    assert!(
        sa.unconsumed_sys_str_writes[0]
            .sample_write
            .contains("CE#5[15]")
    );
    // Informational only: does NOT fail passed_invariants()
    assert!(r.passed_invariants());
    let summary = format_audit_report_human(&r);
    assert!(summary.contains("[unconsumed_sys_w]  Sys[145]"));
    assert!(summary.contains("[unconsumed_syss_w] SysS[ 95]"));
}

#[test]
fn issue149_audit_op102_cancel_modes_and_structural_anomalies() {
    let mut r = AuditReport::default();
    let cmds = [
        // 1. cancel=0 with 421[0] + standard 401[2..=3] -> clean branch_421
        cmd(102, vec![0x02], vec!["Yes", "No"], None),
        cmd(401, vec![2], vec![], None),
        cmd(401, vec![3], vec![], None),
        cmd(421, vec![0], vec![], None),
        cmd(499, vec![], vec![], None),
        // 2. cancel=1 (Disallow) -> clean disallow
        cmd(102, vec![0x12], vec!["Start", "Load"], None),
        cmd(401, vec![2], vec![], None),
        cmd(401, vec![3], vec![], None),
        cmd(499, vec![], vec![], None),
        // 3. cancel=3 (cnt+1 = last option on 2 choices) -> clean select_last_option
        cmd(102, vec![0x32], vec!["Heal", "Nothing"], None),
        cmd(401, vec![2], vec![], None),
        cmd(401, vec![3], vec![], None),
        cmd(499, vec![], vec![], None),
        // 4. cancel=2 (first option on 2 choices) -> clean select_option
        cmd(102, vec![0x22], vec!["No", "Yes"], None),
        cmd(401, vec![2], vec![], None),
        cmd(401, vec![3], vec![], None),
        cmd(499, vec![], vec![], None),
        // 5. Anomalies: cancel=0 without 421, cancel > cnt+1, all-empty, unhandled high flags
        cmd(102, vec![0x02], vec!["A", "B"], None),
        cmd(401, vec![2], vec![], None),
        cmd(401, vec![3], vec![], None),
        cmd(499, vec![], vec![], None),
        cmd(102, vec![0x75], vec!["1", "2", "3", "4", "5"], None),
        cmd(401, vec![2], vec![], None),
        cmd(499, vec![], vec![], None),
        cmd(102, vec![0x00], vec!["", ""], None),
        cmd(421, vec![0], vec![], None),
        cmd(499, vec![], vec![], None),
        cmd(102, vec![0x812], vec!["X", "Y"], None),
        cmd(401, vec![2], vec![], None),
        cmd(499, vec![], vec![], None),
    ];
    audit_command_list(
        &mut r,
        "Choice102Audit.zip",
        "CE#1",
        &cmds,
        GameAuditContext::default(),
        None,
    );

    let modes = &r.param_domain_audit.choice_102_cancel_modes;
    assert_eq!(modes.get("cancel=0:branch_421").map(|u| u.hits), Some(2));
    assert_eq!(modes.get("cancel=0:no_421").map(|u| u.hits), Some(1));
    assert_eq!(modes.get("cancel=1:disallow").map(|u| u.hits), Some(2));
    assert_eq!(
        modes.get("cancel=cnt+1:select_last_option").map(|u| u.hits),
        Some(1)
    );
    assert_eq!(
        modes.get("cancel=2..=cnt:select_option").map(|u| u.hits),
        Some(1)
    );
    assert_eq!(
        modes.get("cancel>cnt+1:out_of_range").map(|u| u.hits),
        Some(1)
    );

    let fb = &r.param_domain_audit.silent_fallbacks;
    assert_eq!(fb.get("op102:cancel0_without_421").map(|u| u.hits), Some(1));
    assert_eq!(
        fb.get("op102:cancel_nibble_gt_count_plus_1")
            .map(|u| u.hits),
        Some(1)
    );
    assert_eq!(fb.get("op102:all_empty_options").map(|u| u.hits), Some(1));
    assert_eq!(
        fb.get("op102:unhandled_high_flags").map(|u| u.hits),
        Some(1)
    );
    assert!(!fb.contains_key("op102:nonstandard_401_arg"));

    let summary = format_audit_report_human(&r);
    assert!(summary.contains("op=102 choice cancel modes"));
}
