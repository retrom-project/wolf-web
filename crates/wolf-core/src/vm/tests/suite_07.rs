use super::*;

#[test]
fn wolf35_op104_force_stop_choice_compat_dst_zero_and_124_0x3000_selectors() {
    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    let mut lib = ProgramLibrary::default();
    // Main fiber opens a 2-option choice; parallel CE calls `op=104` (ForceStopChoice) on tick 2.
    let main_prog = ProgramId::Named("choice_main".into());
    lib.register_program(
        main_prog.clone(),
        "choice_main",
        vec![
            cmd(102, vec![0x02], 0, vec!["Yes", "No"]),
            cmd(401, vec![0], 0, vec![]),
            cmd(121, vec![2_000_000, 11, 0, 0], 1, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_000, 22, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            // #32 compat invalid dst=0 degrades cleanly without aborting fiber
            cmd(121, vec![0, 99, 0, 0], 0, vec![]),
            // #42 `124:0x3000` selectors 22/23/24/29/31
            cmd(124, vec![2_000_001, 0x3000, 24], 0, vec![]),
            cmd(124, vec![2_000_002, 0x3000, 29], 0, vec![]),
            cmd(124, vec![2_000_003, 0x3000, 22], 0, vec![]),
            cmd(124, vec![2_000_004, 0x3000, 31], 0, vec![]),
        ],
    );
    let killer_prog = ProgramId::Named("choice_killer".into());
    lib.register_program(
        killer_prog.clone(),
        "choice_killer",
        vec![cmd(180, vec![1], 0, vec![]), cmd(104, vec![], 0, vec![])],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, main_prog, VarContext::default(), &lib)
        .unwrap();
    vm.spawn(
        FiberKind::ParallelCommon { common_id: 1 },
        killer_prog,
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let mut subs = VmSubsystems::default();
    let input = InputState {
        pointer: crate::host::PointerState {
            position: [100.0, 100.0],
            inside_viewport: true,
            ..Default::default()
        },
        ..InputState::default()
    };
    // Tick 1: choice opens; killer waits 1 tick.
    vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
    assert!(vm.active_choice().is_some());
    // Tick 2..3: killer runs `op=104`, clearing active choice; main continues and queries 124.
    vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
    vm.tick(&lib, &mut world, &input, &mut subs).unwrap();
    assert!(vm.active_choice().is_none());
    // IDA `kalwud_exe/Game.exe` `0x9FDBB9`: `124 0x3000 sel=24` returns Game Language ID (`1`=JP default).
    assert_eq!(world.globals.number(1), 1, "sel=24 game language ID (JP=1)");
    assert_eq!(world.globals.number(2), 1, "sel=29 mouse inside viewport");
    assert!(world.globals.number(3) > 0, "sel=22 free RAM MB");
    assert_eq!(world.globals.number(4), 100, "sel=31 default map zoom pct");
}

#[test]
fn issue37_op122_mode3_interactive_text_input_via_dialog_stream_and_dik_scancodes() {
    let mut lib = ProgramLibrary::default();
    let prog = ProgramId::Named("text_entry".into());
    lib.register_program(
        prog.clone(),
        "text_entry",
        vec![
            // Prompt 1: dialog confirm (`flags = 0x1003` -> mode=3, cancelable=true, max=16)
            cmd(122, vec![3_000_000, 0x1003, 16], 0, vec![]),
            // Prompt 2: DIK scancode typing + Enter (`flags = 0x0003` -> non-cancelable, max=12)
            cmd(122, vec![3_000_001, 0x0003, 12], 0, vec![]),
            // Prompt 3: prefill + cancel (`flags = 0x3003` -> prefill=true, cancelable=true)
            cmd(122, vec![3_000_002, 0x3003, 16], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    world.globals.set_string(2, "KeepMe".into()).unwrap();
    let mut vm = Vm::default();
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut subs = VmSubsystems::default();

    // Tick 1: enters Prompt 1, sets Sys[39] = 1, exposes active_text_input.
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.systems.number(39), 1);
    assert!(vm.active_text_input().is_some());

    // Deliver IME/Japanese dialog submission -> completes Prompt 1 and enters Prompt 2!
    vm.submit_text_input(Some("アヤ".into()));
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.string(0), "アヤ");
    assert_eq!(world.systems.number(39), 1);

    // Prompt 2: type "hi" via raw DIK scancodes (`DIK_H=35`, `DIK_I=23`) + `DIK_RETURN=28`!
    let mut k_h = InputState::default();
    k_h.set_key(35, true);
    vm.tick(&lib, &mut world, &k_h, &mut subs).unwrap();
    assert_eq!(world.globals.string(1), "h");

    let mut k_i = InputState::default();
    k_i.set_key(23, true);
    vm.tick(&lib, &mut world, &k_i, &mut subs).unwrap();
    assert_eq!(world.globals.string(1), "hi");

    let mut k_enter = InputState::default();
    k_enter.set_key(28, true);
    vm.tick(&lib, &mut world, &k_enter, &mut subs).unwrap();
    assert_eq!(world.globals.string(1), "hi");

    // Prompt 3: prefilled "KeepMe", cancel via dialog `None` restores "KeepMe" & sets Sys[39] = -1.
    assert_eq!(
        vm.active_text_input().map(|a| a.current),
        Some("KeepMe".to_owned())
    );
    vm.submit_text_input(None);
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();
    assert_eq!(world.globals.string(2), "KeepMe");
    assert_eq!(world.systems.number(39), -1);
    assert!(vm.active_text_input().is_none());
}

#[test]
fn owh_duplicate_ce_name_last_wins_sys104_camera_and_indirect_actor_graphic() {
    // 1. Duplicate Common Event names resolve to the LAST (highest-ID) event,
    //    matching native `Game.exe` `sub_44E5F0`/`sub_4B2220`.
    let make_ce = |id: u32, name: &str, commands: Vec<RawCommand>| wolf_data::CommonEvent {
        span: Span::new(0, 0),
        id,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: 32,
            encoded_lhs: 2_000_000,
            raw_rhs: 0,
            remaining: [0, 0],
        },
        name: ws(name),
        commands,
        metadata: wolf_data::CommonMetadata {
            unknown11: ws(""),
            description: ws(""),
            arg_names: Vec::new(),
            arg_special_types: Vec::new(),
            arg_choice_strings: Vec::new(),
            arg_choice_values: Vec::new(),
            unknown7: Vec::new(),
            local_names: Vec::new(),
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x91,
            tail: None,
        },
    };
    let mut lib = ProgramLibrary::new();
    lib.register_common_event(&make_ce(
        5,
        "主人公アクション",
        vec![cmd(121, vec![2_000_000, 5, 0, 0], 0, vec![])],
    ));
    lib.register_common_event(&make_ce(
        304,
        "主人公アクション",
        vec![cmd(121, vec![2_000_000, 304, 0, 0], 0, vec![])],
    ));
    assert_eq!(lib.common_id_by_name("主人公アクション"), Some(304));

    // 2. Program executes `op=300` by name, `op=281` lock + `Sys[104/105]` writes + immediate
    //    `op=124` screen-coord query, and indirect `op=122` (`flags = 0x11`) writing
    //    `9_100_000 + 10*EvID + 9` (`ActorGraphic`) onto map event 2 and player (`9_180_009`)!
    let main_prog = ProgramId::Common(99);
    lib.register_program(
        main_prog.clone(),
        "owh_main",
        vec![
            // Call duplicated CE by name -> must invoke CE#304 (V[0] = 304)
            cmd(300, vec![0, 0], 0, vec!["主人公アクション"]),
            // Lock camera (`281 mode=2`) then set Sys[104]=320, Sys[105]=160
            cmd(281, vec![2, 0, 0], 0, vec![]),
            cmd(121, vec![9_000_104, 320, 0, 0], 0, vec![]),
            cmd(121, vec![9_000_105, 160, 0, 0], 0, vec![]),
            // Same-tick `124 0x1000` player scrX (sel=6) & scrY (sel=7) must reflect new camera!
            cmd(124, vec![2_000_001, 0x1000, -2, 6], 0, vec![]),
            cmd(124, vec![2_000_002, 0x1000, -2, 7], 0, vec![]),
            // Indirect `op=122` (`flags = 17 = 0x11`) targeting `9_100_029` (ev=2 graphic)
            cmd(121, vec![1_600_010, 9_100_029, 0, 4], 0, vec![]),
            cmd(122, vec![1_600_009, 0], 0, vec!["CharaChip/Victor.png"]),
            cmd(122, vec![1_600_010, 17, 1_600_009], 0, vec![]),
            // Direct `op=122` targeting player graphic (`9_180_009`)
            cmd(122, vec![9_180_009, 0], 0, vec!["CharaChip/Heroine.png"]),
        ],
    );

    let mut world = WorldState::new();
    let page = wolf_data::Page {
        span: Span::new(0, 0),
        graphic: wolf_data::PageGraphic {
            name: ws(""),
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
            animation_speed: 3,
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
    let map = wolf_data::Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: ws("OWH"),
        tileset: 0,
        width: 50,
        height: 30,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 50 * 30]),
        tiles_span: Span::new(0, 0),
        events: vec![wolf_data::MapEvent {
            span: Span::new(0, 0),
            id: 2,
            name: ws("Victor"),
            x: 12,
            y: 8,
            pages: vec![page],
        }],
    };
    let ts = wolf_data::TileSet {
        span: Span::new(0, 0),
        name: ws("ts"),
        images: (0..16).map(|_| ws("MapChip/base.png")).collect(),
        tags: vec![0; 64],
        flags_marker: 0,
        flags: vec![0; 64],
    };
    let mut scene = MapScene::load(0, &map, ts, None, [15, 10], &world).unwrap();
    scene.update_camera([640, 480]);
    let mut pics = PictureManager::new(640, 480).unwrap();

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        main_prog,
        VarContext {
            map_id: Some(0),
            event_id: None,
            common_event: Some(99),
        },
        &lib,
    )
    .unwrap();
    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    assert_eq!(
        world.globals.number(0),
        304,
        "duplicate CE name must call CE#304"
    );
    assert_eq!(scene.camera.position, [320, 160]);
    assert_eq!(pics.camera_offset(), [320, 160]);
    // Player at tile (15, 10) -> px (480, 320); with camera (320, 160):
    // scrX = 480 - 320 + 16 = 176, scrY = 320 - 160 + 32 = 192!
    assert_eq!(world.globals.number(1), 176);
    assert_eq!(world.globals.number(2), 192);
    assert_eq!(scene.events[&2].actor.graphic, "CharaChip/Victor.png");
    assert_eq!(scene.player.graphic, "CharaChip/Heroine.png");
}

