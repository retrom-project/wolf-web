use super::*;

#[test]
fn query_124_mouse_misc_3000_and_picture_hover_4000_selector8() {
    let mut world = WorldState::new();
    let mut lib = ProgramLibrary::new();
    let mut pics = PictureManager::new(1024, 576).unwrap();
    let create_btn = [0, 15_000, 0, 1, 1, 1, 255, 20, 500, 100, 0];
    pics.execute(150, &create_btn, &create_btn, "save_icon.png", |_| {
        Ok([64, 64])
    })
    .unwrap();

    // Main fiber running Common(65) paused on wait
    lib.register_program(
        ProgramId::Common(65),
        "MainMenu",
        vec![cmd(180, vec![10], 0, vec![])],
    );
    // Parallel fiber polling `124 0x3000` mouse/foreground-event & `124 0x4000` sel 8 hover
    lib.register_program(
        ProgramId::Common(223),
        "MousePoll",
        vec![
            cmd(124, vec![2_000_001, 0x3000, 7], 0, vec![]), // left click state (0/1/2)
            cmd(124, vec![2_000_002, 0x3000, 8], 0, vec![]), // right click state
            cmd(124, vec![2_000_003, 0x3000, 10], 0, vec![]), // wheel delta
            cmd(124, vec![2_000_004, 0x3000, 11], 0, vec![]), // delta X
            cmd(124, vec![2_000_005, 0x3000, 12], 0, vec![]), // delta Y
            cmd(124, vec![2_000_006, 0x3000, 18], 0, vec![]), // foreground Main event ID -> 500065
            cmd(124, vec![2_000_007, 0x3000, 20], 0, vec![]), // mouse X
            cmd(124, vec![2_000_008, 0x3000, 21], 0, vec![]), // mouse Y
            cmd(124, vec![2_000_009, 0x4000, 15_000, 8], 0, vec![]), // mouse on pic 15000
            cmd(180, vec![1], 0, vec![]),
        ],
    );

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(65),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm.spawn(
        FiberKind::ParallelCommon { common_id: 223 },
        ProgramId::Common(223),
        VarContext {
            map_id: None,
            event_id: None,
            common_event: Some(223),
        },
        &lib,
    )
    .unwrap();

    // Tick 1: newly left-clicked on Save icon at (40, 536) with wheel +1
    let mut inp1 = InputState::default();
    inp1.pointer.position = [40.0, 536.0];
    inp1.pointer.buttons = 0x01;
    inp1.pointer.wheel_delta = 1;
    inp1.pointer.inside_viewport = true;
    {
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &inp1, &mut subs).unwrap();
    }
    assert_eq!(world.globals.number(1), 2); // newly pressed!
    assert_eq!(world.globals.number(2), 0);
    assert_eq!(world.globals.number(3), 1);
    assert_eq!(world.globals.number(4), 40);
    assert_eq!(world.globals.number(5), 536);
    assert_eq!(world.globals.number(6), 500_065);
    assert_eq!(world.globals.number(7), 40);
    assert_eq!(world.globals.number(8), 536);
    assert_eq!(world.globals.number(9), 1); // hovering over picture 15000!

    // Tick 2: still held, moved off picture to (200, 100)
    let mut inp2 = inp1;
    inp2.pointer.position = [200.0, 100.0];
    inp2.pointer.wheel_delta = 0;
    {
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &inp2, &mut subs).unwrap();
    }
    // Re-spawn parallel poll check on tick 3 (tick 2 woke from 180[1] and completed)
    vm.spawn(
        FiberKind::ParallelCommon { common_id: 223 },
        ProgramId::Common(223),
        VarContext {
            map_id: None,
            event_id: None,
            common_event: Some(223),
        },
        &lib,
    )
    .unwrap();
    let mut inp3 = inp2;
    inp3.pointer.position = [210.0, 90.0];
    {
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &inp3, &mut subs).unwrap();
    }
    assert_eq!(world.globals.number(1), 1); // held!
    assert_eq!(world.globals.number(4), 10); // delta X = 210 - 200
    assert_eq!(world.globals.number(5), -10); // delta Y = 90 - 100
    assert_eq!(world.globals.number(9), 0); // no longer inside pic 15000
}

