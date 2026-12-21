use super::*;

#[test]
fn wave13_op112_regex_branch_op252_op255_and_mapevent_cself_write_compat() {
    use crate::arithmetic::DatabaseKind;
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut lib = ProgramLibrary::new();
    // Helper CE#2 that returns cself[0] = 77 via CommonTail.return_var = 0.
    let ce2 = common_event(
        2,
        "Ret77",
        0,
        0,
        0,
        vec![cmd(121, vec![1_600_000, 77, 0, 0x04], 0, vec![])],
        Some(0),
    );
    lib.register_common_event(&ce2);

    // 1. Program exercising op=112 op==6 regex, op=252 CDB insert/sort, and op=255 XY array.
    let main_prog = ProgramId::Named("wave13_ops".into());
    lib.register_program(
        main_prog.clone(),
        "wave13_ops",
        vec![
            // op=112 with op=6 (0x6000_0000 | 3_000_000 = S[0]) matching `^Hero-[0-9]+$`
            cmd(
                112,
                vec![1, (6u32 << 28 | 3_000_000) as i32],
                0,
                vec!["^Hero-[0-9]+$"],
            ),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_000, 1, 0, 0x04], 1, vec![]),
            cmd(420, vec![], 0, vec![]),
            cmd(121, vec![2_000_000, 2, 0, 0x04], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            // op=252: sort Mutable type 0 rows 0..2 ascending by field 0
            cmd(252, vec![0, 0, 0, 0x3000, 2], 0, vec![]),
            // op=255: write XY[1](3, 4) = 88, then read into V[1]
            cmd(255, vec![1, 3, 4, 0x0000, 88], 0, vec![]),
            cmd(255, vec![1, 3, 4, 0x1000, 2_000_001], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    let cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![1000],
            rows: vec![
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![50],
                    strings: vec![],
                },
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![10],
                    strings: vec![],
                },
            ],
        }],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::Mutable, &cdb, None)
        .unwrap();
    world.globals.set_string(0, "Hero-42".into()).unwrap();

    let mut vm = Vm::default();
    vm.spawn(FiberKind::Main, main_prog, VarContext::default(), &lib)
        .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(0), 1, "op=112 op==6 regex must match");
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        10,
        "op=252 sort via VM must reorder CDB rows"
    );
    assert_eq!(
        world.globals.number(1),
        88,
        "op=255 XY array via VM must round-trip"
    );

    // 2. MapEvent `cself` write Compat degradation across `121`, `123` poll, `124`, and `210` return writeback!
    let cself_prog = ProgramId::Named("map_cself_writes".into());
    lib.register_program(
        cself_prog.clone(),
        "map_cself_writes",
        vec![
            // 121 direct write to `cself[0]`
            cmd(121, vec![1_600_000, 99, 0, 0x04], 0, vec![]),
            // 123 non-wait poll into `cself[1]`
            cmd(123, vec![1_600_001, 0x0010], 0, vec![]),
            // 124 query into `cself[2]`
            cmd(124, vec![1_600_002, 0x3000, 17], 0, vec![]),
            // 210 call CE#2 with return output into `cself[3]` (`has_output = 0x100_0000`)
            cmd(210, vec![500_002, 0x100_0000, 1_600_003], 0, vec![]),
            // Sentinel write to V[9] = 1234 proving execution continued cleanly!
            cmd(121, vec![2_000_009, 1234, 0, 0x04], 0, vec![]),
        ],
    );
    let map_ctx = VarContext {
        map_id: Some(1),
        event_id: Some(5),
        common_event: None,
    };

    // Compat: zero errors, sentinel V[9] == 1234!
    let mut compat_world = WorldState::new();
    compat_world.execution_mode = ExecutionMode::Compat;
    let mut compat_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    compat_vm
        .spawn(FiberKind::Main, cself_prog.clone(), map_ctx, &lib)
        .unwrap();
    compat_vm
        .tick(
            &lib,
            &mut compat_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert_eq!(compat_world.globals.number(9), 1234);

    // Strict: fails immediately on `121` MapEvent `cself[0]` write!
    let mut strict_world = WorldState::new();
    let mut strict_vm = Vm::default();
    strict_vm
        .spawn(FiberKind::Main, cself_prog, map_ctx, &lib)
        .unwrap();
    assert!(
        strict_vm
            .tick(
                &lib,
                &mut strict_world,
                &InputState::default(),
                &mut VmSubsystems::default()
            )
            .is_err()
    );
}

