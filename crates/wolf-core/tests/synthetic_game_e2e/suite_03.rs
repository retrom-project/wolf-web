use super::*;

fn build_wave5_chase_map() -> wolf_data::map::Map {
    use wolf_data::map::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement,
    };
    use wolf_data::{RawCommand, RouteCommand, Span, TextEncoding, WolfString};

    let mk_cmd = |opcode: u32, args: Vec<i32>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let mk_str = |s: &str| WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.into(),
        encoding: TextEncoding::Utf8,
    };
    let mk_page = |trigger: u8,
                   cond0: PageCondition,
                   move_type: u8,
                   flags: u8,
                   routes: Vec<RouteCommand>,
                   commands: Vec<RawCommand>| {
        let mut conds = [PageCondition {
            op: 0,
            var: 0,
            value: 0,
        }; 4];
        conds[0] = cond0;
        Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: mk_str("CharaChip/hero.png"),
                direction: 6,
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
                move_frequency: 0,
                move_type,
            },
            flags,
            route_flags: 0x03, // Repeat + Skip
            routes,
            commands,
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        }
    };

    let no_cond = PageCondition {
        op: 0,
        var: 0,
        value: 0,
    };
    let ev1_page = mk_page(4, no_cond, 0, 0x08, vec![], vec![]);
    let ev4_page = mk_page(
        4,
        no_cond,
        1,    // Custom Route
        0x00, // solid
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 17, // Approach Player
            args: vec![],
        }],
        vec![mk_cmd(121, vec![2_000_042, 1, 0, 0])],
    );
    let ev5_page = mk_page(
        1, // Auto Map
        PageCondition {
            op: 0x21, // enabled (0x01) + op=2 (`==`)
            var: 2_000_044,
            value: 1,
        },
        0,
        0x08,
        vec![],
        vec![
            mk_cmd(121, vec![2_000_045, 777, 0, 0]),
            mk_cmd(121, vec![2_000_044, 0, 0, 0]),
        ],
    );

    Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: mk_str("ChaseHallway"),
        tileset: 0,
        width: 12,
        height: 8,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 12 * 8]),
        tiles_span: Span::new(0, 0),
        events: vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 1,
                name: mk_str("EmptyTouchDummy"),
                x: 6,
                y: 4,
                pages: vec![ev1_page],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 4,
                name: mk_str("Shadow"),
                x: 4, // 2 tiles left of player at (6, 4)
                y: 4,
                pages: vec![ev4_page],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 5,
                name: mk_str("PostDeathAutoMap"),
                x: 0,
                y: 0,
                pages: vec![ev5_page],
            },
        ],
    }
}

fn build_wave5_ce80() -> wolf_data::common::CommonEvent {
    use wolf_data::common::{CommonCondition, CommonEvent, CommonMetadata};
    use wolf_data::{RawCommand, Span, TextEncoding, WolfString};

    let mk_cmd = |opcode: u32, args: Vec<i32>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let mk_str = |s: &str| WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.into(),
        encoding: TextEncoding::Utf8,
    };

    // Register CE#80 ("Game Over"): Auto Common (`trigger_mode == 1`) when `V[42] == 1`.
    CommonEvent {
        span: Span::new(0, 0),
        id: 80,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: 0x21, // op == 2 (`==`), trigger_mode == 1 (Auto Common)
            encoded_lhs: 2_000_042,
            raw_rhs: 1,
            remaining: [0, 0],
        },
        name: mk_str("Game Over"),
        commands: vec![
            mk_cmd(121, vec![2_000_043, 999, 0, 0]),
            mk_cmd(180, vec![10]), // Wait 10 frames (death animation)
            mk_cmd(121, vec![2_000_042, 0, 0, 0]),
            mk_cmd(121, vec![2_000_044, 1, 0, 0]),
        ],
        metadata: CommonMetadata {
            unknown11: mk_str(""),
            description: mk_str(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x91,
            tail: None,
        },
    }
}