#[test]
fn keyboard_123_any_key_scan_returns_shifted_dik_codes() {
    let mut world = WorldState::new();
    let mut lib = ProgramLibrary::new();
    // `123 [dst, 0x100, 100]` (no `0x1000` filter -> any-key scan returning `100 + DIK_*`)
    // plus rising-edge mode (`0x20100`)
    let prog = vec![
        cmd(123, vec![2_000_001, 0x100, 100], 0, vec![]),
        cmd(123, vec![2_000_002, 0x20100, 100], 0, vec![]),
    ];
    lib.register_program(ProgramId::Common(66), "kb_scan", prog);

    let mut vm = Vm::default();
    // Tick 1: press X (`DIK_X = 45` -> `145`)
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(66),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    let mut inp = InputState::default();
    inp.set_key(45, true);
    vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 145);
    assert_eq!(world.globals.number(2), 145);

    // Tick 2: still holding X (`145` on level poll, `0` on rising-edge poll)
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(66),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 145);
    assert_eq!(world.globals.number(2), 0);

    // Tick 3: press Left Ctrl (`DIK_LCONTROL = 29` -> `129`) after releasing X
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(66),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    let mut inp_ctrl = InputState::default();
    inp_ctrl.set_key(29, true);
    vm.tick(&lib, &mut world, &inp_ctrl, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 129);
    assert_eq!(world.globals.number(2), 129);
}

pub(super) fn make_simple_map_event(id: u32, trigger: u8) -> wolf_data::MapEvent {
    use wolf_data::{MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement};
    let page = Page {
        span: Span::new(0, 0),
        graphic: PageGraphic {
            tile_id: -1,
            name: ws(""),
            direction: 2,
            frame: 1,
            opacity: 255,
            render_mode: 0,
        },
        conditions: PageConditions {
            trigger,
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
        flags: 0x01,
        route_flags: 0,
        routes: vec![],
        commands: vec![],
        features_count: 4,
        shadow_graphic: 0,
        collision_width: 0,
        collision_height: 0,
        page_transfer: None,
        extra_features: vec![],
    };
    MapEvent {
        span: Span::new(0, 0),
        id,
        name: ws(&format!("Ev{id}")),
        x: id,
        y: 0,
        pages: vec![page],
    }
}

#[test]
fn erase_event_173_resolves_target_stops_parallel_fiber_and_guards_map_mismatch() {
    use wolf_data::{Map, TileSet};

    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("Set"),
        images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
        tags: vec![0; 256],
        flags_marker: 0,
        flags: vec![0; 256],
    };
    let map0 = Map {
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
        events: vec![
            make_simple_map_event(0, 1),
            make_simple_map_event(1, 2),
            make_simple_map_event(2, 0),
        ],
    };
    let mut world = WorldState::new();
    world.globals.set_number(50, 2); // variable-resolved erase target (`Ev 2`)
    let mut scene0 = MapScene::load(0, &map0, ts.clone(), None, [0, 0], &world).unwrap();

    let mut lib = ProgramLibrary::new();
    // Main (Map 0 Ev 0): erases explicit Ev 1 (`173 [1, 0]`), var-resolved Ev 2 (`173 [2_000_050, 0]`),
    // ignores player (`173 [-1, 0]`), warns gracefully on missing Ev 99 in Compat, then runs >64 ops
    // so round-robin would yield to ParallelMapEvent Ev 1 if `173` hadn't stopped it immediately!
    let mut main_cmds = vec![
        cmd(173, vec![1, 0], 0, vec![]),
        cmd(173, vec![2_000_050, 0], 0, vec![]),
        cmd(173, vec![-1, 0], 0, vec![]),
        cmd(173, vec![99, 0], 0, vec![]),
    ];
    for _ in 0..70 {
        main_cmds.push(cmd(121, vec![2_000_010, 1, 0, 0x100], 0, vec![])); // V[10] += 1
    }
    lib.register_program(
        ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        },
        "m0_ev0",
        main_cmds,
    );
    // Parallel Ev 1 increments V[99] if it ever runs after Main erases it!
    lib.register_program(
        ProgramId::MapPage {
            map_id: 0,
            event_id: 1,
            page_index: 0,
        },
        "m0_ev1_parallel",
        vec![cmd(121, vec![2_000_099, 1, 0, 0x100], 0, vec![])],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(
        FiberKind::Main,
        ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        },
        VarContext {
            map_id: Some(0),
            event_id: Some(0),
            common_event: None,
        },
        &lib,
    )
    .unwrap();
    vm.spawn(
        FiberKind::ParallelMapEvent {
            map_id: 0,
            event_id: 1,
            page_index: 0,
        },
        ProgramId::MapPage {
            map_id: 0,
            event_id: 1,
            page_index: 0,
        },
        VarContext {
            map_id: Some(0),
            event_id: Some(1),
            common_event: None,
        },
        &lib,
    )
    .unwrap();

    let report = {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene0),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap()
    };
    assert!(scene0.actor(1).unwrap().erased);
    assert!(scene0.actor(2).unwrap().erased);
    assert!(!scene0.actor(0).unwrap().erased);
    assert_eq!(world.globals.number(10), 70);
    assert_eq!(
        world.globals.number(99),
        0,
        "erased parallel Ev 1 must not run in the same tick"
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "UNKNOWN_ERASE_EVENT")
    );

    // Map-mismatch guard: Map 0 Ev 0 executing trailing `173 [-2, 0]` after transferring to Map 1
    // must NOT erase Map 1 Ev 0!
    verify_erase_event_173_map_mismatch_guard(&mut vm, &mut lib, &mut world, map0, ts);
}

