use super::*;

fn build_wave7_world_and_scene() -> (WorldState, MapScene) {
    use wolf_data::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
    };

    let ws_z = |s: &str| {
        let mut raw = s.as_bytes().to_vec();
        raw.push(0);
        WolfString::from_raw(raw, Span::new(0, 0), TextEncoding::Utf8, true)
    };
    let make_page = |trigger: u8| Page {
        span: Span::new(0, 0),
        graphic: PageGraphic {
            tile_id: -1,
            name: ws_z(""),
            opacity: 255,
            render_mode: 0,
            direction: 2,
            frame: 1,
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
    };
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: ws_z("Test"),
        tileset: 0,
        width: 8,
        height: 8,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 64]),
        tiles_span: Span::new(0, 0),
        events: vec![MapEvent {
            span: Span::new(0, 0),
            id: 0,
            name: ws_z("ev0"),
            x: 2,
            y: 2,
            pages: vec![make_page(0), make_page(0)],
        }],
    };
    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws_z("ts"),
        images: (0..16).map(|_| ws_z("MapChip/base.png")).collect(),
        tags: vec![0; 33],
        flags_marker: 0,
        flags: vec![0; 33],
    };
    let mut world = WorldState::new();
    world.set_active_map(1);
    let mut scene = MapScene::load(1, &map, ts, None, [1, 1], &world).unwrap();
    // Force active page of Ev#0 to page 1 so `210 [-1, -2]` resolves page 1!
    scene.events.get_mut(&0).unwrap().actor.active_page = Some(1);
    (world, scene)
}

#[test]
fn wave7_op210_minus1_neg_page_op102_402_105_op126_125_123_op250_actor_prop_and_legacy_serde() {
    let (mut world, mut scene) = build_wave7_world_and_scene();
    // 1. `op=210`: `-1` = ThisEvent, any negative `page_val < 0` = active page, `-2` != ThisEvent.
    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::MapPage {
            map_id: 1,
            event_id: 0,
            page_index: 0,
        },
        "ev0_p0",
        vec![
            cmd(210, vec![-1, -2], 0, vec![]), // ThisEvent (`-1`) + negative page -> active page 1
            cmd(121, vec![2_000_002, 77, 0, 0], 0, vec![]),
        ],
    );
    lib.register_program(
        ProgramId::MapPage {
            map_id: 1,
            event_id: 0,
            page_index: 1,
        },
        "ev0_p1",
        vec![cmd(121, vec![2_000_001, 42, 0, 0], 0, vec![])],
    );
    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::Main,
        ProgramId::MapPage {
            map_id: 1,
            event_id: 0,
            page_index: 0,
        },
        VarContext {
            map_id: Some(1),
            event_id: Some(0),
            common_event: None,
        },
        &lib,
    )
    .unwrap();
    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.number(1), 42);
    assert_eq!(world.globals.number(2), 77);

    // Strict verification that `-2` is NOT ThisEvent in `op=210` (`GamePro.exe 0x4b6ecb`).
    lib.register_program(
        ProgramId::MapPage {
            map_id: 1,
            event_id: 0,
            page_index: 2,
        },
        "ev0_bad_minus2",
        vec![cmd(210, vec![-2, 1], 0, vec![])],
    );
    let mut vm_strict = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm_strict
        .spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 2,
            },
            VarContext {
                map_id: Some(1),
                event_id: Some(0),
                common_event: None,
            },
            &lib,
        )
        .unwrap();
    let mut subs_s = VmSubsystems {
        scene: Some(&mut scene),
        ..VmSubsystems::default()
    };
    assert!(
        vm_strict
            .tick(&lib, &mut world, &InputState::default(), &mut subs_s)
            .is_err()
    );

    verify_wave7_choice_lr_and_force_exit(&mut lib, &mut world);
    verify_wave7_raw_input_126_125_123(&mut lib, &mut world);
    verify_wave7_db250_actor_prop_and_legacy_serde(&mut lib, &mut world, &mut scene);
}

