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
            "op123_unknown_device_5",
            vec![cmd(123, vec![2_000_001, 0x500], 0, vec![])],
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
            // #99: SysDB writes via op=250, op=122, op=251, and row>=10000 all degrade cleanly in Compat
            cmd(250, vec![0, 0, 0, 0x0100, 123], 0, vec![]),
            cmd(122, vec![1_300_000_000, 0x0000], 0, vec!["mutate_sysdb"]),
            cmd(251, vec![0, 0, 0, 0x0100], 0, vec!["Save/sys.csv"]),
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
            // Tick 1: simulate Left click + pos (123, 456 -> clamped to 240) + wheel (-3).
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

    assert_eq!(world.globals.number(0), 123, "simulated mouse X");
    assert_eq!(
        world.globals.number(1),
        240,
        "simulated mouse Y clamped to viewport"
    );
    assert_eq!(world.systems.number(71), 123, "Sys[71] updated");
    assert_eq!(world.systems.number(72), 240, "Sys[72] updated");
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

#[test]
fn issue_104_compat_degrades_hard_throw_error_family_while_strict_faults() {
    use crate::picture::PictureManager;
    use crate::scene::MapScene;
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
        let mut cmds = bad_cmds.clone();
        cmds.push(cmd(121, vec![2_000_009, 999, 0, 0], 0, vec![]));

        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named((*name).into());
        lib.register_program(prog.clone(), *name, cmds);

        // 1. Strict mode must hard-fault on every invalid command.
        let mut strict_world = WorldState::new();
        let mut strict_pics = PictureManager::new(320, 240).unwrap();
        let mut strict_scene =
            MapScene::load(0, &map, tileset.clone(), None, [1, 1], &strict_world).unwrap();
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
                    &mut strict_subs
                )
                .is_err(),
            "Strict mode must still fault on {name}"
        );

        // 2. Compat mode must degrade with a warning diagnostic and execute the sentinel.
        let mut compat_world = WorldState::new();
        compat_world.execution_mode = ExecutionMode::Compat;
        let mut compat_pics = PictureManager::new(320, 240).unwrap();
        let mut compat_scene =
            MapScene::load(0, &map, tileset.clone(), None, [1, 1], &compat_world).unwrap();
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
            report.diagnostics.iter().any(|d| d.code == *expected_code),
            "expected diagnostic {expected_code} for {name}, got {:?}",
            report.diagnostics
        );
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
            // Tick 2 (two active touches): finger 0 clamped, finger 1 via args[2]=1, finger 2 absent (-1).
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