#[test]
fn wave13b_210_compact_literal_args_and_111_short_clauses() {
    let mut lib = ProgramLibrary::new();
    // Callee CE#700: copies cself[0] -> V[0] and cself[5] -> S[0], cself[6] -> S[1], returns 77.
    let callee = common_event(
        700,
        "VoiceHelper",
        1,
        2,
        0,
        vec![
            cmd(121, vec![2_000_000, 1_600_000, 0, 0], 0, vec![]),
            cmd(122, vec![3_000_000, 0x001, 1_600_005], 0, vec![]),
            cmd(122, vec![3_000_001, 0x001, 1_600_006], 0, vec![]),
            cmd(121, vec![1_600_010, 77, 0, 0x04], 0, vec![]),
        ],
        Some(10),
    );
    lib.register_common_event(&callee);

    // Compact WOLF 2.x `op=210` matching GIA CE#397[110]:
    // `flags=0x1011` (`ints=1, strs=1, literals=0b1, has_output=false`), `rest=[42]` (len 1 < 2),
    // literal string 0 in `cmd.strings[1]`.
    let caller_gia = common_event(
        397,
        "CallerGIA",
        0,
        0,
        0,
        vec![
            cmd(
                210,
                vec![500_700, 0x1011, 42],
                0,
                vec!["(", "ep11_007/ep11_007_068"],
            ),
            // Compact mixed call with `ints=1, strs=2, literals=0b01` (str0 literal, str1 var S[5]),
            // `has_output=true` -> `V[2]`, compact `rest=[99, 3_000_005, 2_000_002]` (len 3 < 4).
            cmd(
                210,
                vec![500_700, 0x0100_1021, 99, 3_000_005, 2_000_002],
                0,
                vec!["", "lit0"],
            ),
        ],
        None,
    );
    lib.register_common_event(&caller_gia);

    let mut world = WorldState::new();
    world.globals.set_string(5, "var_str1".into()).unwrap();
    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(397),
        VarContext {
            common_event: Some(397),
            ..VarContext::default()
        },
        &lib,
    )
    .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(0), 99);
    assert_eq!(world.globals.string(0), "lit0");
    assert_eq!(world.globals.string(1), "var_str1");
    assert_eq!(world.globals.number(2), 77);

    // Also test standalone GIA `0x1011` call directly!
    let caller_single = ProgramId::Named("gia_single".into());
    lib.register_program(
        caller_single.clone(),
        "gia_single",
        vec![cmd(
            210,
            vec![500_700, 0x1011, 42],
            0,
            vec!["(", "ep11_007/ep11_007_068"],
        )],
    );
    let mut world2 = WorldState::new();
    let mut vm2 = Vm::default();
    vm2.spawn(FiberKind::Main, caller_single, VarContext::default(), &lib)
        .unwrap();
    vm2.tick(
        &lib,
        &mut world2,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world2.globals.number(0), 42);
    assert_eq!(world2.globals.string(0), "ep11_007/ep11_007_068");

    // `op=111` short clauses matching Wonderland CE#116[183]: `args=[2, 2_000_010, 1, 2]` (count=2, 1 clause).
    let short_111 = ProgramId::Named("short_111".into());
    lib.register_program(
        short_111.clone(),
        "short_111",
        vec![
            cmd(111, vec![2, 2_000_010, 1, 0x12], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_011, 123, 0, 0x04], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );

    // Strict rejects short 111.
    let mut strict_w = WorldState::new();
    strict_w.globals.set_number(10, 1);
    let mut strict_vm = Vm::default();
    strict_vm
        .spawn(
            FiberKind::Main,
            short_111.clone(),
            VarContext::default(),
            &lib,
        )
        .unwrap();
    assert!(
        strict_vm
            .tick(
                &lib,
                &mut strict_w,
                &InputState::default(),
                &mut VmSubsystems::default()
            )
            .is_err()
    );

    // Compat clamps to available clause 1, branches into 401[1], and logs `SHORT_111_CLAUSES`.
    let mut compat_w = WorldState::new();
    compat_w.execution_mode = ExecutionMode::Compat;
    compat_w.globals.set_number(10, 1);
    let mut compat_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    compat_vm
        .spawn(FiberKind::Main, short_111, VarContext::default(), &lib)
        .unwrap();
    let report = compat_vm
        .tick(
            &lib,
            &mut compat_w,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert_eq!(compat_w.globals.number(11), 123);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "SHORT_111_CLAUSES"),
        "expected SHORT_111_CLAUSES diagnostic, got {:?}",
        report.diagnostics
    );
}

