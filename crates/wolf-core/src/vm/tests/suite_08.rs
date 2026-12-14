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
