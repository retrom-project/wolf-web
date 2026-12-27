use super::*;
use crate::audit::tables::is_wolf_core_handled_pro_1000_submode;

#[test]
fn proactive_inline_image_tag_stripping_and_malformed_detection() {
    let mut vfs = WolfVfs::new();
    for (path, bytes) in [
        ("Data/Pic/Test.jpg", vec![0xFF, 0xD8, 0xFF]),
        ("Data/Pic/Sheet.png", vec![0x89, b'P', b'N', b'G']),
        ("Data/Pic/Anim.png", vec![0x89, b'P', b'N', b'G']),
    ] {
        vfs.mount_loose_bytes(path, bytes, "test", wolf_vfs::MountPriority::Loose)
            .expect("mount loose file");
    }

    let mut report = AuditReport::default();
    let mut asset_ctx = AssetAuditContext::new("InlineTags.zip", &vfs, TextEncoding::Utf8);
    let cmds = [
        // Valid `<CUT>`, `<DIV>`, `<ANIME>` pointing to existing VFS assets -> ZERO false missing!
        cmd(
            101,
            vec![],
            vec![concat!(
                r"\img[<CUT/X10-50/Y20-80>Pic/Test.jpg]",
                r"\imgS[<DIV/X3/Y4/5>Pic/Sheet.png]",
                r"\img[<ANIME/X3/Y5/12>Pic/Anim.png]",
                r"\img[<DIV/X3/Y4/\v[0]>Pic/Sheet.png]",
            )],
            None,
        ),
        // Valid `<DIV>` pointing to a genuinely missing asset -> caught with stripped path!
        cmd(
            101,
            vec![],
            vec![r"\img[<DIV/X2/Y2/1>Pic/Missing.png]"],
            None,
        ),
        // Malformed and unknown `<...>` tags -> flagged in `malformed_inline_image_tags`, NOT false missing files
        cmd(
            101,
            vec![],
            vec![concat!(
                r"\img[<ANIME/X3/Y5/S12>Pic/Anim.png]",
                r"\img[<DIV/X3/Y4/99>Pic/Sheet.png]",
                r"\img[<CUT/X50-10/Y0-20>Pic/Test.jpg]",
                r"\img[<UNKNOWN/X1>Pic/Test.jpg]",
                r"\img[<DIV/X3/Y4/1",
            )],
            None,
        ),
    ];
    audit_command_list(
        &mut report,
        "InlineTags.zip",
        "CE#1",
        &cmds,
        GameAuditContext::default(),
        Some(&mut asset_ctx),
    );

    // Existing assets behind `<CUT>`/`<DIV>`/`<ANIME>` (including dynamic `\v[0]`) resolved cleanly!
    assert_eq!(report.asset_audit.missing_inline_icons.len(), 1);
    assert_eq!(
        report.asset_audit.missing_inline_icons[0].asset_path,
        "Pic/Missing.png"
    );
    assert_eq!(
        report.asset_audit.missing_inline_icons[0].category,
        "inline_image"
    );

    // Valid tags recorded in `inline_image_tags`
    let valid_tags = &report.rich_text_audit.inline_image_tags;
    assert_eq!(valid_tags["inline_img:<CUT/X..-../Y..-..>"].hits, 1);
    assert_eq!(valid_tags["inline_img:<DIV/X../Y../..>"].hits, 2);
    assert_eq!(valid_tags["inline_img:<ANIME/X../Y../..>"].hits, 1);
    assert_eq!(valid_tags["inline_img:dynamic:<DIV>"].hits, 1);

    // Malformed / unknown tags flagged cleanly
    let bad_tags = &report.rich_text_audit.malformed_inline_image_tags;
    assert!(
        bad_tags.contains_key("malformed:<ANIME>:invalid_syntax"),
        "{bad_tags:?}"
    );
    assert!(
        bad_tags.contains_key("malformed:<DIV>:cell_out_of_range"),
        "{bad_tags:?}"
    );
    assert!(
        bad_tags.contains_key("malformed:<CUT>:non_positive_extent"),
        "{bad_tags:?}"
    );
    assert!(bad_tags.contains_key("unknown:<UNKNOWN>"), "{bad_tags:?}");

    let summary = format_audit_report_human(&report);
    assert!(summary.contains("inline_img:<ANIME/X../Y../..>"));
    assert!(summary.contains("[rt_inline_img_malformed] unknown:<UNKNOWN>"));
}

fn build_proactive_media_sysdb() -> Database {
    Database {
        version: 0xC3,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            // Type 0: Map settings (fields: 0=str, 1=bgm_sel, 2=bgs_sel, 3=int, 4=int, 5=bgm_file, 6=bgs_file)
            wolf_data::DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002, 1003, 2001, 2002],
                rows: vec![wolf_data::DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![-3, 0, 0, 0],
                    strings: vec![ws("MapData/Map000.mps"), ws("BGM/explicit.mp3"), ws("")],
                }],
            },
            // Type 1: BGM
            wolf_data::DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000],
                rows: vec![wolf_data::DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws("BGM/town.mid")],
                }],
            },
            // Type 2: BGS
            wolf_data::DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000],
                rows: vec![wolf_data::DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws("BGS/rain.wav")],
                }],
            },
            // Type 3: SE
            wolf_data::DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000],
                rows: vec![wolf_data::DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws("SE/exotic.ape")],
                }],
            },
        ],
        terminator: 0xC3,
    }
}