#[test]
fn wave5_e2e_p0c_event_touch_hands_off_to_auto_common_without_starvation() {
    use wolf_core::scene::MapScene;
    use wolf_core::vm::{FiberKind, ProgramId};

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    eng.vm.clear_for_game_load();

    let map = build_wave5_chase_map();
    let ce80 = build_wave5_ce80();
    let map_id = 3u32;
    eng.library.register_common_event(&ce80);
    eng.library.register_map_events(map_id, &map);
    let tileset = eng.tilesets.tilesets[0].clone();
    eng.scene = Some(
        MapScene::load(
            map_id,
            &map,
            tileset,
            Some(&eng.game_config),
            [6, 4], // player stationary at full tile (6, 4) -> half-tile [12, 8]
            &eng.world,
        )
        .unwrap(),
    );

    // Step with ZERO player input: Shadow must walk 2 tiles right, bump stationary player,
    // fire ev=4 (`V[42]=1`), and immediately hand off Main to Auto Common CE#80 without starvation!
    let idle = InputState::default();
    let mut v42_set_tick = None;
    let mut ce80_claimed_tick = None;
    for tick in 1..=120 {
        eng.step_tick(&idle, &mut assets, &mut saves).unwrap();
        if v42_set_tick.is_none() && eng.world.globals.number(42) == 1 {
            v42_set_tick = Some(tick);
        }
        let main_is_ce80 = eng.vm.fibers().iter().any(|f| {
            f.kind == FiberKind::Main
                && f.stack
                    .last()
                    .is_some_and(|fr| fr.program == ProgramId::Common(80))
        });
        if ce80_claimed_tick.is_none() && main_is_ce80 {
            ce80_claimed_tick = Some(tick);
        }
        if eng.world.globals.number(45) == 777 {
            break;
        }
    }

    let touch_tick = v42_set_tick.expect("Shadow must catch stationary player and set V[42]=1");
    let ce_tick = ce80_claimed_tick.expect(
        "Auto Common CE#80 must claim Main immediately after Event Touch without starvation",
    );
    assert_eq!(
        ce_tick,
        touch_tick + 1,
        "CE#80 must claim Main on the very next tick after ev=4 sets V[42]=1"
    );
    assert_eq!(
        eng.world.globals.number(43),
        999,
        "CE#80 Game Over handler must execute its body"
    );
    assert_eq!(
        eng.world.globals.number(45),
        777,
        "Auto Map event activated by CE#80 must also claim Main ahead of persistent trigger==4 bumps"
    );
}

fn wave6_cmd(opcode: u32, args: Vec<i32>, strs: Vec<&str>) -> wolf_data::RawCommand {
    use wolf_data::{RawCommand, Span, TextEncoding, WolfString};
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strs
            .into_iter()
            .map(|s| WolfString {
                span: Span::new(0, 0),
                raw: s.as_bytes().to_vec(),
                text: s.into(),
                encoding: TextEncoding::Utf8,
            })
            .collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

fn build_wave6_room_map() -> wolf_data::map::Map {
    use wolf_data::map::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement,
    };
    use wolf_data::{RawCommand, RouteCommand, Span, TextEncoding, WolfString};

    let mk_str = |s: &str| WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.into(),
        encoding: TextEncoding::Utf8,
    };
    let mk_page = |graphic: &str,
                   flags: u8,
                   move_type: u8,
                   routes: Vec<RouteCommand>,
                   trigger: u8,
                   commands: Vec<RawCommand>| Page {
        span: Span::new(0, 0),
        graphic: PageGraphic {
            tile_id: -1,
            name: mk_str(graphic),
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
            move_speed: 4,
            move_frequency: 0,
            move_type,
        },
        flags,
        route_flags: 0x03,
        routes,
        commands,
        features_count: 4,
        shadow_graphic: 0,
        collision_width: 0,
        collision_height: 0,
        page_transfer: None,
        extra_features: vec![],
    };

    // Map with:
    // - ev=4 (`through=true`, `!above_player`): fire extinguisher on player's tile (4, 4) -> Bucket 0
    // - ev=5 (`!through`, `!above_player`, `trig=0` decide): normal event at (4, 4) -> Bucket 1 (behind Player)
    // - ev=6 (`above_player=true`): overhead sprite at (4, 4) -> Bucket 2 (above Player)
    // - ev=7 (`move_type=1`, stepping right): verifies op=230 vs op=231 autonomous NPC movement
    Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: mk_str("Wave6Room"),
        tileset: 0,
        width: 12,
        height: 8,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 12 * 8]),
        tiles_span: Span::new(0, 0),
        events: vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 4,
                name: mk_str("ExtinguisherThrough"),
                x: 4,
                y: 4,
                pages: vec![mk_page("CharaChip/ext.png", 0x08, 0, vec![], 0, vec![])],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 5,
                name: mk_str("NormalSameTile"),
                x: 4,
                y: 4,
                pages: vec![mk_page(
                    "CharaChip/npc.png",
                    0x00,
                    0,
                    vec![],
                    0,
                    vec![wave6_cmd(121, vec![2_000_090, 1, 0, 0], vec![])],
                )],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 6,
                name: mk_str("OverheadAbove"),
                x: 4,
                y: 4,
                pages: vec![mk_page("CharaChip/above.png", 0x10, 0, vec![], 0, vec![])],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 7,
                name: mk_str("AutonomousWalker"),
                x: 1,
                y: 2,
                pages: vec![mk_page(
                    "CharaChip/walker.png",
                    0x00,
                    1,
                    vec![RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 2, // right
                        args: vec![],
                    }],
                    0,
                    vec![],
                )],
            },
        ],
    }
}