fn verify_wave7_choice_lr_and_force_exit(lib: &mut ProgramLibrary, world: &mut WorldState) {
    // 2. `op=102` high flags (`hi = 0x3` Left/Right + `hi = 0x4` ForcedExit) + `402 [100/101/102]` + `105`.
    lib.register_program(
        ProgramId::Common(700),
        "choice_lr_force",
        vec![
            // flags = 0x712: count=2, cancel=1 (Disallow), hi=0x7 (Left + Right + ForcedExit)
            cmd(102, vec![0x712], 0, vec!["OptA", "OptB"]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_010, 1, 0, 0], 1, vec![]),
            cmd(401, vec![3], 0, vec![]),
            cmd(121, vec![2_000_010, 2, 0, 0], 1, vec![]),
            cmd(402, vec![100], 0, vec![]),
            cmd(121, vec![2_000_010, 100, 0, 0], 1, vec![]),
            cmd(402, vec![101], 0, vec![]),
            cmd(121, vec![2_000_010, 101, 0, 0], 1, vec![]),
            cmd(402, vec![102], 0, vec![]),
            cmd(121, vec![2_000_010, 102, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    // Test Left (`402 [100]`)
    let mut vm_l = Vm::new(VmConfig::default());
    vm_l.spawn(
        FiberKind::Main,
        ProgramId::Common(700),
        VarContext::default(),
        lib,
    )
    .unwrap();
    vm_l.tick(
        lib,
        world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    let ch = vm_l.active_choice().expect("choice active");
    assert_eq!(ch.options, vec!["OptA", "OptB"]);
    assert_eq!(ch.targets, vec![2, 4]);
    assert_eq!(ch.left_target, Some(6));
    assert_eq!(ch.right_target, Some(8));
    assert_eq!(ch.force_exit_target, Some(10));
    let mut left_in = InputState::default();
    left_in.logical.directions[0] = 4;
    left_in.logical.directions[4] = 4;
    vm_l.tick(lib, world, &left_in, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(10), 100);

    // Test Right (`402 [101]`)
    let mut vm_r = Vm::new(VmConfig::default());
    vm_r.spawn(
        FiberKind::Main,
        ProgramId::Common(700),
        VarContext::default(),
        lib,
    )
    .unwrap();
    vm_r.tick(
        lib,
        world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    let mut right_in = InputState::default();
    right_in.logical.directions[0] = 6;
    right_in.logical.directions[5] = 6;
    vm_r.tick(lib, world, &right_in, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(10), 101);

    // Test ForcedExit (`402 [102]`): parallel `op=105` (ForceStopMessage) must NOT close an
    // active `op=102` Choice (#76), whereas parallel `op=104` (ForceStopChoice) takes `402 [102]`.
    lib.register_program(
        ProgramId::Common(701),
        "force_stop_message",
        vec![cmd(105, vec![], 0, vec![])],
    );
    lib.register_program(
        ProgramId::Common(702),
        "force_stop_choice",
        vec![cmd(104, vec![], 0, vec![])],
    );
    let mut vm_f = Vm::new(VmConfig::default());
    vm_f.spawn(
        FiberKind::Main,
        ProgramId::Common(700),
        VarContext::default(),
        lib,
    )
    .unwrap();
    vm_f.tick(
        lib,
        world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    vm_f.spawn(
        FiberKind::ParallelCommon { common_id: 701 },
        ProgramId::Common(701),
        VarContext::default(),
        lib,
    )
    .unwrap();
    vm_f.tick(
        lib,
        world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert!(
        vm_f.active_choice().is_some(),
        "op=105 (ForceStopMessage) must leave active op=102 Choice open"
    );
    vm_f.spawn(
        FiberKind::ParallelCommon { common_id: 702 },
        ProgramId::Common(702),
        VarContext::default(),
        lib,
    )
    .unwrap();
    vm_f.tick(
        lib,
        world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.globals.number(10), 102);
}

fn verify_wave7_raw_input_126_125_123(lib: &mut ProgramLibrary, world: &mut WorldState) {
    // 3. `op=126` raw mode + `op=123` filter + `op=124` mouse filter + `op=125` raw keycode simulate.
    lib.register_program(
        ProgramId::Common(702),
        "raw_input_test",
        vec![
            // Disable key 150 (code 50), disable mouse (`0x10000101`), disable pad (`0x10000102`)
            cmd(126, vec![0x1000_0100_u32 as i32, 150], 0, vec![]),
            cmd(126, vec![0x1000_0101_u32 as i32], 0, vec![]),
            cmd(126, vec![0x1000_0102_u32 as i32], 0, vec![]),
            // Poll key 150 (blocked -> 0), key 145 (allowed -> 145), pad 301 (blocked -> 0),
            // mouse buttons (`123 0x300` -> 0), `124 0x3000 sel=7` (blocked -> 0)
            cmd(123, vec![2_000_020, 0x1100, 150], 0, vec![]),
            cmd(123, vec![2_000_021, 0x1100, 145], 0, vec![]),
            cmd(123, vec![2_000_022, 0x1200, 301], 0, vec![]),
            cmd(123, vec![2_000_023, 0x0300], 0, vec![]),
            cmd(124, vec![2_000_024, 0x3000, 7], 0, vec![]),
            // Simulate raw keycode 142 (`code 42`) for next tick
            cmd(125, vec![0x1000_0000_u32 as i32, 142], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Next tick: `123 0x1100 142` MUST see simulated key 142!
            cmd(123, vec![2_000_025, 0x1100, 142], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
            // Tick after that: latched simulated key must be cleared -> 0!
            cmd(123, vec![2_000_026, 0x1100, 142], 0, vec![]),
        ],
    );
    let mut raw_in = InputState::default();
    raw_in.set_key(50, true);
    raw_in.set_key(45, true);
    raw_in.set_pad_button(301, true);
    raw_in.pointer.buttons = 0x01;
    let mut vm_raw = Vm::new(VmConfig::default());
    vm_raw
        .spawn(
            FiberKind::Main,
            ProgramId::Common(702),
            VarContext::default(),
            lib,
        )
        .unwrap();
    for _ in 0..3 {
        vm_raw
            .tick(lib, world, &raw_in, &mut VmSubsystems::default())
            .unwrap();
    }
    assert_eq!(world.globals.number(20), 0); // key 150 blocked by 126
    assert_eq!(world.globals.number(21), 145); // key 145 still allowed
    assert_eq!(world.globals.number(22), 0); // pad blocked by 126
    assert_eq!(world.globals.number(23), 0); // mouse 123 blocked by 126
    assert_eq!(world.globals.number(24), 0); // mouse 124 sel=7 blocked by 126
    assert_eq!(world.globals.number(25), 142); // raw 125 simulated key observed on Tick N+1
    assert_eq!(world.globals.number(26), 0); // cleared on Tick N+2
}

fn verify_wave7_db250_actor_prop_and_legacy_serde(
    lib: &mut ProgramLibrary,
    world: &mut WorldState,
    scene: &mut MapScene,
) {
    use crate::arithmetic::DatabaseKind;
    use crate::scene::PLAYER_ACTOR_ID;
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    // 4. `op=250` Read-mode writing into `ActorProp` (`9_180_002` half-tile X, `9_180_006` dir).
    let mut_db = Database {
        version: 1,
        compressed: false,
        had_guidelines_notice: false,
        is_utf8: true,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000],
            rows: vec![
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![11],
                    strings: vec![],
                },
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![8],
                    strings: vec![],
                },
            ],
        }],
        terminator: 0xC1,
    };
    world
        .databases
        .load(DatabaseKind::Mutable, &mut_db, None)
        .unwrap();
    lib.register_program(
        ProgramId::Common(703),
        "db250_actor_prop",
        vec![
            // Read Mutable[0][0][0] (= 11) into Player half-tile X (`9_180_002`)
            cmd(250, vec![0, 0, 0, 0x1000, 9_180_002], 0, vec![]),
            // Read Mutable[0][1][0] (= 8) into Player direction (`9_180_006`)
            cmd(250, vec![0, 1, 0, 0x1000, 9_180_006], 0, vec![]),
        ],
    );
    let mut vm_db = Vm::new(VmConfig::default());
    vm_db
        .spawn(
            FiberKind::Main,
            ProgramId::Common(703),
            VarContext::default(),
            lib,
        )
        .unwrap();
    let mut subs_db = VmSubsystems {
        scene: Some(scene),
        ..VmSubsystems::default()
    };
    vm_db
        .tick(lib, world, &InputState::default(), &mut subs_db)
        .unwrap();
    assert_eq!(scene.actor(PLAYER_ACTOR_ID).unwrap().position[0], 11);
    assert_eq!(scene.actor(PLAYER_ACTOR_ID).unwrap().direction, 8);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][2], 11);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][6], 8);

    // 5. `#316` legacy JSON deserialization of `ChoiceState` without new 402 fields.
    let legacy_choice: ChoiceState = serde_json::from_str(
        r#"{"options":["A"],"targets":[1],"cancel_mode":"Disallow","exit_pc":2,"cursor":0,"prev_up":false,"prev_down":false,"prev_confirm":false,"prev_cancel":false}"#,
    )
    .unwrap();
    assert_eq!(legacy_choice.left_target, None);
    assert_eq!(legacy_choice.right_target, None);
    assert_eq!(legacy_choice.force_exit_target, None);
    assert!(!legacy_choice.prev_left);
    assert!(!legacy_choice.prev_right);
}

