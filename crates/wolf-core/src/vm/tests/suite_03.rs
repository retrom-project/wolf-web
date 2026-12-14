use super::*;

#[test]
fn parallel_common_cancels_when_trigger_condition_becomes_false() {
    let mut world = WorldState::new();
    let mut lib = ProgramLibrary::new();
    // Trigger: mode=2 (Parallel-if), op=2 (==), lhs=cself[99] (1_600_099), rhs=1.
    lib.commons.insert(
        132,
        CommonProgramMeta {
            id: 132,
            name: "skip_loop".to_owned(),
            condition: CommonCondition {
                flags: 34, // (2 << 4) | 2 => op==2, mode==2
                encoded_lhs: 1_600_099,
                raw_rhs: 1,
                remaining: [0, 0],
            },
            return_var: None,
        },
    );
    lib.register_program(
        ProgramId::Common(132),
        "skip_loop",
        vec![
            // Infinite loop incrementing V[0] (2_000_000) and waiting 1 tick
            cmd(170, vec![], 0, vec![]),
            cmd(121, vec![2_000_000, 1, 0, 256], 1, vec![]),
            cmd(180, vec![1], 1, vec![]),
            cmd(498, vec![], 0, vec![]),
        ],
    );

    let ctx = VarContext::default();
    let mut vm = Vm::default();
    // Initially cself[99] == 0: parallel common must not spawn.
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 0);
    assert!(vm.fibers().is_empty());

    // Enable trigger (cself[99] = 1): parallel common spawns and increments V[0] each tick.
    world
        .write_number(
            VarAddress::Common {
                common_id: 132,
                slot: 99,
            },
            1,
            ctx,
        )
        .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 1);
    assert_eq!(vm.fibers().len(), 1);

    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 2);

    // Clear trigger (cself[99] = 0): parallel common MUST cancel immediately on the next tick
    // instead of surviving as a zombie fiber!
    world
        .write_number(
            VarAddress::Common {
                common_id: 132,
                slot: 99,
            },
            0,
            ctx,
        )
        .unwrap();
    for _ in 0..3 {
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    }
    assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 2);
    assert!(vm.fibers().is_empty());

    // Re-enabling trigger spawns a fresh parallel common fiber.
    world
        .write_number(
            VarAddress::Common {
                common_id: 132,
                slot: 99,
            },
            1,
            ctx,
        )
        .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.read_number(VarAddress::Global(0), ctx).unwrap(), 3);
    assert_eq!(vm.fibers().len(), 1);
}

