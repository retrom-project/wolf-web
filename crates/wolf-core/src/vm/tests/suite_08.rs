use super::*;

#[test]
fn op150_unresolved_resource_path_degrades_in_compat_and_faults_in_strict() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("op150_unresolved".into());
    lib.register_program(
        prog.clone(),
        "op150_unresolved",
        vec![
            cmd(
                150,
                vec![0x00, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                0,
                vec!["<<NotFound>>.png"],
            ),
            cmd(121, vec![2_000_000, 77, 0, 0], 0, vec![]),
        ],
    );

    // Strict mode faults immediately.
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    assert!(
        strict_vm
            .spawn_main_if_idle(prog.clone(), VarContext::default(), &lib)
            .unwrap()
            .is_some()
    );
    let mut strict_world = WorldState::new();
    let mut strict_pics = PictureManager::new(320, 240).unwrap();
    let err = strict_vm
        .tick(
            &lib,
            &mut strict_world,
            &InputState::default(),
            &mut VmSubsystems {
                pictures: Some(&mut strict_pics),
                ..VmSubsystems::default()
            },
        )
        .unwrap_err();
    assert!(matches!(
        err,
        VmError::StrictFault { ref code, .. } if code == "MISSING_PICTURE_ASSET"
    ));

    // Compat mode records a diagnostic and executes the following command.
    let mut compat_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    assert!(
        compat_vm
            .spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap()
            .is_some()
    );
    let mut compat_world = WorldState::new();
    let mut compat_pics = PictureManager::new(320, 240).unwrap();
    let rep = compat_vm
        .tick(
            &lib,
            &mut compat_world,
            &InputState::default(),
            &mut VmSubsystems {
                pictures: Some(&mut compat_pics),
                ..VmSubsystems::default()
            },
        )
        .unwrap();
    assert_eq!(compat_world.globals.number(0), 77);
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.code == "MISSING_PICTURE_ASSET")
    );
}