fn verify_erase_event_173_map_mismatch_guard(
    vm: &mut Vm,
    lib: &mut ProgramLibrary,
    world: &mut WorldState,
    map0: wolf_data::Map,
    ts: wolf_data::TileSet,
) {
    let map1 = wolf_data::Map {
        events: vec![make_simple_map_event(0, 1)],
        ..map0
    };
    let mut scene1 = MapScene::load(1, &map1, ts, None, [0, 0], world).unwrap();
    lib.register_program(
        ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 1,
        },
        "m0_ev0_tail",
        vec![cmd(173, vec![-2, 0], 0, vec![])],
    );
    vm.spawn(
        FiberKind::Main,
        ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 1,
        },
        VarContext {
            map_id: Some(0),
            event_id: Some(0),
            common_event: None,
        },
        lib,
    )
    .unwrap();
    {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene1),
            ..VmSubsystems::default()
        };
        vm.tick(lib, world, &InputState::default(), &mut subs)
            .unwrap();
    }
    assert!(
        !scene1.actor(0).unwrap().erased,
        "trailing 173 [-2, 0] from Map 0 Ev 0 must not erase Map 1 Ev 0"
    );
}

#[test]
fn missing_common_call_210_300_warns_and_skips_in_compat_but_faults_in_strict() {
    let mut lib = ProgramLibrary::new();
    // Calls missing CE by name (`300`, with output_dst `V[1]`) and missing CE by ID (`210`),
    // then sets `V[2] = 77` to confirm execution continues in Compat while preserving `V[1]`.
    let prog = vec![
        cmd(
            300,
            vec![0, 0x100_0000, 2_000_001],
            0,
            vec!["RenamedMissingCommonEvent"],
        ),
        cmd(210, vec![500_999, 0], 0, vec![]),
        cmd(121, vec![2_000_002, 77, 0, 0], 0, vec![]),
    ];
    lib.register_program(ProgramId::Common(10), "caller", prog);

    // Compat mode: emits Warning diagnostics (`MISSING_COMMON_EVENT`), preserves V[1], runs V[2]=77
    let mut world = WorldState::new();
    world.globals.set_number(1, 123);
    let mut vm_compat = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm_compat
        .spawn(
            FiberKind::Main,
            ProgramId::Common(10),
            VarContext::default(),
            &lib,
        )
        .unwrap();
    let report = vm_compat
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert_eq!(world.globals.number(1), 123);
    assert_eq!(world.globals.number(2), 77);
    let missing_diags: Vec<_> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "MISSING_COMMON_EVENT")
        .collect();
    assert_eq!(missing_diags.len(), 2);

    // Strict mode: faults immediately on missing `300` target
    let mut strict_world = WorldState::new();
    let mut vm_strict = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm_strict
        .spawn(
            FiberKind::Main,
            ProgramId::Common(10),
            VarContext::default(),
            &lib,
        )
        .unwrap();
    let err = vm_strict
        .tick(
            &lib,
            &mut strict_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap_err();
    assert!(matches!(err, VmError::StrictFault { ref code, .. } if code == "MISSING_COMMON_EVENT"));
}