#[test]
fn milestone6_sys12_sys13_sys20_same_tick_parallel_cancel_125_latch_and_face_prefix() {
    let mut world = WorldState::new();
    let mut lib = ProgramLibrary::new();
    let ctx = VarContext::default();

    // 1. Conditional ParallelCommon (CE#137, trigger_mode=2 when V[50]==1): increments V[51]
    //    and waits 1 tick. When Main sets V[50]=0 on the same tick, CE#137 must NOT run a stale step!
    lib.register_common_event(&common_event(
        137,
        "playtime",
        (2 << 4) | 2, // mode=2 (parallel if), op=2 (==)
        2_000_050,
        1,
        vec![
            cmd(170, vec![], 0, vec![]),
            cmd(121, vec![2_000_051, 1, 0, 256], 1, vec![]),
            cmd(180, vec![1], 1, vec![]),
            cmd(498, vec![], 0, vec![]),
        ],
        None,
    ));
    // 2. Always-parallel menu listener (CE#66, trigger_mode=3): if Sys[13]==0 && KeyX, sets V[66]+=1.
    //    When Main finishes on a tick where KeyX is held, Sys[13] must stay 1 during that tick's
    //    parallel pass so CE#66 never re-opens the menu on the closing tick!
    lib.register_common_event(&common_event(
        66,
        "menu_key",
        3, // mode=3 (always parallel)
        0,
        0,
        vec![
            cmd(170, vec![], 0, vec![]),
            cmd(111, vec![1, 9_000_013, 0, 0x10 | 2], 1, vec![]),
            cmd(401, vec![1], 1, vec![]),
            cmd(123, vec![2_000_065, 0x20], 2, vec![]), // poll Cancel (11)
            cmd(111, vec![1, 2_000_065, 11, 0x10 | 2], 2, vec![]),
            cmd(401, vec![1], 2, vec![]),
            cmd(121, vec![2_000_066, 1, 0, 256], 3, vec![]),
            cmd(499, vec![], 2, vec![]),
            cmd(499, vec![], 1, vec![]),
            cmd(180, vec![1], 1, vec![]),
            cmd(498, vec![], 0, vec![]),
        ],
        None,
    ));
    // 3. Main program: sets V[50]=0 (disabling CE#137 mid-tick!), shows `@3\nFirst`, then `Second`
    //    (preserving Sys[0]=3), then `@Alice: hi` (unstripped), then 102 Choice, then waits 1 tick.
    let main_prog = vec![
        cmd(121, vec![2_000_050, 0, 0, 0], 0, vec![]), // disable CE#137 on same tick!
        cmd(101, vec![], 0, vec!["@3\nFirst"]),
        cmd(101, vec![], 0, vec!["Second"]),
        cmd(101, vec![], 0, vec!["@Alice: hi"]),
        cmd(102, vec![0x02], 0, vec!["OptA", "OptB"]),
        cmd(401, vec![1], 0, vec![]),
        cmd(121, vec![2_000_070, 10, 0, 0], 1, vec![]),
        cmd(401, vec![2], 0, vec![]),
        cmd(121, vec![2_000_070, 20, 0, 0], 1, vec![]),
        cmd(499, vec![], 0, vec![]),
        cmd(180, vec![1], 0, vec![]),
    ];
    lib.register_program(ProgramId::Named("m6_main".into()), "m6_main", main_prog);

    // Start CE#137 active for 1 tick (V[50] = 1 -> V[51] becomes 1)
    world.globals.set_number(50, 1);
    let mut vm = Vm::default();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(51), 1);
    assert_eq!(world.systems.number(12), 0);
    assert_eq!(world.systems.number(13), 0);
    assert_eq!(world.systems.number(20), -1);

    // Spawn Main: on this same tick Main disables CE#137 (V[50]=0) and enters `@3\nFirst`!
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("m6_main".into()),
        ctx,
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
    // CE#137 must have been cancelled BEFORE stepping -> V[51] stays 1 (no stale increment)!
    assert_eq!(world.globals.number(51), 1);
    assert_eq!(world.systems.number(0), 3);
    assert_eq!(world.systems.number(12), 1);
    assert_eq!(world.systems.number(13), 1);
    assert_eq!(world.systems.number(20), -1);
    assert_eq!(vm.active_message().unwrap().expanded_text, "First");

    // Advance past "First" -> "Second" must preserve Sys[0] == 3
    let mut confirm = InputState::default();
    confirm.logical.buttons = 1;
    // Fast-forward & dismiss "First" (rate=0 -> instant reveal)
    vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.systems.number(0), 3);
    assert_eq!(world.systems.number(12), 1);
    assert_eq!(vm.active_message().unwrap().expanded_text, "Second");

    // Dismiss "Second" -> "@Alice: hi" must NOT strip non-integer prefix or clobber Sys[0];
    // because rate=0 (instant reveal) and it is immediately followed by `102`, it attaches
    // directly to the `102` Choice on the same tick (`Sys[12]=1, Sys[13]=1, Sys[20]=0`)!
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.systems.number(0), 3);
    assert_eq!(vm.active_message().unwrap().expanded_text, "@Alice: hi");
    assert_eq!(world.systems.number(12), 1);
    assert_eq!(world.systems.number(13), 1);
    assert_eq!(world.systems.number(20), 0);

    // Emit `125 [0x10]` (Down) via a parallel fiber on Tick N -> must latch into Tick N+1
    // and move 102 Choice cursor 0 -> 1 (`Sys[20] == 1`)!
    lib.register_common_event(&common_event(
        224,
        "sim_down",
        (2 << 4) | 2,
        2_000_080,
        1,
        vec![
            cmd(125, vec![0x10], 0, vec![]),
            cmd(121, vec![2_000_080, 0, 0, 0], 0, vec![]),
        ],
        None,
    ));
    world.globals.set_number(80, 1);
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    // Latched for next tick:
    assert_eq!(vm.input_policy.simulated_buttons, 0x10);
    assert_eq!(world.systems.number(20), 0);
    // Next tick: advance_waits consumes latched 0x10 -> cursor moves 0 -> 1, then clears!
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.systems.number(20), 1);
    assert_eq!(vm.input_policy.simulated_buttons, 0);

    // Confirm OptB via `125 [0x01]` -> enters final `180 [1]` wait (Sys[13] still 1, Sys[20] == -1!)
    vm.input_policy.simulated_buttons = 0x01;
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(70), 20);
    assert_eq!(world.systems.number(20), -1);
    assert_eq!(world.systems.number(13), 1);

    // Final tick: Main finishes while Cancel (KeyX) is pressed. Sys[13] MUST remain 1 during
    // that tick's parallel pass so CE#66 does NOT trigger (`V[66] == 0`), then drops to 0 at tick end!
    let mut cancel = InputState::default();
    cancel.logical.buttons = 2;
    vm.tick(&lib, &mut world, &cancel, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(
        world.globals.number(66),
        0,
        "CE#66 must not trigger on Main's closing tick"
    );
    assert_eq!(
        world.systems.number(13),
        0,
        "Sys[13] drops to 0 after Main finishes"
    );

    // Next tick with Cancel pressed while idle: NOW CE#66 sees Sys[13] == 0 and fires!
    vm.tick(&lib, &mut world, &cancel, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(66), 1);

    // 4. `150` variant-2 text picture honors `Sys[8]` default font size.
    world.systems.set_number(8, 10);
    let mut pics = PictureManager::new(320, 240).unwrap();
    let tp_cmd = cmd(
        150,
        vec![0x20, 50, 0, 1, 1, 1, 255, 0, 0, 100, 0],
        0,
        vec!["TinyText"],
    );
    exec_picture_command(&tp_cmd, &mut pics, None, &mut world, ctx, None, None).unwrap();
    let sc = pics.emit_render_scene(vec![]).unwrap();
    let ov = sc
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 50)
        .unwrap();
    assert_eq!(ov.font_size, 10);
}