#[test]
fn proactive_audio_codec_and_video_container_compat_audit() {
    let mut vfs = WolfVfs::new();
    for path in [
        "Data/BGM/theme.ogg",
        "Data/BGM/hq.flac.wolfx",
        "Data/BGM/modern.opus",
        "Data/BGM/aac_track.m4a",
        "Data/BGM/audio_mp4.mp4",
        "Data/BGM/legacy.wma",
        "Data/SE/retro.aiff",
        "Data/Movie/intro.mp4",
        "Data/Movie/ending.webm.wolfx",
        "Data/Movie/win_cutscene.wmv",
        "Data/Movie/old_op.avi",
    ] {
        vfs.mount_loose_bytes(path, vec![0], "test", wolf_vfs::MountPriority::Loose)
            .expect("mount loose file");
    }

    let mut report = AuditReport::default();
    audit_vfs_media_codecs(&mut report, "MediaGame.zip", &vfs);

    // SysDB with Map BGM (-3 explicit .mp3, row 0 .mid) and SysDB BGM/BGS/SE (.mid, .wav, .ape)
    let sys_db = build_proactive_media_sysdb();
    audit_sysdb_audio(&mut report.audio_codec_audit, "MediaGame.zip", &sys_db);

    // Script commands: op=140 explicit file (.aac & .wma), op=150 video (.m4v & .ogv), inline \se
    let cmds = [
        cmd(
            140,
            vec![0x0200_0000, 0, 0, 0, 100, 100],
            vec!["BGM/adts.aac"],
            None,
        ),
        cmd(
            140,
            vec![0x0200_0020, 0, 0, 0, 100, 100],
            vec!["SE/legacy.wma"],
            None,
        ),
        cmd(
            101,
            vec![],
            vec![r"\se[<VOL=80/FREQ=100>SE/voice.ogg]Hello"],
            None,
        ),
        cmd(
            150,
            vec![0x0000, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["Movie/cut.m4v"],
            None,
        ),
        cmd(
            150,
            vec![0x0000, 2, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["<CUT/X0-320/Y0-240>Movie/theora.ogv"],
            None,
        ),
    ];
    audit_command_list(
        &mut report,
        "MediaGame.zip",
        "CE#5",
        &cmds,
        GameAuditContext::default(),
        None,
    );

    let aca = &report.audio_codec_audit;
    for ext in [
        "ogg", "flac", "opus", "m4a", "mp4", "mp3", "mid", "wav", "aac",
    ] {
        assert!(
            aca.supported_extensions.contains_key(ext),
            "missing supported audio ext {ext}: {:?}",
            aca.supported_extensions.keys().collect::<Vec<_>>()
        );
    }
    assert!(aca.has_unsupported());
    for ext in ["wma", "aiff", "ape"] {
        assert!(
            aca.unsupported_extensions.contains_key(ext),
            "missing unsupported audio ext {ext}"
        );
    }
    assert!(aca.supported_by_source.contains_key("map_bgm:mp3"));
    assert!(aca.supported_by_source.contains_key("map_bgs:wav"));
    assert!(aca.supported_by_source.contains_key("sysdb_bgm:mid"));
    assert!(aca.supported_by_source.contains_key("op140:aac"));
    assert!(aca.supported_by_source.contains_key("rt_se:ogg"));
    assert!(aca.unsupported_by_source.contains_key("op140:wma"));
    assert!(aca.unsupported_by_source.contains_key("sysdb_se:ape"));

    let vca = &report.video_compat_audit;
    for ext in ["mp4", "webm", "m4v", "ogv"] {
        assert!(
            vca.browser_native.contains_key(ext),
            "missing supported video ext {ext}"
        );
    }
    assert!(vca.browser_native_by_source.contains_key("op150:ogv"));
    // `Data/BGM/audio_mp4.mp4` must NOT be counted as video!
    assert_eq!(vca.browser_native["mp4"].hits, 1);
    assert!(vca.has_incompatible());
    for ext in ["wmv", "avi"] {
        assert!(
            vca.browser_incompatible.contains_key(ext),
            "missing incompatible video ext {ext}"
        );
    }
    assert!(!vca.browser_incompatible.contains_key("ogv"));

    let summary = format_audit_report_human(&report);
    assert!(summary.contains("[unsupported_audio] .wma"));
    assert!(summary.contains("[browser_incompatible_video] .wmv"));
    assert!(summary.contains("[browser_incompatible_video] .avi"));
    assert!(summary.contains("[video_browser_native] .ogv"));
}

fn build_cmp3x_sysdb() -> Database {
    use wolf_data::{DatabaseRow, DatabaseType};

    let empty_ty = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![],
        rows: vec![],
    };
    let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_ty()).collect();
    types[0] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000, 1000, 1001, 1002],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![-1, -1, 3],
            strings: vec![ws("MapData/Map000.mps")],
        }],
    };
    types[9] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![],
            strings: vec![ws("CharaChip/shadow.png")],
        }],
    };
    Database {
        version: 0x05,
        compressed: false,
        is_utf8: true,
        had_guidelines_notice: false,
        types,
        terminator: 0xC3,
    }
}