#[test]
fn phase2_op141_noop_and_16m_unmapped_compat_vs_strict() {
    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    // Pre-populate `15_000_005` (`CE#0 cself[5]`) to prove `16_000_005` NEVER aliases to `15_xxx_xxx`!
    world
        .write_number(
            VarAddress::Common {
                common_id: 0,
                slot: 5,
            },
            777,
            VarContext::default(),
        )
        .unwrap();

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("phase2_16m".into());
    lib.register_program(
        prog.clone(),
        "phase2_16m",
        vec![
            // op=141 ObsoleteVoice1x -> clean no-op
            cmd(141, vec![1, 2, 3], 0, vec![]),
            // Compat write to unmapped 16_000_005 -> silent no-op + aggregated diagnostic
            cmd(121, vec![16_000_005, 999, 0, 0x04 | 0x08], 0, vec![]),
            // Compat write to another slot in 16M bank -> aggregates into same bank diagnostic
            cmd(121, vec![16_000_099, 123, 0, 0x04 | 0x08], 0, vec![]),
            // Compat read from 16_000_005 into V[1] -> returns 0 (NOT 777!)
            cmd(121, vec![2_000_001, 16_000_005, 0, 0x08], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
        .unwrap();
    let rep = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();

    // `15_000_005` is completely untouched (`777`); read from `16_000_005` yielded `0`.
    assert_eq!(
        world
            .read_number(
                VarAddress::Common {
                    common_id: 0,
                    slot: 5,
                },
                VarContext::default()
            )
            .unwrap(),
        777
    );
    assert_eq!(world.globals.number(1), 0);
    let unmapped_diags: Vec<&Diagnostic> = rep
        .diagnostics
        .iter()
        .filter(|d| d.code == "UNMAPPED_NUMERIC_ADDRESS")
        .collect();
    assert_eq!(
        unmapped_diags.len(),
        2,
        "expected 1 write + 1 read bank diag"
    );
    assert!(
        unmapped_diags
            .iter()
            .any(|d| d.message.contains("16M (write)") && d.count == 2)
    );
    assert!(
        unmapped_diags
            .iter()
            .any(|d| d.message.contains("16M (read)") && d.count == 1)
    );

    // Strict mode: op=141 succeeds, while 16_000_005 fails with InvalidAddress.
    let mut strict_world = WorldState::new();
    let mut strict_lib = ProgramLibrary::new();
    let p_ok = ProgramId::Named("op141_strict".into());
    strict_lib.register_program(
        p_ok.clone(),
        "op141_strict",
        vec![cmd(141, vec![], 0, vec![])],
    );
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    strict_vm
        .spawn(FiberKind::Main, p_ok, VarContext::default(), &strict_lib)
        .unwrap();
    strict_vm
        .tick(
            &strict_lib,
            &mut strict_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();

    strict_vm
        .spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    assert!(matches!(
        strict_vm.tick(
            &lib,
            &mut strict_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        ),
        Err(VmError::Arithmetic(ArithmeticError::InvalidAddress(
            16_000_005
        )))
    ));
}

#[test]
fn phase2_op124_shared_dispatch_0x2000_0x3000_0x4000() {
    struct PixelAudioHost;
    impl AssetHost for PixelAudioHost {
        fn exists(&self, _path: &str) -> bool {
            true
        }
        fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
            Err(HostError::NotFound(path.to_owned()))
        }
        fn image_dimensions(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
            Ok([64, 64])
        }
        fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
            if path.contains("bgm") {
                Ok(Some(91_234))
            } else if path.contains("bgs") {
                Ok(Some(12_345))
            } else {
                Ok(None)
            }
        }
        fn screen_pixel_rgb(&self, x: i32, y: i32) -> Option<[u8; 3]> {
            if x == 10 && y == 20 {
                Some([11, 22, 33])
            } else {
                None
            }
        }
    }

    let mut world = WorldState::new();
    world.game_language_id = 4; // zh-CN
    world.globals.set_number(5, 50); // target for indirect V[5] via raw 5 -> 2_000_005
    world.globals.set_number(6, 500);
    world.globals.set_number(7, 500);
    world.globals.set_number(8, 999);
    world.globals.set_number(9, 777); // untouched by invalid category / op=9
    world.globals.set_number(40, 5); // indirect pointer = 5 (< 1_000_000 -> +2_000_000)

    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut assets = PixelAudioHost;
    let mut audio = AudioController::new();
    audio
        .apply_spec(
            crate::audio::AudioSpec {
                bus: crate::host::AudioBus::Bgm,
                path: Some("BGM/bgm_main.ogg".into()),
                row: 1,
                volume: 100,
                pitch: 100,
                duration: 0,
                seek_ms: 0,
                loop_start_ms: 0,
                group: 0,
                pan: 0,
                action: 0,
            },
            false,
        )
        .unwrap();
    audio
        .apply_spec(
            crate::audio::AudioSpec {
                bus: crate::host::AudioBus::Bgs,
                path: Some("BGS/bgs_wind.ogg".into()),
                row: 2,
                volume: 100,
                pitch: 100,
                duration: 0,
                seek_ms: 0,
                loop_start_ms: 0,
                group: 3,
                pan: 0,
                action: 0,
            },
            false,
        )
        .unwrap();
    world.systems.set_number(99, 3);

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("phase2_124".into());
    lib.register_program(
        prog.clone(),
        "phase2_124",
        vec![
            // Create pic 10 (Add blend=1 at (0,0) 64x64, priority 0) and pic 20 (Normal blend=0 at (0,0) 64x64)
            // args: [flags, id, delay, divX, divY, pat, opacity, x, y, scale, rot]
            cmd(
                150,
                vec![0x0000_0100, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                0,
                vec!["Picture/a.png"],
            ),
            cmd(
                150,
                vec![0x0000_0000, 20, 0, 1, 1, 1, 255, 0, 0, 100, 0],
                0,
                vec!["Picture/b.png"],
            ),
            // Move pic 10 over 10 frames then 4 frames with `blend_raw=15` (`0x0F01` = keep blend Add=1)
            cmd(
                150,
                vec![0x0F01, 10, 10, 0, 0, 0, 255, 20, 20, 100, 0],
                0,
                vec![],
            ),
            cmd(
                150,
                vec![0x0F01, 10, 4, 0, 0, 0, 255, 30, 30, 100, 0],
                0,
                vec![],
            ),
            // Shared dispatch checks:
            // 1) Invalid category 0x5000 -> silent no-op (V[9] remains 777)
            cmd(124, vec![2_000_009, 0x5000, 23], 0, vec![]),
            // 2) Compound op 9 -> silent no-op (V[9] remains 777)
            cmd(124, vec![2_000_009, 0x3900, 23], 0, vec![]),
            // 3) Indirect dst (`flags & 0x10`): V[40]=5 (<1M) -> V[5] = sel 23 (1024)
            cmd(124, vec![2_000_040, 0x3010, 23], 0, vec![]),
            // 4) Compound op 6 = MAX (V[6]=500 max 1024 -> 1024) & op 7 = MIN (V[7]=500 min 1024 -> 500)
            cmd(124, vec![2_000_006, 0x3600, 23], 0, vec![]),
            cmd(124, vec![2_000_007, 0x3700, 23], 0, vec![]),
            // 5) Compound op 8 = ABS on missing pic hit (-1) -> |-1| = 1
            cmd(124, vec![2_000_008, 0x4800, 999, 8], 0, vec![]),
            // 6) `flags & 0x01` clamp `±999_999` on Set: 0x2000 sel 157 miss (-2_000_000_000) -> -999_999!
            cmd(
                124,
                vec![2_000_010, (157 << 16) | 0x2001, 300, 200],
                0,
                vec![],
            ),
            // 0x2000 sel 156/157 hit & miss, sel 158..=160 RGB + OOB=255
            cmd(
                124,
                vec![2_000_011, (157 << 16) | 0x2000, 10, 10],
                0,
                vec![],
            ),
            cmd(
                124,
                vec![2_000_012, (157 << 16) | 0x2000, 300, 200],
                0,
                vec![],
            ),
            cmd(
                124,
                vec![2_000_013, (158 << 16) | 0x2000, 10, 20],
                0,
                vec![],
            ),
            cmd(
                124,
                vec![2_000_014, (159 << 16) | 0x2000, 10, 20],
                0,
                vec![],
            ),
            cmd(
                124,
                vec![2_000_015, (160 << 16) | 0x2000, 10, 20],
                0,
                vec![],
            ),
            cmd(124, vec![2_000_016, (158 << 16) | 0x2000, -1, 0], 0, vec![]),
            // 0x3000 sel 5, 6, 23, 24, 27, 28, 34, 35, unknown 99
            cmd(124, vec![2_000_020, 0x3000, 5], 0, vec![]),
            cmd(124, vec![2_000_021, 0x3000, 6], 0, vec![]),
            cmd(124, vec![2_000_022, 0x3000, 23], 0, vec![]),
            cmd(124, vec![2_000_023, 0x3000, 24], 0, vec![]),
            cmd(124, vec![2_000_024, 0x3000, 27], 0, vec![]),
            cmd(124, vec![2_000_025, 0x3000, 28], 0, vec![]),
            cmd(124, vec![2_000_026, 0x3000, 34], 0, vec![]),
            cmd(124, vec![2_000_027, 0x3000, 35], 0, vec![]),
            cmd(124, vec![2_000_028, 0x3000, 99], 0, vec![]),
            // 0x4000 sel 8 (missing=-1, active hit=1), sel 30 (blend), sel 32/33, sel 36/37
            cmd(124, vec![2_000_030, 0x4000, 999, 8], 0, vec![]),
            cmd(124, vec![2_000_031, 0x4000, 10, 8], 0, vec![]),
            cmd(124, vec![2_000_032, 0x4000, 10, 30], 0, vec![]),
            cmd(124, vec![2_000_033, 0x4000, 999, 30], 0, vec![]),
            cmd(124, vec![2_000_034, 0x4000, 20, 36], 0, vec![]),
            cmd(124, vec![2_000_035, 0x4000, 10, 37], 0, vec![]),
            // Wait 3 ticks while pic 10 ticks down (not ticked by vm alone, so check 32/33 directly below)
            cmd(124, vec![2_000_036, 0x4000, 10, 32], 0, vec![]),
            cmd(124, vec![2_000_037, 0x4000, 10, 33], 0, vec![]),
        ],
    );

    let mut vm = Vm::default();
    vm.set_last_triggered_event_id(17);
    vm.set_prev_frame_timings_us(3450, 1290);
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let mut inp = InputState {
        pad_connected: true,
        ..InputState::default()
    };
    inp.pointer.position = [10.0, 10.0];
    let mut subs = VmSubsystems {
        pictures: Some(&mut pics),
        audio: Some(&mut audio),
        assets: Some(&mut assets),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &inp, &mut subs).unwrap();

    assert_eq!(
        world.globals.number(9),
        777,
        "invalid cat / op=9 must not write"
    );
    assert_eq!(
        world.globals.number(5),
        1024,
        "0x10 indirect <1M adds +2_000_000"
    );
    assert_eq!(world.globals.number(6), 1024, "op=6 must be MAX");
    assert_eq!(world.globals.number(7), 500, "op=7 must be MIN");
    assert_eq!(world.globals.number(8), 1, "op=8 must be ABS(|-1|)");
    assert_eq!(world.globals.number(10), -999_999, "0x01 must clamp Set");
    assert_eq!(
        world.globals.number(11),
        20,
        "0x2000 sel 157 highest pic ID"
    );
    assert_eq!(
        world.globals.number(12),
        -2_000_000_000,
        "0x2000 sel 157 miss"
    );
    assert_eq!(
        [
            world.globals.number(13),
            world.globals.number(14),
            world.globals.number(15)
        ],
        [11, 22, 33]
    );
    assert_eq!(world.globals.number(16), 255, "0x2000 sel 158 OOB -> 255");
    assert_eq!(
        world.globals.number(20),
        91_234,
        "0x3000 sel 5 BGM duration ms"
    );
    assert_eq!(
        world.globals.number(21),
        12_345,
        "0x3000 sel 6 BGS[Sys99] duration ms"
    );
    assert_eq!(
        world.globals.number(22),
        1024,
        "0x3000 sel 23 free memory MB"
    );
    assert_eq!(world.globals.number(23), 4, "0x3000 sel 24 language ID");
    assert_eq!(
        world.globals.number(24),
        1,
        "0x3000 sel 27 XInput connected"
    );
    assert_eq!(
        world.globals.number(25),
        17,
        "0x3000 sel 28 triggered event ID"
    );
    assert_eq!(world.globals.number(26), 34, "0x3000 sel 34 logic 0.1ms");
    assert_eq!(world.globals.number(27), 12, "0x3000 sel 35 draw 0.1ms");
    assert_eq!(world.globals.number(28), 0, "0x3000 unknown -> 0");
    assert_eq!(
        world.globals.number(30),
        -1,
        "0x4000 sel 8 missing pic -> -1"
    );
    assert_eq!(world.globals.number(31), 1, "0x4000 sel 8 active hit -> 1");
    assert_eq!(world.globals.number(32), 1, "0x4000 sel 30 Add blend == 1");
    assert_eq!(world.globals.number(33), -1, "0x4000 sel 30 missing -> -1");
    assert_eq!(
        world.globals.number(34),
        10,
        "0x4000 sel 36 prev pic of 20 -> 10"
    );
    assert_eq!(
        world.globals.number(35),
        20,
        "0x4000 sel 37 next pic of 10 -> 20"
    );
    assert_eq!(
        world.globals.number(36),
        4,
        "0x4000 sel 32 total move duration"
    );
    assert_eq!(
        world.globals.number(37),
        4,
        "0x4000 sel 33 remaining frames"
    );

    // Tick pictures 2 frames and verify sel 32 (duration=4) vs sel 33 (remaining=2) diverge,
    // and verify `pad_connected == false` returns `-1` for `0x3000 sel 27`!
    pics.tick(2).unwrap();
    let prog2 = ProgramId::Named("phase2_124_after".into());
    lib.register_program(
        prog2.clone(),
        "phase2_124_after",
        vec![
            cmd(124, vec![2_000_036, 0x4000, 10, 32], 0, vec![]),
            cmd(124, vec![2_000_037, 0x4000, 10, 33], 0, vec![]),
            cmd(124, vec![2_000_024, 0x3000, 27], 0, vec![]),
        ],
    );
    vm.spawn(FiberKind::Main, prog2, VarContext::default(), &lib)
        .unwrap();
    let mut subs2 = VmSubsystems {
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs2)
        .unwrap();
    assert_eq!(world.globals.number(36), 4, "sel 32 stays total duration 4");
    assert_eq!(world.globals.number(37), 2, "sel 33 decrements to 2");
    assert_eq!(world.globals.number(24), -1, "sel 27 disconnected -> -1");
}

#[test]
fn phase2_op290_raw_slots_mask_self_op150_xy_image_and_op270_overlays() {
    let mut world = WorldState::new();
    // Set XY arrays (`grid[x][y]`) for 2x1 dynamic `<XY_IMAGE/XSIZE=2/YSIZE=1/R=1/G=2>`
    world.xy_arrays_num.insert(
        1,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 255)])),
            (1, BTreeMap::from([(0, 64)])),
        ]),
    );
    world.xy_arrays_num.insert(
        2,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 128)])),
            (1, BTreeMap::from([(0, 32)])),
        ]),
    );
    // Set V[0]=999 to verify RAW literal slots are NOT variable-resolved!
    world.globals.set_number(0, 999);

    let ws = |s: &str| wolf_data::WolfString {
        text: s.into(),
        raw: s.as_bytes().to_vec(),
        encoding: wolf_data::TextEncoding::Utf8,
        span: wolf_data::Span::new(0, 0),
    };
    let page = wolf_data::Page {
        span: wolf_data::Span::new(0, 0),
        graphic: wolf_data::PageGraphic {
            name: ws("CharaChip/npc.png"),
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
            animation_speed: 3,
            move_speed: 3,
            move_frequency: 3,
            move_type: 0,
        },
        flags: 0,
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
    let map = wolf_data::Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("M"),
        tileset: 0,
        width: 5,
        height: 5,
        unknown: None,
        layers: 1,
        tiles_span: wolf_data::Span::new(0, 0),
        tiles: Some(vec![0; 25]),
        events: vec![wolf_data::MapEvent {
            span: wolf_data::Span::new(0, 0),
            id: 7,
            name: ws("SelfEv"),
            x: 2,
            y: 2,
            pages: vec![page],
        }],
    };
    let ts = wolf_data::TileSet {
        span: wolf_data::Span::new(0, 0),
        name: ws("TS"),
        images: vec![ws(""); 16],
        tags: vec![0; 64],
        flags_marker: 0xFF,
        flags: vec![0; 64],
    };
    let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();
    // Attach overlays on Player (-2, slot 1) and Follower 1 (-3, slot 2)
    scene
        .actor_mut(-2)
        .unwrap()
        .overlay_graphics
        .insert(5, "CharaChip/cape.png".into());
    scene
        .party_characters
        .insert(1, ("CharaChip/p1.png".into(), String::new()));
    scene
        .party_characters
        .insert(2, ("CharaChip/p2.png".into(), String::new()));

    let mut pics = PictureManager::new(320, 240).unwrap();
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::MapPage {
        map_id: 0,
        event_id: 7,
        page_index: 0,
    };
    lib.register_program(
        prog.clone(),
        "phase2_290_150_270",
        vec![
            // 1. op=150 `<XY_IMAGE/...>` creates picture 5 from XY arrays
            cmd(
                150,
                vec![0x0000, 5, 0, 1, 1, 1, 255, 10, 10, 100, 0],
                0,
                vec!["<XY_IMAGE/XSIZE=2/YSIZE=1/R=1/G=2>"],
            ),
            // 2. op=290[mask] `0x73` with upper garbage bits (`0xF073`) and `-1` self-event -> masks event 7!
            cmd(290, vec![0xF073, 0, -1, -1, 0, 0, 0], 0, vec![]),
            // 3. op=290[mask] `0x93` -> enables map tile masking synced onto `scene.map_masked()`
            cmd(290, vec![0x0093, 0, 0, 0, 0, 0, 0], 0, vec![]),
            // 4. op=270 mode 4 sub 0x50 (0x54 hide all) must NOT clear overlays
            cmd(270, vec![0x54], 0, vec![]),
            // 5. op=270 mode 2 set slot 1 -> clears Player (-2) overlays!
            cmd(270, vec![2, 1], 0, vec!["CharaChip/new_hero.png"]),
        ],
    );

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        prog,
        VarContext {
            map_id: Some(0),
            event_id: Some(7),
            common_event: None,
        },
        &lib,
    )
    .unwrap();
    let mut subs = VmSubsystems {
        scene: Some(&mut scene),
        pictures: Some(&mut pics),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    assert_eq!(pics.picture_dimensions(5), Some([2, 1]));
    let rendered = pics.emit_render_scene(vec![]).unwrap();
    assert_eq!(rendered.dynamic_images.len(), 1);
    let dyn_img = rendered.dynamic_images.values().next().unwrap();
    assert_eq!(dyn_img.rgba, vec![255, 128, 0, 255, 64, 32, 0, 255]);
    assert!(
        scene.events[&7].actor.masked,
        "0xF073 with -1 must mask self event 7"
    );
    assert!(
        scene.map_masked(),
        "0x93 must sync map_masked onto MapScene"
    );
    assert!(
        scene.actor(-2).unwrap().overlay_graphics.is_empty(),
        "op=270 mode 2 on slot 1 must clear Player overlays"
    );
}