#[test]
fn call_event_210_invokes_map_event_page_and_preserves_self_vars_and_return() {
    let mut lib = ProgramLibrary::new();
    // Map 9 Ev 5 page 1 calls Ev 0 page 1 (`210 [0, 1]`), then calls itself page 2 (`210 [-1, 2]`),
    // then calls missing Ev 0 page 9 (`210 [0, 9]`, skipped in Compat), then sets V[30] = 999.
    lib.register_program(
        ProgramId::MapPage {
            map_id: 9,
            event_id: 5,
            page_index: 1,
        },
        "map9_ev5_p1",
        vec![
            cmd(210, vec![0, 1], 0, vec![]),
            cmd(210, vec![-1, 2], 0, vec![]),
            cmd(210, vec![0, 9], 0, vec![]),
            cmd(121, vec![2_000_030, 999, 0, 0], 0, vec![]),
        ],
    );
    // Map 9 Ev 0 page 1 reads its OWN Self[0] (`1_100_000`) -> copies to V[10]
    lib.register_program(
        ProgramId::MapPage {
            map_id: 9,
            event_id: 0,
            page_index: 1,
        },
        "map9_ev0_p1",
        vec![cmd(121, vec![2_000_010, 1_100_000, 0, 0], 0, vec![])],
    );
    // Map 9 Ev 5 page 2 reads Ev 5's Self[0] (`1_100_000`) -> copies to V[20]
    lib.register_program(
        ProgramId::MapPage {
            map_id: 9,
            event_id: 5,
            page_index: 2,
        },
        "map9_ev5_p2",
        vec![cmd(121, vec![2_000_020, 1_100_000, 0, 0], 0, vec![])],
    );

    let mut world = WorldState::new();
    world.set_active_map(9);
    world
        .write_number(
            VarAddress::Event(0),
            42,
            VarContext {
                map_id: Some(9),
                event_id: Some(0),
                common_event: None,
            },
        )
        .unwrap();
    world
        .write_number(
            VarAddress::Event(0),
            77,
            VarContext {
                map_id: Some(9),
                event_id: Some(5),
                common_event: None,
            },
        )
        .unwrap();

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(
        FiberKind::Main,
        ProgramId::MapPage {
            map_id: 9,
            event_id: 5,
            page_index: 1,
        },
        VarContext {
            map_id: Some(9),
            event_id: Some(5),
            common_event: None,
        },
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
    assert_eq!(world.globals.number(10), 42);
    assert_eq!(world.globals.number(20), 77);
    assert_eq!(world.globals.number(30), 999);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "MISSING_MAP_EVENT_PAGE")
    );

    // Strict mode faults on missing map event page `210 [0, 9]`
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    strict_vm
        .spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 9,
                event_id: 5,
                page_index: 1,
            },
            VarContext {
                map_id: Some(9),
                event_id: Some(5),
                common_event: None,
            },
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
    assert!(
        matches!(err, VmError::StrictFault { ref code, .. } if code == "MISSING_MAP_EVENT_PAGE")
    );
}