fn build_wave13b_scene(world: &WorldState) -> MapScene {
    use wolf_data::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
    };
    // Build a minimal 10x10 map with tileset=7 and 2 map events.
    let dummy_event = |id: u32, name: &str| MapEvent {
        span: Span::new(0, 0),
        id,
        name: ws(name),
        x: 1,
        y: 1,
        pages: vec![Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: ws(""),
                opacity: 255,
                render_mode: 0,
                direction: 2,
                frame: 1,
            },
            conditions: PageConditions {
                trigger: 0,
                conditions: [PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0,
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
    };
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: ws("TestMap"),
        tileset: 7,
        width: 10,
        height: 10,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 100]),
        tiles_span: Span::new(0, 0),
        events: vec![dummy_event(0, "Ev0"), dummy_event(1, "Ev1")],
    };
    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("ts7"),
        images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
        tags: vec![0; 33],
        flags_marker: 0,
        flags: vec![0; 33],
    };
    MapScene::load(1, &map, ts, None, [5, 4], world).unwrap()
}

#[test]
fn wave13b_124_selectors_0x1000_0x3000_0x4000_and_sys123_sharp() {
    let mut world = WorldState::new();
    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut scene = build_wave13b_scene(&world);

    // Set `Sys[123] = 1` before `150` Show picture #10 (map_relative | free_deform `0x0600_0000`,
    // 4x2 divisions, color RGB 50/100/180, free corners TL=(10,20), TR=(110,25), BL=(15,80), BR=(120,90)).
    let mut free_args = vec![0_i32; 25];
    free_args[0] = 0x0600_0000;
    free_args[1] = 10;
    free_args[3] = 4;
    free_args[4] = 2;
    free_args[5] = 1;
    free_args[6] = 255;
    free_args[7] = 10;
    free_args[8] = 20;
    free_args[9] = 100;
    free_args[12] = 0x0200_0000;
    free_args[15] = 50;
    free_args[16] = 100;
    free_args[17] = 180;
    free_args[19] = 110;
    free_args[20] = 25;
    free_args[21] = 15;
    free_args[22] = 80;
    free_args[23] = 120;
    free_args[24] = 90;

    world.systems.set_number(123, 1);
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("wave13b_124".into());
    lib.register_program(
        prog.clone(),
        "wave13b_124",
        vec![
            // [0] Show pic 10 (free-deform + map-relative + RGB tint + Sys[123] sharp)
            cmd(150, free_args, 0, vec!["Picture/hero.png"]),
            // [1] Show pic 11 WITHOUT setting Sys[123] again (proves one-shot reset to 0!)
            cmd(
                150,
                vec![0x0100, 11, 0, 1, 1, 1, 255, 10, 10, 100, 0],
                0,
                vec!["Picture/hero.png"],
            ),
            // [2] Move pic 11 over 10 frames so `picture_remaining_frames(11) == 10`!
            cmd(
                150,
                vec![0x0001, 11, 10, 0, 0, 0, 255, 80, 90, 100, 0],
                0,
                vec![],
            ),
            // [3..=5] Query `124 0x3000`: sel 19 (active Main PC == 3), 25 (tileset_id == 7), 26 (events.len == 2).
            cmd(124, vec![2_000_019, 0x3000, 19], 0, vec![]),
            cmd(124, vec![2_000_025, 0x3000, 25], 0, vec![]),
            cmd(124, vec![2_000_026, 0x3000, 26], 0, vec![]),
            // [6..=20] Query `124 0x4000` pic 10: 13..=20 (all 4 corners), 23 (priority), 25/26 (divs),
            // 27/28/29 (RGB 50/100/180), 31 (map_rel == 1), and pic 11 sel 32 (rem_frames == 10).
            cmd(124, vec![2_000_030, 0x4000, 10, 13], 0, vec![]),
            cmd(124, vec![2_000_031, 0x4000, 10, 14], 0, vec![]),
            cmd(124, vec![2_000_044, 0x4000, 10, 15], 0, vec![]),
            cmd(124, vec![2_000_045, 0x4000, 10, 16], 0, vec![]),
            cmd(124, vec![2_000_046, 0x4000, 10, 17], 0, vec![]),
            cmd(124, vec![2_000_047, 0x4000, 10, 18], 0, vec![]),
            cmd(124, vec![2_000_048, 0x4000, 10, 19], 0, vec![]),
            cmd(124, vec![2_000_049, 0x4000, 10, 20], 0, vec![]),
            cmd(124, vec![2_000_032, 0x4000, 10, 23], 0, vec![]),
            cmd(124, vec![2_000_033, 0x4000, 10, 25], 0, vec![]),
            cmd(124, vec![2_000_034, 0x4000, 10, 26], 0, vec![]),
            cmd(124, vec![2_000_035, 0x4000, 10, 27], 0, vec![]),
            cmd(124, vec![2_000_036, 0x4000, 10, 28], 0, vec![]),
            cmd(124, vec![2_000_037, 0x4000, 10, 29], 0, vec![]),
            cmd(124, vec![2_000_038, 0x4000, 10, 31], 0, vec![]),
            cmd(124, vec![2_000_039, 0x4000, 11, 32], 0, vec![]),
            // Activate 200% zoom around `(160, 120)` via `290` `op=2`, then query Player (-2) `124 0x1000` sel 6, 7, 28, 29!
            cmd(290, vec![0x0002, 0, 0, 0, 160, 120, 200], 0, vec![]),
            cmd(124, vec![2_000_040, 0x1000, -2, 6], 0, vec![]),
            cmd(124, vec![2_000_041, 0x1000, -2, 28], 0, vec![]),
            cmd(124, vec![2_000_042, 0x1000, -2, 7], 0, vec![]),
            cmd(124, vec![2_000_043, 0x1000, -2, 29], 0, vec![]),
        ],
    );

    let mut vm = Vm::default();
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        pictures: Some(&mut pics),
        scene: Some(&mut scene),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    // `Sys[123]` one-shot sharp flag consumed by pic 10 and cleared before pic 11.
    assert_eq!(world.systems.number(123), 0);
    assert_eq!(pics.picture_sharp(10), Some(true));
    assert_eq!(pics.picture_sharp(11), Some(false));

    // `124 0x3000`: sel 19 == active Main PC (3), sel 25 == tileset_id (7), sel 26 == events.len (2).
    assert_eq!(world.globals.number(19), 3);
    assert_eq!(world.globals.number(25), 7);
    assert_eq!(world.globals.number(26), 2);

    // `124 0x4000` pic 10 getters match PictureManager exactly (all 4 corners TL/TR/BL/BR, RGB, divs, map_rel, rem).
    assert_eq!(
        [world.globals.number(30), world.globals.number(31)],
        [10, 20]
    );
    assert_eq!(
        [world.globals.number(44), world.globals.number(45)],
        [110, 25]
    );
    assert_eq!(
        [world.globals.number(46), world.globals.number(47)],
        [15, 80]
    );
    assert_eq!(
        [world.globals.number(48), world.globals.number(49)],
        [120, 90]
    );
    assert_eq!(world.globals.number(32), 0);
    assert_eq!(world.globals.number(33), 4);
    assert_eq!(world.globals.number(34), 2);
    assert_eq!(world.globals.number(35), 50);
    assert_eq!(world.globals.number(36), 100);
    assert_eq!(world.globals.number(37), 180);
    assert_eq!(world.globals.number(38), 1);
    assert_eq!(world.globals.number(39), 10);

    // `124 0x1000` sel 28/29 apply active 200% zoom around (160, 120): `s + (s - center)`.
    let base_x = world.globals.number(40);
    let zoom_x = world.globals.number(41);
    let base_y = world.globals.number(42);
    let zoom_y = world.globals.number(43);
    assert_eq!(zoom_x, base_x + (base_x - 160));
    assert_eq!(zoom_y, base_y + (base_y - 120));
}

