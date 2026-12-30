use super::*;

#[test]
fn compute_121_direct_indirect_range_and_branches_111_112() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();
    world.globals.set_string(0, "hello_wolf".into()).unwrap();

    // Program:
    // 0: V[0..=2] = 10 + 5 (ranged 121)
    // 1: V[10] = 2_000_002 (pointer to V[2])
    // 2: *V[10] += 7 (indirect dst -> V[2] = 22)
    // 3: 111 branch: if V[2] == 22 -> case 1 (set V[3] = 100) else V[3] = 999
    // 4: 112 string branch: if S[0] contains "wolf" -> set V[4] = 77
    let prog = vec![
        cmd(
            121,
            vec![2_000_000, 10, 5, 0x10000 | 0x04 | 0x08, 2],
            0,
            vec![],
        ),
        cmd(121, vec![2_000_010, 2_000_002, 0, 0x04 | 0x08], 0, vec![]),
        cmd(
            121,
            vec![2_000_010, 7, 0, 0x10 | 0x04 | 0x08 | (1 << 8)],
            0,
            vec![],
        ),
        cmd(111, vec![1, 2_000_002, 22, 0x10 | 2], 0, vec![]),
        cmd(401, vec![1], 0, vec![]),
        cmd(121, vec![2_000_003, 100, 0, 0x04 | 0x08], 1, vec![]),
        cmd(420, vec![0], 0, vec![]),
        cmd(121, vec![2_000_003, 999, 0, 0x04 | 0x08], 1, vec![]),
        cmd(499, vec![], 0, vec![]),
        cmd(
            112,
            vec![1, ((2u32 << 28) | 3_000_000) as i32],
            0,
            vec!["wolf"],
        ),
        cmd(401, vec![1], 0, vec![]),
        cmd(121, vec![2_000_004, 77, 0, 0x04 | 0x08], 1, vec![]),
        cmd(499, vec![], 0, vec![]),
    ];
    lib.register_program(ProgramId::Named("calc".into()), "calc", prog);

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("calc".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    let report = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(report.diagnostics.is_empty());
    assert_eq!(world.globals.number(0), 15);
    assert_eq!(world.globals.number(1), 15);
    assert_eq!(world.globals.number(2), 22);
    assert_eq!(world.globals.number(3), 100);
    assert_eq!(world.globals.number(4), 77);
}

#[test]
fn loops_break_continue_and_dynamic_variable_expanded_label_jump() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();
    world.globals.set_number(9, 2); // target suffix "L2"

    // Counted loop 5 times: skip iter when V[0]==3 (continue), break when V[0]==4,
    // then dynamically jump to label "L\v[9]" (matching dynamic label `212 "L\v[9]"`!)
    let prog = vec![
        cmd(179, vec![5], 0, vec![]), // pc 0: loop 5 times
        cmd(
            121,
            vec![2_000_000, 1, 0, 0x04 | 0x08 | (1 << 8)],
            1,
            vec![],
        ), // V[0] += 1
        cmd(111, vec![1, 2_000_000, 3, 0x10 | 2], 1, vec![]), // if V[0] == 3
        cmd(401, vec![1], 1, vec![]),
        cmd(176, vec![], 2, vec![]), // continue
        cmd(499, vec![], 1, vec![]),
        cmd(111, vec![1, 2_000_000, 4, 0x10 | 2], 1, vec![]), // if V[0] == 4
        cmd(401, vec![1], 1, vec![]),
        cmd(171, vec![], 2, vec![]), // break
        cmd(499, vec![], 1, vec![]),
        cmd(
            121,
            vec![2_000_001, 1, 0, 0x04 | 0x08 | (1 << 8)],
            1,
            vec![],
        ), // V[1] += 1 (iters 1, 2)
        cmd(498, vec![], 0, vec![]),
        // Dynamic label jump
        cmd(213, vec![], 0, vec!["L\\v[9]"]),
        cmd(121, vec![2_000_002, 999, 0, 0x04 | 0x08], 0, vec![]), // skipped!
        cmd(212, vec![], 0, vec!["L\\v[9]"]),
        cmd(121, vec![2_000_002, 42, 0, 0x04 | 0x08], 0, vec![]),
    ];
    lib.register_program(ProgramId::Named("loop_label".into()), "loop_label", prog);

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("loop_label".into()),
        VarContext::default(),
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
    assert_eq!(world.globals.number(0), 4);
    assert_eq!(world.globals.number(1), 2);
    assert_eq!(world.globals.number(2), 42);
}