struct Wave8EmptyAssets;
impl AssetHost for Wave8EmptyAssets {
    fn exists(&self, _path: &str) -> bool {
        false
    }
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        Err(HostError::NotFound(path.into()))
    }
    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        Err(HostError::NotFound(path.into()))
    }
    fn list_paths(&self) -> Vec<String> {
        vec![]
    }
}

struct Wave8IconAssets;
impl AssetHost for Wave8IconAssets {
    fn exists(&self, path: &str) -> bool {
        path == "BasicData/icon7.png" || path == "BasicData/icon_custom_42.png"
    }
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        Err(HostError::NotFound(path.into()))
    }
    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        if self.exists(path) {
            Ok([12, 12])
        } else {
            Err(HostError::NotFound(path.into()))
        }
    }
    fn list_paths(&self) -> Vec<String> {
        vec![]
    }
}

fn verify_wave8_auto_map_priority() -> (WorldState, ProgramLibrary) {
    use wolf_data::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, TileSet,
    };

    // 1. Auto Map (`trigger == 1`) claims `Main` BEFORE Auto Common (`trigger_mode == 1`)
    //    on Tick 1 (`PEDESTAL Remake` `MapEv#0` vs `CE#370`), while `211` Reserved Common
    //    still preempts Auto Map!
    let mut world = WorldState::new();
    let mut lib = ProgramLibrary::new();
    let ce_auto = common_event(
        370,
        "auto_save_overwrite",
        0x21, // trigger_mode=1 (Auto), op=2 (==)
        2_000_001,
        0,
        vec![
            cmd(121, vec![2_000_001, 1, 0, 0], 0, vec![]),
            cmd(121, vec![2_000_002, 370, 0, 0], 0, vec![]),
        ],
        None,
    );
    lib.register_common_event(&ce_auto);
    let map_cmds = vec![
        cmd(121, vec![2_000_010, 2_000_001, 0, 0], 0, vec![]),
        cmd(121, vec![2_000_001, 99, 0, 0], 0, vec![]),
    ];
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: ws("Title"),
        tileset: 0,
        width: 5,
        height: 5,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 25]),
        tiles_span: Span::new(0, 0),
        events: vec![MapEvent {
            span: Span::new(0, 0),
            id: 0,
            name: ws("Title"),
            x: 0,
            y: 0,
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
                    trigger: 1, // Auto Map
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
                commands: map_cmds.clone(),
                features_count: 4,
                shadow_graphic: 0,
                collision_width: 0,
                collision_height: 0,
                page_transfer: None,
                extra_features: Vec::new(),
            }],
        }],
    };
    let ts = TileSet {
        span: Span::new(0, 0),
        name: ws("ts"),
        images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
        tags: vec![0; 33],
        flags_marker: 0,
        flags: vec![0; 33],
    };
    let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
    lib.register_program(
        ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        },
        "map0_ev0",
        map_cmds,
    );
    let mut vm = Vm::new(VmConfig::default());
    vm.schedule_events_for_scene(&lib, &mut world, Some(&scene))
        .unwrap();
    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(
        world.globals.number(10),
        0,
        "Auto Map must run BEFORE Auto Common so V[1] is still 0"
    );
    assert_eq!(world.globals.number(1), 99);
    assert_eq!(
        world.globals.number(2),
        0,
        "Auto Common condition V[1]==0 now false"
    );
    (world, lib)
}