#[test]
fn message_auto_close_and_inline_wait_confirm_match_gamepro_under_disabled_input() {
    // 1. Misao HD `toilet_f.mps` EV#3 P1[20..29]: `op=126(759)` disables ALL logical/player
    //    input, then `op=101` runs `\E\f[25]来～玩～吧～\.\.\.\.\.\.\.\.\^` with `SysS[26]` `\>`
    //    prefix. Must reveal immediately, hold across all 8 `\.` waits (~120 ticks), then
    //    auto-close WITHOUT input so `op=126(247)` and the post-cutscene script execute!
    let mut world = WorldState::new();
    world.systems.set_number(9, 1_000_000); // instant base rate
    world
        .systems
        .set_string(26, "\\-[2]\\wE[3]\\>".into())
        .unwrap();
    world.systems.set_string(27, "\\>".into()).unwrap();
    let prog_id = ProgramId::Named("hanako_autoclose".into());
    let mut lib = ProgramLibrary::default();
    lib.register_program(
        prog_id.clone(),
        "hanako_autoclose",
        vec![
            cmd(126, vec![759], 0, vec![]),
            cmd(
                101,
                vec![],
                0,
                vec!["\\E\\f[25]来～玩～吧～\\.\\.\\.\\.\\.\\.\\.\\.\\^"],
            ),
            cmd(126, vec![247], 0, vec![]),
            cmd(121, vec![2_000_000, 777, 0, 0], 0, vec![]),
        ],
    );
    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(FiberKind::Main, prog_id, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems::default();
    // Press Confirm/Cancel continuously while op=126(759) is active — must remain ignored
    // until the 8 `\.` waits complete, after which `\^` auto-closes cleanly.
    let mut pressed_input = InputState::default();
    pressed_input.logical.buttons = 0x03;

    // Tick 0: executes `126(759)` and opens `101` message.
    vm.tick(&lib, &mut world, &pressed_input, &mut subs)
        .unwrap();
    assert_eq!(vm.input_policy.logical_mask, 0);
    assert!(vm.active_message().is_some());
    assert_eq!(world.globals.number(0), 0);

    // First ~115 ticks: message stays visible ("来～玩～吧～") during the 8 `\.` waits.
    for t in 1..=110 {
        vm.tick(&lib, &mut world, &pressed_input, &mut subs)
            .unwrap();
        let msg = vm
            .active_message()
            .unwrap_or_else(|| panic!("message closed too early at tick {t}"));
        assert_eq!(msg.visible_text(), "来～玩～吧～");
        assert_eq!(world.globals.number(0), 0);
    }

    // Within the next ~20 ticks, all 8 `\.` waits finish, `\^` auto-closes, `126(247)`
    // re-enables all input, and V[0] = 777 executes without deadlocking!
    for _ in 0..25 {
        vm.tick(&lib, &mut world, &pressed_input, &mut subs)
            .unwrap();
    }
    assert!(
        vm.active_message().is_none(),
        "\\^ message must auto-close even when op=126(759) disabled input"
    );
    assert_eq!(vm.input_policy.logical_mask, 0xF7);
    assert_eq!(world.globals.number(0), 777);

    verify_inline_wait_confirm_and_legacy_serde();
}

fn verify_inline_wait_confirm_and_legacy_serde() {
    // 2. Inline `\!` pauses inside `\>` instant prefix (`Misao HD` `memory_toilet_m.mps`):
    //    `"好可怕\\!好脏\\!好痛"` must pause at each `\!` and resume only on Confirm edge.
    let mut msg = MessageState::new(
        "好可怕\\!好脏\\!好痛".into(),
        "\\>好可怕\\!好脏\\!好痛".into(),
        30,
        false,
    )
    .unwrap();
    assert!(!msg.tick(false));
    assert_eq!(msg.visible_text(), "好可怕");
    assert!(msg.waiting_for_confirm);
    assert!(!msg.is_fully_revealed());
    // Holding false stays paused on first `\!`.
    assert!(!msg.tick(false));
    assert_eq!(msg.visible_text(), "好可怕");
    // Confirm edge resumes from first `\!` without dismissing.
    assert!(!msg.tick(true));
    assert!(!msg.waiting_for_confirm);
    // Next tick reveals up to second `\!` and pauses.
    assert!(!msg.tick(false));
    assert_eq!(msg.visible_text(), "好可怕好脏");
    assert!(msg.waiting_for_confirm);
    // Confirm edge resumes from second `\!`.
    assert!(!msg.tick(true));
    assert!(!msg.tick(false));
    assert_eq!(msg.visible_text(), "好可怕好脏好痛");
    assert!(!msg.waiting_for_confirm);
    assert!(msg.is_fully_revealed());
    // Final Confirm edge dismisses.
    assert!(msg.tick(true));

    verify_wait_then_auto_mid_instant_and_legacy_serde(&msg);
}

fn verify_wait_then_auto_mid_instant_and_legacy_serde(msg: &MessageState) {
    // 3. `\!` followed by `\^` (`"Foo\\!\\^"`) pauses on `\!`, then auto-closes after Confirm.
    let mut wait_then_auto =
        MessageState::new("Foo\\!\\^".into(), "\\>Foo\\!\\^".into(), 30, false).unwrap();
    assert!(!wait_then_auto.tick(false));
    assert_eq!(wait_then_auto.visible_text(), "Foo");
    assert!(wait_then_auto.waiting_for_confirm);
    assert!(!wait_then_auto.tick(true)); // clears `\!`
    assert!(wait_then_auto.tick(false)); // finishes & auto-closes via `\^`

    // 4. Mid-instant `\.` (`"\\>AB\\.CD"`) must NOT leak `"CD"` before the 15-frame wait drains!
    let mut instant_wait =
        MessageState::new("\\>AB\\.CD".into(), "\\>AB\\.CD".into(), 30, false).unwrap();
    assert!(!instant_wait.tick(false));
    assert_eq!(instant_wait.visible_text(), "AB");
    for _ in 0..14 {
        assert!(!instant_wait.tick(false));
        assert_eq!(instant_wait.visible_text(), "AB");
    }
    assert!(!instant_wait.tick(false)); // wait_remaining hits 0
    assert!(!instant_wait.tick(false)); // reveals "CD"
    assert_eq!(instant_wait.visible_text(), "ABCD");

    // 5. `#316` serde backward compatibility: legacy MessageState JSON without new fields loads cleanly.
    let mut json_val = serde_json::to_value(msg).unwrap();
    for key in [
        "confirm_waits",
        "next_confirm_wait_index",
        "waiting_for_confirm",
        "auto_close",
    ] {
        json_val.as_object_mut().unwrap().remove(key);
    }
    let legacy: MessageState = serde_json::from_value(json_val).unwrap();
    assert!(legacy.confirm_waits.is_empty());
    assert!(!legacy.waiting_for_confirm);
    assert!(!legacy.auto_close);
}

struct Suite06MissingAssets;
impl AssetHost for Suite06MissingAssets {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        Err(HostError::NotFound(path.to_owned()))
    }
    fn exists(&self, _path: &str) -> bool {
        false
    }
    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        Err(HostError::NotFound(path.to_owned()))
    }
}

