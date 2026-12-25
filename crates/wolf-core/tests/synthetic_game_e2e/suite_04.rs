use super::*;

#[test]
fn dynamic_make_event_player_touch_without_commands_reports_sel28_to_parallel_ce() {
    use wolf_core::host::LogicalInput;
    use wolf_core::scene::MakeEventParams;
    use wolf_data::{CommonCondition, CommonEvent, CommonMetadata};

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Dismiss Map 0's initial autorun so the player has free control on Map 0.
    eng.world.globals.set_number(1, 1);
    eng.scene
        .as_mut()
        .unwrap()
        .reselect_all_pages(&eng.world, true)
        .unwrap();

    // Place player at tile (2, 2) (half-tile [4, 4]) and dynamically spawn a command-less
    // `<<MAKE_EVENT_X=3/Y=2/TR=2/SHADE=2>>` statue event directly to the player's right (3, 2).
    let dyn_id = {
        let sc = eng.scene.as_mut().unwrap();
        sc.player.position = [4, 4];
        sc.player.render_quarters = [4 * 16 * 2, 4 * 16 * 2];
        let (id, _, _) = sc
            .make_dynamic_event(
                MakeEventParams {
                    x: 3,
                    y: 2,
                    half: false,
                    explicit_id: Some(48),
                    trigger: Some(2), // `/TR=2` -> native PlayerTouch (3)
                    extend: None,
                    copy_from: None, // command-less dynamic event (not in ProgramLibrary!)
                    shade: Some(2),
                    one_by_one: false,
                    graphic: "CharaChip/hero.png".into(),
                },
                &eng.world,
            )
            .unwrap();
        id
    };
    assert_eq!(dyn_id, 48);

    // Parallel Common Event (like Wolfarl CE#217) polls `op=124 0x3000 sel=28` (triggered event ID)
    // and stores it into V[90] whenever >= 0.
    let mk = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let ws = |s: &str| wolf_data::WolfString {
        span: wolf_data::Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: wolf_data::TextEncoding::Utf8,
    };
    let ce_cmds = vec![
        mk(124, vec![2_000_089, 0x3000, 28]), // V[89] = last_triggered_event_id
        mk(111, vec![1, 2_000_089, 0, 1]),    // if V[89] >= 0
        mk(401, vec![1]),
        mk(121, vec![2_000_090, 2_000_089, 0, 0]), // V[90] = V[89]
        mk(499, vec![]),
    ];
    eng.library.register_common_event(&CommonEvent {
        span: wolf_data::Span::new(0, 0),
        id: 60,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: 3, // ParallelAlways (trigger_mode == 3)
            encoded_lhs: 0,
            raw_rhs: 0,
            remaining: [0, 0],
        },
        name: ws("PollPushTouch"),
        commands: ce_cmds,
        metadata: CommonMetadata {
            unknown11: ws(""),
            description: ws(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: None,
        },
    });
    eng.world.globals.set_number(90, -1);

    // Bump right into dynamic event 48 -> parallel CE must observe `sel=28 == 48`!
    let right_input = InputState {
        logical: LogicalInput {
            directions: [6, 6, 0, 0, 0, 6, 0, 6],
            waiting_directions: [0; 8],
            buttons: 0,
            button_repeat: 0,
            repeat_enabled: 0x03,
        },
        ..InputState::default()
    };
    eng.step_tick(&right_input, &mut assets, &mut saves)
        .unwrap();
    assert_eq!(
        eng.world.globals.number(90),
        48,
        "bumping into command-less MAKE_EVENT /TR=2 statue must report its ID via 124 0x3000 sel=28"
    );
}