#[test]
fn issue47_auto_common_wait1_exit_runs_every_tick_and_mouse_masks_and_sys73() {
    // 1. Auto-Run CE ending in `op=180 [1]` + `op=172` must run every single tick (60 Hz,
    //    zero dead-gap ticks) so rising-edge clicks on BOTH even and odd ticks succeed (#47).
    for click_tick in [4u64, 5u64] {
        let mut lib = ProgramLibrary::new();
        let ce = common_event(
            0,
            "LoadingPoll",
            17, // trigger_mode=1 (Auto-Run), cmp=1 (>=)
            2_000_000,
            0,
            vec![
                // V[1] = poll mouse left rising edge (0x20310)
                cmd(123, vec![2_000_001, 0x20310], 0, vec![]),
                // if V[1] == 20 -> set V[0] = -1 (stop Auto-Run) and V[3] = 1 (clicked!)
                cmd(111, vec![1, 2_000_001, 20, 2], 0, vec![]),
                cmd(401, vec![1], 0, vec![]),
                cmd(121, vec![2_000_000, -1, 0, 0x04], 1, vec![]),
                cmd(121, vec![2_000_003, 1, 0, 0x04], 1, vec![]),
                cmd(172, vec![], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
                // V[2] += 1 (frame counter)
                cmd(121, vec![2_000_002, 1, 0, 0x0104], 0, vec![]),
                cmd(180, vec![1], 0, vec![]),
                cmd(172, vec![], 0, vec![]),
            ],
            None,
        );
        lib.register_common_event(&ce);
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        for tick in 1..=8u64 {
            let mut inp = InputState::default();
            if tick == click_tick || tick == click_tick + 1 {
                inp.pointer.buttons = 0x01; // 2-tick left hold starting on click_tick
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            if tick == click_tick - 1 {
                assert_eq!(
                    world.globals.number(2) as u64,
                    tick,
                    "Auto-Run Wait(1)+Exit must run every tick before click (click_tick={click_tick})"
                );
            }
        }
        assert_eq!(
            world.globals.number(3),
            1,
            "left-click rising edge on tick {click_tick} must never be dropped"
        );
    }

    // 2. `op=123` `0x300` mouse button mask (`0x10`/`0x20`/`0x40`) and `mode == 4` hold frames.
    let prev = InputState::default();
    let mut left_in = InputState::default();
    left_in.pointer.buttons = 0x01;
    let mut right_in = InputState::default();
    right_in.pointer.buttons = 0x02;
    let mut mid_in = InputState::default();
    mid_in.pointer.buttons = 0x04;
    let pol = InputPolicy::default();
    assert_eq!(
        sample_input_123_with_holds(0x20310, 0, &left_in, &prev, pol, false, 0, [1, 0, 0]),
        20
    );
    assert_eq!(
        sample_input_123_with_holds(0x20310, 0, &right_in, &prev, pol, false, 0, [0, 1, 0]),
        0
    );
    assert_eq!(
        sample_input_123_with_holds(0x00320, 0, &left_in, &prev, pol, false, 0, [1, 0, 0]),
        0
    );
    assert_eq!(
        sample_input_123_with_holds(0x00320, 0, &right_in, &prev, pol, false, 0, [0, 1, 0]),
        21
    );
    assert_eq!(
        sample_input_123_with_holds(0x20350, 0, &mid_in, &prev, pol, false, 0, [0, 0, 1]),
        22
    );
    assert_eq!(
        sample_input_123_with_holds(0x20350, 0, &right_in, &prev, pol, false, 0, [0, 1, 0]),
        0
    );
    assert_eq!(
        sample_input_123_with_holds(0x40310, 0, &left_in, &left_in, pol, false, 0, [17, 5, 0]),
        17
    );
    assert_eq!(
        sample_input_123_with_holds(0x40320, 0, &left_in, &left_in, pol, false, 0, [17, 5, 0]),
        5
    );

    // 3. `Sys[73]` (`マウスで文章送り`) advances `op=101` message only when `Sys[73] == 1`.
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("sys73_msg".into());
    lib.register_program(
        prog.clone(),
        "sys73_msg",
        vec![
            cmd(101, vec![], 0, vec!["Hello"]),
            cmd(121, vec![2_000_000, 99, 0, 0x04], 0, vec![]),
        ],
    );
    let mut world = WorldState::new();
    world.systems.set_number(11, 0); // instant reveal
    let mut vm = Vm::new(VmConfig::default());
    vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
        .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert!(vm.active_message().is_some());
    // Sys[73] == 0 -> left click does NOT dismiss
    vm.tick(&lib, &mut world, &left_in, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm.active_message().is_some());
    assert_eq!(world.globals.number(0), 0);
    // Release mouse, enable Sys[73] = 1, click again -> dismisses immediately!
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    world.systems.set_number(73, 1);
    vm.tick(&lib, &mut world, &left_in, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm.active_message().is_none());
    assert_eq!(world.globals.number(0), 99);
}

#[test]
fn issue48_sys73_choice_mouse_hover_click_cancel_cloned_124_and_op122_diag_and_wait_trace() {
    // 1. `Sys[73] == 1` + `op=126(759)` bans all keyboard controls while mouse hover selects
    //    built-in `op=102` rows, left click confirms hovered row, and right click cancels (`六面体`).
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::MapPage {
        map_id: 0,
        event_id: 1,
        page_index: 0,
    };
    lib.register_program(
        prog.clone(),
        "sys73_choice",
        vec![
            cmd(126, vec![759], 0, vec![]), // Ban Confirm/Cancel/Sub/Dirs (mouse still enabled!)
            cmd(102, vec![0x52], 0, vec!["Start", "Quit"]), // 2 opts, cancel=CancelBranch
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_000, 11, 0, 0x04], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_000, 22, 0, 0x04], 1, vec![]),
            cmd(421, vec![], 0, vec![]),
            cmd(121, vec![2_000_000, 99, 0, 0x04], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    let mut world = WorldState::new();
    world.systems.set_number(73, 1);
    let mut vm = Vm::new(VmConfig::default());
    // Spawn with cloned `ctx.event_id = Some(42)` on template `MapPage { event_id: 1 }`.
    vm.spawn_main_if_idle(
        prog.clone(),
        VarContext {
            map_id: Some(0),
            event_id: Some(42),
            common_event: None,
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
    assert!(vm.active_choice().is_some());
    let trace = vm.wait_trace_snapshot();
    assert_eq!(trace.len(), 1);
    assert!(trace[0].wait_reason.starts_with("Choice(cursor=0/2"));
    vm.set_choice_row_rects(vec![
        [100.0, 100.0, 120.0, 24.0],
        [100.0, 124.0, 120.0, 24.0],
    ]);

    // Hover row 1 (`Quit`) -> cursor moves from 0 to 1 without clicking!
    world.systems.set_number(71, 150);
    world.systems.set_number(72, 130);
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(vm.active_choice().unwrap().cursor, 1);

    // Left-click confirms row 1 (`V[0] = 22`) even though `op=126(759)` banned keyboard!
    let mut left_click = InputState::default();
    left_click.pointer.buttons = 0x01;
    vm.tick(&lib, &mut world, &left_click, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm.active_choice().is_none());
    assert_eq!(world.globals.number(0), 22);

    // Re-run and right-click cancel -> enters `421` branch (`V[0] = 99`).
    vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
        .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    let mut right_click = InputState::default();
    right_click.pointer.buttons = 0x02;
    vm.tick(&lib, &mut world, &right_click, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(0), 99);

    // 2. `124 0x3000 sel 14` & `sel 18` report cloned `ctx.event_id` (42), not template ID (1);
    //    and degraded `op=122 0x40200` (`<<GET_IMAGE_SIZE>>missing.png`) emits `OP122_QUERY_DEGRADED`.
    let prog_clone = ProgramId::MapPage {
        map_id: 0,
        event_id: 1,
        page_index: 1,
    };
    lib.register_program(
        prog_clone.clone(),
        "clone_124_and_122_diag",
        vec![
            cmd(124, vec![2_000_001, 0x3000, 14], 0, vec![]),
            cmd(124, vec![2_000_002, 0x3000, 18], 0, vec![]),
            cmd(
                122,
                vec![3_000_000, 0x40200],
                0,
                vec!["<<GET_IMAGE_SIZE>>missing.png"],
            ),
        ],
    );
    let mut world2 = WorldState::new();
    let mut vm2 = Vm::new(VmConfig::default());
    vm2.spawn_main_if_idle(
        prog_clone,
        VarContext {
            map_id: Some(0),
            event_id: Some(42),
            common_event: None,
        },
        &lib,
    )
    .unwrap();
    let report = vm2
        .tick(
            &lib,
            &mut world2,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert_eq!(world2.globals.number(1), 42);
    assert_eq!(world2.globals.number(2), 42);
    assert_eq!(world2.globals.string(0), "<NotFound>");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "OP122_QUERY_DEGRADED"),
        "degraded 0x40200 query must emit OP122_QUERY_DEGRADED diagnostic: {:?}",
        report.diagnostics
    );
}

#[test]
fn cmp3x_p0_op124_current_map_id_ignores_pending_transfer() {
    use crate::scene::{MapScene, MapTransferRequest};
    use wolf_data::{Map, TileSet};

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Common(0);
    lib.register_program(
        prog.clone(),
        "check_map_id_during_pending_transfer",
        vec![cmd(124, vec![2_000_000, 0x3000, 0], 0, vec![])],
    );

    let mut world = WorldState::new();
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("Map1"),
        tileset: 0,
        width: 8,
        height: 8,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 64]),
        tiles_span: Span::new(0, 0),
        events: Vec::new(),
    };
    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("ts"),
        images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
        tags: vec![0; 256],
        flags_marker: 0,
        flags: vec![0; 256],
    };
    let mut scene = MapScene::load(1, &map, ts, None, [2, 2], &world).unwrap();
    scene.pending_transfer = Some(MapTransferRequest {
        map_id: 2,
        x_half_tiles: 10,
        y_half_tiles: 10,
        transition: 0,
        direction: None,
    });

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(
        world.globals.number(0),
        1,
        "124 0x3000 sel=0 must report active map 1, not pending_transfer map 2"
    );
}