#[test]
fn common_call_210_300_arg_binding_return_writeback_and_211_reserve() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();

    // Common 1 ("AddTwo"): cself[10] = cself[0] + cself[1]; return cself[10]
    let callee = common_event(
        1,
        "AddTwo",
        0,
        0,
        0,
        vec![
            cmd(121, vec![1_600_010, 1_600_000, 1_600_001, 0], 0, vec![]),
            cmd(172, vec![], 0, vec![]),
        ],
        Some(1_600_010),
    );
    // Common 2 (reserved via 211): sets V[50] = 555
    let reserved = common_event(
        2,
        "Deferred",
        0,
        0,
        0,
        vec![cmd(121, vec![2_000_050, 555, 0, 0x04 | 0x08], 0, vec![])],
        None,
    );
    // Caller: calls Common 1 by name (300) with args (13, 29) -> V[20], then reserves 500_002
    let caller = vec![
        cmd(
            300,
            vec![0, 0x100_0000 | 2, 13, 29, 2_000_020],
            0,
            vec!["AddTwo"],
        ),
        cmd(211, vec![500_002, 0], 0, vec![]),
    ];
    lib.register_common_event(&callee);
    lib.register_common_event(&reserved);
    lib.register_program(ProgramId::Named("caller".into()), "caller", caller);

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("caller".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    // Tick 1 executes caller + synchronous 300 call + enqueues 211 reservation
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(20), 42);
    assert_eq!(world.globals.number(50), 0);
    // Tick 2 schedules and runs reserved Common 2 on Main fiber
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(50), 555);
}

#[test]
fn message_101_reveal_confirm_and_choice_102_with_cancel_421() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();
    world.systems.set_number(9, 30); // 1 unit per tick (Sys[9] controls 101 message speed)
    world.globals.set_string(0, "Hero".into()).unwrap();

    let prog = vec![
        cmd(101, vec![], 0, vec!["Hi \\s[0]!"]), // 8 chars ("Hi Hero!")
        cmd(102, vec![0x02], 0, vec!["Yes", "No"]), // 2 choices, cancel_nibble=0 -> 421
        cmd(401, vec![1], 0, vec![]),
        cmd(121, vec![2_000_001, 1, 0, 0x04 | 0x08], 1, vec![]),
        cmd(401, vec![2], 0, vec![]),
        cmd(121, vec![2_000_001, 2, 0, 0x04 | 0x08], 1, vec![]),
        cmd(421, vec![0], 0, vec![]),
        cmd(121, vec![2_000_001, 99, 0, 0x04 | 0x08], 1, vec![]),
        cmd(499, vec![], 0, vec![]),
    ];
    lib.register_program(ProgramId::Named("ui".into()), "ui", prog);

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("ui".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    // Tick 1 enters 101 message; Sys[13] becomes 1
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.systems.number(13), 1);
    assert_eq!(vm.active_message().unwrap().expanded_text, "Hi Hero!");
    assert!(!vm.active_message().unwrap().is_fully_revealed());

    // First confirm edge fast-forwards reveal; because `101` is immediately followed by `102`,
    // completing reveal attaches `101` to `102` Choice immediately without an extra confirm!
    let mut confirm_in = InputState::default();
    confirm_in.logical.buttons = 1;
    // Release once so confirm edge is detected cleanly
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    vm.tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm.active_message().unwrap().is_fully_revealed());
    assert_eq!(world.systems.number(12), 1);

    // Now simultaneously displaying the attached `101` message AND `102` Choice ["Yes", "No"]
    let ch = vm.active_choice().unwrap();
    assert_eq!(ch.options, vec!["Yes", "No"]);

    // Press cancel -> jumps to 421 cancel branch setting V[1] = 99 and closing both 102 & attached 101
    let mut cancel_in = InputState::default();
    cancel_in.logical.buttons = 2;
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    vm.tick(&lib, &mut world, &cancel_in, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm.active_choice().is_none());
    assert!(vm.active_message().is_none());
    assert_eq!(world.systems.number(12), 0);
    assert_eq!(world.globals.number(1), 99);
}