#[test]
fn phase2_input_sys38_key_wait_sys134_135_pad_gating_and_cfg40_numpad_diagonal() {
    let mut world = WorldState::new();
    let policy = InputPolicy::default();
    let prev = InputState::default();

    // 1. `Sys[38]` keyboard-wait (`0x180`, key_filter=0) mouse/pad gating.
    let mut mouse_click = InputState::default();
    mouse_click.pointer.buttons = 0x01; // left click
    let mut pad_press = InputState::default();
    pad_press.set_pad_button(301, true);
    assert_eq!(
        sample_input_123(0x180, 0, &mouse_click, &prev, policy, true, 0),
        0
    );
    assert_eq!(
        sample_input_123(0x180, 0, &mouse_click, &prev, policy, true, 1),
        20
    );
    assert_eq!(
        sample_input_123(0x180, 0, &pad_press, &prev, policy, true, 1),
        0
    );
    assert_eq!(
        sample_input_123(0x180, 0, &pad_press, &prev, policy, true, 2),
        301
    );
    assert_eq!(
        sample_input_123(0x180, 0, &mouse_click, &prev, policy, true, 3),
        20
    );
    assert_eq!(
        sample_input_123(0x180, 0, &pad_press, &prev, policy, true, 3),
        301
    );

    // 2. `Sys[134]` (POV) and `Sys[135]` (L-stick) independent direction gating.
    let mut pad_dir = InputState::default();
    pad_dir.set_pad_pov_dpad(0x01); // POV Up
    pad_dir.set_pad_lstick_dpad(0x08); // L-stick Right
    pad_dir.logical.directions = [8, 9, 8, 0, 0, 6, 8, 6];
    // Both enabled (default 1/1) -> Up+Right (dir8 = 9)
    let both_on = apply_system_button_bindings(&pad_dir, &world, policy);
    assert_eq!(both_on.logical.directions[1], 9);
    // Disable POV (`Sys[134] = 0`) -> only L-stick Right remains (dir8 = 6)
    world.write_system_number(134, 0).unwrap();
    let lstick_only = apply_system_button_bindings(&pad_dir, &world, policy);
    assert_eq!(lstick_only.logical.directions[1], 6);
    // Disable L-stick too (`Sys[135] = 0`) -> zeroed!
    world.write_system_number(135, 0).unwrap();
    let both_off = apply_system_button_bindings(&pad_dir, &world, policy);
    assert_eq!(both_off.logical.directions[1], 0);

    // 3. `Game.dat cfg[40]` numpad diagonal keys (`Num1=0x4F`, `Num3=0x51`, `Num7=0x47`, `Num9=0x49`).
    for (dik, expected_dir8) in [(0x4Fu8, 1), (0x51, 3), (0x47, 7), (0x49, 9)] {
        let mut key_in = InputState::default();
        key_in.set_key(dik, true);
        world.numpad_diagonal_enabled = false;
        assert_eq!(
            apply_system_button_bindings(&key_in, &world, policy)
                .logical
                .directions[1],
            0
        );
        world.numpad_diagonal_enabled = true;
        assert_eq!(
            apply_system_button_bindings(&key_in, &world, policy)
                .logical
                .directions[1],
            expected_dir8
        );
    }
}