fn build_query_124_indirect_world_and_scene() -> (WorldState, MapScene) {
    use wolf_data::{Database, DatabaseRow, DatabaseType, Map, TileSet};

    let mut world = WorldState::new();
    let cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000, 1001, 1002],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![0, 0, 0],
                strings: vec![],
            }],
        }],
        terminator: 0xC4,
    };
    world
        .databases
        .load(crate::arithmetic::DatabaseKind::Mutable, &cdb, None)
        .unwrap();

    // 16-slot WOLF 2.x tileset, 4x4 map with 3 layers:
    // cell (2, 1) has layer 0 = base tile 8 (slot 24), layer 1 = autotile group 2 (slot 1), layer 2 = base tile 3 (slot 19)
    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("Set2x"),
        images: (0..16).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
        tags: vec![0; 64],
        flags_marker: 0,
        flags: vec![0; 64],
    };
    let mut tiles = vec![100_000; 3 * 4 * 4];
    let tile_idx = |layer: usize, x: usize, y: usize| (layer * 4 + x) * 4 + y;
    tiles[tile_idx(0, 2, 1)] = 8;
    tiles[tile_idx(1, 2, 1)] = 204_444;
    tiles[tile_idx(2, 2, 1)] = 3;
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("Farm"),
        tileset: 0,
        width: 4,
        height: 4,
        unknown: None,
        layers: 3,
        tiles: Some(tiles),
        tiles_span: Span::new(0, 0),
        events: vec![],
    };
    let scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
    (world, scene)
}

#[test]
fn query_124_indirect_destination_0x10_writes_layer_tiles_through_pointer_without_pixel_scaling() {
    let (mut world, mut scene) = build_query_124_indirect_world_and_scene();

    // Store CDB[0:0:0..=2] pointers in cself[30..=32] (`1_100_000_000..=1_100_000_002`),
    // then query layers 0..=2 at tile (2, 1) with `0x52010`, `0x62010`, `0x72010` (`flags & 0x10` = indirect dst!).
    let ctx = VarContext {
        map_id: Some(0),
        event_id: None,
        common_event: Some(1),
    };
    world
        .write_number(
            VarAddress::Common {
                common_id: 1,
                slot: 30,
            },
            1_100_000_000,
            ctx,
        )
        .unwrap();
    world
        .write_number(
            VarAddress::Common {
                common_id: 1,
                slot: 31,
            },
            1_100_000_001,
            ctx,
        )
        .unwrap();
    world
        .write_number(
            VarAddress::Common {
                common_id: 1,
                slot: 32,
            },
            1_100_000_002,
            ctx,
        )
        .unwrap();
    world
        .write_number(
            VarAddress::Common {
                common_id: 1,
                slot: 12,
            },
            2,
            ctx,
        )
        .unwrap();
    world
        .write_number(
            VarAddress::Common {
                common_id: 1,
                slot: 13,
            },
            1,
            ctx,
        )
        .unwrap();

    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Common(1),
        "copy_map_to_cdb",
        vec![
            cmd(
                124,
                vec![1_600_030, 0x52010, 1_600_012, 1_600_013],
                0,
                vec![],
            ),
            cmd(
                124,
                vec![1_600_031, 0x62010, 1_600_012, 1_600_013],
                0,
                vec![],
            ),
            cmd(
                124,
                vec![1_600_032, 0x72010, 1_600_012, 1_600_013],
                0,
                vec![],
            ),
        ],
    );

    let mut vm = Vm::default();
    vm.spawn(FiberKind::Main, ProgramId::Common(1), ctx, &lib)
        .unwrap();
    {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
    }
    // Pointers in cself[30..=32] must stay intact!
    assert_eq!(
        world
            .read_number(
                VarAddress::Common {
                    common_id: 1,
                    slot: 30
                },
                ctx
            )
            .unwrap(),
        1_100_000_000
    );
    // CDB[0:0:0..=2] must receive the exact 16-slot tileset indices [24, 1, 19]!
    assert_eq!(
        world
            .read_number(
                VarAddress::Database(DatabaseAddress::decode(1_100_000_000).unwrap()),
                ctx
            )
            .unwrap(),
        24
    );
    assert_eq!(
        world
            .read_number(
                VarAddress::Database(DatabaseAddress::decode(1_100_000_001).unwrap()),
                ctx
            )
            .unwrap(),
        1
    );
    assert_eq!(
        world
            .read_number(
                VarAddress::Database(DatabaseAddress::decode(1_100_000_002).unwrap()),
                ctx
            )
            .unwrap(),
        19
    );
}

