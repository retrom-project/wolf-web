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

    // op=125 high-nibble >= 2 emits a deduplicated warning diagnostic without aborting.
    let mut lib125 = ProgramLibrary::new();
    let prog125 = ProgramId::Named("op125_diag".into());
    lib125.register_program(
        prog125.clone(),
        "op125_diag",
        vec![
            cmd(125, vec![0x2000_0009, 100, 200], 0, vec![]),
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
            cmd(123, vec![2_000_000, 0x401], 0, vec![]), // L-stick X
            cmd(123, vec![2_000_001, 0x402], 0, vec![]), // L-stick Y
            cmd(123, vec![2_000_002, 0x403], 0, vec![]), // L-stick angle
            cmd(123, vec![2_000_003, 0x404], 0, vec![]), // L-stick tilt
            cmd(123, vec![2_000_004, 0x405], 0, vec![]), // R-stick X
            cmd(123, vec![2_000_005, 0x406], 0, vec![]), // R-stick Y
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
    // L-stick down (0, 1000 -> angle 900, tilt 1000); R-stick up-left (-600, -800 -> tilt 1000)
    input.set_pad_sticks(0, 1000, -600, -800);
    let rep = vm
        .tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert!(rep.diagnostics.is_empty(), "device=4 must not emit warning");
    assert_eq!(world.globals.number(0), 0);
    assert_eq!(world.globals.number(1), 1000);
    assert_eq!(world.globals.number(2), 900);
    assert_eq!(world.globals.number(3), 1000);
    assert_eq!(world.globals.number(4), -600);
    assert_eq!(world.globals.number(5), -800);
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