#[test]
fn cmp3x_commit5a_op123_unrestricted_scan_bounds_pad320_and_mode4_holds() {
    let policy = InputPolicy::default();
    let prev = InputState::default();

    // Unrestricted 0x100 scan skips ArrowLeft (203), Escape (1), Space (57), Return (28),
    // and returns 100 + DIK for regular keys inside 2..=146 (e.g. A = 30 -> 130).
    let mut arrow_only = InputState::default();
    arrow_only.set_key(203, true); // DIK_LEFT -> must NOT collide with pad 303!
    arrow_only.set_key(1, true); // ESC
    arrow_only.set_key(57, true); // SPACE
    arrow_only.set_key(28, true); // RETURN
    assert_eq!(
        sample_input_123(0x100, 0, &arrow_only, &prev, policy, false, 0),
        0
    );

    let mut key_a = InputState::default();
    key_a.set_key(30, true); // DIK_A
    assert_eq!(
        sample_input_123(0x100, 0, &key_a, &prev, policy, false, 0),
        130
    );

    // Gamepad 0x200 supports full 301..=320 range without colliding with POV/LStick bits.
    let mut pad20 = InputState::default();
    pad20.set_pad_pov_dpad(0x05);
    pad20.set_pad_lstick_dpad(0x0A);
    pad20.set_pad_button(316, true);
    pad20.set_pad_button(320, true);
    assert_eq!(pad20.pad_pov_dpad(), 0x05);
    assert_eq!(pad20.pad_lstick_dpad(), 0x0A);
    assert_eq!(
        sample_input_123(0x1200, 316, &pad20, &prev, policy, false, 0),
        316
    );
    assert_eq!(
        sample_input_123(0x1200, 320, &pad20, &prev, policy, false, 0),
        320
    );

    // Mode 4 hold-tick counters across Logical, Keyboard, Gamepad, and Mouse.
    let mut keys = BTreeMap::new();
    keys.insert(30u8, 11u32);
    let mut pad = [0u32; 20];
    pad[19] = 9; // button 320
    let holds = InputHoldCounts {
        mouse: &[7, 0, 0],
        keys: &keys,
        pad: &pad,
        logical_btn: &[15, 0, 0],
        logical_dir: &[4, 0, 0, 0, 0, 0, 0, 0],
        pov_dir: &[0; 8],
    };
    assert_eq!(
        sample_input_123_with_all_holds(0x41100, 130, &key_a, &key_a, policy, false, 0, holds),
        11
    );
    assert_eq!(
        sample_input_123_with_all_holds(0x41200, 320, &pad20, &pad20, policy, false, 0, holds),
        9
    );
    assert_eq!(
        sample_input_123_with_all_holds(0x40010, 0, &prev, &prev, policy, false, 0, holds),
        15
    );
    assert_eq!(
        sample_input_123_with_all_holds(0x40001, 0, &prev, &prev, policy, false, 0, holds),
        4
    );
    assert_eq!(
        sample_input_123_with_all_holds(0x40310, 0, &prev, &prev, policy, false, 0, holds),
        7
    );
}