#[test]
fn wave2_124_compound_ops_official_4000_selectors_3000_audio_sel14_sys108_syss25_and_281_wait() {
    use wolf_data::{Database, DatabaseRow, DatabaseType, Map, TileSet};

    let mut world = WorldState::new();
    // Seed SysDB type 1 (BGM) row 2 and type 2 (BGS) row 4
    let make_audio_type = |path: &str, count: usize| DatabaseType {
        span: Span::new(0, 0),
        tag: 100_000,
        extra: None,
        fields: vec![2000, 1000, 1001, 1002],
        rows: (0..count)
            .map(|_| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![85, 110, 0],
                strings: vec![ws(path)],
            })
            .collect(),
    };
    world
        .databases
        .load(
            crate::arithmetic::DatabaseKind::System,
            &Database {
                version: 0xC4,
                is_utf8: true,
                compressed: false,
                had_guidelines_notice: false,
                types: vec![
                    make_audio_type("", 1),
                    make_audio_type("BGM/theme.ogg", 3),
                    make_audio_type("BGS/rain.ogg", 5),
                ],
                terminator: 0xC4,
            },
            None,
        )
        .unwrap();

    let mut audio = AudioController::new();
    let mut pics = PictureManager::new(640, 360).unwrap();
    // Create picture 10: 60x40 divided 3x2 (pattern cell=2), opacity=180, scale_x=150, scale_y=75, angle=450
    let create_p10 = [
        0x0030_0000,
        10,
        0,
        3,
        2,
        2,
        180,
        100,
        50,
        150,
        450,
        0,
        0,
        0,
        0,
        100,
        100,
        100,
        75,
    ];
    pics.execute(150, &create_p10, &create_p10, "Pic/box.png", |_| {
        Ok([180, 80])
    })
    .unwrap();

    // Map 12x10 with blocked base tile 1 at (2, 1) and (3, 1)
    let mut ts = TileSet {
        span: Span::new(0, 0),
        name: ws("TS"),
        images: vec![ws("base.png"); 32],
        tags: vec![0; 64],
        flags_marker: 0,
        flags: vec![0; 64],
    };
    ts.flags[33] = 0x0F; // base tile 1 blocked
    let mut tiles = vec![0i32; 12 * 10];
    tiles[2 * 10 + 1] = 1;
    tiles[3 * 10 + 1] = 1;
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("Wave2Map"),
        tileset: 0,
        width: 12,
        height: 10,
        unknown: None,
        layers: 1,
        tiles: Some(tiles),
        tiles_span: Span::new(0, 0),
        events: vec![],
    };
    let mut scene = MapScene::load(1, &map, ts, None, [5, 5], &world).unwrap();

    // Program called from MapPage(1, event_id=42, page=0) -> calls CE#7 which queries `124 0x3000 sel=14`!
    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Common(7),
        "CE7",
        vec![
            // 124 0x3000 sel=14 -> must return caller Map Event ID 42!
            cmd(124, vec![2_000_030, 0x3000, 14], 0, vec![]),
        ],
    );
    lib.register_program(
        ProgramId::MapPage {
            map_id: 1,
            event_id: 42,
            page_index: 0,
        },
        "MapEv42",
        vec![
            // Start BGM row 2 (seek=500) & BGS row 4 via `140`
            cmd(140, vec![0x0100_0000, 0, 2, 500], 0, vec![]),
            cmd(140, vec![0x0100_0010, 0, 4, 250], 0, vec![]),
            // Query 0x3000 audio selectors 1..=4
            cmd(124, vec![2_000_001, 0x3000, 1], 0, vec![]),
            cmd(124, vec![2_000_002, 0x3000, 2], 0, vec![]),
            cmd(124, vec![2_000_003, 0x3000, 3], 0, vec![]),
            cmd(124, vec![2_000_004, 0x3000, 4], 0, vec![]),
            // Query 0x4000 official selectors 2,3,4,5,6,7,11,12 (base cell is 180/3=60 x 80/2=40)
            cmd(124, vec![2_000_010, 0x4000, 10, 2], 0, vec![]), // width = 60
            cmd(124, vec![2_000_011, 0x4000, 10, 3], 0, vec![]), // height = 40
            cmd(124, vec![2_000_012, 0x4000, 10, 4], 0, vec![]), // pattern = 2
            cmd(124, vec![2_000_013, 0x4000, 10, 5], 0, vec![]), // opacity = 180
            cmd(124, vec![2_000_014, 0x4000, 10, 6], 0, vec![]), // rotation = 450
            cmd(124, vec![2_000_015, 0x4000, 10, 7], 0, vec![]), // scale = 150
            cmd(124, vec![2_000_016, 0x4000, 10, 11], 0, vec![]), // scale_x = 150
            cmd(124, vec![2_000_017, 0x4000, 10, 12], 0, vec![]), // scale_y = 75
            // Universal compound assignment:
            // - V[20] = 1200; 124 0x4400 (div by width 60) -> V[20] = 20!
            cmd(121, vec![2_000_020, 1200, 0, 0], 0, vec![]),
            cmd(124, vec![2_000_020, 0x4400, 10, 2], 0, vec![]),
            // - V[21] = 60; 124 0x4300 sel=11 (*= scale_x 150) -> V[21] = 9000!
            cmd(121, vec![2_000_021, 60, 0, 0], 0, vec![]),
            cmd(124, vec![2_000_021, 0x4300, 10, 11], 0, vec![]),
            // - V[22] = 0; 124 0x0002_2100 (+= blocked tile) on (2,1) & (3,1) -> V[22] = 2!
            cmd(121, vec![2_000_022, 0, 0, 0], 0, vec![]),
            cmd(124, vec![2_000_022, 0x0002_2100, 2, 1], 0, vec![]),
            cmd(124, vec![2_000_022, 0x0002_2100, 3, 1], 0, vec![]),
            // - V[23] = 100; 124 0x1200 (-= player tile X=5) -> V[23] = 95!
            cmd(121, vec![2_000_023, 100, 0, 0], 0, vec![]),
            cmd(124, vec![2_000_023, 0x1200, -2, 0], 0, vec![]),
            // Call CE#7 to test nested `124 0x3000 sel=14` -> V[30] = 42
            cmd(210, vec![500_007, 0], 0, vec![]),
            // Capture live `Sys[108]` per-tick instruction count into V[31] (must be > 0!)
            cmd(121, vec![2_000_031, 9_000_108, 0, 0], 0, vec![]),
            // `281` scroll right +2 tiles at speed=2 (4 px/tick = 16 ticks) WITH `0x100` wait!
            cmd(281, vec![0x0120, 2, 0], 0, vec![]),
            // Sets V[32] = 1 ONLY AFTER scroll finishes, then shows `101` message -> updates SysS[25]!
            cmd(121, vec![2_000_032, 1, 0, 0], 0, vec![]),
            cmd(101, vec![], 0, vec!["@3\nSaved to SysS25!"]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::Main,
        ProgramId::MapPage {
            map_id: 1,
            event_id: 42,
            page_index: 0,
        },
        VarContext {
            map_id: Some(1),
            event_id: Some(42),
            common_event: None,
        },
        &lib,
    )
    .unwrap();

    let input = InputState::default();
    // Tick 1 executes everything up to `281 [0x0120, 2, 0]` and suspends on `FiberWait::CameraScroll`!
    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        pictures: Some(&mut pics),
        audio: Some(&mut audio),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &input, &mut subs).unwrap();

    assert_eq!(world.globals.number(1), 2); // BGM row
    assert_eq!(world.globals.number(2), 4); // BGS row
    assert_eq!(world.globals.number(3), 500); // BGM seek_ms
    assert_eq!(world.globals.number(4), 250); // BGS seek_ms
    assert_eq!(world.systems.string(33), "BGM/theme.ogg");
    assert_eq!(world.systems.string(34), "BGS/rain.ogg");
    assert_eq!(world.systems.number(95), 85);
    assert_eq!(world.systems.number(96), 110);

    assert_eq!(world.globals.number(10), 60); // width
    assert_eq!(world.globals.number(11), 40); // height
    assert_eq!(world.globals.number(12), 2); // pattern cell
    assert_eq!(world.globals.number(13), 180); // opacity
    assert_eq!(world.globals.number(14), 450); // rotation
    assert_eq!(world.globals.number(15), 150); // scale
    assert_eq!(world.globals.number(16), 150); // scale_x
    assert_eq!(world.globals.number(17), 75); // scale_y

    assert_eq!(world.globals.number(20), 20); // 1200 /= 60
    assert_eq!(world.globals.number(21), 9000); // 60 *= 150
    assert_eq!(world.globals.number(22), 2); // 0 += 1 + 1 blocked tiles
    assert_eq!(world.globals.number(23), 95); // 100 -= 5
    assert_eq!(world.globals.number(30), 42); // nested caller event ID!
    assert!(
        world.globals.number(31) >= 20,
        "Sys[108] must track live tick commands"
    );
    assert_eq!(
        world.globals.number(32),
        0,
        "fiber must still be waiting on 281 0x100 scroll"
    );

    // Advance camera 15 ticks (60/64px): STILL waiting!
    for _ in 0..15 {
        scene.update_camera([320, 240]);
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            pictures: Some(&mut pics),
            audio: Some(&mut audio),
            ..VmSubsystems::default()
        };
        vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
    }
    assert_eq!(world.globals.number(32), 0);

    // 16th tick completes 64px scroll -> fiber resumes, sets V[32]=1, runs `101`, sets SysS[25]!
    scene.update_camera([320, 240]);
    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        pictures: Some(&mut pics),
        audio: Some(&mut audio),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
    assert_eq!(world.globals.number(32), 1);
    assert_eq!(world.systems.string(25), "Saved to SysS25!");
}

