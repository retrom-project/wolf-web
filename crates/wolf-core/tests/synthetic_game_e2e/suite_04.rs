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