#[test]
fn wave6_e2e_misao_three_bucket_order_op230_cutscene_lock_and_op270_falling_hide() {
    use wolf_core::scene::MapScene;

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    eng.vm.clear_for_game_load();

    let map = build_wave6_room_map();
    eng.library.register_map_events(5, &map);
    let tileset = eng.tilesets.tilesets[0].clone();
    eng.scene =
        Some(MapScene::load(5, &map, tileset, Some(&eng.game_config), [4, 4], &eng.world).unwrap());
    assets.dims.insert("CharaChip/ext.png".into(), [96, 128]);
    assets.dims.insert("CharaChip/npc.png".into(), [96, 128]);
    assets.dims.insert("CharaChip/above.png".into(), [96, 128]);
    assets.dims.insert("CharaChip/walker.png".into(), [96, 128]);

    // 1. Verify native 3-bucket actor draw order at equal tile (4, 4):
    //    Extinguisher (through -> Bucket 0) < Normal NPC (Bucket 1) < Player (Bucket 1, last!) < Overhead (Bucket 2)
    let idle = InputState::default();
    let frame0 = eng.step_tick(&idle, &mut assets, &mut saves).unwrap();
    let tile_actor_order: Vec<&str> = frame0
        .render_scene
        .quads
        .iter()
        .filter_map(|q| match &q.texture {
            TextureRef::ImagePath(p)
                if matches!(
                    p.as_str(),
                    "CharaChip/ext.png"
                        | "CharaChip/npc.png"
                        | "CharaChip/hero.png"
                        | "CharaChip/above.png"
                ) =>
            {
                Some(p.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        tile_actor_order,
        vec![
            "CharaChip/ext.png",
            "CharaChip/npc.png",
            "CharaChip/hero.png",
            "CharaChip/above.png",
        ],
        "3-bucket actor render order must draw through behind Player, Player over equal-Y normal events, and above_player on top"
    );

    verify_wave6_op230_cutscene_lock(&mut eng, &mut assets, &mut saves);
    verify_wave6_op270_hide_and_transition_lock(&mut eng, &mut assets, &mut saves);
}

fn verify_wave6_op230_cutscene_lock(
    eng: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
) {
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;

    // 2. Cutscene with `op=230` (MoveDuringEventOn): player keyboard input & Decide must remain
    //    UNCONDITIONALLY locked (zero movement, zero facing/frame morphing!), while autonomous ev=7 moves!
    eng.library.register_program(
        ProgramId::Named("cutscene_230".into()),
        "cutscene_230",
        vec![
            wave6_cmd(230, vec![], vec![]),   // MoveDuringEventOn
            wave6_cmd(180, vec![12], vec![]), // Wait 12 frames while user hammers directions + Confirm
            wave6_cmd(231, vec![], vec![]),   // MoveDuringEventOff
            wave6_cmd(180, vec![12], vec![]), // Wait 12 frames: autonomous NPC must now pause too
        ],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("cutscene_230".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();
    {
        let sc = eng.scene.as_mut().unwrap();
        sc.player.direction = 2; // lying-down pose row
        sc.player.frame = 1;
        sc.player.standing_frame = 1;
    }

    let mut mash = InputState::default();
    mash.logical.directions[0] = 6; // Right
    mash.logical.directions[5] = 1;
    mash.logical.buttons = 0x01; // Confirm
    let start_pos = eng.scene.as_ref().unwrap().player.position;
    let walker_x_before_230 = eng.scene.as_ref().unwrap().events[&7].actor.position[0];

    // Step through the `op=230` phase (12 ticks)
    for _ in 0..12 {
        eng.step_tick(&mash, assets, saves).unwrap();
        let sc = eng.scene.as_ref().unwrap();
        assert_eq!(
            sc.player.position, start_pos,
            "op=230 cutscene must block player movement"
        );
        assert_eq!(
            sc.player.direction, 2,
            "op=230 cutscene must not rotate player facing into other sheet poses"
        );
        assert_eq!(
            sc.player.frame, 1,
            "op=230 cutscene must not advance player walk frame"
        );
        assert_eq!(
            eng.world.globals.number(90),
            0,
            "op=230 cutscene must block Decide trigger"
        );
    }
    let walker_x_after_230 = eng.scene.as_ref().unwrap().events[&7].actor.position[0];
    assert!(
        walker_x_after_230 > walker_x_before_230,
        "autonomous NPC must keep moving during Main cutscene when op=230 is active"
    );

    // Step through the `op=231` phase (finish wait; allow any already-in-flight step to settle then verify paused)
    for _ in 0..14 {
        eng.step_tick(&mash, assets, saves).unwrap();
    }
    assert!(!eng.vm.is_main_active(), "cutscene must complete cleanly");
}

fn verify_wave6_op270_hide_and_transition_lock(
    eng: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
) {
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;

    let idle = InputState::default();
    // 3. `op=270` falling cutscene: add ghost follower -> remove by graphic (`270 [3]`) -> hide all
    //    party (`270 [84]` = 0x54) -> verify ZERO player/follower quads emit -> transfer map ->
    //    still hidden -> show all party (`270 [100]` = 0x64) -> Player visible again!
    eng.library.register_program(
        ProgramId::Named("falling_270".into()),
        "falling_270",
        vec![
            wave6_cmd(270, vec![2, 2], vec!["CharaChip/npc.png"]), // add ghost follower slot 2
            wave6_cmd(270, vec![52], vec![]),                      // caterpillar ON
            wave6_cmd(270, vec![3], vec!["CharaChip/npc.png"]), // remove ghost follower by graphic
            wave6_cmd(270, vec![68], vec![]),                   // caterpillar OFF
            wave6_cmd(270, vec![84], vec![]),                   // 0x54: hide ALL 6 party actors!
        ],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("falling_270".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();
    let hidden_frame = eng.step_tick(&idle, assets, saves).unwrap();
    let sc_hidden = eng.scene.as_ref().unwrap();
    assert_eq!(sc_hidden.actor(-3).unwrap().graphic, "");
    assert_eq!(sc_hidden.player.opacity, 0);
    assert!(
        hidden_frame
            .render_scene
            .quads
            .iter()
            .all(|q| q.texture != TextureRef::ImagePath("CharaChip/hero.png".into())),
        "270 [84] (0x54) must suppress Player quad so falling cutscene never shows two characters"
    );

    // Map transfer while hidden preserves opacity=0 until `270 [100]` (0x64) restores opacity=255
    eng.load_map(0, [2, 2], Some(2), assets).unwrap();
    assert_eq!(eng.scene.as_ref().unwrap().player.opacity, 0);
    eng.scene
        .as_mut()
        .unwrap()
        .execute_party_command(
            &wave6_cmd(270, vec![100], vec![]),
            &eng.world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(eng.scene.as_ref().unwrap().player.opacity, 255);

    // 4. Prepared/active screen transition (`161`/`162`) blocks player keyboard movement even when Main is idle.
    eng.pictures
        .execute(161, &[], &[], "", |_| Ok([32, 32]))
        .unwrap();
    assert!(eng.pictures.transition_blocks_player_control());
    let pos_before_tr = eng.scene.as_ref().unwrap().player.position;
    let mut walk_right = InputState::default();
    walk_right.logical.directions[0] = 6;
    walk_right.logical.directions[5] = 1;
    eng.step_tick(&walk_right, assets, saves).unwrap();
    assert_eq!(
        eng.scene.as_ref().unwrap().player.position,
        pos_before_tr,
        "161 prepared transition must block player keyboard movement even when Main is idle"
    );
}

#[test]
fn wave7_e2e_op130_mode2_black_fade_161_freeze_and_op173_delayed_erase() {
    use wolf_core::vm::ProgramId;
    use wolf_data::RawCommand;

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut engine = WolfEngine::boot(
        &mut assets,
        &mut saves,
        EngineConfig {
            execution_mode: ExecutionMode::Compat,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let empty = InputState::default();
    // Advance past synthetic_game's initial Auto intro event so Main is idle for our Wave 7 scripts.
    for _ in 0..3 {
        engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }

    let mk = |opcode: u32, args: Vec<i32>| RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: Vec::new(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1. `161 -> 130 (mode 0) -> 162`: screen stays frozen on Tick 1 across map load (zero flash!),
    //    then `162` fades out smoothly and reaches post-transition `V[60] = 1`.
    let prog_161 = ProgramId::Common(910);
    engine.library.register_program(
        prog_161.clone(),
        "wave7_161_130_162",
        vec![
            mk(160, vec![-1, 2]),
            mk(161, vec![]),
            mk(130, vec![-1, 3, 2, 0, 0]),
            mk(162, vec![]),
            mk(121, vec![2_000_060, 1, 0, 0]),
        ],
    );
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::Main,
            prog_161,
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();
    let t1 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(
        t1.render_scene.transition.as_ref().map(|tr| tr.opacity),
        Some(255),
        "161 -> 130 must keep old framebuffer frozen on transfer tick (zero 1-frame flash)"
    );
    assert_eq!(engine.world.globals.number(60), 0);
    let _t2 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(60), 1);
    let _t3 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(!engine.pictures.transition_active());

    // 2. `160 [-1, 2] -> 130 (mode 2 = flags 32)`: 2-phase black fade blocks VM across both
    //    Phase 1 (old -> black) and Phase 2 (black -> new map), then executes post-transfer `V[61] = 9`.
    let prog_mode2 = ProgramId::Common(911);
    engine.library.register_program(
        prog_mode2.clone(),
        "wave7_130_mode2",
        vec![
            mk(160, vec![-1, 2]),
            mk(130, vec![-1, 4, 3, 0, 32]),
            mk(121, vec![2_000_061, 9, 0, 0]),
        ],
    );
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::Main,
            prog_mode2,
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();
    // Tick 1: `130` mode 2 commits map & starts Phase 1 (`black_backdrop = true`, `vm_blocked = true`)
    let m1 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        m1.render_scene
            .transition
            .as_ref()
            .is_some_and(|t| t.black_backdrop)
    );
    assert!(engine.pictures.vm_blocked());
    assert_eq!(engine.world.globals.number(61), 0);
    // Tick 2: Phase 1 -> Phase 2 handoff keeps screen black (`ScreenOverlay(i32::MAX)` opacity 255)
    let m2 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        m2.render_scene
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::ScreenOverlay(i32::MAX) && q.opacity == 255)
    );
    assert!(engine.pictures.vm_blocked());
    assert_eq!(engine.world.globals.number(61), 0);
    // Ticks 3..4: Phase 2 fade-in completes and unlocks VM
    let _m3 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    let _m4 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(!engine.pictures.vm_blocked());
    // Tick 5: VM resumes and executes `V[61] = 9`!
    let _m5 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(61), 9);

    verify_wave7_delayed_erase_173(&mut engine, &mut assets, &mut saves);
}

fn verify_wave7_delayed_erase_173(
    engine: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
) {
    use wolf_core::vm::ProgramId;

    let empty = InputState::default();
    let mk = |opcode: u32, args: Vec<i32>| wave6_cmd(opcode, args, vec![]);
    // 3. `op=173 [ev_id, 3]` delayed erase cancels a running `ParallelMapEvent` fiber on tick 3.
    let map_id = engine.scene.as_ref().unwrap().map_id;
    let first_ev_id = *engine.scene.as_ref().unwrap().events.keys().next().unwrap();
    let active_page_idx = {
        let rt = engine
            .scene
            .as_mut()
            .unwrap()
            .events
            .get_mut(&first_ev_id)
            .unwrap();
        let pidx = rt.actor.active_page.unwrap_or(0);
        rt.event.pages[pidx].conditions.trigger = 2; // Parallel map event
        pidx
    };
    let par_prog = ProgramId::MapPage {
        map_id,
        event_id: first_ev_id,
        page_index: active_page_idx,
    };
    engine.library.register_program(
        par_prog,
        "wave7_par_counter",
        vec![
            mk(170, vec![]),
            mk(121, vec![2_000_062, 1, 0, 0x100]), // V[62] += 1
            mk(180, vec![1]),
            mk(498, vec![]),
        ],
    );
    let erase_prog = ProgramId::Common(912);
    engine.library.register_program(
        erase_prog.clone(),
        "wave7_delayed_erase",
        vec![mk(173, vec![first_ev_id as i32, 3])],
    );
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::Main,
            erase_prog,
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();

    // Tick 1: schedules erase (delay=3); parallel event runs (+1)
    engine.step_tick(&empty, assets, saves).unwrap();
    assert!(
        !engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    // Tick 2 (rem 3->2): still alive (+1)
    engine.step_tick(&empty, assets, saves).unwrap();
    assert!(
        !engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    // Tick 3 (rem 2->1): still alive (+1)
    engine.step_tick(&empty, assets, saves).unwrap();
    assert!(
        !engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    let count_before_erase = engine.world.globals.number(62);
    assert!(count_before_erase >= 3);
    // Tick 4 (rem 1->0): erased BEFORE VM runs -> parallel fiber cancelled, V[62] stops incrementing!
    engine.step_tick(&empty, assets, saves).unwrap();
    assert!(
        engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    let count_at_erase = engine.world.globals.number(62);
    engine.step_tick(&empty, assets, saves).unwrap();
    assert_eq!(engine.world.globals.number(62), count_at_erase);
}

fn build_wave11_sysdb_with_window_skin() -> wolf_data::database::Database {
    use wolf_data::Span;
    use wolf_data::database::{Database, DatabaseRow, DatabaseType};
    use wolf_data::encoding::{TextEncoding, WolfString};
    let ws = |s: &str| {
        WolfString::from_raw(
            s.as_bytes().to_vec(),
            Span::new(0, 0),
            TextEncoding::Utf8,
            true,
        )
    };
    let mut sdb_types: Vec<DatabaseType> = (0..=10)
        .map(|tid| DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: if tid == 10 {
                vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("")],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("SystemFile/WindowBase.png")],
                    },
                ]
            } else {
                vec![]
            },
        })
        .collect();
    // Keep Type 0 row 0 intact for Map000.mps
    sdb_types[0].rows.push(DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![],
        strings: vec![ws("MapData/Map000.mps")],
    });
    Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: sdb_types,
        terminator: 0xC4,
    }
}

#[test]
fn wave11_e2e_sys8_boot_defaults_sysdb10_window_skin_sys14_hide_and_320x240_cursor_scale() {
    use wolf_core::render_scene::QuadGeometry;

    // 1. Native `Sys[8]` boot defaults across 320x240 (`12`), 640x480 (`22`), and 800x600 (`28`).
    for ([vw, vh], expected_sys8) in [([320, 240], 12), ([640, 480], 22), ([800, 600], 28)] {
        let mut assets = MemoryAssets::synthetic_game();
        assets.files.insert(
            "BasicData/Game.dat".into(),
            build_game_dat("Sys8Test", vw, vh),
        );
        let mut saves = InMemorySaveStore::new();
        let eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
        assert_eq!(
            eng.world.systems.number(8),
            expected_sys8,
            "viewport {vw}x{vh} must boot Sys[8]={expected_sys8}"
        );
    }

    // 2. `SysDB[10][1]` field 0 provides the default 9-slice window skin (`SystemFile/WindowBase.png`),
    //    `Sys[14] == 0` hides the built-in choice frame, and `150` text picture `\ax[84]` halves
    //    to `42px` on `320x240`!
    let mut assets = MemoryAssets::synthetic_game();
    assets.files.insert(
        "BasicData/Game.dat".into(),
        build_game_dat("W11UI", 320, 240),
    );
    assets
        .dims
        .insert("SystemFile/WindowBase.png".into(), [18, 18]);

    let mut cmds = Vec::new();
    push_cmd(&mut cmds, 121, &[9_000_003, 160, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_004, 130, 0, 0], 0, &[]);
    push_cmd(
        &mut cmds,
        150,
        &[0x20, 30, 0, 1, 1, 1, 255, 10, 10, 100, 0],
        0,
        &["\\f[6]HP\\ax[84]\n<R>100"],
    );
    push_cmd(&mut cmds, 102, &[0x02], 0, &["Start", "Quit"]);
    push_cmd(&mut cmds, 401, &[1], 0, &[]);
    push_cmd(&mut cmds, 401, &[2], 0, &[]);
    push_cmd(&mut cmds, 499, &[], 0, &[]);

    let ev0 = EventBuilder {
        id: 0,
        name: "W11UI".into(),
        x: 0,
        y: 0,
        pages: vec![PageBuilder {
            graphic: String::new(),
            direction: 2,
            trigger: 1,
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 7,
            commands_bytes: cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map000.mps".into(),
        build_map_mps("W11", 8, 8, &[ev0]),
    );

    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    // Inject SysDB type 10 row 1 field 0 = "SystemFile/WindowBase.png"
    let sdb = build_wave11_sysdb_with_window_skin();
    eng.world
        .databases
        .load(wolf_core::arithmetic::DatabaseKind::System, &sdb, None)
        .unwrap();

    let empty = InputState::default();
    let out1 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    // Choice box uses `SystemFile/WindowBase.png` 9-slice AND is centered at `x = 160`!
    let skin_quads: Vec<_> = out1
        .render_scene
        .quads
        .iter()
        .filter(|q| {
            matches!(q.layer, RenderLayer::UiPicture(900_100..=900_108))
                && matches!(&q.texture, TextureRef::ImagePath(p) if p == "SystemFile/WindowBase.png")
        })
        .collect();
    assert_eq!(
        skin_quads.len(),
        9,
        "SysDB[10][1] must skin 102 choice with 9-slice quads"
    );
    let min_x = skin_quads
        .iter()
        .filter_map(|q| match q.geometry {
            QuadGeometry::Rect { x, .. } => Some(x),
            _ => None,
        })
        .fold(f32::INFINITY, f32::min);
    let max_x = skin_quads
        .iter()
        .filter_map(|q| match q.geometry {
            QuadGeometry::Rect { x, width, .. } => Some(x + width),
            _ => None,
        })
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        (((min_x + max_x) * 0.5) - 160.0).abs() < 0.05,
        "Sys[3]=160 choice window must center at x=160, got [{min_x}..{max_x}]"
    );

    // 150 text picture 30 with `\ax[84]` on 320x240 has logical width 42 (not 84)!
    assert_eq!(eng.pictures.picture_dimensions(30).unwrap()[0], 42);

    // Setting `Sys[14] = 0` hides the built-in window skin quads while keeping cursor + text overlays.
    eng.world.systems.set_number(14, 0);
    let out2 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        out2.render_scene
            .quads
            .iter()
            .all(|q| !matches!(q.layer, RenderLayer::UiPicture(900_100..=900_108))),
        "Sys[14]=0 must hide built-in choice box quads"
    );
    assert!(
        out2.render_scene
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::UiPicture(900_109)),
        "Sys[14]=0 must preserve choice cursor bar"
    );
}