#[test]
fn cmp3x_permanent_static_audit_rules_cover_differential_classes() {
    use wolf_vfs::MountPriority;

    let mut report = AuditReport::default();
    let game = "Cmp3xSuite.zip";

    // 1. Pre-bundled `Save/*` COW files & `common.sav`/`common.save` classification parity
    assert_eq!(
        classify_save_store_path("Save/common.sav"),
        "system_snapshot_basename"
    );
    assert_eq!(
        classify_save_store_path("Save/common.save"),
        "settings_basename"
    );
    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes(
        "Save/SaveData99.sav",
        b"cfg".to_vec(),
        "test",
        MountPriority::Loose,
    )
    .unwrap();
    vfs.mount_loose_bytes(
        "CharaChip/shadow.png",
        b"png".to_vec(),
        "test",
        MountPriority::Loose,
    )
    .unwrap();
    for entry in vfs.entries() {
        let norm = entry.path.replace('\\', "/");
        if norm.to_ascii_lowercase().starts_with("save/") {
            let cls = classify_save_store_path(&norm);
            report
                .save_target_audit
                .prebundled_save_files
                .entry(cls.to_owned())
                .or_default()
                .record(game, || format!("{game}:vfs:{norm}"));
            report
                .wolf3x_compat_audit
                .signals
                .entry(format!("vfs:prebundled_save:{cls}"))
                .or_default()
                .record(game, || format!("{game}:vfs:{norm}"));
        }
    }

    // 2. SysDB[0] looping map (`field 3 = 3`) & SysDB[9] shadow sheet
    let sys_db = build_cmp3x_sysdb();
    let mut asset_ctx = AssetAuditContext::new(game, &vfs, TextEncoding::Utf8);
    audit_sysdb_cmp3x_features(&mut report, &mut asset_ctx, game, &sys_db);

    // 3. Commands exercising all cmp-3x universal classes:
    //    - op=123 mode=4 hold-tick polling + extended pad 318
    //    - op=150 Move (`operation=1`) with non-zero pattern (`args[5]=3`)
    //    - op=250 dynamic `\udb[...]` name selector
    //    - op=300 dynamic name call
    //    - op=121 write Sys[52] & read Sys[84] on non-standard HD screen
    //    - op=112 read SysS[19] (third-party runtime ID = "" in Game.exe) & SysS[1]
    //    - op=101 `\f+[-2]` relative font size delta
    let cmds = [
        cmd(123, vec![2_000_000, 0x0004_1200, 318], vec![], None),
        cmd(
            150,
            vec![0x0001, 10, 0, 1, 1, 3, 255, 0, 0, 100, 0],
            vec![],
            None,
        ),
        cmd(
            250,
            vec![0, 0, 0, 0x0001_1200, 2_000_001],
            vec!["", r"\udb[0:0:0]"],
            None,
        ),
        cmd(300, vec![0, 0], vec![r"\s[1]"], None),
        cmd(121, vec![9_000_052, 130, 0, 0], vec![], None),
        cmd(121, vec![2_000_002, 9_000_084, 0, 0], vec![], None),
        cmd(112, vec![1, 9_900_019, 0], vec![""], None),
        cmd(112, vec![1, 9_900_001, 0], vec!["Z"], None),
        cmd(101, vec![], vec![r"\f+[-2]Small text\f+[2]Normal"], None),
        cmd(124, vec![2_000_003, 0x3000, 28], vec![], None),
    ];
    let game_ctx = GameAuditContext {
        is_nonstandard_screen_class: true,
        ..GameAuditContext::default()
    };
    audit_command_list(&mut report, game, "CE#1", &cmds, game_ctx, None);
    record_cmp3x_game_signals(&mut report, game, game_ctx);
    report.finalize_derived_audits();

    assert!(
        report.passed_invariants(),
        "{:?}",
        report.param_domain_audit.violations
    );
    assert!(report.param_domain_audit.silent_fallbacks.is_empty());
    // SysS[19] is zero_default_handled & Sys[5..=6, 26..=27] are populated/write_consumed
    assert_eq!(classify_wolf_core_sys_str(19), "zero_default_handled");
    assert_eq!(classify_wolf_core_sys_var(5), "populated");
    assert_eq!(classify_wolf_core_sys_var(26), "populated");
    assert_eq!(classify_wolf_core_sys_var_write(6), "write_consumed");
    assert_eq!(classify_wolf_core_sys_var_write(27), "write_consumed");
    assert!(
        report
            .system_var_audit
            .uninitialized_sys_str_reads
            .is_empty(),
        "SysS[19] must not trigger uninit_syss warning: {:?}",
        report.system_var_audit.uninitialized_sys_str_reads
    );
    assert_eq!(
        report.rich_text_audit.controls_by_status["rendered:\\f+[]"].hits,
        2
    );
    assert!(
        report
            .param_domain_audit
            .gamepad_button_checks
            .contains_key("123:pad_318")
    );
    for sig in [
        "vfs:prebundled_save:settings_basename",
        "sysdb0:looping_map:mode=3",
        "sysdb9:shadow_sheet",
        "op123:mode4_hold_ticks:pad",
        "op123:pad_ext_317_320",
        "op150:move_pattern_div",
        "op250:dynamic_name_selector_escape",
        "op300:dynamic_name_call",
        "sys52_57:binding_write",
        "syss1_6:label_read",
        "sys84:nonstandard_screen_class",
        "rich_text:font_size_delta",
        "op124:0x3000_sel28_triggered_event",
    ] {
        assert!(
            report.wolf3x_compat_audit.signals.contains_key(sig),
            "missing expected cmp3x signal {sig}: {:?}",
            report
                .wolf3x_compat_audit
                .signals
                .keys()
                .collect::<Vec<_>>()
        );
    }
    let summary = format_audit_report_human(&report);
    assert!(summary.contains("WOLF 3.x Differential Compatibility Signals (cmp-3x:"));
    assert!(summary.contains("[cmp3x_signal] sysdb0:looping_map:mode=3"));
    assert!(summary.contains("[prebundled_save] settings_basename"));
}