#[test]
fn erase_event_173_self_inside_loop_exits_map_event_and_unblocks_auto_common() {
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
        events: vec![suite_02::make_simple_map_event(0, 1)],
    };
    let mut world = WorldState::new();
    let mut scene = MapScene::load(0, &map0, ts, None, [0, 0], &world).unwrap();

    let mut lib = ProgramLibrary::new();
    // Auto Map Event 0 enters an infinite loop (`170..498`), sets `V[0] = 1`, and self-erases
    // via `173 [-2, 0]` with no explicit `BreakLoop`/`BreakEvent`. Native `Game.exe` (`sub_460E20`)
    // exits the map event immediately so `V[99]` is NOT written and Auto Common Event 1 can run.
    lib.register_program(
        ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        },
        "m0_ev0_loop_self_erase",
        vec![
            cmd(170, vec![], 0, vec![]),
            cmd(121, vec![2_000_000, 1, 0, 0], 1, vec![]), // V[0] = 1
            cmd(173, vec![-2, 0], 1, vec![]),              // EraseEvent(ThisEvent)
            cmd(121, vec![2_000_099, 1, 0, 0], 1, vec![]), // must NOT execute
            cmd(498, vec![], 0, vec![]),
        ],
    );
    // Auto Common Event 1 triggers when `V[0] == 1` and sets `V[1] = 42` then clears `V[0] = 0`.
    let auto_ce = common_event(
        1,
        "AutoAfterSelfErase",
        0x21, // Auto (`mode=1`, cmp=Equal)
        2_000_000,
        1,
        vec![
            cmd(121, vec![2_000_001, 42, 0, 0], 0, vec![]),
            cmd(121, vec![2_000_000, 0, 0, 0], 0, vec![]),
        ],
        None,
    );
    lib.register_common_event(&auto_ce);

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    for _ in 0..2 {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
    }
    assert!(scene.actor(0).unwrap().erased);
    assert_eq!(
        world.globals.number(99),
        0,
        "commands after self-erase 173 [-2, 0] must not run"
    );
    assert_eq!(
        world.globals.number(1),
        42,
        "Auto Common Event must run after Map Event self-erases out of an infinite loop"
    );
}

#[test]
fn move_route_201_waits_per_actor_without_blocking_on_parallel_event_routes() {
    use wolf_data::{Map, MoveData, RouteCommand, TileSet};

    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("Set"),
        images: (0..32).map(|i| ws(&format!("MapChip/t{i}.png"))).collect(),
        tags: vec![0; 256],
        flags_marker: 0,
        flags: vec![0; 256],
    };
    let route_cmd = |target: i32, flags: u8, steps: Vec<RouteCommand>| RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![target],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags,
            routes: steps,
        })),
        extension: None,
    };
    let rc = |opcode: u8, args: Vec<i32>| RouteCommand {
        span: Span::new(0, 0),
        opcode,
        args,
    };

    let mut parallel_ev = suite_02::make_simple_map_event(0, 2);
    parallel_ev.pages[0].commands = vec![route_cmd(-1, 4, vec![rc(47, vec![100])])];

    let map0 = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("M0"),
        tileset: 0,
        width: 12,
        height: 12,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 144]),
        tiles_span: Span::new(0, 0),
        events: vec![parallel_ev],
    };
    let mut world = WorldState::new();
    let mut scene = MapScene::load(0, &map0, ts, None, [2, 2], &world).unwrap();

    let mut lib = ProgramLibrary::new();
    lib.register_map_events(0, &map0);
    // Main runs a 2-frame forced wait route on Player (`flags = 4` = Wait), sets `V[10] = 1`,
    // then executes `op=202` (`WaitForMove`, waits for ALL forced routes), then sets `V[11] = 1`.
    lib.register_program(
        ProgramId::Common(0),
        "main_short_route_then_202",
        vec![
            route_cmd(-2, 4, vec![rc(47, vec![2])]),
            cmd(121, vec![2_000_010, 1, 0, 0], 0, vec![]),
            cmd(202, vec![], 0, vec![]),
            cmd(121, vec![2_000_011, 1, 0, 0], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(0),
        VarContext {
            map_id: Some(0),
            event_id: None,
            common_event: Some(0),
        },
        &lib,
    )
    .unwrap();

    // Advance 6 ticks: Player's 2-frame `201` route must finish and set `V[10] = 1` WITHOUT
    // waiting for Parallel Event 0's 100-frame route, while `op=202` MUST still hold `V[11] == 0`.
    for _ in 0..6 {
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), true)
            .unwrap();
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
    }
    assert_eq!(
        world.globals.number(10),
        1,
        "op=201 flags&4 must wait only for its target actor, not unrelated parallel event routes"
    );
    assert_eq!(
        world.globals.number(11),
        0,
        "op=202 must continue waiting while parallel event 0's forced route is still active"
    );
}