#[test]
fn wave3_cancel_key_advances_101_without_leaking_to_parallel_123_or_auto_skipping() {
    let mut world = WorldState::new();
    // Progressive reveal rate = 30 (1 unit/tick via Sys[9])
    world.systems.set_number(9, 30);

    let mut lib = ProgramLibrary::new();
    // Main program: two chained `101` messages ("Hello" then "World"), then V[10]=1
    lib.register_program(
        ProgramId::Named("chained_msg".into()),
        "chained_msg",
        vec![
            cmd(101, vec![], 0, vec!["Hello"]),
            cmd(101, vec![], 0, vec!["World"]),
            cmd(121, vec![2_000_010, 1, 0, 0x04 | 0x08], 0, vec![]),
        ],
    );
    // Parallel menu listener (`CE 32` style, Always-Parallel trigger_mode == 3):
    //   V[92] = 123(logical cancel, rising edge)
    //   V[93] = 123(DIK_X=145, rising edge)
    //   if Sys[12] == 0:
    //     V[90] = 123(logical cancel)
    //     if V[90] == 11 -> V[99] = 1
    lib.register_common_event(&common_event(
        32,
        "ParallelMenuKey",
        3, // Always parallel (re-runs every tick!)
        0,
        0,
        vec![
            // Direct `123` edge poll for logical Cancel (`0x20020`, mode=2 rising edge, btn cancel=0x20)
            cmd(123, vec![2_000_092, 0x20020], 0, vec![]),
            // Direct `123` edge poll for DIK_X (`145`, flags=0x21100)
            cmd(123, vec![2_000_093, 0x21100, 145], 0, vec![]),
            // Guarded by Sys[12] == 0 (like PARANOIAC CE 32)
            cmd(111, vec![1, 9_000_012, 0, 0x12], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(123, vec![2_000_090, 0x0020], 1, vec![]),
            cmd(111, vec![1, 2_000_090, 11, 0x12], 1, vec![]),
            cmd(401, vec![1], 1, vec![]),
            cmd(121, vec![2_000_099, 1, 0, 0x04 | 0x08], 2, vec![]),
            cmd(499, vec![], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
        None,
    ));

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("chained_msg".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let idle = InputState::default();
    let mut cancel_inp = InputState::default();
    cancel_inp.logical.buttons = 0x02; // Cancel
    cancel_inp.set_key(45, true); // DIK_X

    // Tick 1: opens "Hello" (partially revealed), Sys[12] == 1
    let mut subs = VmSubsystems::default();
    vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
    assert_eq!(world.systems.number(12), 1);
    assert!(!vm.active_message().unwrap().is_fully_revealed());

    // Tick 2: press KeyX -> fast-forwards reveal of "Hello" without dismissing or leaking!
    vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
    assert!(vm.active_message().unwrap().is_fully_revealed());
    assert_eq!(world.globals.number(92), 0);
    assert_eq!(world.globals.number(93), 0);
    assert_eq!(world.globals.number(99), 0);

    // Tick 3: release KeyX
    vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();

    // Tick 4: press KeyX -> dismisses "Hello" and opens "World" (MUST NOT auto-skip "World"!)
    vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
    assert_eq!(
        vm.active_message().map(|m| m.expanded_text.as_str()),
        Some("World")
    );
    assert_eq!(world.globals.number(92), 0);
    assert_eq!(world.globals.number(93), 0);
    assert_eq!(world.globals.number(99), 0);

    // Tick 5: still holding KeyX -> "World" stays open and keeps revealing (no auto-skip)
    vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
    assert!(vm.active_message().is_some());

    // Tick 6..=12: release KeyX and let "World" finish revealing
    for _ in 0..7 {
        vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
    }
    assert!(vm.active_message().unwrap().is_fully_revealed());

    // Tick 13: press KeyX -> dismisses "World" & sets V[10]=1; MUST NOT leak to parallel 123 or open menu!
    vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
    assert!(vm.active_message().is_none());
    assert_eq!(world.globals.number(10), 1);
    assert_eq!(
        world.systems.number(12),
        0,
        "Sys[12] drops to 0 post-parallel at end of tick"
    );
    assert_eq!(
        world.globals.number(92),
        0,
        "consumed KeyX must not trigger same-tick logical 123"
    );
    assert_eq!(
        world.globals.number(93),
        0,
        "consumed KeyX must not trigger same-tick DIK_X 123"
    );
    assert_eq!(
        world.globals.number(99),
        0,
        "CE 32 menu must NOT open on dialogue dismissal tick"
    );

    // Tick 14: still holding KeyX -> rising-edge `123` MUST stay 0 (prev_input recorded real KeyX!)
    vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
    assert_eq!(world.globals.number(92), 0);
    assert_eq!(world.globals.number(93), 0);

    // Tick 15: release KeyX; Tick 16: fresh KeyX press -> NOW menu opens cleanly!
    vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
    world.globals.set_number(99, 0);
    vm.tick(&lib, &mut world, &cancel_inp, &mut subs).unwrap();
    assert_eq!(
        world.globals.number(92),
        11,
        "fresh KeyX after dialogue must report logical cancel 11"
    );
    assert_eq!(
        world.globals.number(93),
        145,
        "fresh KeyX after dialogue must report DIK_X 145"
    );
    assert_eq!(
        world.globals.number(99),
        1,
        "fresh KeyX when Sys[12]==0 opens menu cleanly"
    );
}

#[test]
fn wave4_p1_p2_sys9_reveal_sys10_opening_wait_and_121_actor_prop_writes() {
    let mut world = WorldState::new();
    // Sys[9]=120 (4 units/tick for 101), Sys[10]=10 (opening wait), Sys[11]=1_000_000 (150 only!).
    world.systems.set_number(9, 120);
    world.systems.set_number(10, 10);
    world.systems.set_number(11, 1_000_000);

    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Named("sys9_10".into()),
        "sys9_10",
        vec![
            // 121 indirect write to ev=3's shadow_graphic (9_100_035 = 5) & direction (9_100_036 = 8)
            cmd(121, vec![9_100_035, 5, 0, 0x04 | 0x08], 0, vec![]),
            cmd(121, vec![9_100_036, 8, 0, 0x04 | 0x08], 0, vec![]),
            cmd(121, vec![9_100_037, 12, 0, 0x04 | 0x08], 0, vec![]),
            cmd(121, vec![9_100_038, -4, 0, 0x04 | 0x08], 0, vec![]),
            // Read back into V[1..=4]
            cmd(121, vec![2_000_001, 9_100_035, 0, 0x08], 0, vec![]),
            cmd(121, vec![2_000_002, 9_100_036, 0, 0x08], 0, vec![]),
            cmd(121, vec![2_000_003, 9_100_037, 0, 0x08], 0, vec![]),
            cmd(121, vec![2_000_004, 9_100_038, 0, 0x08], 0, vec![]),
            // 101 Message with inline wait `\w[3]` ("ABCD\w[3]EFGH")
            cmd(101, vec![], 0, vec!["ABCD\\w[3]EFGH"]),
            cmd(121, vec![2_000_010, 77, 0, 0x04 | 0x08], 0, vec![]),
        ],
    );

    let page = wolf_data::Page {
        span: Span::new(0, 0),
        graphic: wolf_data::PageGraphic {
            name: ws("NPC.png"),
            tile_id: -1,
            direction: 2,
            frame: 1,
            opacity: 255,
            render_mode: 0,
        },
        conditions: wolf_data::PageConditions {
            trigger: 0,
            conditions: [wolf_data::PageCondition {
                op: 0,
                var: 0,
                value: 0,
            }; 4],
            raw: vec![0; 37],
        },
        movement: wolf_data::PageMovement {
            animation_speed: 2,
            move_speed: 3,
            move_frequency: 3,
            move_type: 0,
        },
        flags: 2,
        route_flags: 0,
        routes: vec![],
        commands: vec![],
        features_count: 4,
        shadow_graphic: 2,
        collision_width: 0,
        collision_height: 0,
        page_transfer: None,
        extra_features: vec![],
    };
    let map = wolf_data::Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: ws("Test"),
        tileset: 0,
        width: 5,
        height: 5,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 25]),
        tiles_span: Span::new(0, 0),
        events: vec![wolf_data::MapEvent {
            span: Span::new(0, 0),
            id: 3,
            name: ws("Shadow"),
            x: 2,
            y: 2,
            pages: vec![page],
        }],
    };
    let tileset = wolf_data::TileSet {
        span: Span::new(0, 0),
        name: ws("TS"),
        images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
        tags: vec![0; 33],
        flags_marker: 0,
        flags: vec![0; 33],
    };
    let mut scene = MapScene::load(1, &map, tileset, None, [2, 2], &world).unwrap();
    scene.sync_actor_props_to_world(&mut world);

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("sys9_10".into()),
        VarContext {
            map_id: Some(1),
            event_id: None,
            common_event: None,
        },
        &lib,
    )
    .unwrap();

    let idle = InputState::default();
    let mut confirm = InputState::default();
    confirm.logical.buttons = 0x01;

    // Tick 1: executes 121 actor_prop writes + reads, opens 101 with Sys[10]=10 -> opening_wait_ticks=9!
    {
        let mut subs = VmSubsystems {
            scene: Some(&mut scene),
            ..Default::default()
        };
        vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
    }
    assert_eq!(world.globals.number(1), 5);
    assert_eq!(world.globals.number(2), 8);
    assert_eq!(world.globals.number(3), 12);
    assert_eq!(world.globals.number(4), -4);
    assert_eq!(scene.events[&3].actor.shadow_graphic, 5);
    assert_eq!(scene.events[&3].actor.direction, 8);
    assert_eq!(scene.events[&3].actor.offset_x, 12);
    assert_eq!(scene.events[&3].actor.offset_y, -4);

    // Immediately after open: opening_wait_ticks == 9, 0 visible text, not fully revealed!
    let msg = vm.active_message().unwrap();
    assert_eq!(msg.opening_wait_ticks, 9);
    assert_eq!(msg.visible_text(), "");
    assert_eq!(msg.visible_run_count(), 0);
    assert!(!msg.is_fully_revealed());

    // Press Confirm during opening wait (ticks 2..=10): MUST be ignored (0 chars, no fast-forward/dismiss)!
    for tick_i in 0..9 {
        let inp = if tick_i % 2 == 0 { &confirm } else { &idle };
        vm.tick(&lib, &mut world, inp, &mut VmSubsystems::default())
            .unwrap();
        let m = vm.active_message().unwrap();
        assert_eq!(
            m.visible_text(),
            "",
            "0 chars must show throughout Sys[10] wait (step {tick_i})"
        );
        assert!(!m.is_fully_revealed());
    }
    assert_eq!(vm.active_message().unwrap().opening_wait_ticks, 0);

    // Tick 11: opening wait finished -> Sys[9]=120 reveals 4 units ("ABCD") and hits `\w[3]`!
    vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(vm.active_message().unwrap().visible_text(), "ABCD");
    assert!(!vm.active_message().unwrap().is_fully_revealed());

    // Ticks 12..=14: `\w[3]` pauses reveal at "ABCD" for 3 ticks!
    for _ in 0..3 {
        vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(vm.active_message().unwrap().visible_text(), "ABCD");
    }

    // Tick 15: `\w[3]` complete -> reveals "ABCDEFGH" (4 more units)!
    vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(vm.active_message().unwrap().visible_text(), "ABCDEFGH");

    // Tick 16 (Confirm edge after reveal finished -> fast-forwards/finishes, then dismisses)
    vm.tick(&lib, &mut world, &idle, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm.active_message().unwrap().is_fully_revealed());
    vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm.active_message().is_none());
    assert_eq!(world.globals.number(10), 77);

    // Checkpoint backward-compatibility (`#316`): legacy MessageState JSON without `opening_wait_ticks`
    let msg_sample = MessageState::new("Hi".into(), "Hi".into(), 120, false).unwrap();
    let mut val = serde_json::to_value(&msg_sample).unwrap();
    val.as_object_mut().unwrap().remove("opening_wait_ticks");
    let legacy: MessageState = serde_json::from_value(val).unwrap();
    assert_eq!(legacy.opening_wait_ticks, 0);
}