#[test]
fn compat_regression_scan_detects_shadow_query_pro1002_and_expanded_touch() {
    use wolf_data::{
        Map, MapEvent, Page, PageConditions, PageGraphic, PageMovement, Span, WolfString,
    };

    let wstr = |s: &str| {
        WolfString::from_raw(
            s.as_bytes().to_vec(),
            Span::default(),
            TextEncoding::Utf8,
            true,
        )
    };
    let make_touch_event = |id: u32, x: u32, y: u32, col: (u8, u8), flags: u8| MapEvent {
        span: Span::default(),
        id,
        name: wstr(&format!("NPC{id}")),
        x,
        y,
        pages: vec![Page {
            span: Span::default(),
            graphic: PageGraphic {
                tile_id: -1,
                name: WolfString::empty(Span::default(), TextEncoding::Utf8),
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions::from_bytes(vec![3u8; 37]),
            movement: PageMovement::from_bytes([3, 3, 3, 0]),
            flags,
            route_flags: 0,
            routes: vec![],
            commands: vec![
                cmd(124, vec![1_600_010, 0x1000, -1, 8], vec![], None),
                cmd(1000, vec![2], vec!["Save/A.sav", "Save/B.sav"], None),
                cmd(1000, vec![3], vec!["Save/A.sav"], None),
                cmd(1000, vec![4], vec!["Save/shot.png"], None),
                cmd(1000, vec![5, 50], vec![], None),
                cmd(1000, vec![9, 500, 120], vec![], None),
                cmd(1002, vec![], vec![], None),
            ],
            features_count: 3,
            shadow_graphic: 1,
            collision_width: col.0,
            collision_height: col.1,
            page_transfer: None,
            extra_features: vec![],
        }],
    };

    let map = Map {
        version: 101,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: wstr("TestMap"),
        tileset: 0,
        width: 20,
        height: 20,
        unknown: None,
        layers: 3,
        tiles: None,
        tiles_span: Span::default(),
        events: vec![
            // Two nearby solid expanded PlayerTouch NPCs (`exp=(3,3)`): overlap at dist 3 tiles (6 <= 3+3+2).
            make_touch_event(1, 5, 5, (3, 3), 0x23),
            make_touch_event(2, 8, 5, (3, 3), 0x23),
            // Through-flag (`0x08`) event must NOT count as solid expanded PlayerTouch.
            make_touch_event(3, 6, 5, (3, 3), 0x08),
            // Half-shifted (`0x40`) solid visual event stacked above a floor PlayerTouch event.
            {
                let mut ev = make_touch_event(4, 11, 4, (0, 0), 0x23);
                ev.pages[0].graphic.name = wstr("");
                ev.pages[0].commands.clear();
                ev
            },
            {
                let mut ev = make_touch_event(5, 11, 4, (0, 0), 0x63);
                ev.pages[0].conditions.trigger = 0;
                ev.pages[0].graphic.name = wstr("CharaChip/kabejiri.png");
                ev.pages[0].commands.clear();
                ev
            },
        ],
    };

    let vfs = WolfVfs::new();
    let mut report = AuditReport::default();
    let mut asset_ctx = AssetAuditContext::new("CompatScan.zip", &vfs, TextEncoding::Utf8);
    audit_map(
        &mut report,
        "CompatScan.zip",
        "MapData/Map001.mps",
        &map,
        None,
        GameAuditContext::default(),
        &mut asset_ctx,
    );
    report.finalize_derived_audits();

    assert!(report.passed_invariants());
    assert!(report.param_domain_audit.silent_fallbacks.is_empty());
    assert_eq!(
        report.wolf3x_compat_audit.signals["op124:0x1000_sel8_shadow_graphic"].hits,
        3
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["op1000:pro_file_copy"].hits,
        3
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["op1000:pro_file_delete"].hits,
        3
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["op1000:pro_screenshot_png"].hits,
        3
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["op1000:pro_freeze_ms"].hits,
        3
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["op1000:pro_gamepad_vibration"].hits,
        3
    );
    assert!(is_wolf_core_handled_pro_1000_submode(4));
    assert!(is_wolf_core_handled_pro_1000_submode(9));
    assert!(!is_wolf_core_handled_pro_1000_submode(6));
    assert!(!is_wolf_core_handled_pro_1000_submode(7));
    assert!(!is_wolf_core_handled_pro_1000_submode(8));
    assert_eq!(
        report.wolf3x_compat_audit.signals["op1002:pro_force_abort_main"].hits,
        3
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["map_event:expanded_solid_player_touch"].hits,
        2
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["map_event:overlapping_expanded_player_touch"].hits,
        1
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["map_event:half_shifted_solid_above_player_touch"].hits,
        1
    );
}

#[test]
fn compat_regression_scan_detects_parallel_default_zero_and_rich_text_txt_collision() {
    use wolf_data::{MapEvent, PageCondition, PageConditions, PageGraphic, PageMovement};

    let wstr = |s: &str| WolfString {
        span: Span::default(),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    };
    let mut conds = [PageCondition {
        op: 0,
        var: 0,
        value: 0,
    }; 4];
    conds[0] = PageCondition {
        op: 49,
        var: 1_000_000,
        value: 0,
    };
    let map = Map {
        version: 0x67,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: wstr("Map133"),
        tileset: 0,
        width: 10,
        height: 10,
        unknown: None,
        layers: 3,
        tiles: None,
        tiles_span: Span::default(),
        events: vec![MapEvent {
            span: Span::default(),
            id: 1,
            name: wstr("Enemy_TEST"),
            x: 7,
            y: 6,
            pages: vec![Page {
                span: Span::default(),
                graphic: PageGraphic {
                    tile_id: -1,
                    name: wstr("CharaChip/mons98.png"),
                    direction: 2,
                    frame: 0,
                    opacity: 255,
                    render_mode: 0,
                },
                conditions: PageConditions {
                    trigger: 2,
                    conditions: conds,
                    raw: vec![0; 37],
                },
                movement: PageMovement {
                    animation_speed: 2,
                    move_speed: 3,
                    move_frequency: 3,
                    move_type: 0,
                },
                flags: 0x2b,
                route_flags: 0,
                routes: Vec::new(),
                commands: Vec::new(),
                features_count: 4,
                shadow_graphic: 0,
                collision_width: 0,
                collision_height: 0,
                page_transfer: None,
                extra_features: Vec::new(),
            }],
        }],
    };
    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes(
        "Add/talk.txt",
        b"[1_\\c[16]foo\\c[0]]\r\n[16]\r\nTEXT>L>hi\r\n".to_vec(),
        "test",
        wolf_vfs::MountPriority::Loose,
    )
    .unwrap();
    let mut report = AuditReport::default();
    let mut asset_ctx = AssetAuditContext::new("CompatScan.zip", &vfs, TextEncoding::Utf8);
    audit_map(
        &mut report,
        "CompatScan.zip",
        "MapData/Map133.mps",
        &map,
        None,
        GameAuditContext::default(),
        &mut asset_ctx,
    );
    audit_vfs_txt_rich_text_collisions(&mut report, "CompatScan.zip", &vfs, TextEncoding::Utf8);
    report.finalize_derived_audits();

    assert_eq!(
        report.wolf3x_compat_audit.signals["map_event:parallel_page_default_zero_self_cond"].hits,
        1
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["vfs_txt:section_tag_collides_with_rich_text_code"].hits,
        1
    );
}

#[test]
fn audit_flags_op150_map_relative_then_absolute_move() {
    let cmds = vec![
        // `PicParallaxe`: SHOW map_relative -> MOVE absolute (should trigger)
        cmd(
            150,
            vec![
                0x0200_0010,
                -999_998,
                0,
                1,
                1,
                1,
                255,
                0,
                0,
                200,
                0,
                1_600_005,
            ],
            vec![],
            None,
        ),
        cmd(
            150,
            vec![1, -999_998, 0, 0, 0, 1, 255, 0, 0, 100, 0],
            vec![],
            None,
        ),
        // SHOW map_relative -> MOVE relative (`0x10001`, should NOT trigger)
        cmd(
            150,
            vec![0x0200_0000, 50, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["a.png"],
            None,
        ),
        cmd(
            150,
            vec![0x0001_0001, 50, 0, 0, 0, 1, 255, 10, 20, 100, 0],
            vec![],
            None,
        ),
    ];
    let mut report = AuditReport::default();
    audit_command_list(
        &mut report,
        "Parallax.zip",
        "CE#358",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    report.finalize_derived_audits();
    assert_eq!(
        report.wolf3x_compat_audit.signals["op150:map_relative_then_absolute_move"].hits,
        1
    );
}

#[test]
fn audit_flags_op211_inside_parallel_events() {
    let cmds = vec![
        cmd(211, vec![500_263, 0], vec![], None),
        cmd(211, vec![12, 0], vec![], None),
    ];
    let mut report = AuditReport::default();
    let par_ce = GameAuditContext {
        trigger_kind: "ce_parallel_if",
        ..GameAuditContext::default()
    };
    let call_ce = GameAuditContext {
        trigger_kind: "ce_call",
        ..GameAuditContext::default()
    };
    let par_map = GameAuditContext {
        in_map_event: true,
        trigger_kind: "map_parallel",
        ..GameAuditContext::default()
    };
    audit_command_list(&mut report, "Game.zip", "CE#260", &cmds, par_ce, None);
    audit_command_list(&mut report, "Game.zip", "CE#10", &cmds, call_ce, None);
    audit_command_list(
        &mut report,
        "Game.zip",
        "Map1:Ev#2p0",
        &cmds[..1],
        par_map,
        None,
    );
    report.finalize_derived_audits();
    assert_eq!(
        report.wolf3x_compat_audit.signals["op211:parallel_reserve_event"].hits,
        3
    );
}

#[test]
fn audit_flags_op160_missing_transition_mask_and_op102_count_mismatch() {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes(
        "Data/Picture/ok_mask.png",
        b"png".to_vec(),
        "test",
        wolf_vfs::MountPriority::Loose,
    )
    .unwrap();

    // Build a SysDB with 12 types so type 11 (Transition Masks) has:
    // - row 0: existing image "Picture/ok_mask.png"
    // - row 1: missing image "Picture/missing_mask.png"
    // - row 2: empty/unresolved path ""
    let mut types = (0..11)
        .map(|_| DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![],
            rows: vec![],
        })
        .collect::<Vec<_>>();
    types.push(DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![
            DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("Picture/ok_mask.png")],
            },
            DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("Picture/missing_mask.png")],
            },
            DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("")],
            },
        ],
    });
    let sys_db = Database {
        version: 0xC3,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types,
        terminator: 0xC1,
    };

    let mut asset_ctx = AssetAuditContext::new("TransitionAndChoice.zip", &vfs, TextEncoding::Utf8);
    asset_ctx.load_sysdb_transition_masks(&sys_db);

    let cmds = vec![
        cmd(160, vec![-1, 30], vec![], None), // fade: OK
        cmd(160, vec![0, 30], vec![], None),  // row 0: existing mask -> OK
        cmd(160, vec![1, 30], vec![], None),  // row 1: missing file -> flagged
        cmd(160, vec![2, 30], vec![], None),  // row 2: empty path -> flagged
        cmd(160, vec![5, 30], vec![], None),  // row 5: OOB unresolved -> flagged
        // op=102 valid 8 options (`flags = 0x08`, 8 strings) -> NOT flagged
        cmd(
            102,
            vec![0x08],
            vec!["O0", "O1", "O2", "O3", "O4", "O5", "O6", "O7"],
            None,
        ),
        // op=102 mismatched (`flags = 0x13` count_nibble=3, 8 strings) -> flagged
        cmd(
            102,
            vec![0x13],
            vec!["O0", "O1", "O2", "O3", "O4", "O5", "O6", "O7"],
            None,
        ),
    ];

    let mut report = AuditReport::default();
    audit_command_list(
        &mut report,
        "TransitionAndChoice.zip",
        "CE#10",
        &cmds,
        GameAuditContext::default(),
        Some(&mut asset_ctx),
    );
    report.finalize_derived_audits();

    let missing_masks: Vec<_> = report
        .asset_audit
        .missing_static_files
        .iter()
        .filter(|m| m.category == "transition_mask_160")
        .collect();
    assert_eq!(missing_masks.len(), 3, "got {missing_masks:?}");
    assert!(
        missing_masks
            .iter()
            .any(|m| m.asset_path == "Picture/missing_mask.png")
    );
    assert!(
        missing_masks
            .iter()
            .any(|m| m.asset_path == "SysDB[11][2][0] (unresolved)")
    );
    assert!(
        missing_masks
            .iter()
            .any(|m| m.asset_path == "SysDB[11][5][0] (unresolved)")
    );
    assert_eq!(
        report.param_domain_audit.silent_fallbacks["op102:count_nibble_strings_mismatch"].hits,
        1
    );
}