#[test]
fn op122_special_queries_and_video_picture_compat_diagnostics() {
    // Issue #4: implemented op=122 queries (`<<GET_COMMONEVENT_ID_FROM_NAME>>`,
    // `<<GET_COMMONEVENT_NAME_FROM_ID>>`, `<<GET_TITLE>>`, `<<GET_TITLE_PLUS>>`) succeed
    // in both Strict and Compat modes, while unsupported `<<...>>` queries degrade cleanly
    // with `UNSUPPORTED_122_QUERY` in Compat mode and fail in Strict mode.
    let mut world = WorldState::new();
    world
        .systems
        .set_string(60, "Wolfarl's Sample Game".to_owned())
        .unwrap();
    world.common_event_names.insert(42, "PirateTalk".to_owned());

    let prog_id = ProgramId::Named("issue4_11_compat".into());
    let mut lib = ProgramLibrary::default();
    lib.register_program(
        prog_id.clone(),
        "issue4_11_compat",
        vec![
            // S[0] = <<GET_COMMONEVENT_ID_FROM_NAME>>PirateTalk
            cmd(
                122,
                vec![3_000_000, 0x500],
                0,
                vec!["<<GET_COMMONEVENT_ID_FROM_NAME>>PirateTalk"],
            ),
            // S[1] = <<GET_COMMONEVENT_ID_FROM_NAME>>MissingEvent
            cmd(
                122,
                vec![3_000_001, 0x500],
                0,
                vec!["<<GET_COMMONEVENT_ID_FROM_NAME>>MissingEvent"],
            ),
            // S[2] = <<GET_COMMONEVENT_NAME_FROM_ID>>42
            cmd(
                122,
                vec![3_000_002, 0x500],
                0,
                vec!["<<GET_COMMONEVENT_NAME_FROM_ID>>42"],
            ),
            // S[3] = <<GET_TITLE>>
            cmd(122, vec![3_000_003, 0x500], 0, vec!["<<GET_TITLE>>"]),
            // S[4] = <<MS_VOICE_PLAY>>hello (recognized WOLF 3.72 no-op -> "1", zero warning!)
            cmd(
                122,
                vec![3_000_004, 0x40200],
                0,
                vec!["<<MS_VOICE_PLAY>>hello"],
            ),
            // S[6] = <<UNKNOWN_FUTURE_DIRECTIVE>>hello (0x40200 unknown -> compat degrade)
            cmd(
                122,
                vec![3_000_006, 0x40200],
                0,
                vec!["<<UNKNOWN_FUTURE_DIRECTIVE>>hello"],
            ),
            // S[5] = <<FIND_PATH_DIR>>1,2,3,4 (0x500 special query -> "<<NoPath>>" in compat)
            cmd(
                122,
                vec![3_000_005, 0x500],
                0,
                vec!["<<FIND_PATH_DIR>>1,2,3,4"],
            ),
            // Issue #11: op=150 referencing a missing video file emits MISSING_PICTURE_ASSET
            // (while an existing video file creates PictureSource::Video + VideoCommand::Open).
            cmd(
                150,
                vec![0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                0,
                vec!["Movie/intro.mp4"],
            ),
        ],
    );

    let mut pictures = PictureManager::new(320, 240).unwrap();
    let mut assets = Suite06MissingAssets;
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog_id, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        pictures: Some(&mut pictures),
        assets: Some(&mut assets),
        ..Default::default()
    };
    let rep = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.string(0), "42");
    assert_eq!(world.globals.string(1), "-1");
    assert_eq!(world.globals.string(2), "PirateTalk");
    assert_eq!(world.globals.string(3), "Wolfarl's Sample Game");
    assert_eq!(world.globals.string(4), "1");
    assert_eq!(world.globals.string(6), "<<UNKNOWN_FUTURE_DIRECTIVE>>hello");
    assert_eq!(world.globals.string(5), "<<NoPath>>");
    let codes: Vec<&str> = rep.diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(
        codes
            .iter()
            .filter(|&&c| c == "UNSUPPORTED_122_QUERY")
            .count(),
        2
    );
    assert!(codes.contains(&"MISSING_PICTURE_ASSET"));

    // Strict mode still rejects unknown op=122 special queries.
    let strict_id = ProgramId::Named("issue4_strict".into());
    let mut strict_lib = ProgramLibrary::default();
    strict_lib.register_program(
        strict_id.clone(),
        "issue4_strict",
        vec![cmd(
            122,
            vec![3_000_000, 0x500],
            0,
            vec!["<<UNKNOWN_FUTURE_DIRECTIVE>>hello"],
        )],
    );
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    strict_vm
        .spawn(
            FiberKind::Main,
            strict_id,
            VarContext::default(),
            &strict_lib,
        )
        .unwrap();
    let mut empty_subs = VmSubsystems::default();
    assert!(
        strict_vm
            .tick(
                &strict_lib,
                &mut world,
                &InputState::default(),
                &mut empty_subs
            )
            .is_err()
    );
}