#[test]
fn input_123_wait_query_124_multifiber_budget_and_strict_vs_compat() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();

    // Parallel always common event (trigger_mode = 3) increments V[90] every tick after 180 wait(1)
    let parallel = common_event(
        5,
        "Counter",
        3,
        0,
        0,
        vec![
            cmd(
                121,
                vec![2_000_090, 1, 0, 0x04 | 0x08 | (1 << 8)],
                0,
                vec![],
            ),
            cmd(180, vec![1], 0, vec![]),
        ],
        None,
    );
    lib.register_common_event(&parallel);

    // Main waits for key 28 (123 keyboard wait) then queries picture 7 existence (124)
    let main_prog = vec![
        cmd(123, vec![2_000_000, 0x1000 | 0x100 | 0x80, 28], 0, vec![]),
        cmd(124, vec![2_000_001, 0x4000, 7, 9], 0, vec![]),
        cmd(9999, vec![], 0, vec![]), // unknown opcode to test Strict vs Compat
    ];
    lib.register_program(ProgramId::Named("main".into()), "main", main_prog);

    // Create undivided picture 7 so 124 returns 1
    let mut pics = PictureManager::new(320, 240).unwrap();
    let create_pic7 = [0, 7, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    pics.execute(150, &create_pic7, &create_pic7, "Picture/test.png", |_| {
        Ok([32, 32])
    })
    .unwrap();

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("main".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    // Tick 1: Main blocks on 123 key wait; Parallel common 5 spawns & increments V[90] to 1
    let mut subs = VmSubsystems {
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    let r1 = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert!(r1.diagnostics.is_empty());
    assert_eq!(world.globals.number(0), 0);
    assert_eq!(world.globals.number(90), 1);

    // Tick 2: Press key 28 -> Main wakes, runs 124 (V[1]=1), hits opcode 9999 -> Compat warning
    let mut inp = InputState::default();
    inp.set_key(28, true);
    let r2 = vm.tick(&lib, &mut world, &inp, &mut subs).unwrap();
    assert_eq!(world.globals.number(0), 1);
    assert_eq!(world.globals.number(1), 1);
    assert_eq!(r2.diagnostics.len(), 1);
    assert_eq!(r2.diagnostics[0].severity, DiagnosticSeverity::Warning);
    assert_eq!(r2.diagnostics[0].code, "UNSUPPORTED_OPCODE");

    // Strict mode faults immediately on opcode 9999
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    lib.register_program(
        ProgramId::Named("bad".into()),
        "bad",
        vec![cmd(9999, vec![], 0, vec![])],
    );
    strict_vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("bad".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
    let err = strict_vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap_err();
    assert!(matches!(err, VmError::StrictFault { code, .. } if code == "UNSUPPORTED_OPCODE"));
}

#[test]
fn global_instruction_budget_preempts_infinite_loop_and_resumes_cleanly() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();
    // Infinite 170 loop incrementing V[0] every pass
    let prog = vec![
        cmd(170, vec![], 0, vec![]),
        cmd(
            121,
            vec![2_000_000, 1, 0, 0x04 | 0x08 | (1 << 8)],
            1,
            vec![],
        ),
        cmd(498, vec![], 0, vec![]),
    ];
    lib.register_program(ProgramId::Named("spin".into()), "spin", prog);

    let mut vm = Vm::new(VmConfig {
        instruction_budget_per_tick: 50,
        ..VmConfig::default()
    });
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("spin".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let r1 = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(r1.budget_exhausted);
    assert_eq!(r1.instructions_executed, 50);
    let count_after_1 = world.globals.number(0);
    assert!(count_after_1 > 0);

    let r2 = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(r2.budget_exhausted);
    assert!(world.globals.number(0) > count_after_1);
}

#[test]
fn end_to_end_vm_scene_audio_save_store_integration() {
    use crate::host::InMemorySaveStore;
    use crate::scene::{MapScene, PLAYER_ACTOR_ID};
    use wolf_data::{Map, MoveData, RouteCommand, TileSet};

    let mut world = WorldState::new();
    let mut audio = AudioController::new();
    let mut save_store = InMemorySaveStore::new();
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
    let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();

    // Program: 201 move player right + 202 wait + 124 query player tile X + 130 transfer + 122 write save
    let mut move_cmd = cmd(201, vec![PLAYER_ACTOR_ID], 0, vec![]);
    move_cmd.terminator = 1;
    move_cmd.movement = Some(Box::new(MoveData {
        unknown: [0; 5],
        flags: 0x04,
        routes: vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 2, // right
            args: vec![],
        }],
    }));

    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Named("integration".into()),
        "integration",
        vec![
            move_cmd,
            cmd(202, vec![], 0, vec![]),
            cmd(124, vec![2_000_005, 0x1000, PLAYER_ACTOR_ID, 0], 0, vec![]), // player X tile
            cmd(130, vec![-1, 5, 6, 3, 0], 0, vec![]),
            cmd(122, vec![3_000_000, 0x000], 0, vec!["moved=\\v[5]"]),
            cmd(122, vec![3_000_000, 0x600], 0, vec!["Save/progress.txt"]),
        ],
    );

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("integration".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    for _ in 0..25 {
        scene
            .tick(&mut world, [320, 240], None, vm.input_policy, false)
            .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            audio: Some(&mut audio),
            save_store: Some(&mut save_store),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
    }

    assert_eq!(world.globals.number(5), 3); // started at X=2, stepped right to X=3
    assert_eq!(scene.pending_transfer.as_ref().unwrap().map_id, 3);
    assert_eq!(
        save_store
            .read_named("Save/progress.txt")
            .unwrap()
            .as_deref(),
        Some(&b"moved=3"[..])
    );
}

#[test]
fn message_rate_zero_does_not_stall_and_thresholds_are_one_based() {
    // Default Sys[11] == 0 => instant reveal, never stalls forever
    let mut msg_zero = MessageState::new("AB".into(), "AB".into(), 0, false).unwrap();
    assert!(msg_zero.is_fully_revealed());
    assert_eq!(msg_zero.visible_text(), "AB");
    assert!(msg_zero.tick(true)); // first confirm dismisses immediately

    // Progressive rate = 30 (1 unit/tick) with instant span and wait uses exact 1-based thresholds:
    // unit 0 is NOT visible at accumulator == 0.0; unit 1 ('A') appears on tick 1;
    // instant span \>BC\< jumps to 3 on tick 2; \w[2] pauses 2 ticks before 'D' (unit 4).
    let mut msg =
        MessageState::new(r"A\>BC\<\w[2]D".into(), r"A\>BC\<\w[2]D".into(), 30, false).unwrap();
    assert_eq!(msg.visible_text(), "");
    assert!(!msg.tick(false));
    assert_eq!(msg.visible_text(), "A");
    assert!(!msg.tick(false));
    assert_eq!(msg.visible_text(), "ABC");
    assert!(!msg.tick(false)); // wait frame 1
    assert_eq!(msg.visible_text(), "ABC");
    assert!(!msg.tick(false)); // wait frame 2
    assert_eq!(msg.visible_text(), "ABC");
    assert!(!msg.tick(false)); // resumes -> reveals 'D'
    assert_eq!(msg.visible_text(), "ABCD");
}

#[test]
fn picture_150_uses_asset_host_dimensions_including_nine_slice_window() {
    use crate::host::HostError;

    struct MockAssets;
    impl AssetHost for MockAssets {
        fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
            Err(HostError::NotFound(path.to_owned()))
        }
        fn exists(&self, _path: &str) -> bool {
            true
        }
        fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            match path {
                "Picture/win.png" => Ok([36, 36]), // 36 % 3 == 0 valid 9-slice skin
                "Picture/hero.png" => Ok([96, 128]),
                _ => Err(HostError::NotFound(path.to_owned())),
            }
        }
    }

    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();
    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut assets = MockAssets;

    // 150 variant 0 (image) for pic 1 (96x128) + variant 3 (9-slice window 120x60) for pic 2 (36x36 skin)
    // + 124 query pic 1 width -> V[0], pic 1 height -> V[1], pic 2 width -> V[2]
    let prog = vec![
        cmd(
            150,
            vec![0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
            0,
            vec!["Picture/hero.png"],
        ),
        cmd(
            150,
            vec![0x30, 2, 0, 120, 60, 0, 255, 10, 10, 100, 0],
            0,
            vec!["Picture/win.png"],
        ),
        cmd(124, vec![2_000_000, 0x4000, 1, 2], 0, vec![]),
        cmd(124, vec![2_000_001, 0x4000, 1, 3], 0, vec![]),
        cmd(124, vec![2_000_002, 0x4000, 2, 2], 0, vec![]),
    ];
    lib.register_program(ProgramId::Named("pics".into()), "pics", prog);

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("pics".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    let mut subs = VmSubsystems {
        pictures: Some(&mut pics),
        assets: Some(&mut assets),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.number(0), 96);
    assert_eq!(world.globals.number(1), 128);
    assert_eq!(world.globals.number(2), 120);
}

fn build_milestone2_mutable_db_world() -> WorldState {
    use crate::arithmetic::DatabaseKind;
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut world = WorldState::new();
    // Load a 1-type Mutable DB so 7-arg 121 can write dynamically into CDB[0:1:0]
    world
        .databases
        .load(
            DatabaseKind::Mutable,
            &Database {
                version: 0xC4,
                is_utf8: true,
                compressed: false,
                had_guidelines_notice: false,
                types: vec![DatabaseType {
                    span: Span::new(0, 0),
                    tag: 100_000,
                    extra: None,
                    fields: vec![1000],
                    rows: vec![
                        DatabaseRow {
                            span: Span::new(0, 0),
                            integers: vec![0],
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
            },
            None,
        )
        .unwrap();
    world
}

#[test]
fn milestone2_opcodes_105_174_177_178_230_231_121_7arg_124_multiplexer_and_common_slot_return() {
    use crate::arithmetic::DatabaseKind;
    use crate::world::DatabaseValue;

    let mut lib = ProgramLibrary::new();
    let mut world = build_milestone2_mutable_db_world();

    // Common 10: returns STRING cself[8] (native slot index `8`, NOT 1_600_008!)
    let str_ret = common_event(
        10,
        "ReturnStr",
        0,
        0,
        0,
        vec![
            cmd(122, vec![1_600_008, 0], 0, vec!["hello_\\cself[5]"]),
            // Query current common ID via 124 0x3000 3-arg selector 17 -> V[17]
            cmd(124, vec![2_000_017, 0x3000, 17], 0, vec![]),
        ],
        Some(8),
    );
    // Common 11: called relatively via 210 target `600_101` (cur_common=10 -> 10+1=11), returns NUMERIC slot `12`
    let num_ret = common_event(
        11,
        "ReturnNum",
        0,
        0,
        0,
        vec![cmd(121, vec![1_600_012, 321, 0, 0x04 | 0x08], 0, vec![])],
        Some(12),
    );
    // Common 10 wrapper calling Common 11 relatively (`600_101`) & testing 121 7-arg + 105/107/177/178/230/231/150/174
    let driver = common_event(
        10,
        "Driver",
        0,
        0,
        0,
        vec![
            // Call Common 11 relatively (600_101 = +1) -> V[30]
            cmd(210, vec![600_101, 0x0100_0000, 2_000_030], 0, vec![]),
            // Query current common ID (10) via 124 0x3000 3-arg selector 17 -> V[17]
            cmd(124, vec![2_000_017, 0x3000, 17], 0, vec![]),
            // 7-arg 121 dynamic write into Mutable DB base 1_100_000_000 (type=0, row=1, field=0) += 35 -> 45
            cmd(
                121,
                vec![1_100_000_000, 35, 0, 0x04 | 0x08 | (1 << 8), 0, 1, 0],
                0,
                vec![],
            ),
            // 150 variant 2 text picture with missing inline `\img[missing.png]` + 150 op=2 delete with args[4]=6579300
            cmd(
                150,
                vec![0x20, 5, 0, 1, 1, 1, 255, 10, 20, 100, 0],
                0,
                vec![r"\c[2]\E\img[missing.png]OK"],
            ),
            cmd(150, vec![0x0100_0002, 5, 0, 0, 6_579_300, 5], 0, vec![]),
            // 105, 107, 10001, 177, 178, 230, 231, 174
            cmd(105, vec![], 0, vec![]),
            cmd(107, vec![], 0, vec![]),
            cmd(10001, vec![], 0, vec![]),
            cmd(177, vec![], 0, vec![]),
            cmd(230, vec![], 0, vec![]),
            cmd(174, vec![], 0, vec![]),
        ],
        None,
    );
    // Register Common 9 for string-return test + Common 10/11
    let mut str_ret_ce = str_ret;
    str_ret_ce.id = 9;
    lib.register_common_event(&str_ret_ce);
    lib.register_common_event(&driver);
    lib.register_common_event(&num_ret);

    let caller = common_event(
        1,
        "Caller",
        0,
        0,
        0,
        vec![
            cmd(122, vec![1_600_005, 0], 0, vec!["wolf"]),
            // Call CE9 ("ReturnStr") passing cself[5] -> output into cself[5] (string return!)
            cmd(
                300,
                vec![0, 0x0100_0010, 1_600_005, 1_600_005],
                0,
                vec!["ReturnStr"],
            ),
            // Call CE10 ("Driver")
            cmd(210, vec![500_010, 0], 0, vec![]),
        ],
        None,
    );
    lib.register_common_event(&caller);

    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(1),
        VarContext {
            map_id: None,
            event_id: None,
            common_event: Some(1),
        },
        &lib,
    )
    .unwrap();
    let mut subs = VmSubsystems {
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    let report = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert!(report.diagnostics.is_empty());
    assert_eq!(world.commons.string(105), "hello_wolf");
    assert_eq!(world.globals.number(30), 321);
    assert_eq!(world.globals.number(17), 10);
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 1,
                field: 0,
            })
            .unwrap(),
        DatabaseValue::Number(45)
    );
    assert!(!pics.picture_exists(5));
    assert!(vm.non_pic_paused);
    assert!(vm.allows_move_during_event());
    assert!(vm.return_to_title_requested);
}

#[test]
fn milestone3_123_wait_yields_and_edge_gates_plus_102_empty_filter_and_offset_401() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();

    // 1. Loop { 123(wait, logical confirm 0x90) -> V[0]; V[1] += 1 }
    // Holding confirm across 5 ticks must NOT spin within a tick or repeat on held frames!
    let loop_prog = vec![
        cmd(170, vec![], 0, vec![]),
        cmd(123, vec![2_000_000, 0x90], 1, vec![]),
        cmd(
            121,
            vec![2_000_001, 1, 0, 0x04 | 0x08 | (1 << 8)],
            1,
            vec![],
        ),
        cmd(498, vec![], 0, vec![]),
    ];
    lib.register_program(ProgramId::Named("wait123".into()), "wait123", loop_prog);

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("wait123".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let mut confirm_in = InputState::default();
    confirm_in.logical.buttons = 1;
    // Tick 1: enters 123(wait) and yields immediately (even though confirm is down!)
    let r1 = vm
        .tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
        .unwrap();
    assert!(!r1.budget_exhausted);
    assert_eq!(world.globals.number(1), 0);
    // Tick 2..4 while confirm stays held: already held on tick 1 -> no rising edge -> V[1] stays 0
    for _ in 0..3 {
        let r = vm
            .tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(!r.budget_exhausted);
        assert_eq!(world.globals.number(1), 0);
    }
    // Tick 5: release confirm; Tick 6: press confirm -> rising edge wakes ONCE, increments V[1] to 1, yields at 123!
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    let r6 = vm
        .tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
        .unwrap();
    assert!(!r6.budget_exhausted);
    assert_eq!(world.globals.number(0), 10);
    assert_eq!(world.globals.number(1), 1);
    // Tick 7 while confirm remains held: does NOT re-trigger!
    vm.tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 1);

    // 2. 102 Choice with empty expanded options AND 2-based `401 args=[2, 3, 4, 5]` (Drago Noka / Shiori layout)
    let choice_prog = vec![
        cmd(
            102,
            vec![0x14], // count = 4, cancel = option 1 (orig index 0)
            0,
            vec!["", r"\E\f[50]Start", "", "Config"],
        ),
        cmd(401, vec![2], 0, vec![]),
        cmd(121, vec![2_000_010, 100, 0, 0x04 | 0x08], 1, vec![]),
        cmd(401, vec![3], 0, vec![]),
        cmd(121, vec![2_000_010, 200, 0, 0x04 | 0x08], 1, vec![]),
        cmd(401, vec![4], 0, vec![]),
        cmd(121, vec![2_000_010, 300, 0, 0x04 | 0x08], 1, vec![]),
        cmd(401, vec![5], 0, vec![]),
        cmd(121, vec![2_000_010, 400, 0, 0x04 | 0x08], 1, vec![]),
        cmd(499, vec![], 0, vec![]),
    ];
    lib.register_program(
        ProgramId::Named("choice102".into()),
        "choice102",
        choice_prog,
    );

    let mut vm2 = Vm::default();
    vm2.spawn(
        FiberKind::Main,
        ProgramId::Named("choice102".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm2.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    let ch = vm2.active_choice().unwrap();
    // Empty slots hidden; cursor starts at visible index 0 ("\E\f[50]Start")
    assert_eq!(ch.options, vec![r"\E\f[50]Start", "Config"]);
    assert_eq!(ch.cursor, 0);
    // Confirming cursor 0 jumps to original option 1's branch (401 [3] -> V[10] = 200!)
    vm2.tick(&lib, &mut world, &confirm_in, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(10), 200);
}

#[test]
fn input_control_126_nibble_layout_keeps_confirm_and_sub_while_blocking_dirs_and_cancel() {
    let mut world = WorldState::new();
    let mut lib = ProgramLibrary::new();
    // Matches The Boogie Man Map 1 Ev 1: `126 [754]` (`0x2F2`) disables dirs (0xF0) + Cancel (0x02),
    // keeping Confirm (0x01) + Sub (0x04) active for `123` polls and `101` message confirm!
    let prog = vec![
        cmd(126, vec![0x2F2], 0, vec![]),
        cmd(123, vec![2_000_001, 0x40], 0, vec![]), // poll Sub (0x40 -> 12)
        cmd(123, vec![2_000_002, 0x20], 0, vec![]), // poll Cancel (0x20 -> 0, masked by 0x02!)
        cmd(123, vec![2_000_003, 0x01], 0, vec![]), // poll dir4 (0x01 -> 0, masked by 0xF0!)
        cmd(123, vec![2_000_004, 0x10], 0, vec![]), // poll Confirm (0x10 -> 10)
    ];
    lib.register_program(ProgramId::Named("policy_test".into()), "policy_test", prog);
    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("policy_test".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let mut all_pressed = InputState::default();
    all_pressed.logical.buttons = 0x07; // Confirm + Cancel + Sub
    all_pressed.logical.directions[0] = 6; // Right
    vm.tick(&lib, &mut world, &all_pressed, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 12); // Sub accepted!
    assert_eq!(world.globals.number(2), 0); // Cancel blocked!
    assert_eq!(world.globals.number(3), 0); // Direction blocked!
    assert_eq!(world.globals.number(4), 10); // Confirm accepted!
}