#[test]
fn issue_triage_audit_rules_surface_touch_mouse_sim_save_under_freeze_and_op105() {
    let cmds = vec![
        cmd(105, vec![], vec![], None),
        cmd(123, vec![1_600_000, 0x603], vec![], None),
        cmd(123, vec![1_600_001, 0x508], vec![], None),
        cmd(123, vec![1_600_002, 0x708], vec![], None),
        cmd(125, vec![0x2000_0009, 10, 20], vec![], None),
        cmd(161, vec![], vec![], None),
        cmd(220, vec![0, 1], vec![], None), // Save while op=161 freeze is active -> flagged
        cmd(162, vec![], vec![], None),
        cmd(220, vec![0, 2], vec![], None), // Save after op=162 unfreeze -> NOT flagged
    ];
    let mut report = AuditReport::default();
    audit_command_list(
        &mut report,
        "IssueTriage.zip",
        "CE#72",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    report.finalize_derived_audits();

    let sigs = &report.wolf3x_compat_audit.signals;
    assert_eq!(sigs["op105:force_stop_message"].hits, 1);
    assert_eq!(sigs["op123:pov_dpad_device_0x500"].hits, 1);
    assert_eq!(sigs["op123:touch_device_0x600"].hits, 1);
    assert_eq!(sigs["op125:mouse_simulate_mode2"].hits, 1);
    assert_eq!(sigs["op220:save_under_op161_freeze"].hits, 1);
    assert_eq!(
        report.param_domain_audit.silent_fallbacks["123:unknown_device=0x0700"].hits,
        1
    );
}

#[test]
fn issue_101_audit_domain_table_covers_151_160_240_242_252_255_257_270() {
    let cmds = vec![
        cmd(151, vec![1], vec![], None),
        cmd(160, vec![0, -5], vec![], None),
        cmd(240, vec![1], vec![], None),
        cmd(241, vec![], vec![], None),
        cmd(242, vec![1, 2, 3], vec![], None),
        cmd(252, vec![0, 0, 0, 0x5100, 0], vec![], None),
        cmd(255, vec![0, 0, 0, 0x2000], vec![], None),
        cmd(256, vec![0, -1, 0, 0, 5], vec!["a.csv"], None),
        cmd(257, vec![0, 0, 0, 0x5000], vec![], None),
        cmd(270, vec![0xB4], vec![], None),
    ];
    let mut report = AuditReport::default();
    audit_command_list(
        &mut report,
        "Domain101.zip",
        "CE#1",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    report.finalize_derived_audits();

    let viols = &report.param_domain_audit.violations;
    for op in [151, 160, 240, 241, 242, 256] {
        assert!(
            viols.iter().any(|v| v.opcode == op),
            "expected domain violation for op={op}, got {viols:?}"
        );
    }
    let fallbacks = &report.param_domain_audit.silent_fallbacks;
    for key in [
        "252:non_mutable_bank=1",
        "252:unknown_mode=5",
        "255:unknown_mode=0x2000",
        "257:unknown_mode=5",
        "270:unknown_special_subop=0xb",
    ] {
        assert_eq!(
            fallbacks.get(key).map_or(0, |b| b.hits),
            1,
            "expected silent fallback {key}"
        );
    }
}

#[test]
fn audit_detects_passable_decide_adjacent_to_solid_decide_map_events() {
    use wolf_data::{MapEvent, PageCondition, PageConditions, PageGraphic, PageMovement};

    let wstr = |s: &str| WolfString {
        span: Span::default(),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    };
    let conds = PageConditions {
        trigger: 0,
        conditions: [PageCondition {
            op: 32,
            var: 1_000_000,
            value: 0,
        }; 4],
        raw: vec![0; 37],
    };
    let mv = PageMovement {
        animation_speed: 3,
        move_speed: 3,
        move_frequency: 3,
        move_type: 0,
    };
    let map = Map {
        version: 100,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: wstr("Map007"),
        tileset: 0,
        width: 20,
        height: 15,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 300]),
        tiles_span: Span::default(),
        events: vec![
            MapEvent {
                span: Span::default(),
                id: 11,
                name: wstr("Fairy"),
                x: 10,
                y: 9,
                pages: vec![Page {
                    span: Span::default(),
                    graphic: PageGraphic {
                        tile_id: -1,
                        name: wstr(""),
                        direction: 2,
                        frame: 1,
                        opacity: 255,
                        render_mode: 0,
                    },
                    conditions: conds.clone(),
                    movement: mv,
                    flags: 35,
                    route_flags: 2,
                    routes: vec![],
                    commands: vec![cmd(0, vec![], vec![], None)],
                    features_count: 3,
                    shadow_graphic: 0,
                    collision_width: 0,
                    collision_height: 0,
                    page_transfer: None,
                    extra_features: vec![],
                }],
            },
            MapEvent {
                span: Span::default(),
                id: 12,
                name: wstr("Door"),
                x: 10,
                y: 10,
                pages: vec![Page {
                    span: Span::default(),
                    graphic: PageGraphic {
                        tile_id: -1,
                        name: wstr("CharaChip/door.png"),
                        direction: 2,
                        frame: 0,
                        opacity: 255,
                        render_mode: 0,
                    },
                    conditions: conds,
                    movement: mv,
                    flags: 36,
                    route_flags: 2,
                    routes: vec![],
                    commands: vec![cmd(121, vec![2_000_015, 1, 0, 512], vec![], None)],
                    features_count: 3,
                    shadow_graphic: 0,
                    collision_width: 0,
                    collision_height: 0,
                    page_transfer: None,
                    extra_features: vec![],
                }],
            },
        ],
    };
    let mut report = AuditReport::default();
    let vfs = WolfVfs::new();
    let mut asset_ctx = AssetAuditContext::new("DoorGame.zip", &vfs, TextEncoding::Utf8);
    audit_map(
        &mut report,
        "DoorGame.zip",
        "MapData/Map007.mps",
        &map,
        None,
        GameAuditContext::default(),
        &mut asset_ctx,
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["map_event:passable_decide_adjacent_to_solid_decide"]
            .hits,
        1
    );
}