#[test]
fn op_260_offline_fast_fails_with_sys48_neg1_and_zero_byte_counts() {
    let mut world = WorldState::new();
    assert_eq!(
        world.systems.number(48),
        1,
        "Sys[48] must boot idle (1), not downloading (0)"
    );
    world.systems.set_number(43, 123);
    world.systems.set_number(44, 456);

    let prog_id = ProgramId::Named("op260_fast_fail".into());
    let mut lib = ProgramLibrary::default();
    lib.register_program(
        prog_id.clone(),
        "op260_fast_fail",
        vec![
            cmd(260, vec![0], 0, vec!["https://example.invalid/camp.txt"]),
            // Write Sys[48] into V[0] right after op=260 to prove immediate visibility.
            cmd(121, vec![2_000_000, 9_000_048, 0, 0], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog_id, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems::default();
    let rep = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.systems.number(48), -1);
    assert_eq!(world.systems.number(43), 0);
    assert_eq!(world.systems.number(44), 0);
    assert_eq!(world.globals.number(0), -1);
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.code == "OPTIONAL_EXTERNAL_OPCODE"),
        "op=260 must record an OPTIONAL_EXTERNAL_OPCODE diagnostic"
    );
}

#[test]
fn cross_map_transfer_kills_departing_parallel_map_event_same_tick() {
    let mut world = WorldState::new();
    let ts = wolf_data::TileSet {
        span: Span::new(0, 0),
        name: ws("Set"),
        images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
        tags: vec![0; 256],
        flags_marker: 0,
        flags: vec![0; 256],
    };
    let map = wolf_data::Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("M0"),
        tileset: 0,
        width: 8,
        height: 8,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 64]),
        tiles_span: Span::new(0, 0),
        events: Vec::new(),
    };
    let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();

    let main_prog = ProgramId::MapPage {
        map_id: 0,
        event_id: 1,
        page_index: 0,
    };
    let par_prog = ProgramId::MapPage {
        map_id: 0,
        event_id: 0,
        page_index: 0,
    };
    let mut lib = ProgramLibrary::default();
    // Main (Map 0): clear V[0]=0 (simulating title picture delete), then transfer Player to Map 4.
    lib.register_program(
        main_prog.clone(),
        "title_autorun",
        vec![
            cmd(121, vec![2_000_000, 0, 0, 0], 0, vec![]),
            cmd(130, vec![-1, 5, 5, 4, 0], 0, vec![]),
        ],
    );
    // Parallel Map Event (Map 0): if it ran after Map 0 transferred away, it would rewrite V[0]=99!
    lib.register_program(
        par_prog.clone(),
        "title_parallel",
        vec![cmd(121, vec![2_000_000, 99, 0, 0], 0, vec![])],
    );

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(FiberKind::Main, main_prog, VarContext::default(), &lib)
        .unwrap();
    vm.spawn(
        FiberKind::ParallelMapEvent {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        },
        par_prog,
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        ..Default::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(
        scene.pending_transfer.as_ref().map(|r| r.map_id),
        Some(4),
        "op=130 must queue Map 4 transfer"
    );
    assert_eq!(
        world.globals.number(0),
        0,
        "departing Map 0 ParallelMapEvent must NOT execute after op=130 queues Map 4 transfer"
    );
}