#[test]
fn op1002_from_parallel_aborts_main_and_allows_auto_recovery_ce() {
    let mut world = WorldState::new();
    let mut lib = ProgramLibrary::new();

    // CE#0 (Main): displays a blocking message, then writes V[20] = 99 (must NOT execute after abort).
    lib.register_program(
        ProgramId::Common(0),
        "cutscene_main",
        vec![
            cmd(101, vec![], 0, vec!["Cutscene line"]),
            cmd(121, vec![2_000_020, 99, 0, 0], 0, vec![]),
        ],
    );
    // CE#1 (Parallel, V[1] == 1): sets V[2] = 1, executes op=1002 (Force-Abort Main), clears V[1] = 0,
    // and sets V[21] = 1 to prove the parallel fiber itself continues past op=1002.
    lib.register_common_event(&common_event(
        1,
        "event_skip",
        34, // Parallel when V[1] == 1
        2_000_001,
        1,
        vec![
            cmd(121, vec![2_000_002, 1, 0, 0], 0, vec![]),
            cmd(1002, vec![], 0, vec![]),
            cmd(121, vec![2_000_001, 0, 0, 0], 0, vec![]),
            cmd(121, vec![2_000_021, 1, 0, 0], 0, vec![]),
        ],
        None,
    ));
    // CE#2 (Auto, V[2] == 1): clears V[2] = 0 and sets V[22] = 1 (models `イベントスキップ復帰`).
    lib.register_common_event(&common_event(
        2,
        "skip_resume",
        33, // Auto when V[2] == 1
        2_000_002,
        1,
        vec![
            cmd(121, vec![2_000_002, 0, 0, 0], 0, vec![]),
            cmd(121, vec![2_000_022, 1, 0, 0], 0, vec![]),
        ],
        None,
    ));

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(0),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    // Tick 1: Main reaches blocking op=101 message.
    let mut subs = VmSubsystems::default();
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert!(vm.active_message().is_some());

    // Trigger Parallel skip CE#1 (`V[1] = 1`).
    world.globals.set_number(1, 1);
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    // Next tick: Auto CE#2 (`V[2] == 1`) must start and complete now that Main was aborted.
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    assert!(
        vm.active_message().is_none(),
        "op=1002 must clear Main's active message wait"
    );
    assert_eq!(
        world.globals.number(20),
        0,
        "aborted Main must not resume past its message"
    );
    assert_eq!(
        world.globals.number(21),
        1,
        "parallel fiber issuing op=1002 must continue to pc + 1"
    );
    assert_eq!(
        world.globals.number(22),
        1,
        "auto recovery CE must schedule after op=1002 aborts Main"
    );
}

#[test]
fn pro_op1000_copy_delete_save_files_and_freeze_wait() {
    use crate::host::{InMemorySaveStore, SaveStore};

    let mut store = InMemorySaveStore::new();
    store.write_slot(1, b"slot1-payload").unwrap();
    store
        .write_named("Save/CommonData.sav", b"common-payload")
        .unwrap();

    let mut world = WorldState::new();
    world.globals.set_string(0, "Backup".to_owned()).unwrap();
    world.globals.set_number(10, 50); // 50 ms

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("pro_1000_ops".into());
    lib.register_program(
        prog.clone(),
        "pro_1000_ops",
        vec![
            // case 2: copy numbered save slot 1 -> slot 2
            cmd(
                1000,
                vec![2],
                0,
                vec!["Save/SaveData01.sav", "Save/SaveData02.sav"],
            ),
            // case 2: copy named save using \s[0] expansion
            cmd(
                1000,
                vec![2],
                0,
                vec!["Save/CommonData.sav", r"Save/\s[0].sav"],
            ),
            // case 3: delete numbered save slot 1
            cmd(1000, vec![3], 0, vec!["Save/SaveData01.sav"]),
            // case 3: delete named save
            cmd(1000, vec![3], 0, vec!["Save/CommonData.sav"]),
            // case 3: protected Data/ deletion must be rejected safely (warning, no crash)
            cmd(1000, vec![3], 0, vec!["Data/BasicData/Game.dat"]),
            // case 3: traversal path must be rejected safely (warning, no crash)
            cmd(1000, vec![3], 0, vec!["../outside.sav"]),
            // case 5: accumulate freeze ms via variable (`V[10] = 50`) + literal (`30`) = 80 ms
            cmd(1000, vec![5, 2_000_010], 0, vec![]),
            cmd(1000, vec![5, 30], 0, vec![]),
            // case 5: negative delta clamps safely at >= 0 (80 - 20 = 60 ms)
            cmd(1000, vec![5, -20], 0, vec![]),
            // case 0 (JPEG screenshot), case 4 (PNG screenshot), case 1 (virtual mkdir),
            // and case 9 (gamepad vibration no-op) execute cleanly
            cmd(1000, vec![0], 0, vec!["Save/shot.png"]),
            cmd(1000, vec![4], 0, vec!["Save/shot_pro.png"]),
            cmd(1000, vec![1], 0, vec!["Save/shots"]),
            cmd(1000, vec![9, 200, 500], 0, vec![]),
            // case 6 (desktop exe restart) -> degraded via OPTIONAL_EXTERNAL_OPCODE in Compat
            cmd(1000, vec![6], 0, vec![]),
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
        .unwrap();

    assert_eq!(store.read_slot(1).unwrap(), None, "slot 1 deleted");
    assert_eq!(
        store.read_slot(2).unwrap().as_deref(),
        Some(b"slot1-payload".as_slice()),
        "slot 1 copied to slot 2"
    );
    assert_eq!(
        store.read_named("Save/CommonData.sav").unwrap(),
        None,
        "CommonData.sav deleted"
    );
    assert_eq!(
        store.read_named("Save/Backup.sav").unwrap().as_deref(),
        Some(b"common-payload".as_slice()),
        "CommonData.sav copied to Save/Backup.sav"
    );
    assert_eq!(
        vm.take_pro_freeze_ms(),
        60,
        "case 5 must accumulate and clamp ms across multiple calls in one tick"
    );
    assert_eq!(
        vm.take_pro_screenshots(),
        vec!["Save/shot.png".to_owned(), "Save/shot_pro.png".to_owned()]
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "PRO_1000_DELETE_PROTECTED")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "PRO_1000_INVALID_PATH")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "OPTIONAL_EXTERNAL_OPCODE")
    );
}