#[test]
fn issues_103_107_108_audit_rules_surface_analog_stick_textpic_backslash_n_and_wolfx() {
    let cmds = vec![
        cmd(123, vec![2_000_000, 0x401], vec![], None),
        cmd(123, vec![2_000_001, 0x406], vec![], None),
        cmd(
            122,
            vec![3_000_000, 0x40200],
            vec!["<<LOAD_CHECK_WOLFX_FILE>>Data/Extra"],
            None,
        ),
        cmd(
            150,
            vec![0x20, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec![r"Line1\nLine2"],
            None,
        ),
    ];
    let mut report = AuditReport::default();
    audit_command_list(
        &mut report,
        "IssueSignals.zip",
        "CE#1",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    report.finalize_derived_audits();
    assert_eq!(
        report.wolf3x_compat_audit.signals["op123:analog_stick_device_0x400"].hits,
        2
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["op122:load_check_wolfx_file"].hits,
        1
    );
    assert_eq!(
        report.wolf3x_compat_audit.signals["op150:textpic_literal_backslash_n"].hits,
        1
    );
}

#[test]
fn issues_105_121_122_123_audit_rules_surface_mouse_scale_pattern_qclear_and_empty_112() {
    let cmds = vec![
        // #105: op=125 mode 2 mouse position on a scaled viewport
        cmd(125, vec![0x2000_0009, 240, 60], vec![], None),
        // #121: op=150 Move pattern=0 and pattern=-1; Show undivided/divided pattern=0 and -1
        cmd(
            150,
            vec![1, 10, 0, 0, 0, 0, 255, 0, 0, 100, 0],
            vec![],
            None,
        ),
        cmd(
            150,
            vec![1, 10, 0, 0, 0, -1, 255, 0, 0, 100, 0],
            vec![],
            None,
        ),
        cmd(
            150,
            vec![0, 11, 0, 1, 1, 0, 255, 0, 0, 100, 0],
            vec!["Picture/plain.png"],
            None,
        ),
        cmd(
            150,
            vec![0, 12, 0, 2, 2, 0, 255, 0, 0, 100, 0],
            vec!["Picture/grid.png"],
            None,
        ),
        cmd(
            150,
            vec![0, 13, 0, 2, 2, -1, 255, 0, 0, 100, 0],
            vec!["Picture/grid.png"],
            None,
        ),
        // #122: op=150 queue-clear single & ranged
        cmd(150, vec![3, 20], vec![], None),
        cmd(150, vec![0x0100_0003, 20, 25], vec![], None),
        // #123: op=112 empty RHS (cmp=2,3,4,5) and regex (cmp=6)
        cmd(
            112,
            vec![1, ((2u32 << 28) | 3_000_000) as i32],
            vec![""],
            None,
        ),
        cmd(
            112,
            vec![1, ((3u32 << 28) | 3_000_000) as i32],
            vec![""],
            None,
        ),
        cmd(
            112,
            vec![1, ((6u32 << 28) | 3_000_000) as i32],
            vec!["^Hero-[0-9]+$"],
            None,
        ),
    ];
    let mut report = AuditReport::default();
    let scaled_ctx = GameAuditContext {
        has_scaled_cursor: true,
        base_draw_scale: 2,
        ..GameAuditContext::default()
    };
    audit_command_list(
        &mut report,
        "IssueBatch.zip",
        "CE#1",
        &cmds,
        scaled_ctx,
        None,
    );
    report.finalize_derived_audits();
    let sigs = &report.wolf3x_compat_audit.signals;
    assert_eq!(sigs["op125:mouse_pos_mode2"].hits, 1);
    assert_eq!(sigs["op125:mouse_pos_mode2_scaled"].hits, 1);
    assert_eq!(sigs["op150:move_pattern_zero"].hits, 1);
    assert_eq!(sigs["op150:move_pattern_negative"].hits, 1);
    assert_eq!(sigs["op150:show_file_undivided_pattern_zero"].hits, 1);
    assert_eq!(sigs["op150:show_file_divided_pattern_zero"].hits, 1);
    assert_eq!(sigs["op150:show_file_pattern_negative"].hits, 1);
    assert_eq!(sigs["op150:queue_clear"].hits, 1);
    assert_eq!(sigs["op150:queue_clear_range"].hits, 1);
    assert_eq!(sigs["op112:empty_rhs_cmp2"].hits, 1);
    assert_eq!(sigs["op112:empty_rhs_cmp3"].hits, 1);
    assert_eq!(sigs["op112:regex_cmp6"].hits, 1);
}

#[test]
fn op122_slice_source_and_downstream_dataflow_audit_rules_cover_issues_144_and_145() {
    let cmds = vec![
        // #145: literal, var, DB, and indirect slice sources
        cmd(122, vec![3_000_001, 0x400], vec!["前に一歩"], None),
        cmd(122, vec![3_000_002, 0x401, 3_000_000], vec![], None),
        cmd(122, vec![3_000_003, 0x401, 1_100_000_000], vec![], None),
        cmd(122, vec![3_000_004, 0x302, 2_000_000], vec![], None),
        cmd(122, vec![3_000_005, 0x200], vec!["行1\n行2"], None),
        // #144: downstream append (var + literal_expand), indirect copy, indirect dst, CE arg, op=150
        cmd(122, vec![3_000_010, 0x101, 3_000_002], vec![], None),
        cmd(122, vec![3_000_011, 0x100], vec!["\\s[2]"], None),
        cmd(122, vec![3_000_012, 0x002, 2_000_001], vec![], None),
        cmd(122, vec![2_000_002, 0x011, 3_000_002], vec![], None),
        cmd(210, vec![500_001, 0x10, 3_000_002], vec![""], None),
        cmd(
            150,
            vec![32, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            vec!["\\s[10]"],
            None,
        ),
    ];
    let mut report = AuditReport::default();
    audit_command_list(
        &mut report,
        "SliceAudit.zip",
        "CE#1",
        &cmds,
        GameAuditContext::default(),
        None,
    );
    report.finalize_derived_audits();
    let sigs = &report.wolf3x_compat_audit.signals;
    assert_eq!(sigs["op122:slice_0x400_src_literal"].hits, 1);
    assert_eq!(sigs["op122:slice_0x400_src_var"].hits, 1);
    assert_eq!(sigs["op122:slice_0x400_src_db"].hits, 1);
    assert_eq!(sigs["op122:slice_0x300_src_indirect"].hits, 1);
    assert_eq!(sigs["op122:slice_0x200_src_literal"].hits, 1);
    assert_eq!(sigs["op122:sliced_var_then_append_var"].hits, 1);
    assert_eq!(sigs["op122:sliced_var_then_append_literal_expand"].hits, 1);
    assert_eq!(sigs["op122:sliced_var_then_copy_indirect"].hits, 1);
    assert_eq!(sigs["op122:sliced_var_then_indirect_dst"].hits, 1);
    assert_eq!(sigs["op122:sliced_var_then_ce_arg"].hits, 1);
    assert_eq!(sigs["op122:sliced_var_then_pic150_text"].hits, 1);
}