fn build_mask_test_scene(world: &WorldState) -> MapScene {
    use wolf_data::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
    };
    let page = Page {
        span: Span::new(0, 0),
        graphic: PageGraphic {
            tile_id: -1,
            name: ws("CharaChip/ghost.png"),
            direction: 0,
            frame: 1,
            opacity: 255,
            render_mode: 0,
        },
        conditions: PageConditions {
            raw: vec![],
            trigger: 0,
            conditions: [PageCondition {
                op: 0,
                var: 0,
                value: 0,
            }; 4],
        },
        movement: PageMovement {
            animation_speed: 2,
            move_speed: 3,
            move_frequency: 3,
            move_type: 0,
        },
        flags: 0,
        route_flags: 0,
        routes: vec![],
        commands: vec![],
        features_count: 0,
        shadow_graphic: 0,
        collision_width: 0,
        collision_height: 0,
        extra_features: vec![],
        page_transfer: None,
    };
    let ev12 = MapEvent {
        span: Span::new(0, 0),
        id: 12,
        name: ws("<MASK>Ghost"),
        x: 1,
        y: 1,
        pages: vec![page],
    };
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("MaskMap"),
        tileset: 0,
        width: 4,
        height: 4,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 16]),
        tiles_span: Span::new(0, 0),
        events: vec![ev12],
    };
    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("ts"),
        images: vec![ws(""); 16],
        tags: vec![0; 32],
        flags_marker: 0,
        flags: vec![0; 32],
    };
    MapScene::load(0, &map, ts, None, [0, 0], world).unwrap()
}

#[test]
fn vm_290_screen_mask_0x73_0x83_targets_map_actors_not_pictures_and_0x03_clears_both() {
    let mut world = WorldState::new();
    let mut scene = build_mask_test_scene(&world);
    let mut pictures = PictureManager::new(320, 240).unwrap();

    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Common(1),
        "mask_test",
        vec![
            // Create picture 12 (same numeric ID as MapEvent 12 to prove zero cross-talk!)
            cmd(
                150,
                vec![0, 12, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                0,
                vec!["ui.png"],
            ),
            // 0x73 enables ScreenMask ONLY on MapEvent 12 (NOT Picture 12!)
            cmd(290, vec![0x73, 0, 12, 12, 0, 0, 0], 0, vec![""]),
            // 0x13 enables ScreenMask on Picture 12
            cmd(290, vec![0x13, 0, 12, 12, 0, 0, 0], 0, vec![""]),
        ],
    );

    let ctx = VarContext {
        map_id: Some(0),
        event_id: None,
        common_event: Some(1),
    };
    let mut vm = Vm::default();
    vm.spawn(FiberKind::Main, ProgramId::Common(1), ctx, &lib)
        .unwrap();
    {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pictures),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
    }
    assert!(scene.events[&12].actor.masked);
    assert!(pictures.emit_render_scene(vec![]).unwrap().quads[0].masked);

    // 0x83 disables ScreenMask on MapEvents 0..=9999 while keeping Picture 12 masked!
    lib.register_program(
        ProgramId::Common(2),
        "unmask_events",
        vec![cmd(290, vec![0x83, 0, 0, 9999, 0, 0, 0], 0, vec![""])],
    );
    vm.spawn(FiberKind::Main, ProgramId::Common(2), ctx, &lib)
        .unwrap();
    {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pictures),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
    }
    assert!(!scene.events[&12].actor.masked);
    assert!(pictures.emit_render_scene(vec![]).unwrap().quads[0].masked);

    // Re-enable event 12 mask then run `0x03` (reset mask screen):
    // IDA `kalwud_exe/Game.exe` `sub_A12A00` `0xA13D09..0xA13E03` (§3.2.2):
    // `0x03` clears ONLY picture masks & mask buffer/cache, preserving `actor.masked` & `map_masked`.
    lib.register_program(
        ProgramId::Common(3),
        "clear_all",
        vec![
            cmd(290, vec![0x73, 0, 12, 12, 0, 0, 0], 0, vec![""]),
            cmd(290, vec![0x03, 0, 0, 0, 0, 0, 0], 0, vec![""]),
        ],
    );
    vm.spawn(FiberKind::Main, ProgramId::Common(3), ctx, &lib)
        .unwrap();
    {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pictures),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
    }
    assert!(
        scene.events[&12].actor.masked,
        "IDA 0xA13D09: 290[mask] 0x03 clears picture masks only, preserving actor.masked"
    );
    assert!(!pictures.emit_render_scene(vec![]).unwrap().quads[0].masked);
}