#[test]
fn parallel_map_event_invalidated_by_same_tick_main_init_is_cancelled_before_stepping() {
    use crate::scene::MapScene;
    use wolf_data::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
    };

    let make_page = |trigger: u8, cond_op: u8, cond_var: i32, cond_val: i32| {
        let mut conds = [PageCondition {
            op: 0,
            var: 0,
            value: 0,
        }; 4];
        conds[0] = PageCondition {
            op: cond_op,
            var: cond_var,
            value: cond_val,
        };
        Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: ws("CharaChip/enemy.png"),
                direction: 2,
                frame: 0,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions {
                trigger,
                conditions: conds,
                raw: vec![0; 37],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0x20,
            route_flags: 0,
            routes: Vec::new(),
            commands: Vec::new(),
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: Vec::new(),
        }
    };

    let map = Map {
        version: 0x67,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("Map133"),
        tileset: 0,
        width: 5,
        height: 5,
        unknown: None,
        layers: 3,
        tiles: Some(vec![0; 75]),
        tiles_span: Span::new(0, 0),
        events: vec![MapEvent {
            span: Span::new(0, 0),
            id: 1,
            name: ws("Enemy"),
            x: 2,
            y: 2,
            pages: vec![
                make_page(4, 32, 1_000_000, 0), // p0: alive (EventTouch, unconditional)
                make_page(2, 49, 1_000_000, 0), // p1: death handler (Parallel when self[0] <= 0)
            ],
        }],
    };
    let tileset = TileSet {
        span: Span::new(0, 0),
        name: ws("ts"),
        images: vec![ws("MapChip/base.png"); 16],
        tags: vec![0; 16],
        flags_marker: 0,
        flags: vec![0; 16],
    };

    let mut world = WorldState::new();
    let mut scene = MapScene::load(133, &map, tileset, None, [2, 2], &world).unwrap();
    scene.reselect_all_pages(&world, true).unwrap();
    assert_eq!(
        scene.events.get(&1).unwrap().actor.active_page,
        Some(1),
        "default self[0]==0 starts on parallel death-handler page 1"
    );

    let mut lib = ProgramLibrary::new();
    // Main map-entry initializer sets Ev#1 self[0] = 70 (HP) and self[1] = 1 (initialized).
    lib.register_program(
        ProgramId::Common(9),
        "MapInit",
        vec![
            cmd(121, vec![1_000_010, 70, 0, 0], 0, vec![]),
            cmd(121, vec![1_000_011, 1, 0, 0], 0, vec![]),
        ],
    );
    // Parallel p1 death handler: if self[1] >= 1 -> self[0] = 9999.
    lib.register_program(
        ProgramId::MapPage {
            map_id: 133,
            event_id: 1,
            page_index: 1,
        },
        "EnemyDeath",
        vec![
            cmd(111, vec![1, 1_100_001, 1, 1], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![1_100_000, 9999, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(9),
        VarContext {
            map_id: Some(133),
            event_id: None,
            common_event: Some(9),
        },
        &lib,
    )
    .unwrap();
    // Schedule ParallelMapEvent(Ev#1, p1) before Main runs, mirroring fresh post-op=130 entry.
    vm.schedule_events_for_scene(&lib, &mut world, Some(&scene))
        .unwrap();

    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    let ev_ctx = VarContext {
        map_id: Some(133),
        event_id: Some(1),
        common_event: None,
    };
    assert_eq!(
        world.resolve_operand(1_100_000, ev_ctx).unwrap(),
        70,
        "stale ParallelMapEvent must be cancelled after Main raises self[0] above 0"
    );
    assert_eq!(
        world.resolve_operand(1_100_001, ev_ctx).unwrap(),
        1,
        "Main initialization flag must remain set"
    );
}

#[test]
fn op211_common_reserve_uses_native_single_slot_and_map_reserve_deduplicates() {
    // Native WOLF (`Game.exe` `sub_461F40`/`dword_A8CC08`, `GamePro.exe` `sub_6EBC70`/`dword_1048634`)
    // uses a single scalar slot for reserved common events (overwriting prior reservations) and a
    // per-event boolean flag for reserved map events (deduplicated and cleared on map transfer).
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();

    // Common 1 (Main cutscene): waits 10 ticks while HP==0, then heals V[0]=1 (HP>0).
    let ce_cutscene = common_event(
        1,
        "Cutscene",
        0,
        0,
        0,
        vec![
            cmd(180, vec![10], 0, vec![]),
            cmd(121, vec![2_000_000, 1, 0, 0], 0, vec![]),
        ],
        None,
    );
    // Common 2 (Parallel Always): while V[0]==0, repeatedly executes `op=211` for Common 3
    // (mirroring `CE#260 [Parallel]Status` reserving `CE#263 |-[DOWN]` every tick during defeat).
    let ce_monitor = common_event(
        2,
        "Monitor",
        3, // parallel-always
        0,
        0,
        vec![
            cmd(111, vec![1, 2_000_000, 0, 2], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(211, vec![500_003, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
        ],
        None,
    );
    // Common 3 (Reserved target): increments V[10] each time it runs.
    let ce_down = common_event(
        3,
        "Down",
        0,
        0,
        0,
        vec![cmd(121, vec![2_000_010, 1, 0, 0x0100], 0, vec![])],
        None,
    );
    // Common 4 (Secondary target): verifies later `211` overwrites earlier pending common slot.
    let ce_override = common_event(
        4,
        "Override",
        0,
        0,
        0,
        vec![cmd(121, vec![2_000_011, 1, 0, 0x0100], 0, vec![])],
        None,
    );
    lib.register_common_event(&ce_cutscene);
    lib.register_common_event(&ce_monitor);
    lib.register_common_event(&ce_down);
    lib.register_common_event(&ce_override);

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(1),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    // Run 12 ticks: cutscene lasts 10 ticks while CE#2 calls `op=211 500003` ~10 times.
    for _ in 0..12 {
        vm.schedule_events_for_scene(&lib, &mut world, None)
            .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    }
    assert_eq!(world.globals.number(0), 1);
    // At most ONE leftover reservation of Common 3 may execute after the cutscene finishes;
    // subsequent ticks must NOT spawn repeated stale copies of Common 3!
    assert!(
        world.globals.number(10) <= 1,
        "expected at most 1 single-slot Common(3) run, got {}",
        world.globals.number(10)
    );
    let runs_after_drain = world.globals.number(10);
    for _ in 0..5 {
        vm.schedule_events_for_scene(&lib, &mut world, None)
            .unwrap();
        assert!(
            !vm.is_main_active(),
            "player control must not be starved by queued op=211 duplicates"
        );
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    }
    assert_eq!(world.globals.number(10), runs_after_drain);

    // Single-slot overwrite check: reserving Common 3 then Common 4 in one frame runs only Common 4.
    lib.register_program(
        ProgramId::Named("overwrite_test".into()),
        "overwrite_test",
        vec![
            cmd(211, vec![500_003, 0], 0, vec![]),
            cmd(211, vec![500_004, 0], 0, vec![]),
        ],
    );
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("overwrite_test".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    let step_once = |vm: &mut Vm, lib: &ProgramLibrary, world: &mut WorldState| {
        vm.tick(
            lib,
            world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    };
    step_once(&mut vm, &lib, &mut world);
    vm.schedule_events_for_scene(&lib, &mut world, None)
        .unwrap();
    step_once(&mut vm, &lib, &mut world);
    assert_eq!(world.globals.number(10), runs_after_drain);
    assert_eq!(world.globals.number(11), 1);

    // Map event `211` deduplication & clear_reserved_map_events across map load.
    lib.register_program(
        ProgramId::Named("map_reserve_test".into()),
        "map_reserve_test",
        vec![
            cmd(211, vec![7, 0], 0, vec![]),
            cmd(211, vec![7, 0], 0, vec![]),
            cmd(211, vec![7, 0], 0, vec![]),
        ],
    );
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("map_reserve_test".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    step_once(&mut vm, &lib, &mut world);
    vm.clear_reserved_map_events();
    vm.schedule_events_for_scene(&lib, &mut world, None)
        .unwrap();
    assert!(!vm.is_main_active());
}

#[test]
fn issue67_op160_missing_mask_degrades_to_fade_in_compat_and_faults_in_strict() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("op160_missing_mask".into());
    lib.register_program(
        prog.clone(),
        "op160_missing_mask",
        vec![
            cmd(160, vec![1, 10], 0, vec![]),
            cmd(161, vec![], 0, vec![]),
            cmd(121, vec![2_000_005, 77, 0, 0], 0, vec![]),
            cmd(162, vec![], 0, vec![]),
        ],
    );

    // 1. Compat mode: unresolved SystemDB type 11 mask degrades cleanly to fade (`kind = -1`)
    //    with a non-fatal warning, preserving duration and allowing subsequent commands to run.
    let mut world = WorldState::new();
    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    let report = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "MISSING_TRANSITION_MASK"),
        "expected MISSING_TRANSITION_MASK warning, got {:?}",
        report.diagnostics
    );
    assert_eq!(
        world.globals.number(5),
        77,
        "subsequent commands after degraded op=160 must execute"
    );
    assert!(
        pics.transition_active(),
        "op=162 must start the fallback fade transition cleanly"
    );

    // 2. Strict mode: unresolved SystemDB type 11 mask still faults immediately.
    let mut strict_world = WorldState::new();
    let mut strict_pics = PictureManager::new(320, 240).unwrap();
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    strict_vm
        .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut strict_subs = VmSubsystems {
        pictures: Some(&mut strict_pics),
        ..VmSubsystems::default()
    };
    let strict_err = strict_vm.tick(
        &lib,
        &mut strict_world,
        &InputState::default(),
        &mut strict_subs,
    );
    assert!(
        strict_err.is_err(),
        "Strict mode must still fault on unresolved op=160 mask"
    );
}

#[test]
fn issue_85_op160_unsupported_kind_degrades_to_fade_in_compat_and_faults_in_strict() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("op160_kind_m3".into());
    lib.register_program(
        prog.clone(),
        "op160_kind_m3",
        vec![
            cmd(160, vec![-3, 12], 0, vec![]),
            cmd(161, vec![], 0, vec![]),
            cmd(121, vec![2_000_006, 99, 0, 0], 0, vec![]),
            cmd(162, vec![], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems {
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    let report = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "UNSUPPORTED_TRANSITION_KIND"),
        "expected UNSUPPORTED_TRANSITION_KIND diagnostic, got {:?}",
        report.diagnostics
    );
    assert_eq!(world.globals.number(6), 99);
    assert!(pics.transition_active());

    let mut strict_world = WorldState::new();
    let mut strict_pics = PictureManager::new(320, 240).unwrap();
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    strict_vm
        .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut strict_subs = VmSubsystems {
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
        "Strict mode must keep faulting on unsupported op=160 kind=-3"
    );
}

#[test]
fn issue_84_compat_degrades_unsupported_save_audio_picture_db_modes_and_strict_faults() {
    let cases = [
        (
            "op220_mode_2",
            cmd(220, vec![2, 1], 0, vec![]),
            "UNSUPPORTED_SAVE_MODE",
        ),
        (
            "op140_bad_submode",
            cmd(140, vec![0xFF, 0, 0], 0, vec![]),
            "UNSUPPORTED_AUDIO_COMMAND",
        ),
        (
            "op150_bad_submode",
            cmd(150, vec![0x0F, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0, vec![]),
            "UNSUPPORTED_PICTURE_COMMAND",
        ),
        (
            "op250_bad_bank",
            cmd(250, vec![0, 0, 0, 0x0300, 2_000_000], 0, vec![]),
            "UNSUPPORTED_DB_COMMAND",
        ),
        (
            "op252_bad_mode",
            cmd(252, vec![0, 0, 0, 0x9000, 1], 0, vec![]),
            "UNSUPPORTED_DB_COMMAND",
        ),
        (
            "op255_bad_args",
            cmd(255, vec![0, 0], 0, vec![]),
            "UNSUPPORTED_DB_COMMAND",
        ),
        (
            "op257_bad_mode",
            cmd(257, vec![0, 0, 0, 0x9000], 0, vec![]),
            "UNSUPPORTED_DB_COMMAND",
        ),
    ];

    for (name, bad_cmd, expected_code) in cases {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named(name.into());
        lib.register_program(
            prog.clone(),
            name,
            vec![bad_cmd, cmd(121, vec![2_000_007, 42, 0, 0], 0, vec![])],
        );

        let mut world = WorldState::new();
        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut audio = AudioController::new();
        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems {
            pictures: Some(&mut pics),
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        let report = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap_or_else(|e| panic!("Compat mode should degrade {name}, got err: {e}"));
        assert!(
            report.diagnostics.iter().any(|d| d.code == expected_code),
            "{name}: expected {expected_code}, got {:?}",
            report.diagnostics
        );
        assert_eq!(
            world.globals.number(7),
            42,
            "{name}: must continue to next cmd"
        );

        let mut strict_world = WorldState::new();
        let mut strict_pics = PictureManager::new(320, 240).unwrap();
        let mut strict_audio = AudioController::new();
        let mut strict_vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        strict_vm
            .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let mut strict_subs = VmSubsystems {
            pictures: Some(&mut strict_pics),
            audio: Some(&mut strict_audio),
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
            "{name}: Strict mode must still fault"
        );
    }
}
