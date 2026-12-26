use super::*;
use crate::scene::PLAYER_ACTOR_ID;
use wolf_data::{Map, MoveData, RouteCommand, TileSet};

fn minimal_scene(world: &WorldState) -> MapScene {
    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("Set"),
        images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
        tags: vec![0; 256],
        flags_marker: 0,
        flags: vec![0; 256],
    };
    let map = Map {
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
        events: vec![],
    };
    MapScene::load(0, &map, ts, None, [2, 2], world).unwrap()
}

#[test]
fn issue_86_out_of_range_route_party_effect_branch_input_emit_diagnostics_in_compat_and_fault_in_strict()
 {
    let mut route_42 = cmd(201, vec![PLAYER_ACTOR_ID], 0, vec![]);
    route_42.terminator = 1;
    route_42.movement = Some(Box::new(MoveData {
        unknown: [0; 5],
        flags: 0,
        routes: vec![
            RouteCommand {
                opcode: 42,
                args: vec![],
                span: Span::new(0, 0),
            },
            RouteCommand {
                opcode: 43,
                args: vec![],
                span: Span::new(0, 0),
            },
        ],
    }));

    let cases: Vec<(&str, Vec<RawCommand>, &str)> = vec![
        ("route_42_43", vec![route_42], "UNSUPPORTED_ROUTE_OPCODE"),
        (
            "op270_mode_5",
            vec![cmd(270, vec![5], 0, vec![])],
            "UNSUPPORTED_PARTY_MODE",
        ),
        (
            "op280_mode_3",
            vec![cmd(280, vec![0x300, 10], 0, vec![])],
            "UNSUPPORTED_MAP_EFFECT_MODE",
        ),
        (
            "op290_pic_submode_31",
            vec![cmd(290, vec![0x1F0, 0, 1, 1, 0, 0, 0], 0, vec![])],
            "UNSUPPORTED_290_SUBMODE",
        ),
        (
            "op290_screen_submode_bad",
            vec![cmd(290, vec![0x92, 0, 0, 0, 0, 0, 0], 0, vec![])],
            "UNSUPPORTED_290_SUBMODE",
        ),
        (
            "op290_mask_submode_11",
            vec![cmd(290, vec![0xB3, 0, 0, 0, 0, 0, 0], 0, vec![])],
            "UNSUPPORTED_290_SUBMODE",
        ),
        (
            "op111_op_7",
            vec![
                cmd(111, vec![1, 2_000_000, 0, 0x17], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
            "UNSUPPORTED_111_OPERATOR",
        ),
        (
            "op112_op_7",
            vec![
                cmd(
                    112,
                    vec![1, ((7u32 << 28) | 3_000_000u32) as i32],
                    0,
                    vec!["a"],
                ),
                cmd(401, vec![1], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
            "UNSUPPORTED_112_OPERATOR",
        ),
        (
            "op123_unknown_device_7",
            vec![cmd(123, vec![2_000_001, 0x700], 0, vec![])],
            "UNSUPPORTED_123_DEVICE",
        ),
    ];

    for (name, mut cmds, expected_code) in cases {
        cmds.push(cmd(121, vec![2_000_008, 123, 0, 0], 0, vec![]));
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named(name.into());
        lib.register_program(prog.clone(), name, cmds);

        let mut world = WorldState::new();
        let mut scene = minimal_scene(&world);
        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        let report = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap_or_else(|e| panic!("Compat should degrade {name}, got err: {e}"));
        assert!(
            report.diagnostics.iter().any(|d| d.code == expected_code),
            "{name}: expected {expected_code}, got {:?}",
            report.diagnostics
        );
        assert_eq!(
            world.globals.number(8),
            123,
            "{name}: execution must continue past degraded op"
        );

        let mut strict_world = WorldState::new();
        let mut strict_scene = minimal_scene(&strict_world);
        let mut strict_pics = PictureManager::new(320, 240).unwrap();
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        strict_vm
            .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let mut strict_subs = VmSubsystems {
            scene: Some(&mut strict_scene),
            pictures: Some(&mut strict_pics),
            ..VmSubsystems::default()
        };
        assert!(
            strict_vm
                .tick(
                    &lib,
                    &mut strict_world,
                    &InputState::default(),
                    &mut strict_subs,
                )
                .is_err(),
            "{name}: Strict mode must fault"
        );
    }
}

#[test]
fn issue_86_op256_silent_skips_emit_deduplicated_diagnostics() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("op256_diags".into());
    lib.register_program(
        prog.clone(),
        "op256_diags",
        vec![
            // negative start_x
            cmd(256, vec![1, -1, 0, 0, 5], 0, vec!["a.csv"]),
            // non-positive max_rows
            cmd(256, vec![1, 0, 0, 0, 0], 0, vec!["a.csv"]),
            // empty path
            cmd(256, vec![1, 0, 0, 0, 5], 0, vec!["   "]),
            // missing import CSV
            cmd(256, vec![1, 0, 0, 0, 5], 0, vec!["Save/missing.csv"]),
            // trailing compute proves execution continued cleanly
            cmd(121, vec![2_000_009, 55, 0, 0], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let report = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "XY_256_SKIPPED"),
        "expected XY_256_SKIPPED diagnostic, got {:?}",
        report.diagnostics
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "XY_256_MISSING_CSV"),
        "expected XY_256_MISSING_CSV diagnostic, got {:?}",
        report.diagnostics
    );
    assert_eq!(world.globals.number(9), 55);

    // op=125 high-nibble >= 3 emits a deduplicated warning diagnostic without aborting.
    let mut lib125 = ProgramLibrary::new();
    let prog125 = ProgramId::Named("op125_diag".into());
    lib125.register_program(
        prog125.clone(),
        "op125_diag",
        vec![
            cmd(125, vec![0x3000_0009, 100, 200], 0, vec![]),
            cmd(121, vec![2_000_010, 88, 0, 0], 0, vec![]),
        ],
    );
    let mut world125 = WorldState::new();
    let mut vm125 = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm125
        .spawn(FiberKind::Main, prog125, VarContext::default(), &lib125)
        .unwrap();
    let rep125 = vm125
        .tick(
            &lib125,
            &mut world125,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(
        rep125
            .diagnostics
            .iter()
            .any(|d| d.code == "UNSUPPORTED_125_DEVICE"),
        "expected UNSUPPORTED_125_DEVICE diagnostic, got {:?}",
        rep125.diagnostics
    );
    assert_eq!(world125.globals.number(10), 88);
}

#[test]
fn issue_92_op123_device4_analog_stick_queries_left_and_right_sticks() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("analog_stick".into());
    lib.register_program(
        prog.clone(),
        "analog_stick",
        vec![
            cmd(123, vec![2_000_000, 0x401], 0, vec![]), // L-stick Y (0x401)
            cmd(123, vec![2_000_001, 0x402], 0, vec![]), // L-stick X (0x402)
            cmd(123, vec![2_000_002, 0x403], 0, vec![]), // L-stick angle
            cmd(123, vec![2_000_003, 0x404], 0, vec![]), // L-stick tilt
            cmd(123, vec![2_000_004, 0x405], 0, vec![]), // R-stick Y (0x405)
            cmd(123, vec![2_000_005, 0x406], 0, vec![]), // R-stick X (0x406)
            cmd(123, vec![2_000_006, 0x407], 0, vec![]), // R-stick angle
            cmd(123, vec![2_000_007, 0x408], 0, vec![]), // R-stick tilt
        ],
    );
    let mut world = WorldState::new();
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut input = InputState {
        pad_connected: true,
        ..InputState::default()
    };
    // L-stick down (x=0, y=1000 -> 0x401=1000, 0x402=0, angle=900, tilt=1000);
    // R-stick up-left (x=-600, y=-800 -> 0x405=-800, 0x406=-600, tilt=1000).
    input.set_pad_sticks(0, 1000, -600, -800);
    let rep = vm
        .tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert!(rep.diagnostics.is_empty(), "device=4 must not emit warning");
    assert_eq!(world.globals.number(0), 1000);
    assert_eq!(world.globals.number(1), 0);
    assert_eq!(world.globals.number(2), 900);
    assert_eq!(world.globals.number(3), 1000);
    assert_eq!(world.globals.number(4), -800);
    assert_eq!(world.globals.number(5), -600);
    assert!((2330..=2332).contains(&world.globals.number(6)));
    assert_eq!(world.globals.number(7), 1000);
}

#[test]
fn issue_94_random_condition_reads_advance_rng_and_vary_outcomes() {
    // Repeated `if random[9] == 0` inside op=111 must draw fresh RNG values and advance Sys[110].
    let mut cmds = Vec::new();
    for _ in 0..40 {
        cmds.push(cmd(111, vec![1, 8_000_009, 0, 0x12], 0, vec![])); // if random[9] == 0
        cmds.push(cmd(401, vec![1], 0, vec![]));
        cmds.push(cmd(121, vec![2_000_000, 1, 0, 0x1008], 1, vec![])); // V[0] += 1
        cmds.push(cmd(499, vec![], 0, vec![]));
    }
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("rand_cond".into());
    lib.register_program(prog.clone(), "rand_cond", cmds);

    let mut world = WorldState::new();
    assert_eq!(world.rng.state(), 1);
    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();

    assert_ne!(
        world.rng.state(),
        1,
        "op=111 random condition reads must advance RNG seed from 1"
    );
    let hits = world.globals.number(0);
    assert!(
        hits > 0 && hits < 40,
        "40 independent random[9]==0 checks must produce mixed outcomes, got {hits}/40"
    );
}

#[test]
fn issue_97_compat_degrades_illegal_paths_across_122_251_256_220_221_222() {
    use crate::host::InMemorySaveStore;

    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    world.globals.set_string(0, "../escape.txt".into()).unwrap();
    world.globals.set_string(1, "/abs/path.sav".into()).unwrap();
    let mut store = InMemorySaveStore::new();

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("illegal_paths".into());
    lib.register_program(
        prog.clone(),
        "illegal_paths",
        vec![
            // op=122 0x500 file read with "../escape.txt" -> "<NoFile>" + ILLEGAL_122_PATH
            cmd(122, vec![3_000_002, 0x0500], 0, vec!["../escape.txt"]),
            // op=122 0x600 file write with "/abs/path.sav" -> noop + ILLEGAL_122_PATH
            cmd(122, vec![3_000_002, 0x0600], 0, vec!["/abs/path.sav"]),
            // op=122 0x700 dir_list with "../escape" -> "" + ILLEGAL_122_PATH
            cmd(122, vec![3_000_003, 0x0700], 0, vec!["../escape"]),
            // op=251 export with "../bad.csv" -> ILLEGAL_FILE_PATH
            cmd(251, vec![0, 0, 0, 0x1000], 0, vec!["../bad.csv"]),
            // op=256 import with "/bad.csv" -> ILLEGAL_FILE_PATH
            cmd(256, vec![0, 0, 0, 0, 10], 0, vec!["/bad.csv"]),
            // op=220 load with string target S[1] ("/abs/path.sav") -> INVALID_220_TARGET, Sys[24]=0
            cmd(220, vec![1, 3_000_001], 0, vec![]),
            // op=221 read with string target S[1] ("/abs/path.sav") -> INVALID_221_TARGET
            cmd(221, vec![2_000_005, 3_000_001, 2_000_000], 0, vec![]),
            // op=222 write with string target S[1] ("/abs/path.sav") -> INVALID_222_TARGET
            cmd(222, vec![2_000_005, 3_000_001, 2_000_000], 0, vec![]),
            // Sentinel proves VM did not hard-fault!
            cmd(121, vec![2_000_010, 777, 0, 0], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        save_store: Some(&mut store),
        ..VmSubsystems::default()
    };
    let report = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .expect("Compat mode must degrade illegal paths without crashing VM");

    assert_eq!(world.globals.number(10), 777);
    assert_eq!(world.globals.string(2), "<NoFile>");
    assert_eq!(world.globals.string(3), "");
    assert_eq!(world.systems.number(24), 0);
    for expected in [
        "ILLEGAL_122_PATH",
        "ILLEGAL_FILE_PATH",
        "INVALID_220_TARGET",
        "INVALID_221_TARGET",
        "INVALID_222_TARGET",
    ] {
        assert!(
            report.diagnostics.iter().any(|d| d.code == expected),
            "expected {expected} in {:?}",
            report.diagnostics
        );
    }
}

#[test]
fn issues_99_101_sysdb_policy_db_compat_degradation_utf16_cp932_op140_op270_op290() {
    use crate::audio::AudioController;
    use crate::host::InMemorySaveStore;
    use wolf_data::{TextEncoding, decode_text_document};

    // 1. UTF-16 LE & BE BOM detection (#101)
    let mut utf16le = vec![0xFF, 0xFE];
    for cu in "テスト".encode_utf16() {
        utf16le.extend_from_slice(&cu.to_le_bytes());
    }
    assert_eq!(
        decode_text_document(&utf16le, TextEncoding::Auto).0,
        "テスト"
    );

    let mut utf16be = vec![0xFE, 0xFF];
    for cu in "日本語".encode_utf16() {
        utf16be.extend_from_slice(&cu.to_be_bytes());
    }
    assert_eq!(
        decode_text_document(&utf16be, TextEncoding::Auto).0,
        "日本語"
    );

    // 2. op=122 encoding 2 writes Shift-JIS/CP932 and reads back without mojibake (#101)
    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    world.globals.set_string(0, "こんにちは".into()).unwrap();
    let mut store = InMemorySaveStore::new();
    let mut audio = AudioController::new();
    let mut scene = minimal_scene(&world);
    let mut pics = PictureManager::new(320, 240).unwrap();

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("issues_99_101".into());
    lib.register_program(
        prog.clone(),
        "issues_99_101",
        vec![
            // op=122 write encoding 2 (CP932) then read encoding 2 (CP932)
            cmd(122, vec![3_000_000, 0x0600, 0, 2], 0, vec!["Save/jp.txt"]),
            cmd(122, vec![3_000_001, 0x0500, 0, 2], 0, vec!["Save/jp.txt"]),
            // Native `GamePro.exe` (`0x9eee1f`/`0xa350cf`/`0xa37855`): transient SysDB writes via
            // op=250, op=122, and op=251 succeed in memory; op=252 on SysDB (`0xa38644`) and
            // row>=10000 degrade cleanly to DB_COMPAT_DEGRADED in Compat (#99).
            cmd(250, vec![0, 0, 0, 0x0100, 123], 0, vec![]),
            cmd(122, vec![1_300_000_000, 0x0000], 0, vec!["456"]),
            cmd(252, vec![0, 0, 0, 0x0100, 1], 0, vec![]),
            cmd(250, vec![0, 10_000, 0, 0x0000, 42], 0, vec![]),
            // #101: op=140 negative duration degrades cleanly in Compat
            cmd(140, vec![0x0000, -10, 0], 0, vec![]),
            // #101: op=290 chara unknown submode (0x201) & target>=4 (0x04) emit UNSUPPORTED_290_SUBMODE
            cmd(290, vec![0x201, 0, 0, 0, 0, 0, 0], 0, vec![]),
            cmd(290, vec![0x004, 0, 0, 0, 0, 0, 0], 0, vec![]),
            // #101: op=270 mode 4 unknown subop (0xB4) emits UNSUPPORTED_PARTY_MODE
            cmd(270, vec![0xB4], 0, vec![]),
            // Sentinel proves VM completed every command without fatal abort
            cmd(121, vec![2_000_010, 999, 0, 0], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        save_store: Some(&mut store),
        audio: Some(&mut audio),
        scene: Some(&mut scene),
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    let report = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .expect("Compat mode must degrade all #99/#101 error classes");

    assert_eq!(world.globals.number(10), 999);
    assert_eq!(world.globals.string(1), "こんにちは");
    let raw_cp932 = store.read_named("Save/jp.txt").unwrap().unwrap();
    assert_ne!(
        raw_cp932,
        "こんにちは".as_bytes(),
        "encoding 2 must write CP932 bytes, not UTF-8"
    );
    for expected in [
        "DB_COMPAT_DEGRADED",
        "INVALID_140_ARGS",
        "UNSUPPORTED_290_SUBMODE",
        "UNSUPPORTED_PARTY_MODE",
    ] {
        assert!(
            report.diagnostics.iter().any(|d| d.code == expected),
            "expected {expected} in {:?}",
            report.diagnostics
        );
    }
}

#[test]
fn debug_message_106_and_107_update_and_clear_sys_s54() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("debug_sys_s54".into());
    lib.register_program(
        prog.clone(),
        "debug_sys_s54",
        vec![
            // op=106 expands text and populates SysS[54] only in TestPlay mode
            cmd(106, vec![], 0, vec!["HP=\\v[0]"]),
            // Copy SysS[54] -> S0
            cmd(122, vec![3_000_000, 0x0001, 9_900_054], 0, vec![]),
            // Script write to read-only SysS[54] must be ignored
            cmd(122, vec![9_900_054, 0x0000], 0, vec!["spoofed"]),
            // Copy SysS[54] -> S1
            cmd(122, vec![3_000_001, 0x0001, 9_900_054], 0, vec![]),
            // op=107 clears SysS[54]
            cmd(107, vec![], 0, vec![]),
            // Copy SysS[54] -> S2 (now empty)
            cmd(122, vec![3_000_002, 0x0001, 9_900_054], 0, vec![]),
        ],
    );

    // 1. Default shipped Game.exe mode (`test_play: false`): op=106 must NOT pollute SysS[54].
    let mut shipped_world = WorldState::new();
    shipped_world.globals.set_number(0, 42);
    let mut shipped_vm = Vm::new(VmConfig::default());
    shipped_vm
        .spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
        .unwrap();
    shipped_vm
        .tick(
            &lib,
            &mut shipped_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert_eq!(shipped_world.globals.string(0), "");
    assert_eq!(shipped_world.globals.string(1), "");
    assert_eq!(shipped_world.globals.string(2), "");

    // 2. Editor TestPlay mode (`test_play: true`): op=106 updates SysS[54] and op=107 clears it.
    let mut debug_world = WorldState::new();
    debug_world.globals.set_number(0, 42);
    let mut debug_vm = Vm::new(VmConfig {
        test_play: true,
        ..VmConfig::default()
    });
    debug_vm
        .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    debug_vm
        .tick(
            &lib,
            &mut debug_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();

    assert_eq!(debug_world.globals.string(0), "HP=42");
    assert_eq!(debug_world.globals.string(1), "HP=42");
    assert_eq!(debug_world.globals.string(2), "");
}

#[test]
fn issue_105_op125_mode2_mouse_simulation_buttons_pos_wheel_and_disable_bypass() {
    use crate::picture::PictureManager;

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("op125_mouse_sim".into());
    lib.register_program(
        prog.clone(),
        "op125_mouse_sim",
        vec![
            // Disable physical mouse via op=126 (`0x1000_0101` = disable mouse) to prove
            // simulated mouse input still bypasses `mouse_enabled == false`.
            cmd(126, vec![0x1000_0101], 0, vec![]),
            // Tick 1: simulate Left click + pos (123, 456 -> divided by native_draw_scale=2
            // at 320x240 -> (61, 228)) + wheel (-3).
            cmd(125, vec![0x2000_0009, 123, 456], 0, vec![]),
            cmd(125, vec![0x2000_0010, -3], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Tick 2: poll simulated mouse X, Y, wheel, left-down (mode 0), left-rising (mode 2).
            cmd(123, vec![2_000_000, 0x301], 0, vec![]),
            cmd(123, vec![2_000_001, 0x302], 0, vec![]),
            cmd(123, vec![2_000_002, 0x303], 0, vec![]),
            cmd(123, vec![2_000_003, 0x310], 0, vec![]),
            cmd(123, vec![2_000_004, 0x20310], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Tick 3: simulated pulse expired -> button released (mode 3 fires, mode 0 is 0, wheel 0).
            cmd(123, vec![2_000_005, 0x310], 0, vec![]),
            cmd(123, vec![2_000_006, 0x30310], 0, vec![]),
            cmd(123, vec![2_000_007, 0x303], 0, vec![]),
            // Simulate Right + Middle buttons.
            cmd(125, vec![0x2000_0006], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Tick 4: verify Right (21) and Middle (22).
            cmd(123, vec![2_000_008, 0x320], 0, vec![]),
            cmd(123, vec![2_000_009, 0x340], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    let mut pictures = PictureManager::new(320, 240).unwrap();
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();

    for _ in 0..4 {
        let mut subs = VmSubsystems {
            pictures: Some(&mut pictures),
            ..VmSubsystems::default()
        };
        let rep = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert!(
            rep.diagnostics.is_empty(),
            "op=125 mode 2 must not emit UNSUPPORTED_125_DEVICE: {:?}",
            rep.diagnostics
        );
    }

    assert_eq!(
        world.globals.number(0),
        61,
        "simulated mouse X scaled by native_draw_scale=2 at 320x240"
    );
    assert_eq!(
        world.globals.number(1),
        228,
        "simulated mouse Y scaled by native_draw_scale=2 at 320x240"
    );
    assert_eq!(world.systems.number(71), 61, "Sys[71] updated");
    assert_eq!(world.systems.number(72), 228, "Sys[72] updated");
    assert_eq!(world.globals.number(2), -3, "simulated mouse wheel");
    assert_eq!(world.globals.number(3), 20, "simulated Left button down");
    assert_eq!(
        world.globals.number(4),
        20,
        "simulated Left button rising edge"
    );
    assert_eq!(
        world.globals.number(5),
        0,
        "simulated Left button cleared next tick"
    );
    assert_eq!(
        world.globals.number(6),
        20,
        "simulated Left button falling edge next tick"
    );
    assert_eq!(
        world.globals.number(7),
        0,
        "simulated wheel cleared next tick"
    );
    assert_eq!(world.globals.number(8), 21, "simulated Right button");
    assert_eq!(world.globals.number(9), 22, "simulated Middle button");
}

#[test]
fn issue_108_op122_unknown_query_echoes_input_and_wolfx_checks_pro_mode() {
    use crate::host::{AssetHost, HostError};

    struct TestProAssets {
        pro: bool,
        files: Vec<String>,
    }

    impl AssetHost for TestProAssets {
        fn exists(&self, path: &str) -> bool {
            self.files.iter().any(|p| p.eq_ignore_ascii_case(path))
        }
        fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
            if self.exists(path) {
                Ok(b"wolfx-ok".to_vec())
            } else {
                Err(HostError::NotFound(path.to_owned()))
            }
        }
        fn list_paths(&self) -> Vec<String> {
            self.files.clone()
        }
        fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            Err(HostError::NotFound(path.to_owned()))
        }
        fn is_pro_mode(&self) -> bool {
            self.pro
        }
    }

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("issue_108".into());
    lib.register_program(
        prog.clone(),
        "issue_108",
        vec![
            cmd(
                122,
                vec![3_000_000, 0x40200],
                0,
                vec!["<<UNKNOWN_TAG>>payload"],
            ),
            cmd(
                122,
                vec![3_000_001, 0x40200],
                0,
                vec!["<<LOAD_CHECK_WOLFX_FILE>>Data/Extra"],
            ),
            cmd(
                122,
                vec![3_000_002, 0x40200],
                0,
                vec!["<<LOAD_CHECK_WOLFX_FILE>>Data/Missing"],
            ),
        ],
    );

    // 1. Standard / non-Pro mode: WOLFX always yields "<<NotProMode>>"; unknown query echoes input.
    let mut world = WorldState::new();
    let mut std_assets = TestProAssets {
        pro: false,
        files: vec!["Data/Extra.wolfx".to_owned()],
    };
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        assets: Some(&mut std_assets),
        ..VmSubsystems::default()
    };
    let rep = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.string(0), "<<UNKNOWN_TAG>>payload");
    assert_eq!(world.globals.string(1), "<<NotProMode>>");
    assert_eq!(world.globals.string(2), "<<NotProMode>>");
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.code == "UNSUPPORTED_122_QUERY")
    );

    // 2. Pro mode: auto-appends ".wolfx", returns "1" for present readable file & "<<NotFound>>" for missing.
    let mut pro_world = WorldState::new();
    let mut pro_assets = TestProAssets {
        pro: true,
        files: vec!["Data/Extra.wolfx".to_owned()],
    };
    let mut pro_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    pro_vm
        .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut pro_subs = VmSubsystems {
        assets: Some(&mut pro_assets),
        ..VmSubsystems::default()
    };
    pro_vm
        .tick(&lib, &mut pro_world, &InputState::default(), &mut pro_subs)
        .unwrap();
    assert_eq!(pro_world.globals.string(1), "1");
    assert_eq!(pro_world.globals.string(2), "<<NotFound>>");
}

fn assert_issue_104_case(
    map: &Map,
    tileset: &TileSet,
    name: &str,
    bad_cmds: &[RawCommand],
    expected_code: &str,
) {
    use crate::picture::PictureManager;
    use crate::scene::MapScene;

    let mut cmds = bad_cmds.to_vec();
    cmds.push(cmd(121, vec![2_000_009, 999, 0, 0], 0, vec![]));

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named(name.into());
    lib.register_program(prog.clone(), name, cmds);

    let mut strict_world = WorldState::new();
    let mut strict_pics = PictureManager::new(320, 240).unwrap();
    let mut strict_scene =
        MapScene::load(0, map, tileset.clone(), None, [1, 1], &strict_world).unwrap();
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    strict_vm
        .spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
        .unwrap();
    let mut strict_subs = VmSubsystems {
        scene: Some(&mut strict_scene),
        pictures: Some(&mut strict_pics),
        ..VmSubsystems::default()
    };
    assert!(
        strict_vm
            .tick(
                &lib,
                &mut strict_world,
                &InputState::default(),
                &mut strict_subs,
            )
            .is_err(),
        "Strict mode must still fault on {name}"
    );

    let mut compat_world = WorldState::new();
    compat_world.execution_mode = ExecutionMode::Compat;
    let mut compat_pics = PictureManager::new(320, 240).unwrap();
    let mut compat_scene =
        MapScene::load(0, map, tileset.clone(), None, [1, 1], &compat_world).unwrap();
    let mut compat_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    compat_vm
        .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut compat_subs = VmSubsystems {
        scene: Some(&mut compat_scene),
        pictures: Some(&mut compat_pics),
        ..VmSubsystems::default()
    };
    let report = compat_vm
        .tick(
            &lib,
            &mut compat_world,
            &InputState::default(),
            &mut compat_subs,
        )
        .unwrap_or_else(|e| panic!("Compat mode crashed on {name}: {e}"));
    assert_eq!(
        compat_world.globals.number(9),
        999,
        "Compat mode must continue past {name} to sentinel"
    );
    assert!(
        report.diagnostics.iter().any(|d| d.code == expected_code),
        "expected diagnostic {expected_code} for {name}, got {:?}",
        report.diagnostics
    );
}

#[test]
fn issue_104_compat_degrades_hard_throw_error_family_while_strict_faults() {
    use wolf_data::{Map, Span, TileSet};

    let tileset = TileSet {
        span: Span::new(0, 0),
        name: ws("ts"),
        images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
        tags: vec![0; 256],
        flags_marker: 0,
        flags: vec![0; 256],
    };
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("M0"),
        tileset: 0,
        width: 4,
        height: 4,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 16]),
        tiles_span: Span::new(0, 0),
        events: Vec::new(),
    };

    let cases: &[(&str, Vec<RawCommand>, &str)] = &[
        (
            "op150_invalid_args",
            vec![cmd(150, vec![0], 0, vec![])],
            "INVALID_PICTURE_ARGS",
        ),
        (
            "op160_invalid_args",
            vec![cmd(160, vec![-1], 0, vec![])],
            "INVALID_PICTURE_ARGS",
        ),
        (
            "op281_invalid_mode",
            vec![cmd(281, vec![0x0F], 0, vec![])],
            "INVALID_SCENE_COMMAND",
        ),
        (
            "op130_missing_args",
            vec![cmd(130, vec![-1], 0, vec![])],
            "INVALID_SCENE_COMMAND",
        ),
        (
            "op130_oob_preset",
            vec![cmd(130, vec![-10_001, 999, 0, 0, 0], 0, vec![])],
            "SCENE_WORLD_DEGRADED",
        ),
        (
            "op201_invalid_args",
            vec![cmd(201, vec![], 0, vec![])],
            "INVALID_SCENE_COMMAND",
        ),
        (
            "op240_invalid_args",
            vec![cmd(240, vec![], 0, vec![])],
            "INVALID_SCENE_COMMAND",
        ),
        (
            "op111_invalid_count",
            vec![cmd(111, vec![0], 0, vec![]), cmd(499, vec![], 0, vec![])],
            "INVALID_111",
        ),
        (
            "op112_invalid_count",
            vec![cmd(112, vec![0], 0, vec![]), cmd(499, vec![], 0, vec![])],
            "INVALID_112",
        ),
        (
            "op121_invalid_args",
            vec![cmd(121, vec![2_000_000], 0, vec![])],
            "INVALID_121",
        ),
        (
            "op210_invalid_args",
            vec![cmd(210, vec![500_000], 0, vec![])],
            "INVALID_CALL",
        ),
    ];

    for (name, bad_cmds, expected_code) in cases {
        assert_issue_104_case(&map, &tileset, name, bad_cmds, expected_code);
    }
}

#[test]
fn issue_109_op123_device6_touch_queries_xy_id_bounds_and_disable_gate() {
    use crate::host::TouchPoint;
    use crate::picture::PictureManager;

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("op123_touch".into());
    lib.register_program(
        prog.clone(),
        "op123_touch",
        vec![
            // Tick 1 (no touches): all selectors return -1.
            cmd(123, vec![2_000_000, 0x601], 0, vec![]),
            cmd(123, vec![2_000_001, 0x602], 0, vec![]),
            cmd(123, vec![2_000_002, 0x603], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Tick 2 (two active touches): count=2, finger 0 clamped, finger 1 via args[2]=1, finger 2 absent (-1).
            cmd(123, vec![2_000_014, 0x600], 0, vec![]),
            cmd(123, vec![2_000_003, 0x601], 0, vec![]),
            cmd(123, vec![2_000_004, 0x602], 0, vec![]),
            cmd(123, vec![2_000_005, 0x603], 0, vec![]),
            cmd(123, vec![2_000_006, 0x1601, 1], 0, vec![]),
            cmd(123, vec![2_000_007, 0x1602, 1], 0, vec![]),
            cmd(123, vec![2_000_008, 0x1603, 1], 0, vec![]),
            cmd(123, vec![2_000_009, 0x1603, 2], 0, vec![]),
            // Disable mouse/touch via op=126 (`0x1000_0101`) -> must return -1 even while touched.
            cmd(126, vec![0x1000_0101], 0, vec![]),
            cmd(123, vec![2_000_010, 0x601], 0, vec![]),
            cmd(123, vec![2_000_011, 0x603], 0, vec![]),
            // Re-enable mouse/touch (`0x1000_0001`) and wait on touch ID (`0x683`).
            cmd(126, vec![0x1000_0001], 0, vec![]),
            cmd(123, vec![2_000_012, 0x683], 0, vec![]),
            cmd(121, vec![2_000_013, 555, 0, 0], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    let mut pictures = PictureManager::new(320, 240).unwrap();
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();

    // Tick 1: no touches
    let mut subs = VmSubsystems {
        pictures: Some(&mut pictures),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.number(0), -1);
    assert_eq!(world.globals.number(1), -1);
    assert_eq!(world.globals.number(2), -1);

    // Tick 2: two active touches (finger 0 Y > 240 clamps to 240); enters wait on 0x683.
    let mut touched = InputState::default();
    touched.set_touches(&[
        TouchPoint {
            id: 7,
            x: 120.4,
            y: 260.0,
        },
        TouchPoint {
            id: 9,
            x: 45.0,
            y: 90.0,
        },
    ]);
    let mut subs = VmSubsystems {
        pictures: Some(&mut pictures),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &touched, &mut subs).unwrap();
    assert_eq!(
        world.globals.number(14),
        2,
        "touch count 0x600 must equal 2"
    );
    assert_eq!(world.globals.number(3), 120);
    assert_eq!(world.globals.number(4), 240);
    assert_eq!(world.globals.number(5), 7);
    assert_eq!(world.globals.number(6), 45);
    assert_eq!(world.globals.number(7), 90);
    assert_eq!(world.globals.number(8), 9);
    assert_eq!(world.globals.number(9), -1);
    assert_eq!(world.globals.number(10), -1);
    assert_eq!(world.globals.number(11), -1);
    assert_eq!(world.globals.number(13), 0, "still waiting on 0x683");

    // Tick 3: still no touch -> wait must NOT resume on -1!
    let mut subs = VmSubsystems {
        pictures: Some(&mut pictures),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(
        world.globals.number(13),
        0,
        "wait must remain suspended when no touch active"
    );

    // Tick 4: touch arrives -> wait resumes and writes touch ID (7) + sentinel (555).
    let mut subs = VmSubsystems {
        pictures: Some(&mut pictures),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &touched, &mut subs).unwrap();
    assert_eq!(world.globals.number(12), 7);
    assert_eq!(world.globals.number(13), 555);
}

#[test]
fn p2_op123_device_0x500_pov_dpad_selectors_edges_wait_and_pad_gate() {
    use crate::stuck::decode_op123_flags;

    assert_eq!(decode_op123_flags(0x501), ("GamepadPov", "Level"));
    assert_eq!(decode_op123_flags(0x20503), ("GamepadPov", "RisingEdge"));
    assert_eq!(decode_op123_flags(0x30506), ("GamepadPov", "FallingEdge"));

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("op123_pov".into());
    lib.register_program(
        prog.clone(),
        "op123_pov",
        vec![
            // Tick 1 (POV Up+Right = 0x09): query all 8 selectors 0x501..=0x508.
            cmd(123, vec![2_000_000, 0x501], 0, vec![]), // dir4 (priority down/left/right/up -> right=6)
            cmd(123, vec![2_000_001, 0x502], 0, vec![]), // dir8 -> up-right=9
            cmd(123, vec![2_000_002, 0x503], 0, vec![]), // up -> 8
            cmd(123, vec![2_000_003, 0x504], 0, vec![]), // down -> 0
            cmd(123, vec![2_000_004, 0x505], 0, vec![]), // left -> 0
            cmd(123, vec![2_000_005, 0x506], 0, vec![]), // right -> 6
            cmd(123, vec![2_000_006, 0x507], 0, vec![]), // vert -> 8
            cmd(123, vec![2_000_007, 0x508], 0, vec![]), // horiz -> 6
            cmd(123, vec![2_000_008, 0x20503], 0, vec![]), // rising edge up -> 8
            cmd(180, vec![1], 0, vec![]),
            // Tick 2 (POV held Up+Right): rising edge must be 0, falling edge 0.
            cmd(123, vec![2_000_009, 0x20503], 0, vec![]),
            cmd(123, vec![2_000_010, 0x30503], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Tick 3 (POV released): falling edge up -> 8.
            cmd(123, vec![2_000_011, 0x30503], 0, vec![]),
            // Disable gamepad via op=126 (`0x1000_0102`: raw device mode + disable + sub=2 pad) and verify POV returns 0.
            cmd(126, vec![0x1000_0102], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Tick 4 (POV Down+Left = 0x06 while pad disabled): returns 0.
            cmd(123, vec![2_000_012, 0x502], 0, vec![]),
            // Re-enable gamepad (`0x1000_0002`) and wait on POV 4-dir (`0x581`).
            cmd(126, vec![0x1000_0002], 0, vec![]),
            cmd(123, vec![2_000_013, 0x581], 0, vec![]),
            cmd(121, vec![2_000_014, 777, 0, 0], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();

    // Tick 1: POV Up (bit 0) + Right (bit 3) = 0x09.
    let mut pov_ur = InputState::default();
    pov_ur.set_pad_pov_dpad(0x09);
    vm.tick(&lib, &mut world, &pov_ur, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(0), 8);
    assert_eq!(world.globals.number(1), 9);
    assert_eq!(world.globals.number(2), 8);
    assert_eq!(world.globals.number(3), 0);
    assert_eq!(world.globals.number(4), 0);
    assert_eq!(world.globals.number(5), 6);
    assert_eq!(world.globals.number(6), 8);
    assert_eq!(world.globals.number(7), 6);
    assert_eq!(world.globals.number(8), 8);
    assert_ne!(vm.polled_input_device_mask_this_tick() & 0x04, 0);

    // Tick 2: held -> rising/falling edges both 0.
    vm.tick(&lib, &mut world, &pov_ur, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(9), 0);
    assert_eq!(world.globals.number(10), 0);

    // Tick 3: released -> falling edge up = 8.
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(11), 8);

    // Tick 4: Down+Left (0x06) while pad disabled -> 0, then re-enables pad and pauses at wait 0x581.
    let mut pov_dl = InputState::default();
    pov_dl.set_pad_pov_dpad(0x06);
    vm.tick(&lib, &mut world, &pov_dl, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(12), 0);
    assert_eq!(world.globals.number(14), 0, "must wait on 0x581");

    // Tick 5: no POV input -> stays suspended.
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(14), 0);

    // Tick 6: POV Left (bit 2 = 0x04) -> wait resumes with 4 and sets sentinel 777.
    let mut pov_left = InputState::default();
    pov_left.set_pad_pov_dpad(0x04);
    vm.tick(&lib, &mut world, &pov_left, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(13), 4);
    assert_eq!(world.globals.number(14), 777);
}

#[test]
fn p2_op160_kind_neg2_preserves_prior_transition_kind_and_mask() {
    use crate::picture::PictureManager;
    use crate::render_scene::TransitionKind;

    let mut pics = PictureManager::new(320, 240).unwrap();
    // 1. Configure mask transition kind=0 with duration=30, gate=true.
    pics.execute(
        160,
        &[0, 0x10000 | 30],
        &[0, 0x10000 | 30],
        "Picture/wipe_mask.png",
        |_| Ok([320, 240]),
    )
    .unwrap();

    // 2. Update with kind=-2 ("keep current effect"): duration=12, gate=false.
    pics.execute(160, &[-2, 12], &[-2, 12], "", |_| {
        Err("kind=-2 must not re-lookup mask asset".into())
    })
    .unwrap();

    // 3. Prepare (161) and start (162) -> active transition must keep mask_path + new duration/gate!
    pics.execute(161, &[], &[], "", |_| Ok([1, 1])).unwrap();
    pics.execute(162, &[], &[], "", |_| Ok([1, 1])).unwrap();
    assert!(pics.transition_active());
    assert!(
        !pics.vm_blocked(),
        "kind=-2 cleared gate flag so VM must not block"
    );

    let scene = pics.emit_render_scene(Vec::new()).unwrap();
    let tr = scene
        .transition
        .expect("active transition must appear in RenderScene");
    assert_eq!(
        tr.kind,
        TransitionKind::Mask {
            texture: crate::render_scene::TextureRef::ImagePath("Picture/wipe_mask.png".into())
        }
    );

    // Progress finishes in 12 ticks (not the old 30 ticks).
    for _ in 0..12 {
        pics.tick(1).unwrap();
    }
    let done_scene = pics.emit_render_scene(Vec::new()).unwrap();
    assert!(
        done_scene
            .transition
            .as_ref()
            .is_none_or(|t| t.progress >= 1.0),
        "updated 12-tick duration must complete by tick 12"
    );

    // 4. Verify kind < -2 is still rejected as Unsupported.
    let err = pics
        .execute(160, &[-3, 10], &[-3, 10], "", |_| Ok([1, 1]))
        .unwrap_err();
    assert!(matches!(err, PictureError::Unsupported(_)));
}

#[test]
fn p2_op123_pov_mode4_tracks_hold_duration_and_resets_on_release_or_disable() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("pov_hold_mode4".into());
    lib.register_program(
        prog.clone(),
        "pov_hold_mode4",
        vec![
            cmd(123, vec![2_000_000, 0x40501], 0, vec![]), // 4-dir POV hold ticks
            cmd(123, vec![2_000_001, 0x40503], 0, vec![]), // Up POV hold ticks
            cmd(180, vec![1], 0, vec![]),
            cmd(123, vec![2_000_002, 0x40501], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            cmd(123, vec![2_000_003, 0x40501], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Released -> hold resets to 0
            cmd(123, vec![2_000_004, 0x40501], 0, vec![]),
            // Disable pad (`0x1000_0102`) -> hold reports 0 even while POV bit is held
            cmd(126, vec![0x1000_0102], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            cmd(123, vec![2_000_005, 0x40501], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    let mut world = WorldState::new();
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();

    let mut pov_up = InputState::default();
    pov_up.set_pad_pov_dpad(0x01);
    vm.tick(&lib, &mut world, &pov_up, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(0), 1);
    assert_eq!(world.globals.number(1), 1);

    vm.tick(&lib, &mut world, &pov_up, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(2), 2);

    vm.tick(&lib, &mut world, &pov_up, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(3), 3);

    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(4), 0);

    vm.tick(&lib, &mut world, &pov_up, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(5), 0);
}

#[test]
fn unpaired_break_continue_are_clean_noops_and_notfound_queries_do_not_degrade_and_hazards_surface()
{
    use crate::vm::compat_degrade::{CompatDegradeRisk, classify_fault_risk};

    // 1. Unpaired 171 / 176 outside any loop execute as clean PC+1 no-ops in BOTH Strict & Compat.
    for mode in [ExecutionMode::Strict, ExecutionMode::Compat] {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("unpaired_171_176".into());
        lib.register_program(
            prog.clone(),
            "unpaired_171_176",
            vec![
                cmd(171, vec![], 0, vec![]),
                cmd(121, vec![2_000_000, 11, 0, 0], 0, vec![]),
                cmd(176, vec![], 0, vec![]),
                cmd(121, vec![2_000_001, 22, 0, 0], 0, vec![]),
            ],
        );
        let mut vm = Vm::new(VmConfig {
            execution_mode: mode,
            ..VmConfig::default()
        });
        let mut world = WorldState::new();
        world.execution_mode = mode;
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let report = vm
            .tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();
        assert_eq!((world.globals.number(0), world.globals.number(1)), (11, 22));
        assert!(
            !report
                .diagnostics
                .iter()
                .any(|d| d.code == "STRUCTURAL_BLOCK_ERROR"),
            "unpaired 171/176 must never emit STRUCTURAL_BLOCK_ERROR: {:?}",
            report.diagnostics
        );
    }

    // 2. `<<GET_FILENAME_FROM_PICTURE>>` and `<<GET_TILE_FILENAME>>` returning `<<NotFound>>`
    //    must NOT emit `OP122_QUERY_DEGRADED`, while `op=255` invalid dst in Compat emits
    //    `XY_255_INVALID_DST`.
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("queries_and_xy_dst".into());
    lib.register_program(
        prog.clone(),
        "queries_and_xy_dst",
        vec![
            cmd(
                122,
                vec![3_000_000, 0x40200],
                0,
                vec!["<<GET_FILENAME_FROM_PICTURE>>90100"],
            ),
            cmd(
                122,
                vec![3_000_001, 0x40200],
                0,
                vec!["<<GET_TILE_FILENAME>>99"],
            ),
            // op=255 read to cself[0] (`1_600_000`) outside any common event -> XY_255_INVALID_DST
            cmd(255, vec![0, 0, 0, 0x11000, 1_600_000], 0, vec!["", "grid"]),
        ],
    );
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut scene = minimal_scene(&world);
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let report = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems {
                scene: Some(&mut scene),
                pictures: Some(&mut pics),
                ..VmSubsystems::default()
            },
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "<<NotFound>>");
    assert_eq!(world.globals.string(1), "<<NotFound>>");
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|d| d.code == "OP122_QUERY_DEGRADED"),
        "<<NotFound>> from picture/tile introspection must not emit OP122_QUERY_DEGRADED: {:?}",
        report.diagnostics
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "XY_255_INVALID_DST"),
        "compat op=255 invalid destination must emit XY_255_INVALID_DST: {:?}",
        report.diagnostics
    );

    // 3. M9: `UNSUPPORTED_ROUTE_OPCODE` & `UNSUPPORTED_PARTY_MODE` are `LogicHazard`.
    assert_eq!(
        classify_fault_risk("UNSUPPORTED_ROUTE_OPCODE"),
        CompatDegradeRisk::LogicHazard
    );
    assert_eq!(
        classify_fault_risk("UNSUPPORTED_PARTY_MODE"),
        CompatDegradeRisk::LogicHazard
    );
}