#[test]
fn e2e_op256_csv_op201_route_op130_op270_overlays_op280_infinite_op1000_sub4_sub9_and_missing_actor_sprite()
 {
    use wolf_core::host::{ExecutionMode, SaveStore};
    use wolf_data::{CommonCondition, CommonEvent, CommonMetadata, MoveData, RouteCommand};

    let mut assets = MemoryAssets::synthetic_game();
    assets
        .dims
        .insert("CharaChip/hero_hat.png".into(), [96, 128]);
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(
        &mut assets,
        &mut saves,
        EngineConfig {
            execution_mode: ExecutionMode::Compat,
            ..EngineConfig::default()
        },
    )
    .unwrap();

    // Dismiss Map 0's initial autorun so our synthetic Common Event drives the test deterministically.
    eng.world.globals.set_number(1, 1);
    eng.scene
        .as_mut()
        .unwrap()
        .reselect_all_pages(&eng.world, true)
        .unwrap();

    // Seed a missing actor sprite on Map 0's NPC (or dynamically created event) to verify
    // `Haderia Quest`-style missing CharaChip degrades to `MISSING_SCENE_IMAGE` without crashing.
    let sc = eng.scene.as_mut().unwrap();
    sc.make_dynamic_event(
        wolf_core::scene::MakeEventParams {
            x: 5,
            y: 5,
            half: false,
            explicit_id: Some(77),
            trigger: Some(0),
            extend: None,
            copy_from: None,
            shade: None,
            one_by_one: false,
            graphic: "MaincharaChip/missing_mojibake_actor.png".into(),
        },
        &eng.world,
    )
    .unwrap();
    // Seed base party graphic + overlay on player slot 1 before running op=270 tests.
    sc.player.graphic = "CharaChip/hero.png".into();
    sc.player
        .overlay_graphics
        .insert(1, "CharaChip/hero_hat.png".into());
    sc.party_characters
        .insert(1, ("CharaChip/hero.png".into(), String::new()));

    // Pre-populate SaveStore with a native-header CSV for `op=256` import + in-place merge.
    saves
        .write_named(
            "Save/e2e_xy.csv",
            b"\xEF\xBB\xBFArray Data,\r\n\"42\"\t-5,\r\n100,200,\r\n",
        )
        .unwrap();

    let mk = |opcode: u32, args: Vec<i32>, strs: Vec<&str>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strs
            .into_iter()
            .map(|s| wolf_data::WolfString {
                span: wolf_data::Span::new(0, 0),
                raw: s.as_bytes().to_vec(),
                text: s.to_owned(),
                encoding: wolf_data::TextEncoding::Utf8,
            })
            .collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };
    let mut route_cmd = mk(201, vec![-2], vec![]);
    route_cmd.terminator = 1;
    route_cmd.movement = Some(Box::new(MoveData {
        unknown: [0; 5],
        flags: 0,
        routes: vec![
            RouteCommand {
                span: wolf_data::Span::new(0, 0),
                opcode: 28,
                args: vec![9_190_004, 15], // Player height_offset = 15
            },
            RouteCommand {
                span: wolf_data::Span::new(0, 0),
                opcode: 55,
                args: vec![9_190_004, 5], // Player height_offset += 5 -> 20
            },
        ],
    }));

    // Common Event #61 runs once (V[95] == 0 -> sets V[95] = 1) and exercises all parity fixes.
    let ce_cmds = vec![
        mk(121, vec![2_000_095, 1, 0, 0], vec![]),
        // 1. op=255 pre-seed cell (0, 3) = 999, op=256 import in-place, op=256 export rectangular BOM CSV
        mk(255, vec![0, 0, 3, 0x10000, 999], vec!["", "bag"]),
        mk(
            256,
            vec![0, 0, 0, 0x10000, 4],
            vec!["Save/e2e_xy.csv", "bag"],
        ),
        mk(
            256,
            vec![0, 0, 0, 0x11000, 4],
            vec!["Save/e2e_xy_out.csv", "bag"],
        ),
        // Reserved "<S>" suffix rejected cleanly with XY_RESERVED_SUFFIX_S across 255/256/257
        mk(255, vec![0, 0, 0, 0x10000, 1], vec!["", "bad<S>"]),
        // 2. op=201 Route 28/55 ActorProp 9_190_004 write on player
        route_cmd,
        // 3. op=130 variable-resolved -2 stays on current map (ignoring args[3]=99)
        mk(121, vec![2_000_096, -2, 0, 0], vec![]),
        mk(130, vec![2_000_096, 3, 4, 99, 0], vec![]),
        // 4. op=270 save (116), insert at slot 1 (shifts slot 1 + hero_hat overlay to slot 2!),
        //    then restore (132) recovering hero_hat on player slot 1!
        mk(270, vec![116], vec![]),
        mk(270, vec![1, 1], vec!["CharaChip/new_lead.png"]),
        mk(270, vec![132], vec![]),
        // 5. op=280 infinite horizontal shake (speed nibble 3 -> speed=8, duration=99_999 -> 100_000)
        mk(280, vec![0x032, 99_999], vec![]),
        // 6. op=122 trailing-slash file read ("Data/") -> "<NoFile>" without ILLEGAL_122_PATH,
        //    and <<GET_DIRECTORY_EXIST>>Data/ -> "1"
        mk(122, vec![3_000_020, 0x500], vec!["Data/"]),
        mk(
            122,
            vec![3_000_021, 0x500],
            vec!["<<GET_DIRECTORY_EXIST>>Data/"],
        ),
        // 7. op=1000 sub=4 PNG screenshot + sub=9 gamepad vibration (clean no-op)
        mk(1000, vec![4], vec!["Save/e2e_pro_png.png"]),
        mk(1000, vec![9, 250, 400], vec![]),
    ];

    eng.library.register_common_event(&CommonEvent {
        span: wolf_data::Span::new(0, 0),
        id: 61,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: 0x21, // Autorun (1) when V[95] == 0 (op=2 in high nibble)
            encoded_lhs: 2_000_095,
            raw_rhs: 0,
            remaining: [0, 0],
        },
        name: wolf_data::WolfString {
            span: wolf_data::Span::new(0, 0),
            raw: b"ParityE2E".to_vec(),
            text: "ParityE2E".to_owned(),
            encoding: wolf_data::TextEncoding::Utf8,
        },
        commands: ce_cmds,
        metadata: CommonMetadata {
            unknown11: wolf_data::WolfString {
                span: wolf_data::Span::new(0, 0),
                raw: Vec::new(),
                text: String::new(),
                encoding: wolf_data::TextEncoding::Utf8,
            },
            description: wolf_data::WolfString {
                span: wolf_data::Span::new(0, 0),
                raw: Vec::new(),
                text: String::new(),
                encoding: wolf_data::TextEncoding::Utf8,
            },
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: None,
        },
    });

    // Tick 1 executes through op=130 (which yields once for same-map commit); Tick 2 finishes tail ops;
    // Tick 3..5 verify infinite op=280 shake does not decrement and MISSING_SCENE_IMAGE is deduplicated.
    let mut all_diags = Vec::new();
    let mut captured_shots = Vec::new();
    for _ in 0..5 {
        let out = eng
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .expect("missing actor graphic and all parity opcodes must step cleanly without error");
        all_diags.extend(out.diagnostics);
        captured_shots.extend(out.pro_screenshot_paths);
    }

    assert_eq!(eng.world.globals.number(95), 1);
    assert_eq!(
        saves.read_named("Save/e2e_xy_out.csv").unwrap().as_deref(),
        Some(b"\xEF\xBB\xBFArray Data,\r\n42,-5,0,999,\r\n100,200,0,0,\r\n".as_slice())
    );
    assert_eq!(eng.scene.as_ref().unwrap().player.height_offset, 20);
    assert_eq!(eng.scene.as_ref().unwrap().map_id, 0);
    assert_eq!(eng.scene.as_ref().unwrap().player.position, [6, 8]);
    assert_eq!(
        eng.scene
            .as_ref()
            .unwrap()
            .player
            .overlay_graphics
            .get(&1)
            .map(String::as_str),
        Some("CharaChip/hero_hat.png")
    );
    assert_eq!(eng.scene.as_ref().unwrap().screen_shake.speed, 8);
    assert_eq!(
        eng.scene.as_ref().unwrap().screen_shake.remaining_ticks,
        100_000
    );
    assert_eq!(eng.world.globals.string(20), "<NoFile>");
    assert_eq!(eng.world.globals.string(21), "1");
    assert_eq!(captured_shots, vec!["Save/e2e_pro_png.png".to_owned()]);
    assert!(
        all_diags.iter().any(|d| d.code == "XY_RESERVED_SUFFIX_S"),
        "expected XY_RESERVED_SUFFIX_S in {all_diags:?}"
    );
    assert_eq!(
        all_diags
            .iter()
            .filter(|d| d.code == "MISSING_SCENE_IMAGE")
            .count(),
        1,
        "missing actor sprite must emit exactly one deduplicated MISSING_SCENE_IMAGE diagnostic across 5 ticks"
    );
    assert!(
        !all_diags.iter().any(|d| d.code == "ILLEGAL_122_PATH"),
        "safe trailing-slash Data/ file read must not emit ILLEGAL_122_PATH: {all_diags:?}"
    );
    assert!(
        !all_diags
            .iter()
            .any(|d| d.code == "OPTIONAL_EXTERNAL_OPCODE"),
        "op=1000 sub=4 and sub=9 must execute cleanly without OPTIONAL_EXTERNAL_OPCODE: {all_diags:?}"
    );
}