#[test]
fn wave8_auto_map_priority_missing_pic_compat_direction_selectors_and_icon_table() {
    let (mut world, mut lib) = verify_wave8_auto_map_priority();

    // 2. `op=150` missing asset warns & continues in Compat mode, faults in Strict mode
    lib.register_program(
        ProgramId::Named("missing_pic".into()),
        "missing_pic",
        vec![
            cmd(
                150,
                vec![0x00, 1, 1, 1, 0, 1, 255, 0, 0, 100, 0],
                0,
                vec!["SystemFile/Missing.png"],
            ),
            cmd(121, vec![2_000_050, 777, 0, 0], 0, vec![]),
        ],
    );
    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut empty_assets = Wave8EmptyAssets;
    let mut vm_compat = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm_compat
        .spawn(
            FiberKind::Main,
            ProgramId::Named("missing_pic".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
    let rep = vm_compat
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems {
                pictures: Some(&mut pics),
                assets: Some(&mut empty_assets),
                ..VmSubsystems::default()
            },
        )
        .unwrap();
    assert_eq!(
        world.globals.number(50),
        777,
        "Compat must skip missing pic and run tail"
    );
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.code == "MISSING_PICTURE_ASSET")
    );

    let mut vm_strict = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    vm_strict
        .spawn(
            FiberKind::Main,
            ProgramId::Named("missing_pic".into()),
            VarContext::default(),
            &lib,
        )
        .unwrap();
    assert!(matches!(
        vm_strict.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems {
                pictures: Some(&mut pics),
                assets: Some(&mut empty_assets),
                ..VmSubsystems::default()
            },
        ),
        Err(VmError::StrictFault { ref code, .. }) if code == "MISSING_PICTURE_ASSET"
    ));

    // 3. `op=123` direction selectors `3=Up(8), 4=Down(2), 5=Left(4), 6=Right(6)` (`ユキホシインパクト` CE#007)
    //    match native WOLF for BOTH live `InputState.logical.directions[2..=5]` and `op=125` simulation!
    let prev = InputState::default();
    for (sel, idx, val, sim_bit) in [
        (3i32, 2usize, 8i32, 0x80u8), // Up
        (4, 3, 2, 0x10),              // Down
        (5, 4, 4, 0x20),              // Left
        (6, 5, 6, 0x40),              // Right
    ] {
        let mut live = InputState::default();
        live.logical.directions[idx] = val;
        assert_eq!(
            sample_input_123(sel, 0, &live, &prev, InputPolicy::default(), false, 0),
            val
        );
        let sim_pol = InputPolicy {
            simulated_buttons: sim_bit,
            ..InputPolicy::default()
        };
        assert_eq!(
            sample_input_123(sel, 0, &prev, &prev, sim_pol, false, 0),
            val
        );
        // Adjacent selector must read 0
        let other = if sel == 6 { 3 } else { sel + 1 };
        assert_eq!(
            sample_input_123(other, 0, &live, &prev, InputPolicy::default(), false, 0),
            0
        );
    }

    // 4. `AssetBackedTextMetrics` resolves unpadded icons & returns Err(NotFound) for missing inline images
    let icon_table = BTreeMap::from([(42u32, "BasicData/icon_custom_42.png".to_owned())]);
    let mut icon_assets = Wave8IconAssets;
    let mut metrics = AssetBackedTextMetrics {
        assets: Some(&mut icon_assets),
        text_metrics: None,
        icon_table: Some(&icon_table),
    };
    assert_eq!(
        metrics.resolve_icon_path(42).as_deref(),
        Some("BasicData/icon_custom_42.png")
    );
    assert_eq!(
        metrics.resolve_icon_path(7).as_deref(),
        Some("BasicData/icon7.png")
    );
    assert_eq!(metrics.resolve_icon_path(99), None);
    assert_eq!(
        metrics.measure_inline_image("BasicData/icon7.png").unwrap(),
        [12, 12]
    );
    assert!(
        metrics
            .measure_inline_image("BasicData/absent.png")
            .is_err()
    );
}

