use super::*;

#[test]
fn wave5_p0c_event_touch_fires_on_stationary_player_for_approach_overlap_and_forced_201() {
    let mut world = WorldState::new();
    let make_touch_page = |move_type: u8, through: bool, routes: Vec<RouteCommand>| {
        let mut p = make_page(4, 0, 0, 0, 2);
        p.graphic.name = ws("CharaChip/Shadow.png");
        p.movement.move_speed = 3;
        p.movement.move_frequency = 0;
        p.movement.move_type = move_type;
        p.flags = if through { 0x08 } else { 0x00 };
        p.route_flags = 0x03; // Repeat + Skip
        p.routes = routes;
        p
    };

    let map = sample_map(
        12,
        12,
        1,
        vec![
            // ev=1: move_type=1 `[opcode 17]` Approach Player, solid, 1 tile above stationary player
            MapEvent {
                span: Span::new(0, 0),
                id: 1,
                name: ws("ApproachRoute"),
                x: 4,
                y: 3,
                pages: vec![make_touch_page(
                    1,
                    false,
                    vec![RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 17,
                        args: vec![],
                    }],
                )],
            },
            // ev=2: move_type=3 Approach Player, solid, 1 tile left of stationary player
            MapEvent {
                span: Span::new(0, 0),
                id: 2,
                name: ws("ApproachType3"),
                x: 3,
                y: 4,
                pages: vec![make_touch_page(3, false, vec![])],
            },
            // ev=3: through=true overlapping stationary player (position overlap, no bump)
            MapEvent {
                span: Span::new(0, 0),
                id: 3,
                name: ws("ThroughOverlap"),
                x: 4,
                y: 4,
                pages: vec![make_touch_page(0, true, vec![])],
            },
            // ev=4: Fixed solid 1 tile right of stationary player; bumped via VM-phase forced `201`
            MapEvent {
                span: Span::new(0, 0),
                id: 4,
                name: ws("Forced201Bump"),
                x: 5,
                y: 4,
                pages: vec![make_touch_page(0, false, vec![])],
            },
        ],
    );

    let mut scene = MapScene::load(
        1,
        &map,
        make_tileset(32),
        None,
        [4, 4], // player stationary at full tile (4, 4) -> half-tile [8, 8]
        &world,
    )
    .unwrap();

    // Execute a VM-phase forced `201` on ev=4 stepping LEFT (opcode 1) into stationary player at [8, 8].
    let cmd_201 = RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![4],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 2, // Skip
            routes: vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 1, // step left into [8, 8]
                args: vec![],
            }],
        })),
        extension: None,
    };
    scene
        .execute_route_command(&cmd_201, &mut world, VarContext::default())
        .unwrap();
    assert_eq!(
        scene.events[&4].actor.pending_vm_bump,
        Some([8, 8]),
        "VM-phase forced 201 collision must latch pending_vm_bump"
    );

    // Tick once with ZERO player input (player remains stationary at [8, 8]).
    scene
        .tick(&mut world, [320, 240], None, InputPolicy::default(), true)
        .unwrap();
    let touches = scene.scan_touch_triggers();
    let ids: Vec<u32> = touches.iter().map(|t| t.event_id).collect();
    assert!(
        ids.contains(&1),
        "move_type=1 [17] bump must trigger Event Touch: {ids:?}"
    );
    assert!(
        ids.contains(&2),
        "move_type=3 bump must trigger Event Touch: {ids:?}"
    );
    assert!(
        ids.contains(&3),
        "through overlap must trigger Event Touch: {ids:?}"
    );
    assert!(
        ids.contains(&4),
        "VM-phase forced 201 pending_vm_bump must trigger Event Touch: {ids:?}"
    );

    // Erased trigger==4 event must NOT trigger.
    scene.execute_erase_event(3).unwrap();
    let touches_after = scene.scan_touch_triggers();
    assert!(
        !touches_after.iter().any(|t| t.event_id == 3),
        "erased event must not fire Event Touch"
    );
}