#[test]
fn issue17_parallel_map_event_calling_177_stop_non_pic_resumes_after_wait() {
    let mut world = WorldState::new();
    let par_prog = ProgramId::MapPage {
        map_id: 75,
        event_id: 0,
        page_index: 0,
    };
    let mut lib = ProgramLibrary::default();
    lib.register_program(
        par_prog.clone(),
        "op_movie_parallel",
        vec![
            cmd(177, vec![], 0, vec![]),                    // StopNonPic
            cmd(180, vec![2], 0, vec![]),                   // Wait 2 ticks
            cmd(121, vec![2_000_000, 42, 0, 0], 0, vec![]), // V[0] = 42
            cmd(178, vec![], 0, vec![]),                    // ResumeNonPic
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::ParallelMapEvent {
            map_id: 75,
            event_id: 0,
            page_index: 0,
        },
        par_prog,
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let mut subs = VmSubsystems::default();
    // Tick 1: executes 177 and suspends on 180(2).
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert!(vm.is_non_pic_paused());
    assert_eq!(world.globals.number(0), 0);

    // Ticks 2..=3: wait drains, ParallelMapEvent resumes despite non_pic_paused, sets V[0]=42 & clears 177.
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.number(0), 42);
    assert!(!vm.is_non_pic_paused());
}

#[test]
fn issue72_touch_0x603_returns_neg1_and_op125_mouse_mode_does_not_leak_logical_buttons() {
    let mut world = WorldState::new();
    let prog = ProgramId::Common(72);
    let mut lib = ProgramLibrary::default();
    lib.register_program(
        prog.clone(),
        "touch_and_mouse_sim",
        vec![
            // op=123 device=0x600 sub=3 (Touch ID when no touch active -> must store -1, not 0).
            cmd(123, vec![2_000_000, 0x603], 0, vec![]),
            // op=123 device=0x600 sub=0 (Touch count -> 0).
            cmd(123, vec![2_000_001, 0x600], 0, vec![]),
            // op=125 high-nibble mode=2 (0x2000_0009 mouse simulate) -> must NOT set Confirm (0x01)
            // in `simulated_buttons`.
            cmd(125, vec![0x2000_0009, 100, 200], 0, vec![]),
            // Sample logical confirm (`op=123 flags=0x10`) -> must stay 0 (unpressed).
            cmd(123, vec![2_000_002, 0x10], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems::default();
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    assert_eq!(
        world.globals.number(0),
        -1,
        "op=123 0x603 (Touch ID) must return -1 when no touch point is active"
    );
    assert_eq!(world.globals.number(1), 0);
    assert_eq!(
        vm.input_policy.simulated_buttons, 0,
        "op=125 mode=2 (mouse simulate) must not leak into logical simulated_buttons"
    );
    assert_eq!(world.globals.number(2), 0);
}