#[test]
fn wave9_vm_emits_warning_diagnostics_for_221_empty_target_and_250_oob_read_in_compat() {
    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    world.globals.set_number(1, 55);
    world.globals.set_number(2, 66);

    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Named("wave9_diag".into()),
        "wave9_diag",
        vec![
            // 221 reading from empty string var S[0] (`3_000_000`) into V[1] (`2_000_001`)
            cmd(221, vec![2_000_001, 3_000_000, 9_000_024, 0], 0, vec![]),
            // 250 reading OOB User[0][0][73] (`0x1200`) into V[2] (`2_000_002`)
            cmd(250, vec![0, 0, 73, 0x1200, 2_000_002], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("wave9_diag".into()),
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
    assert_eq!(world.globals.number(1), 0);
    assert_eq!(world.globals.number(2), 0);
    let codes: Vec<&str> = report.diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(codes, vec!["SAVE_221_EMPTY_TARGET", "DB_250_OOB_READ"]);
    assert!(
        report
            .diagnostics
            .iter()
            .all(|d| d.severity == DiagnosticSeverity::Warning)
    );
}

#[test]
fn wave10_askgear_123_gamepad_key_filter_sys55_57_circle_syss40_49_and_sys1_4_defaults() {
    // 1. `Askgear Reboost Demo` CE#92: `op=123` `0x1200` Gamepad `key_filter = 301..=315`
    //    must return `key_filter` itself (not `1`) when pressed, and `0` when unpressed!
    let mut pad_in = InputState::default();
    pad_in.set_pad_button(301, true);
    pad_in.set_pad_button(312, true);
    let prev = InputState::default();
    assert_eq!(
        sample_input_123(
            0x1200,
            301,
            &pad_in,
            &prev,
            InputPolicy::default(),
            false,
            0
        ),
        301
    );
    assert_eq!(
        sample_input_123(
            0x1200,
            312,
            &pad_in,
            &prev,
            InputPolicy::default(),
            false,
            0
        ),
        312
    );
    assert_eq!(
        sample_input_123(
            0x1200,
            302,
            &pad_in,
            &prev,
            InputPolicy::default(),
            false,
            0
        ),
        0
    );

    // 2. `Sys[55..=57]` PlayStation preset (`Confirm=302, Cancel=301`): remaps `0x000` Basic
    //    logical buttons even when host pre-populated default `301=Confirm / 302=Cancel`!
    let mut world = WorldState::new();
    world.systems.set_number(55, 302);
    world.systems.set_number(56, 301);
    world.systems.set_number(57, 303);
    let mut ps_confirm = InputState::default();
    ps_confirm.set_pad_button(302, true);
    ps_confirm.logical.buttons = 0x02; // host default mapped 302 -> Cancel
    let remapped = apply_system_button_bindings(&ps_confirm, &world, InputPolicy::default());
    assert_eq!(remapped.logical.buttons, 0x01); // now Confirm (10)!
    assert_eq!(
        sample_input_123(0x000, 0, &remapped, &prev, InputPolicy::default(), false, 0),
        10
    );
    let mut ps_cancel = InputState::default();
    ps_cancel.set_pad_button(301, true);
    ps_cancel.logical.buttons = 0x01; // host default mapped 301 -> Confirm
    let remapped_cancel = apply_system_button_bindings(&ps_cancel, &world, InputPolicy::default());
    assert_eq!(remapped_cancel.logical.buttons, 0x02); // now Cancel (11)!
    assert_eq!(
        sample_input_123(
            0x000,
            0,
            &remapped_cancel,
            &prev,
            InputPolicy::default(),
            false,
            0
        ),
        11
    );

    // 3. `Circle.zip` CE#4: `op=102` clears `SysS[40..=49]` and populates `SysS[40 + i]`.
    let mut choice_world = WorldState::new();
    choice_world
        .systems
        .set_string(42, "StaleOption".into())
        .unwrap();
    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Named("circle_choice".into()),
        "circle_choice",
        vec![
            cmd(102, vec![18], 0, vec!["English", "Japanese"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("circle_choice".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm.tick(
        &lib,
        &mut choice_world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(choice_world.systems.string(40), "English");
    assert_eq!(choice_world.systems.string(41), "Japanese");
    assert_eq!(choice_world.systems.string(42), "");
    assert_eq!(choice_world.systems.string(49), "");

    // 4. `A Long Stroll.zip`: `Sys[1..=4]` `-1` reset resolves native viewport/tile defaults.
    let mut stroll_world = WorldState::new();
    stroll_world.systems.set_number(116, 320);
    stroll_world.systems.set_number(117, 240);
    stroll_world.systems.set_number(118, 16);
    for idx in 1..=4 {
        stroll_world.write_system_number(idx, -1).unwrap();
    }
    assert_eq!(stroll_world.systems.number(1), 8);
    assert_eq!(stroll_world.systems.number(2), 152);
    assert_eq!(stroll_world.systems.number(3), 160);
    assert_eq!(stroll_world.systems.number(4), 85);

    let mut std_world = WorldState::new();
    std_world.systems.set_number(116, 640);
    std_world.systems.set_number(117, 480);
    std_world.systems.set_number(118, 32);
    for idx in 1..=4 {
        std_world.write_system_number(idx, -1).unwrap();
    }
    assert_eq!(std_world.systems.number(1), 16);
    assert_eq!(std_world.systems.number(2), 304);
    assert_eq!(std_world.systems.number(3), 320);
    assert_eq!(std_world.systems.number(4), 170);
}

#[test]
fn wave10_cooperative_fibers_do_not_preempt_shared_ce_cself_mid_loop() {
    // Reproduces `Fire Embrace II` (`#591`): `Main` and `ParallelCommon` both invoke CE#79
    // on the same tick. CE#79 runs a 25-iteration loop (>64 instructions total!) mutating
    // its shared `cself[21]`. Cooperative execution runs Main's call to completion before
    // ParallelCommon enters CE#79, so `cself[21]` never races or overflows past 25.
    let mut lib = ProgramLibrary::new();
    // CE#79: cself[21]=0; cself[22]=0; loop 25 { cself[21]+=1; cself[22]+=cself[21]; };
    // if V[20]==0 { V[20]=cself[21]; V[21]=cself[22]; } else { V[22]=cself[21]; V[23]=cself[22]; }
    lib.register_program(
        ProgramId::Common(79),
        "ce79",
        vec![
            cmd(121, vec![1_600_021, 0, 0, 0], 0, vec![]),
            cmd(121, vec![1_600_022, 0, 0, 0], 0, vec![]),
            cmd(179, vec![25], 0, vec![]),
            cmd(121, vec![1_600_021, 1, 0, 0x100], 1, vec![]), // cself[21] += 1
            cmd(121, vec![1_600_022, 1_600_021, 0, 0x100], 1, vec![]), // cself[22] += cself[21]
            cmd(498, vec![], 0, vec![]),
            cmd(111, vec![0x11, 2_000_020, 0, 2], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_020, 1_600_021, 0, 0], 1, vec![]),
            cmd(121, vec![2_000_021, 1_600_022, 0, 0], 1, vec![]),
            cmd(420, vec![0], 0, vec![]),
            cmd(121, vec![2_000_022, 1_600_021, 0, 0], 1, vec![]),
            cmd(121, vec![2_000_023, 1_600_022, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    lib.register_program(
        ProgramId::Named("main_caller".into()),
        "main_caller",
        vec![cmd(210, vec![500_079, 0], 0, vec![])],
    );
    lib.register_program(
        ProgramId::Common(48),
        "ce48",
        vec![cmd(210, vec![500_079, 0], 0, vec![])],
    );

    let mut world = WorldState::new();
    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("main_caller".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm.spawn(
        FiberKind::ParallelCommon { common_id: 48 },
        ProgramId::Common(48),
        VarContext {
            common_event: Some(48),
            ..Default::default()
        },
        &lib,
    )
    .unwrap();

    let rep = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(!rep.budget_exhausted);
    assert!(rep.instructions_executed > 150);
    // Both calls saw clean 1..=25 (sum = 325) with zero interleaving corruption!
    assert_eq!(world.globals.number(20), 25);
    assert_eq!(world.globals.number(21), 325);
    assert_eq!(world.globals.number(22), 25);
    assert_eq!(world.globals.number(23), 325);
}