#[test]
fn wave6_op270_remove_by_graphic_opacity_hide_show_save_restore_compact_and_transfer() {
    let mut world = WorldState::new();
    let map = sample_map(8, 8, 1, vec![]);
    let mut scene = MapScene::load(1, &map, make_tileset(32), None, [3, 3], &world).unwrap();

    let mk_270 = |args: Vec<i32>, strs: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode: 270,
        args,
        indent: 0,
        strings: strs.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // Populate slots 1, 2, 4 (leaving slot 3 empty)
    scene
        .execute_party_command(
            &mk_270(vec![2, 1], vec!["CharaChip/aki.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    scene
        .execute_party_command(
            &mk_270(vec![2, 2], vec!["CharaChip/misao_ghost$.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    scene
        .execute_party_command(
            &mk_270(vec![2, 4], vec!["CharaChip/kudo.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/aki.png");
    assert_eq!(
        scene.actor(-3).unwrap().graphic,
        "CharaChip/misao_ghost$.png"
    );
    assert_eq!(scene.actor(-5).unwrap().graphic, "CharaChip/kudo.png");

    // 0x74 (116): Save all 6 party graphics
    scene
        .execute_party_command(&mk_270(vec![116], vec![]), &world, VarContext::default())
        .unwrap();

    // 0x04 (4): Compact left-shifts slot 4 into slot 3
    scene
        .execute_party_command(&mk_270(vec![4], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.actor(-4).unwrap().graphic, "CharaChip/kudo.png");
    assert_eq!(scene.actor(-5).unwrap().graphic, "");

    // Mode 3 (literal, 1-arg form with backslash/case difference): remove by graphic name
    scene
        .execute_party_command(
            &mk_270(vec![3], vec!["CharaChip\\MISAO_GHOST$.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.actor(-3).unwrap().graphic, "");
    assert_eq!(scene.player.graphic, "CharaChip/aki.png");

    // Mode 3 with flags & 0x100 (string variable): remove kudo from slot 3
    world
        .globals
        .set_string(5, "CharaChip/kudo.png".into())
        .unwrap();
    scene
        .execute_party_command(
            &mk_270(vec![0x103, 3_000_005], vec![]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.actor(-4).unwrap().graphic, "");

    // 0x14 (20): Clear all 6 party graphics (including slot 1 / player)
    scene
        .execute_party_command(&mk_270(vec![20], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.player.graphic, "");

    // 0x84 (132): Restore all 6 saved party graphics
    scene
        .execute_party_command(&mk_270(vec![132], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/aki.png");
    assert_eq!(
        scene.actor(-3).unwrap().graphic,
        "CharaChip/misao_ghost$.png"
    );
    assert_eq!(scene.actor(-5).unwrap().graphic, "CharaChip/kudo.png");

    // Caterpillar ON (52), Align (36), Party flag ON (148)
    scene.actor_mut(-3).unwrap().position = [2, 2];
    scene
        .execute_party_command(&mk_270(vec![52], vec![]), &world, VarContext::default())
        .unwrap();
    scene
        .execute_party_command(&mk_270(vec![36], vec![]), &world, VarContext::default())
        .unwrap();
    scene
        .execute_party_command(&mk_270(vec![148], vec![]), &world, VarContext::default())
        .unwrap();
    assert!(scene.caterpillar_enabled);
    assert!(scene.party_flag);
    assert_eq!(scene.actor(-3).unwrap().position, scene.player.position);

    // 0x54 (84): Hide ALL 6 party actors (`opacity = 0`), preserving graphics!
    scene
        .execute_party_command(&mk_270(vec![84], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.player.opacity, 0);
    assert_eq!(scene.player.graphic, "CharaChip/aki.png");
    for fid in -7..=-3 {
        assert_eq!(scene.actor(fid).unwrap().opacity, 0);
    }

    // Carry over across map transfer preserves opacity=0, saved slots, caterpillar, party_flag
    let mut next = MapScene::load(2, &map, make_tileset(32), None, [4, 4], &world).unwrap();
    next.carry_over_party_from(&scene, [8, 8], Some(2));
    assert_eq!(next.player.opacity, 0);
    assert_eq!(next.actor(-3).unwrap().opacity, 0);
    assert!(next.caterpillar_enabled);
    assert!(next.party_flag);
    assert_eq!(
        next.saved_party_characters.get(&2).map(|(g, _)| g.as_str()),
        Some("CharaChip/misao_ghost$.png")
    );

    // 0x64 (100): Show ALL 6 party actors (`opacity = 255`); 0x44 (68) & 0xA4 (164) clear flags
    next.execute_party_command(&mk_270(vec![100], vec![]), &world, VarContext::default())
        .unwrap();
    next.execute_party_command(&mk_270(vec![68], vec![]), &world, VarContext::default())
        .unwrap();
    next.execute_party_command(&mk_270(vec![164], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(next.player.opacity, 255);
    for fid in -7..=-3 {
        assert_eq!(next.actor(fid).unwrap().opacity, 255);
    }
    assert!(!next.caterpillar_enabled);
    assert!(!next.party_flag);

    // #316 legacy serde compatibility: MapScene JSON without new fields deserializes cleanly
    let mut val = serde_json::to_value(&next).unwrap();
    let obj = val.as_object_mut().unwrap();
    obj.remove("saved_party_characters");
    obj.remove("caterpillar_enabled");
    obj.remove("party_flag");
    let legacy: MapScene = serde_json::from_value(val).unwrap();
    assert!(legacy.saved_party_characters.is_empty());
    assert!(!legacy.caterpillar_enabled);
    assert!(legacy.party_flag);
}

#[test]
fn wave6_autonomous_npc_move_gated_separately_from_forced_201_routes() {
    let mut world = WorldState::new();
    let mut p_auto = make_page(0, 0, 0, 0, 6);
    p_auto.movement.move_type = 1;
    p_auto.movement.move_speed = 4;
    p_auto.movement.move_frequency = 0;
    p_auto.route_flags = 3; // Repeat + Skip
    p_auto.routes = vec![RouteCommand {
        span: Span::new(0, 0),
        opcode: 2, // step right
        args: vec![],
    }];
    let mut p_approach = make_page(0, 0, 0, 0, 4);
    p_approach.movement.move_type = 3; // Approach player
    p_approach.movement.move_speed = 4;
    p_approach.movement.move_frequency = 0;
    let p_forced = make_page(0, 0, 0, 0, 2);

    let map = sample_map(
        12,
        8,
        1,
        vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 1,
                name: ws("AutoRoute"),
                x: 2,
                y: 2,
                pages: vec![p_auto],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 2,
                name: ws("AutoApproach"),
                x: 8,
                y: 5,
                pages: vec![p_approach],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 3,
                name: ws("ForcedTarget"),
                x: 2,
                y: 6,
                pages: vec![p_forced],
            },
        ],
    );
    let mut scene = MapScene::load(1, &map, make_tileset(32), None, [2, 5], &world).unwrap();

    // Install a forced `201` route on ev=3 stepping right twice.
    let cmd_201 = RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![3],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 2,
            routes: vec![
                RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 2,
                    args: vec![],
                },
                RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 2,
                    args: vec![],
                },
            ],
        })),
        extension: None,
    };
    scene
        .execute_route_command(&cmd_201, &mut world, VarContext::default())
        .unwrap();

    // Hold RIGHT on keyboard while BOTH player control AND autonomous NPC move are OFF
    // (simulates Main event under op=231): player & autonomous NPCs stay frozen, forced 201 runs!
    let mut right_in = InputState::default();
    right_in.logical.directions[0] = 6;
    right_in.logical.directions[5] = 1;
    for _ in 0..24 {
        scene
            .tick_with_options(
                &mut world,
                [320, 240],
                Some(&right_in),
                InputPolicy::default(),
                false,
                false,
            )
            .unwrap();
    }
    assert_eq!(scene.player.position, [4, 10], "player must stay frozen");
    assert_eq!(
        scene.events[&1].actor.position,
        [4, 4],
        "move_type=1 must pause when allow_autonomous_npc_move=false"
    );
    assert_eq!(
        scene.events[&2].actor.position,
        [16, 10],
        "move_type=3 must pause when allow_autonomous_npc_move=false"
    );
    assert_eq!(
        scene.events[&3].actor.position,
        [8, 12],
        "forced 201 route must still finish during Main event"
    );

    // Now enable allow_autonomous_npc_move=true while keeping allow_player_control=false
    // (simulates Main event under op=230): autonomous NPCs move, player STILL stays frozen!
    for _ in 0..16 {
        scene
            .tick_with_options(
                &mut world,
                [320, 240],
                Some(&right_in),
                InputPolicy::default(),
                false,
                true,
            )
            .unwrap();
    }
    assert_eq!(
        scene.player.position,
        [4, 10],
        "op=230 must NEVER unlock player keyboard movement"
    );
    assert!(
        scene.events[&1].actor.position[0] > 4,
        "move_type=1 must advance under op=230"
    );
    assert!(
        scene.events[&2].actor.position[0] < 16,
        "move_type=3 must advance under op=230"
    );
}

#[test]
fn wave6_emit_draw_quads_places_followers_in_player_bucket_not_below() {
    let world = WorldState::new();
    let mut p_through = make_page(0, 0, 0, 0, 2);
    p_through.graphic.name = ws("CharaChip/extinguisher.png");
    p_through.flags = 0x08; // through -> Bucket 0

    let mut p_normal = make_page(0, 0, 0, 0, 2);
    p_normal.graphic.name = ws("CharaChip/normal_ev.png");
    p_normal.flags = 0x00; // normal -> Bucket 1

    let mut p_above = make_page(0, 0, 0, 0, 2);
    p_above.graphic.name = ws("CharaChip/above_ev.png");
    p_above.flags = 0x10; // above_player -> Bucket 2

    let mut map = sample_map(
        2,
        2,
        3,
        vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 4,
                name: ws("Extinguisher"),
                x: 0,
                y: 0,
                pages: vec![p_through],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 5,
                name: ws("NormalEvent"),
                x: 0,
                y: 0,
                pages: vec![p_normal],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 6,
                name: ws("AboveEvent"),
                x: 0,
                y: 0,
                pages: vec![p_above],
            },
        ],
    );
    // 3 layers at (0, 0): tile 0 (prio 0), tile 1 (prio 1), tile 2 (prio 2)
    let tiles = map.tiles.as_mut().unwrap();
    tiles[0] = 0; // layer 0 (0,0)
    tiles[4] = 1; // layer 1 (0,0)
    tiles[8] = 2; // layer 2 (0,0)

    let mut ts = make_tileset(32);
    ts.flags[32] = 0x00; // base tile 0 -> prio 0
    ts.flags[33] = 0x100; // base tile 1 -> prio 1
    ts.flags[34] = 0x10; // base tile 2 -> prio 2

    let mut scene = MapScene::load(1, &map, ts, None, [0, 0], &world).unwrap();
    let mk_270 = |args: Vec<i32>, strs: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode: 270,
        args,
        indent: 0,
        strings: strs.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };
    scene
        .execute_party_command(
            &mk_270(vec![2, 1], vec!["CharaChip/player.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    scene
        .execute_party_command(
            &mk_270(vec![2, 2], vec!["CharaChip/follower.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert!(
        scene.actor(-3).unwrap().through,
        "follower retains collision through=true"
    );

    let quads = scene
        .emit_draw_quads([32, 32], |path| {
            if path == "MapChip/base.png" {
                Ok([256, 32])
            } else {
                Ok([96, 128])
            }
        })
        .unwrap();
    let order: Vec<(&str, &str)> = quads
        .iter()
        .map(|q| {
            let kind = match q.layer {
                crate::render_scene::RenderLayer::MapTilePriority0 => "p0",
                crate::render_scene::RenderLayer::MapActorBelow { .. } => "b0",
                crate::render_scene::RenderLayer::MapInterleaved { sub_order, .. }
                    if sub_order >= 1_000_000 =>
                {
                    "p1"
                }
                crate::render_scene::RenderLayer::MapInterleaved { .. } => "b1",
                crate::render_scene::RenderLayer::MapActorAbove { .. } => "b2",
                crate::render_scene::RenderLayer::MapTilePriority2 => "p2",
                _ => "other",
            };
            let tex = match &q.texture {
                crate::render_scene::TextureRef::ImagePath(p) => p.as_str(),
                _ => "",
            };
            (kind, tex)
        })
        .collect();
    assert_eq!(
        order,
        vec![
            ("p0", "MapChip/base.png"),
            ("b0", "CharaChip/extinguisher.png"),
            ("b1", "CharaChip/normal_ev.png"),
            ("b1", "CharaChip/follower.png"),
            ("b1", "CharaChip/player.png"),
            ("p1", "MapChip/base.png"),
            ("b2", "CharaChip/above_ev.png"),
            ("p2", "MapChip/base.png"),
        ],
        "followers must share Player's Bucket 1 (MapEvent -> Follower -> Player -> Priority-1), not Bucket 0"
    );

    // When Player enters through=true (`route 38`), both Player and Follower move to Bucket 0.
    scene.player.through = true;
    let quads_through = scene
        .emit_draw_quads([32, 32], |path| {
            if path == "MapChip/base.png" {
                Ok([256, 32])
            } else {
                Ok([96, 128])
            }
        })
        .unwrap();
    let follower_layer = quads_through
        .iter()
        .find(|q| {
            q.texture == crate::render_scene::TextureRef::ImagePath("CharaChip/follower.png".into())
        })
        .unwrap()
        .layer;
    assert!(matches!(
        follower_layer,
        crate::render_scene::RenderLayer::MapActorBelow { .. }
    ));
}

#[test]
fn wave6_route44_and_290_0x321_keep_party_slot1_synced_across_op270() {
    use wolf_data::database::{Database, DatabaseRow, DatabaseType};

    let mut world = WorldState::new();
    let mut types = Vec::new();
    for _ in 0..8 {
        types.push(DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000],
            rows: vec![],
        });
    }
    types.push(DatabaseType {
        span: Span::new(0, 0),
        tag: 100_000,
        extra: None,
        fields: vec![2000],
        rows: vec![
            DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("CharaChip/aki_f.png")],
            },
            DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws("CharaChip/aki_m.png")],
            },
        ],
    });
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types,
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();

    let map = sample_map(6, 6, 1, vec![]);
    let mut scene = MapScene::load(1, &map, make_tileset(32), None, [2, 2], &world).unwrap();
    let mk_270 = |args: Vec<i32>, strs: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode: 270,
        args,
        indent: 0,
        strings: strs.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // Initial default slot 1 = Aki-F
    scene
        .execute_party_command(
            &mk_270(vec![2, 1], vec!["CharaChip/aki_f.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/aki_f.png");

    // Switch player costume to Aki-M via `201 [-2] (route 44 [1])`
    let cmd_44 = RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![PLAYER_ACTOR_ID],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 2,
            routes: vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 44,
                args: vec![1],
            }],
        })),
        extension: None,
    };
    scene
        .execute_route_command(&cmd_44, &mut world, VarContext::default())
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/aki_m.png");
    assert_eq!(
        scene.party_characters.get(&1).map(|(g, _)| g.as_str()),
        Some("CharaChip/aki_m.png")
    );

    // Adding & removing a follower via `270 [2, 2]` / `270 [3]` must NOT revert player back to aki_f!
    scene
        .execute_party_command(
            &mk_270(vec![2, 2], vec!["CharaChip/misao_ghost$.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/aki_m.png");
    scene
        .execute_party_command(
            &mk_270(vec![3], vec!["CharaChip/misao_ghost$.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/aki_m.png");
    assert_eq!(scene.actor(-3).unwrap().graphic, "");

    // Switch player graphic via `290 0x321` -> `270 [4]` compact & `270 [3]` see updated slot 1!
    scene.execute_character_effect_290(
        0x321,
        &[0x321, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
        "CharaChip/aki_uniform.png",
        VarContext::default(),
    );
    scene
        .execute_party_command(&mk_270(vec![4], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/aki_uniform.png");
    scene
        .execute_party_command(
            &mk_270(vec![3], vec!["CharaChip/aki_uniform.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.player.graphic, "");
}

#[test]
fn wave7_op280_shake_bitfields_op173_delayed_erase_actor_prop_0_to_3_and_legacy_serde() {
    let mut world = WorldState::new();
    let ev0 = MapEvent {
        span: Span::new(0, 0),
        id: 0,
        name: ws("ev0"),
        x: 2,
        y: 2,
        pages: vec![make_page(0, 0, 0, 0, 2)],
    };
    let map = sample_map(8, 8, 3, vec![ev0]);
    let mut scene = MapScene::load(1, &map, make_tileset(32), None, [1, 1], &world).unwrap();
    let raw = |opcode: u32, args: Vec<i32>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: Vec::new(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1. op=280 native bitfields (`GamePro.exe 0x4bd130`/`0x4a6dd0`):
    //    mode=0 (horiz), speed=4, power=3 (`amp=8`), duration=3 (`remaining=4`).
    scene
        .execute_map_effect_command(&raw(280, vec![0x043, 3]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.screen_shake.power, 8);
    assert_eq!(scene.screen_shake.remaining_ticks, 4);
    let off_h = scene.screen_shake_offset();
    assert_ne!(off_h[0], 0.0);
    assert_eq!(off_h[1], 0.0);

    // Concurrent vertical shake: mode=1, speed=4, power=2 (`amp=4`), duration=4 (`remaining=5`).
    scene
        .execute_map_effect_command(&raw(280, vec![0x142, 4]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.screen_shake.power, 8);
    assert_eq!(scene.screen_shake.vertical_power, 4);
    assert_eq!(scene.screen_shake.vertical_remaining_ticks, 5);
    let off_hv = scene.screen_shake_offset();
    assert_ne!(off_hv[0], 0.0);
    assert_ne!(off_hv[1], 0.0);

    // Mode 2 (`0x200`) immediately stops BOTH horizontal and vertical shakes.
    scene
        .execute_map_effect_command(&raw(280, vec![0x200, 10]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.screen_shake_offset(), [0.0, 0.0]);
    assert!(!scene.screen_shake.is_active());

    // `args=[0, 0]` (`duration == 0`) sets `remaining = 1` (1 tick, NEVER infinite!).
    scene
        .execute_map_effect_command(&raw(280, vec![0, 0]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.screen_shake.remaining_ticks, 1);
    assert!(scene.screen_shake.is_active());
    scene.screen_shake.tick();
    assert!(!scene.screen_shake.is_active());
    assert_eq!(scene.screen_shake_offset(), [0.0, 0.0]);

    // 2. op=173 delayed erase (`delay_frames = 3`): stays active for 2 ticks, erases on tick 3.
    assert!(!scene.schedule_erase_event(0, 3).unwrap());
    assert!(!scene.events[&0].actor.erased);
    let eff1 = scene
        .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
        .unwrap();
    assert!(eff1.is_empty());
    assert!(!scene.events[&0].actor.erased);
    let eff2 = scene
        .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
        .unwrap();
    assert!(eff2.is_empty());
    assert!(!scene.events[&0].actor.erased);
    let eff3 = scene
        .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
        .unwrap();
    assert!(scene.events[&0].actor.erased);
    assert!(eff3.contains(&SceneEffect::EventErased {
        map_id: 1,
        event_id: 0
    }));

    // 3. `write_actor_prop` fields 0..=3 (full-tile X/Y and half-tile X/Y).
    scene.write_actor_prop(PLAYER_ACTOR_ID, 0, 4, &mut world);
    scene.write_actor_prop(PLAYER_ACTOR_ID, 1, 5, &mut world);
    assert_eq!(scene.player.position, [8, 10]);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][0], 4);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][1], 5);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][2], 8);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][3], 10);
    scene.write_actor_prop(PLAYER_ACTOR_ID, 2, 7, &mut world);
    scene.write_actor_prop(PLAYER_ACTOR_ID, 3, 9, &mut world);
    assert_eq!(scene.player.position, [7, 9]);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][2], 7);
    assert_eq!(world.actor_props[&PLAYER_ACTOR_ID][3], 9);

    // 4. `#316` legacy JSON deserialization for `ScreenShakeState` and `MapScene`.
    let legacy_shake: ScreenShakeState =
        serde_json::from_str(r#"{"power":4,"remaining_ticks":2,"continuous":false,"speed":1}"#)
            .unwrap();
    assert_eq!(legacy_shake.vertical_power, 0);
    assert_eq!(legacy_shake.vertical_remaining_ticks, 0);
    let mut scene_json = serde_json::to_value(&scene).unwrap();
    scene_json.as_object_mut().unwrap().remove("pending_erases");
    scene_json.as_object_mut().unwrap().remove("parallax");
    let restored: MapScene = serde_json::from_value(scene_json).unwrap();
    assert!(restored.pending_erases.is_empty());
    assert!(restored.parallax.path.is_empty());
    assert_eq!(restored.parallax.parallax_id, -1);
}

#[test]
fn wave8_map_parallax_load_scroll_sync_dynamic_sys66_and_direction_channels() {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    // 1. Build SysDB[0] (Map settings) + SysDB[13] (遠景 table) covering all 4 modes (-1, -2, -3, >=0)
    let mut world = WorldState::new();
    let make_row = |ints: Vec<i32>, strs: Vec<&str>| DatabaseRow {
        span: Span::new(0, 0),
        integers: ints,
        strings: strs.into_iter().map(ws).collect(),
    };
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![],
        rows: vec![],
    };
    let mut types: Vec<DatabaseType> = (0..14).map(|_| empty_type()).collect();
    // SysDB[0]: fields [2000, 1000, 1001, 1002, 1003, 2001, 2002, 2003]
    types[0] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000, 1000, 1001, 1002, 1003, 2001, 2002, 2003],
        rows: vec![
            // Map 0: -3 inline 4-line spec (`詩穗梨逃亡` pattern)
            make_row(
                vec![-1, -1, 0, -3],
                vec!["Map0.mps", "", "", "Picture/bg1.png\r\n8\r\n-16\r\n0"],
            ),
            // Map 1: -2 keep previous
            make_row(vec![-1, -1, 0, -2], vec!["Map1.mps", "", "", ""]),
            // Map 2: row 0 in SysDB[13] (`Imouto! Life` / `ぐれいてすとキャッピー` pattern)
            make_row(vec![-1, -1, 0, 0], vec!["Map2.mps", "", "", ""]),
            // Map 3: -1 none
            make_row(vec![-1, -1, 0, -1], vec!["Map3.mps", "", "", ""]),
        ],
    };
    // SysDB[13]: fields [2000, 1000, 1001, 1002]
    types[13] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000, 1000, 1001, 1002],
        rows: vec![make_row(vec![-8, 0, 2], vec!["cg/bg_001.jpg"])],
    };
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types,
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();

    // Load Map 0 (-3 inline)
    let mut p0 = MapParallaxState::load_for_map(0, &world, None);
    assert_eq!(p0.path, "Picture/bg1.png");
    assert_eq!((p0.scroll_x, p0.scroll_y, p0.map_sync), (8, -16, 0));
    p0.image_size = [64, 64];
    p0.sync_to_world(&mut world);
    assert_eq!(world.systems.number(66), -3);
    assert_eq!(world.systems.number(67), 8);
    assert_eq!(world.systems.number(68), -16);
    assert_eq!(world.systems.string(30), "Picture/bg1.png");

    // Tick once -> acc_x = +8 (+1px), acc_y = -16 mod 512 = 496 (62px -> start_y = -2)
    p0.tick();
    let mut quads = Vec::new();
    p0.emit_quads([64, 64], [0, 0], &mut |_| Ok([64, 64]), &mut quads);
    assert_eq!(
        quads.len(),
        4,
        "shifted 64x64 tile covers 2x2 across 64x64 viewport"
    );
    assert!(
        quads
            .iter()
            .all(|q| q.layer == crate::render_scene::RenderLayer::MapParallax)
    );

    // Map 1 (-2) preserves p0 including accumulators!
    let p1 = MapParallaxState::load_for_map(1, &world, Some(&p0));
    assert_eq!(p1, p0);

    // Map 2 (SysDB[13] row 0): map_sync = 2 -> camera X=+20 shifts parallax by -10px!
    let mut p2 = MapParallaxState::load_for_map(2, &world, Some(&p1));
    assert_eq!(p2.path, "cg/bg_001.jpg");
    assert_eq!((p2.scroll_x, p2.scroll_y, p2.map_sync), (-8, 0, 2));
    p2.sync_to_world(&mut world);
    let mut sync_quads = Vec::new();
    p2.emit_quads([64, 64], [20, 0], &mut |_| Ok([64, 64]), &mut sync_quads);
    assert_eq!(sync_quads.len(), 2);
    match sync_quads[0].geometry {
        crate::render_scene::QuadGeometry::Rect { x, y, .. } => {
            assert!(
                (x - (-10.0)).abs() < 1e-4,
                "expected -10px half-speed camera sync, got {x}"
            );
            assert!((y - 0.0).abs() < 1e-4);
        }
        _ => panic!("expected rect"),
    }

    // Dynamic runtime Sys[66] = -1 clears parallax cleanly
    world.systems.set_number(66, -1);
    p2.sync_from_world(&mut world);
    assert!(p2.path.is_empty());
    assert_eq!(world.systems.string(30), "");

    // Map 3 (-1) disables parallax
    let p3 = MapParallaxState::load_for_map(3, &world, Some(&p1));
    assert!(p3.path.is_empty());

    // 2. Verify native WOLF cardinal channel order `[2]=Up(8), [3]=Down(2), [4]=Left(4), [5]=Right(6)`
    for (idx, expected) in [(2usize, 8i16), (3, 2), (4, 4), (5, 6)] {
        let mut inp = InputState::default();
        inp.logical.directions[idx] = i32::from(expected);
        assert_eq!(
            desired_player_direction(&inp, InputPolicy::default(), 4),
            expected,
            "directions[{idx}] must map to numpad dir {expected}"
        );
    }
}
