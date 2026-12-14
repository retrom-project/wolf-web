use super::*;

#[test]
fn passability_respects_16_and_32_slots_directional_star_and_counter() {
    let world = WorldState::new();

    // WOLF 2.x 16-slot tileset: base tile 1 is at slot index 17
    let mut ts2 = make_tileset(WOLF2_TILESET_SLOTS);
    ts2.flags[17] = 0x0F; // blocked base tile 1
    ts2.flags[18] = 0x200; // star pass-through on base tile 2
    ts2.flags[19] = 0x80; // counter tile on base tile 3

    let mut map = sample_map(4, 4, 2, vec![]);
    // Layer 0 tile (1, 1) = base tile 1 (blocked); Layer 1 tile (1, 1) = base tile 2 (star)
    map.tiles.as_mut().unwrap()[5] = 1;
    map.tiles.as_mut().unwrap()[21] = 2;
    // Layer 0 tile (2, 1) = counter tile 3
    map.tiles.as_mut().unwrap()[(2 * 4) + 1] = 3;

    let scene = MapScene::load(0, &map, ts2, None, [0, 1], &world).unwrap();
    // Star on layer 1 defers to layer 0's blocked tile -> impassable
    assert!(!scene.passable_direction(2, 2, false, 0, 2));
    // Empty layer 0 tile (0, 1) is passable
    assert!(scene.passable_direction(0, 2, false, 0, 2));
    // Quadrant-blocked 0x20 tile check: `8=TL, 4=TR, 2=BL, 1=BR` indexed by `(sample_x%2, sample_y%2)`
    // where `sample_y = y2 + 1` selects `ty = sample_y / 2`.
    let mut ts_q = make_tileset(WOLF2_TILESET_SLOTS);
    ts_q.flags[17] = 0x20 | 0x04; // Top-Right quadrant (`sample_x%2=1, sample_y%2=0`) blocked
    let mut map_q = sample_map(4, 4, 1, vec![]);
    map_q.tiles.as_mut().unwrap()[5] = 1;
    let scene_q = MapScene::load(0, &map_q, ts_q, None, [0, 0], &world).unwrap();
    assert!(!scene_q.passable_direction(2, 1, true, 0, 1)); // sample_x=3 (odd), sample_y=2 (even, top of ty=1) -> bit 4 blocked
    assert!(scene_q.passable_direction(2, 2, true, 0, 1)); // sample_y=3 (odd, bottom of ty=1) -> bits 2 & 1 clear -> passable!
    // Counter tile check
    assert!(scene.is_counter_tile(2, 1));
    assert!(!scene.is_counter_tile(0, 1));
}

#[test]
fn tile_242_replaces_rectangle_and_recomputes_autotile_seams() {
    let world = WorldState::new();
    let ts3 = make_tileset(WOLF3_TILESET_SLOTS);
    let mut map = sample_map(4, 3, 2, vec![]);
    map.tiles = Some(vec![100_000; 24]);
    let mut scene = MapScene::load(0, &map, ts3, None, [0, 0], &world).unwrap();

    // Single isolated autotile (group 2 = tile number 1) -> 200_000
    scene.replace_tiles_rect(1, 1, 1, 1, 1, 1).unwrap();
    assert_eq!(scene.tile_word(0, 1, 1), Some(200_000));
    // Place neighbor right at (2, 1) -> seams update both cells
    scene.replace_tiles_rect(1, 2, 1, 1, 1, 1).unwrap();
    assert_eq!(scene.tile_word(0, 1, 1), Some(200_202));
    assert_eq!(scene.tile_word(0, 2, 1), Some(202_020));
    // Fill whole 4x3 map with group 2 -> all interior 204_444 (map edges count as connected)
    scene.replace_tiles_rect(1, 0, 0, 4, 3, 1).unwrap();
    assert!(
        scene.tiles.as_ref().unwrap()[..12]
            .iter()
            .all(|&w| w == 204_444)
    );
    // Carve center (1, 1) with base tile 0 (slot 32) -> (0,0) gets inner corner 204_443
    scene.replace_tiles_rect(1, 1, 1, 1, 1, 32).unwrap();
    assert_eq!(scene.tile_word(0, 1, 1), Some(0));
    assert_eq!(scene.tile_word(0, 0, 0), Some(204_443));
}

#[test]
fn page_reselection_retention_counter_trigger_and_quad_emission() {
    let mut world = WorldState::new();
    let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
    ts.flags[33] = 0x80; // base tile 1 is a counter tile

    let p0 = make_page(0, 0, 0, 0, 2); // always active, down (WOLF numpad 2)
    let mut p1 = make_page(0, (2 << 4) | 1, 2_000_001, 5, 8); // V[1] == 5, up (WOLF numpad 8)
    p1.page_transfer = Some(0x01); // retain direction & frame from previous page!

    let ev = MapEvent {
        span: Span::new(0, 0),
        id: 7,
        name: ws("Shopkeeper"),
        x: 3,
        y: 1,
        pages: vec![p0, p1],
    };
    let mut map = sample_map(6, 4, 1, vec![ev]);
    // Put counter tile at (2, 1) between player (1, 1) facing right (6) and Shopkeeper (3, 1)
    map.tiles.as_mut().unwrap()[(2 * 4) + 1] = 1;

    let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();
    scene.player.direction = 6; // facing right toward counter (2,1) and event (3,1)
    assert_eq!(scene.actor(7).unwrap().active_page, Some(0));
    assert_eq!(scene.actor(7).unwrap().direction, 2);

    // Counter tile reach-over triggers event 7!
    let trig = scene.scan_decide_trigger().unwrap();
    assert_eq!(trig.event_id, 7);
    assert_eq!(trig.page_index, 0);

    // Set V[1] = 5 and reselect -> switches to page 1 while retaining direction 2!
    world.globals.set_number(1, 5);
    scene.reselect_all_pages(&world, true).unwrap();
    assert_eq!(scene.actor(7).unwrap().active_page, Some(1));
    assert_eq!(scene.actor(7).unwrap().direction, 2);

    // Emit pure GPU DrawQuads via tile_actor without CPU pixel blitting
    let quads = scene
        .emit_draw_quads([192, 128], |path| {
            if path.contains("base") {
                Ok([256, 256])
            } else {
                Ok([96, 128])
            }
        })
        .unwrap();
    assert!(!quads.is_empty());
}

#[test]
fn route_201_jump_arc_camera_281_and_pathfinding() {
    let mut world = WorldState::new();
    let ts = make_tileset(WOLF3_TILESET_SLOTS);
    let map = sample_map(12, 10, 1, vec![]);
    let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();

    // Jump arc formula check (9F16E0)
    let jump = JumpState {
        total_ticks: 20,
        remaining_ticks: 10,
        from_quarters: [0, 0],
        to_quarters: [128, 0],
    };
    assert_eq!(jump.vertical_offset_pixels(32, 0), 60);

    // 201 route: step right + jump (1, 0) + SE 4
    let route_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![PLAYER_ACTOR_ID],
        indent: 0,
        strings: vec![],
        terminator: 1,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 0x04, // wait bit
            routes: vec![
                RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 2, // right
                    args: vec![],
                },
                RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 46, // SE row 4 (IDA WOLF route opcode 46)
                    args: vec![4],
                },
            ],
        })),
        extension: None,
    };
    scene
        .execute_route_command(&route_cmd, &mut world, VarContext::default())
        .unwrap();
    assert!(!scene.wait_for_move_complete());

    let mut saw_se = false;
    for _ in 0..30 {
        let effects = scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
        if effects.contains(&SceneEffect::PlayRouteSe(4)) {
            saw_se = true;
        }
    }
    assert!(saw_se);
    assert!(scene.wait_for_move_complete());
    assert_eq!(scene.player.position, [6, 4]); // moved 1 full tile (+2 half-tiles) right

    // 281 camera lock + scroll
    let lock_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 281,
        args: vec![4, 1, 0, 16],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    scene
        .execute_camera_command(&lock_cmd, &world, VarContext::default())
        .unwrap();
    let before_x = scene.camera.position[0];
    scene.update_camera([320, 240]);
    scene.update_camera([320, 240]);
    assert_eq!(scene.camera.position[0], before_x + 32);

    // Bounded A* pathfinding finds clear 3-step path from tile (2,2) -> (5,2)
    let path = scene
        .find_path(PLAYER_ACTOR_ID, [4, 4], [5, 2], false, true, false)
        .unwrap();
    assert_eq!(path.len(), 3);
    assert_eq!(path.back(), Some(&[5, 2]));
}

#[test]
fn game_config_flags_page_direction_and_base_tile_zero_passability() {
    let world = WorldState::new();
    // Configure Game.dat bytes:
    // [0]=32px, [1]=4 dirs, [7]=5 patterns (standing frame 2!),
    // [8]=0 (half-tile step_width=1), [36]=1 (collision checks only layer 0)
    let mut cfg_bytes = vec![0u8; 40];
    cfg_bytes[0] = 32;
    cfg_bytes[1] = 4;
    cfg_bytes[7] = 5;
    cfg_bytes[8] = 0; // half-tile mode!
    cfg_bytes[36] = 1; // collision layer limit = 1
    let cfg = GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: cfg_bytes,
        string_count: 8,
        title: ws("T"),
        decrypt_key_len: 0,
        font: ws(""),
        fallback_fonts: vec![],
        default_character_graphic: ws("CharaChip/p.png"),
        extra_strings: vec![],
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words: vec![0; 48],
        internal_offsets: [0, 0],
        opaque_tail: vec![],
        opaque_tail_span: Span::new(0, 0),
    };

    // Page with direction=4 (left), flags = 0x01 (step_anim) | 0x20 (half_height), NO 0x02 (walk_anim)
    let mut p = make_page(0, 0, 0, 0, 4);
    p.flags = 0x01 | 0x20;
    let ev = MapEvent {
        span: Span::new(0, 0),
        id: 1,
        name: ws("NPC"),
        x: 1,
        y: 1,
        pages: vec![p],
    };
    let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
    // Base tile 0 (word=0 -> slot 32) is passable (0); base tile 1 (word=1 -> slot 33) is blocked (0x0F).
    ts.flags[32] = 0;
    ts.flags[33] = 0x0F;

    let mut map = sample_map(4, 4, 2, vec![ev]);
    // Layer 0 tile (2,2) = base tile 1 (blocked); Layer 1 tile (2,2) = base tile 0 (word=0, opaque passable!)
    map.tiles.as_mut().unwrap()[2 * 4 + 2] = 1;
    map.tiles.as_mut().unwrap()[16 + 2 * 4 + 2] = 0;

    // With GameConfig (collision_layer_limit=1), layer 1 is ignored -> blocked by layer 0!
    let scene_cfg = MapScene::load(0, &map, ts.clone(), Some(&cfg), [0, 0], &world).unwrap();
    assert_eq!(scene_cfg.patterns, 5);
    assert_eq!(scene_cfg.player.frame, 2); // 5-pattern standing frame = 2
    assert_eq!(scene_cfg.player.step_width(), 1); // config[8] == 0 -> half-tile
    assert_eq!(scene_cfg.collision_layer_limit, 1);
    let npc = scene_cfg.actor(1).unwrap();
    assert_eq!(npc.direction, 4); // numpad left preserved (not remapped!)
    assert!(npc.step_anim); // 0x01 = stationary anim
    assert!(!npc.walk_anim); // 0x02 unset = no walk anim
    assert!(npc.half_height); // 0x20 = half_height
    assert_eq!(npc.step_width(), 1); // reset from config[8]
    assert!(!scene_cfg.passable_direction(4, 4, false, 0, 2));

    // Without config (collision_layer_limit=2), layer 1 base tile 0 (word=0, slot=32) does NOT defer down
    // to layer 0's blocked tile (only word=100_000 slot=0 defers down!) -> passable!
    let scene_two_layers = MapScene::load(0, &map, ts.clone(), None, [0, 0], &world).unwrap();
    assert_eq!(scene_two_layers.player.step_width(), 2); // default full-tile
    assert!(scene_two_layers.passable_direction(4, 4, false, 0, 2));

    // Replacing layer 1 tile (2,2) with autotile slot 0 (word=100_000 -> index=0) DOES defer down -> blocked!
    let mut map_transparent = map.clone();
    map_transparent.tiles.as_mut().unwrap()[16 + 2 * 4 + 2] = 100_000;
    let scene_trans = MapScene::load(0, &map_transparent, ts, None, [0, 0], &world).unwrap();
    assert!(!scene_trans.passable_direction(4, 4, false, 0, 2));
}

#[test]
fn milestone2_chip_240_241_party_270_shake_280_camera_281_and_124_queries() {
    let mut world = WorldState::new();
    let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
    // Set terrain tag = 7 on base tile 0 (slot 32)
    ts.tags[32] = 7;
    // Set base tile 1 (slot 33) impassable
    ts.flags[33] = 0x0F;

    let ev = MapEvent {
        span: Span::new(0, 0),
        id: 5,
        name: ws("Guard"),
        x: 3,
        y: 2,
        pages: vec![make_page(0, 0, 0, 0, 2)],
    };
    let mut map = sample_map(8, 8, 2, vec![ev]);
    map.tiles.as_mut().unwrap()[2 * 8 + 4] = 1; // blocked base tile 1 at (4, 2)
    let mut scene = MapScene::load(7, &map, ts, None, [1, 1], &world).unwrap();
    let raw = |opcode: u32, args: Vec<i32>, strings: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1. 240 Chip override (literal tile 9 -> 9 + (32 - 8) = slot 33) & 241 ChipSet pending swap
    scene
        .execute_chip_override_command(
            &raw(240, vec![9, 0x00, 0], vec![]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.tileset.flags[33] & 0x0F, 0); // now passable
    scene
        .execute_tileset_change_command(&raw(241, vec![3], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.pending_tileset_id, Some(3));

    // 2. 270 Party (mode 2 = replace, 1-based slots: slot 1 -> player, slot 2 -> follower -3)
    scene
        .execute_party_command(
            &raw(270, vec![2, 1], vec!["CharaChip/p1.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    scene
        .execute_party_command(
            &raw(270, vec![2, 2], vec!["CharaChip/p2.png"]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/p1.png");
    assert_eq!(scene.actor(-3).unwrap().graphic, "CharaChip/p2.png");
    // 201 on absent event ID is a safe no-op
    let mut absent_201 = raw(201, vec![999, 0], vec![]);
    absent_201.movement = Some(Box::new(MoveData {
        unknown: [0; 5],
        flags: 0,
        routes: vec![],
    }));
    scene
        .execute_route_command(&absent_201, &mut world, VarContext::default())
        .unwrap();

    // 3. 280 MapEffect deterministic screen shake
    scene
        .execute_map_effect_command(
            &raw(280, vec![0, 3, 2, 6], vec![]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    let mut saw_nonzero_shake = false;
    for _ in 0..8 {
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
        if scene.screen_shake_offset() != [0.0, 0.0] {
            saw_nonzero_shake = true;
        }
    }
    assert!(saw_nonzero_shake);
    assert_eq!(scene.screen_shake_offset(), [0.0, 0.0]); // decayed to 0

    // 4. 281 packed camera lock/unlock modes (lock XY = 2, unlock = 3)
    scene
        .execute_camera_command(&raw(281, vec![0x02], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.camera.lock_mask, 3);
    scene
        .execute_camera_command(&raw(281, vec![0x03], vec![]), &world, VarContext::default())
        .unwrap();
    assert_eq!(scene.camera.lock_mask, 0);

    // 5. IDA query_actor (0..=17) & sync_actor_props_to_world (9_180_000..9_180_009)
    assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 0).unwrap(), 1); // tile X
    assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 1).unwrap(), 1); // tile Y
    assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 8).unwrap(), 0); // shadow_graphic (sel 8)
    assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 26).unwrap(), 255); // opacity (sel 26)
    assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 9).unwrap(), 7); // terrain tag
    assert_eq!(scene.query_actor(5, 10).unwrap(), 5); // event's own ID (CE266@8)
    assert_eq!(scene.query_actor(5, 12).unwrap(), 1); // active page (1-based)
    assert_eq!(scene.query_actor(5, 17).unwrap(), 0); // stationary
    scene.sync_actor_props_to_world(&mut world);
    assert_eq!(
        world
            .resolve_operand(9_180_000, VarContext::default())
            .unwrap(),
        1
    );
    assert_eq!(
        world
            .actor_graphics
            .get(&PLAYER_ACTOR_ID)
            .map(String::as_str),
        Some("CharaChip/p1.png")
    );

    // 6. query_tile_124 selectors (tag, event_at_pos, tile passability, tile+event passability)
    assert_eq!(scene.query_tile_124(0x2000, 1, 1), 7); // selector 0: terrain tag
    assert_eq!(scene.query_tile_124(0x0001_2000, 3, 2), 5); // selector 1: event 5 at (3, 2)
    assert_eq!(scene.query_tile_124(0x0002_2000, 3, 2), 0); // selector 2: tile passable (tiles only per IDA)
    // IDA `0x9FBCFF`: selector 3 returns tile+event passability (`0` = passable, `1` = blocked), NOT event ID!
    assert_eq!(scene.query_tile_124(0x0003_2000, 3, 2), 1); // blocked by solid event 5 at (3, 2)
    assert_eq!(scene.query_tile_124(0x0003_2000, 1, 1), 0); // passable open tile
}

#[test]
fn transfer_130_handles_player_map_change_half_tile_preset_and_event_relocation() {
    use wolf_data::{Database, DatabaseRow, DatabaseType};
    let raw = |opcode: u32, args: Vec<i32>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };

    let mut world = WorldState::new();
    // Populate SysDB type 7 (registered preset places): row 0 = startup, row 3 = (map=4, x=17, y=18)
    let mut types = Vec::new();
    for _ in 0..7 {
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
        fields: vec![1000, 1001, 1002],
        rows: (0..=3)
            .map(|row_idx| DatabaseRow {
                span: Span::new(0, 0),
                integers: if row_idx == 3 {
                    vec![4, 17, 18]
                } else {
                    vec![0, 1, 1]
                },
                strings: vec![],
            })
            .collect(),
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

    let npc = MapEvent {
        span: Span::new(0, 0),
        id: 5,
        name: ws("NPC"),
        x: 3,
        y: 2,
        pages: vec![make_page(0, 0, 0, 0, 2)],
    };
    let map = sample_map(6, 5, 1, vec![npc]);
    let mut scene = MapScene::load(
        0,
        &map,
        make_tileset(WOLF3_TILESET_SLOTS),
        None,
        [1, 1],
        &world,
    )
    .unwrap();

    // 1. Player transfer to map 1 at full tile (7, 4), flags=0 -> half-tiles (14, 8)
    let req = scene
        .execute_transfer_command(
            &raw(130, vec![-1, 7, 4, 1, 0]),
            &world,
            VarContext::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(req.map_id, 1);
    assert_eq!([req.x_half_tiles, req.y_half_tiles], [14, 8]);

    // 2. Player transfer with flags=1 (precise half-tiles) + optional facing direction 8
    let req_half = scene
        .execute_transfer_command(
            &raw(130, vec![-1, 19, 20, 9, 1, 8]),
            &world,
            VarContext::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(req_half.map_id, 9);
    assert_eq!([req_half.x_half_tiles, req_half.y_half_tiles], [19, 20]);
    assert_eq!(req_half.direction, Some(8));

    // 3. Registered preset place (-10001, row 3) -> SysDB type 7 row 3 (map=4, tile 17,18 -> half 34,36)
    let req_preset = scene
        .execute_transfer_command(
            &raw(130, vec![-10_001, 3, 0, 0, 0]),
            &world,
            VarContext::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(req_preset.map_id, 4);
    assert_eq!([req_preset.x_half_tiles, req_preset.y_half_tiles], [34, 36]);

    // 3b. Pre-2.0 / 1.x legacy 2-arg preset teleport (-10001, row 3) without trailing zero args (#51)
    let req_preset_2arg = scene
        .execute_transfer_command(&raw(130, vec![-10_001, 3]), &world, VarContext::default())
        .unwrap()
        .unwrap();
    assert_eq!(req_preset_2arg.map_id, 4);
    assert_eq!(
        [req_preset_2arg.x_half_tiles, req_preset_2arg.y_half_tiles],
        [34, 36]
    );

    // 4. Event relocation (event 5 -> tile 4,3) moves NPC on current map without overwriting pending_transfer
    scene.pending_transfer = None;
    let ev_res = scene
        .execute_transfer_command(
            &raw(130, vec![5, 4, 3, -1, 0]),
            &world,
            VarContext::default(),
        )
        .unwrap();
    assert!(ev_res.is_none());
    assert!(scene.pending_transfer.is_none());
    assert_eq!(scene.events[&5].actor.position, [8, 6]);

    // 5. 290 Character Effect `0x321` changes player/event graphic; `0x61` updates height_offset
    scene.execute_character_effect_290(
        0x321,
        &[0x321, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
        "CharaChip/chara_aki_f_taiki.png",
        VarContext::default(),
    );
    assert_eq!(scene.player.graphic, "CharaChip/chara_aki_f_taiki.png");
    scene.execute_character_effect_290(
        0x61,
        &[0x61, 0, 5, 0, -14, 0, 0],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.events[&5].actor.height_offset, -14);
}

#[test]
fn stationary_event_touch_trigger_fires_without_movement_and_respects_jump() {
    let world = WorldState::new();
    let mut page = make_page(0, 0, 0, 0, 2);
    page.conditions.trigger = 4; // Event Touch
    let ev = MapEvent {
        span: Span::new(0, 0),
        id: 10,
        name: ws("TouchEv"),
        x: 4,
        y: 4,
        pages: vec![page],
    };
    let map = sample_map(10, 10, 1, vec![ev]);
    let mut scene = MapScene::load(
        1,
        &map,
        make_tileset(WOLF3_TILESET_SLOTS),
        None,
        [4, 4], // standing directly on event 10 (tile 4,4 -> half 8,8)
        &world,
    )
    .unwrap();
    scene.reselect_all_pages(&world, false).unwrap();

    // Stationary player standing directly on stationary trigger-4 event (e.g. after 130 teleport)
    assert!(!scene.player.moved_this_tick);
    assert!(!scene.events[&10].actor.moved_this_tick);
    let touches = scene.scan_touch_triggers();
    assert_eq!(
        touches,
        vec![TriggerEvent {
            event_id: 10,
            page_index: 0,
            trigger: 4,
        }]
    );

    // While player is jumping, touch triggers are suppressed (IDA 9F63E0)
    scene.player.jump = Some(JumpState {
        total_ticks: 10,
        remaining_ticks: 5,
        from_quarters: scene.player.render_quarters,
        to_quarters: scene.player.render_quarters,
    });
    assert!(scene.scan_touch_triggers().is_empty());

    // Trigger expansion on stationary trigger-4 event reaches adjacent tiles
    scene.player.jump = None;
    scene.player.position = [10, 8]; // 2 half-tiles right of (8,8)
    assert!(scene.scan_touch_triggers().is_empty());
    scene.events.get_mut(&10).unwrap().actor.trigger_expansion = [2, 0];
    assert_eq!(scene.scan_touch_triggers().len(), 1);
}

#[test]
fn route_opcodes_match_ida_table_jump_through_turn_and_4dir_facing() {
    let mut world = WorldState::new();
    let map = sample_map(10, 10, 1, vec![]);
    let mut scene = MapScene::load(
        1,
        &map,
        make_tileset(WOLF3_TILESET_SLOTS),
        None,
        [4, 4],
        &world,
    )
    .unwrap();
    // Default 4-direction sheet (`directions == 4`)
    assert_eq!(scene.directions, 4);
    let mk_rc = |opcode: u8, args: Vec<i32>| RouteCommand {
        span: Span::new(0, 0),
        opcode,
        args,
    };
    let route_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![PLAYER_ACTOR_ID],
        indent: 0,
        strings: vec![],
        terminator: 1,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 0x04,
            routes: vec![
                mk_rc(38, vec![]),     // Through ON (must set through=true, NOT above_player!)
                mk_rc(40, vec![]),     // Above player ON
                mk_rc(45, vec![180]),  // Opacity = 180
                mk_rc(21, vec![0, 0]), // Jump-in-place (must NOT turn diagonal dir 3!)
                mk_rc(13, vec![]),     // Face DR (diagonal 3 -> 4-dir fallback 2, never 3!)
                mk_rc(22, vec![]),     // Turn right 90° (2 -> 4)
                mk_rc(48, vec![]),     // Half-tile step_width = 1
                mk_rc(52, vec![]),     // Standing frame = 2
                mk_rc(28, vec![2_000_005, 10]), // V[5] = 10
                mk_rc(55, vec![2_000_005, 7]), // V[5] += 7 -> 17
            ],
        })),
        extension: None,
    };
    scene
        .execute_route_command(&route_cmd, &mut world, VarContext::default())
        .unwrap();
    for _ in 0..40 {
        let _ = scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert!(scene.wait_for_move_complete());
    assert!(scene.player.through);
    assert!(scene.player.above_player);
    assert_eq!(scene.player.opacity, 180);
    // 4-dir facing fallback kept cardinal direction (2 -> turn right -> 4), never diagonal 3!
    assert_eq!(scene.player.direction, 4);
    assert_eq!(scene.player.step_width, 1);
    assert_eq!(scene.player.frame, 2);
    assert_eq!(world.globals.number(5), 17);
}

#[test]
fn back_to_back_201_routes_apply_instant_opcodes_immediately_and_wait_flag_blocks() {
    let mut world = WorldState::new();
    let mut page = make_page(0, 0, 0, 0, 2);
    page.flags = 0x04; // direction_fix ON initially (matches Misao HD Ev 33!)
    let ev = MapEvent {
        span: Span::new(0, 0),
        id: 33,
        name: ws("Aki"),
        x: 4,
        y: 4,
        pages: vec![page],
    };
    let map = sample_map(10, 10, 1, vec![ev]);
    let mut scene = MapScene::load(
        3,
        &map,
        make_tileset(WOLF3_TILESET_SLOTS),
        None,
        [1, 1],
        &world,
    )
    .unwrap();
    scene.reselect_all_pages(&world, false).unwrap();
    assert!(scene.events[&33].actor.direction_fix);
    assert_eq!(scene.events[&33].actor.direction, 2);

    let mk_201 = |target: i32, flags: u8, ops: Vec<u8>| RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![target],
        indent: 0,
        strings: vec![],
        terminator: 1,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags,
            routes: ops
                .into_iter()
                .map(|opcode| RouteCommand {
                    span: Span::new(0, 0),
                    opcode,
                    args: vec![],
                })
                .collect(),
        })),
        extension: None,
    };

    // Same-tick back-to-back 201: `37` (direction_fix OFF) then `23` (TurnLeft90: 2->6)
    let (_, _, wait1) = scene
        .execute_route_command(&mk_201(33, 6, vec![37]), &mut world, VarContext::default())
        .unwrap();
    assert!(!wait1);
    assert!(!scene.events[&33].actor.direction_fix);

    let (_, _, wait2) = scene
        .execute_route_command(&mk_201(33, 6, vec![23]), &mut world, VarContext::default())
        .unwrap();
    assert!(!wait2);
    assert_eq!(scene.events[&33].actor.direction, 6);
    // Live actor_props immediately reflects the new direction (`9_1xx_xx6`) & shadow graphic (`9_1xx_xx5`)!
    assert_eq!(world.actor_props[&33][5], 0);
    assert_eq!(world.actor_props[&33][6], 6);

    // Multi-tick step with wait bit (`flags & 4`) sets `should_wait == true` until finished
    let (_, _, wait3) = scene
        .execute_route_command(
            &mk_201(PLAYER_ACTOR_ID, 4, vec![2]),
            &mut world,
            VarContext::default(),
        )
        .unwrap();
    assert!(wait3);
    assert!(!scene.wait_for_move_complete());

    // 8-direction ring rotation (45° per step for route opcodes 22 CW / 23 CCW):
    // diagonal `3` (DR) turns CCW `3 -> 6 -> 9 -> 8` and CW `8 -> 9 -> 6 -> 3`
    scene.directions = 8;
    scene.events.get_mut(&33).unwrap().actor.direction = 3;
    for expected in [6, 9, 8] {
        scene
            .execute_route_command(&mk_201(33, 6, vec![23]), &mut world, VarContext::default())
            .unwrap();
        assert_eq!(scene.events[&33].actor.direction, expected);
    }
    for expected in [9, 6, 3, 2, 1, 4, 7, 8] {
        scene
            .execute_route_command(&mk_201(33, 6, vec![22]), &mut world, VarContext::default())
            .unwrap();
        assert_eq!(scene.events[&33].actor.direction, expected);
    }
}

fn assert_cat1_290_tint_and_shake(scene: &mut MapScene, world: &mut WorldState) {
    // 0x01 Flash (IDA `0x99340B`): clamps RGB to `[-100, 100]` and scales by `2.55` (`cvttsd2si` -> 254), decaying over `dur=4` ticks
    scene.execute_character_effect_290(
        0x01,
        &[0x01, 4, 5, 0, 100, -100, -100],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.events[&5].actor.combined_tint(), [254, -254, -254]);
    for _ in 0..2 {
        scene
            .tick(world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert_eq!(scene.events[&5].actor.combined_tint(), [127, -127, -127]);
    for _ in 0..2 {
        scene
            .tick(world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert_eq!(scene.events[&5].actor.combined_tint(), [0, 0, 0]);

    // 0x21 Auto-Blink (IDA `0x993450`, triangle wave, RGB `[-100,100]*2.55`, period=4):
    // peaks at phase 0 and hits trough `[0,0,0]` at phase == period; `dur <= 0` stops.
    scene.execute_character_effect_290(
        0x21,
        &[0x21, 4, 5, 0, -255, -255, -255],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.events[&5].actor.combined_tint(), [-254, -254, -254]);
    for _ in 0..4 {
        scene
            .tick(world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert_eq!(scene.events[&5].actor.combined_tint(), [0, 0, 0]);
    scene.execute_character_effect_290(0x21, &[0x21, 0, 5, 0, 0, 0, 0], "", VarContext::default());
    assert!(scene.events[&5].actor.auto_flash.is_none());

    // 0x31 Auto-Flash (IDA `0x99347D`, sawtooth wave sharing pulse slot with `0x21`,
    // RGB `[-100,100]*2.55`): starts at `[254, -127, -127]`, decays linearly over 4 ticks; `dur <= 0` clears!
    scene.execute_character_effect_290(
        0x31,
        &[0x31, 4, 5, 0, 150, -50, -50],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.events[&5].actor.combined_tint(), [254, -127, -127]);
    for _ in 0..2 {
        scene
            .tick(world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert_eq!(scene.events[&5].actor.combined_tint(), [127, -63, -63]);
    scene.execute_character_effect_290(
        0x31,
        &[0x31, 0, 5, 0, 150, -50, -50],
        "",
        VarContext::default(),
    );
    assert!(scene.events[&5].actor.auto_flash.is_none());

    // 0x11 Character Shake: [0x11, leg=2, actor=-2, 0, dx=6, dy=0, count=3] produces non-zero offset & count=0 clears
    scene.execute_character_effect_290(
        0x11,
        &[0x11, 2, PLAYER_ACTOR_ID, 0, 6, 0, 3],
        "",
        VarContext::default(),
    );
    scene
        .tick(world, [320, 240], None, InputPolicy::default(), false)
        .unwrap();
    scene
        .tick(world, [320, 240], None, InputPolicy::default(), false)
        .unwrap();
    assert_ne!(scene.player.effect_offset_pixels()[0], 0);
    scene.execute_character_effect_290(
        0x11,
        &[0x11, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.player.effect_offset_pixels(), [0, 0]);
}

#[test]
fn cat1_290_character_effects_and_actor_screen_mask_round_trip() {
    let mut world = WorldState::new();
    let mut page = make_page(0, 0, 0, 0, 2);
    page.graphic.name = ws("CharaChip/npc.png");
    let ev = MapEvent {
        span: Span::new(0, 0),
        id: 5,
        name: ws("Npc5"),
        x: 2,
        y: 2,
        pages: vec![page],
    };
    let map = sample_map(8, 8, 1, vec![ev]);
    let mut scene = MapScene::load(
        1,
        &map,
        make_tileset(WOLF3_TILESET_SLOTS),
        None,
        [1, 1],
        &world,
    )
    .unwrap();
    scene.directions = 8;
    scene.patterns = 3; // 6 cols x 4 rows = 24 cells (for 0x51 cell 16/17 test)
    scene.player.graphic = "CharaChip/aki.png".into();
    scene.reselect_all_pages(&world, false).unwrap();

    assert_cat1_290_tint_and_shake(&mut scene, &mut world);

    // 0x61 Instant height offset (IDA `0x993572`: ignores `args[1]` duration) &
    // 0x71 Pixel Movement (IDA `0x9935C6 -> sub_9DB7E0`: collision-checked pixel move)
    let ev5_qx_before = scene.events[&5].actor.render_quarters[0];
    scene.execute_character_effect_290(0x61, &[0x61, 4, 5, 0, -8, 0, 0], "", VarContext::default());
    assert_eq!(scene.events[&5].actor.height_offset, -8); // immediate!
    scene.execute_character_effect_290(0x71, &[0x71, 4, 5, 0, 12, 0, 0], "", VarContext::default());
    assert_eq!(
        scene.events[&5].actor.render_quarters[0],
        ev5_qx_before + 12 * 4
    );

    // 0x51 Force fixed 1-based sprite cell (cell=16 on 6x4=24-cell 192x128 sheet -> idx=15 -> col=3, row=2 -> u=0.5, v=0.5)
    scene.execute_character_effect_290(
        0x51,
        &[0x51, 0, PLAYER_ACTOR_ID, 0, 16, 0, 0],
        "",
        VarContext::default(),
    );
    // 0x331 Overlay CharaChip layers: slot -1 behind, slot +1 front
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, PLAYER_ACTOR_ID, 0, -1, 0, 0],
        "CharaChip/aura_back.png",
        VarContext::default(),
    );
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, PLAYER_ACTOR_ID, 0, 1, 0, 0],
        "CharaChip/akame_front.png",
        VarContext::default(),
    );
    // 0x73 / 0x83 ScreenMask on events 0..=9999
    scene.set_actors_masked(5, 5, true);
    assert!(scene.events[&5].actor.masked);
    assert!(!scene.player.masked);

    // Serde round-trip preserves all active Cat 1 & mask state
    let json = serde_json::to_string(&scene).unwrap();
    let restored: MapScene = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.player.forced_cell, Some(16));
    assert_eq!(restored.player.overlay_graphics.len(), 2);
    assert_eq!(restored.events[&5].actor.height_offset, -8);
    assert_eq!(
        restored.events[&5].actor.render_quarters[0],
        ev5_qx_before + 12 * 4
    );
    assert!(restored.events[&5].actor.masked);

    let quads = restored
        .emit_draw_quads([320, 240], |path| {
            if path.starts_with("MapChip/") {
                Ok([256, 128])
            } else {
                Ok([192, 128])
            }
        })
        .unwrap();
    let names: Vec<&str> = quads
        .iter()
        .filter_map(|q| match &q.texture {
            TextureRef::ImagePath(p) => Some(p.as_str()),
            _ => None,
        })
        .collect();
    // Behind overlay strictly precedes base player quad, which strictly precedes front overlay!
    let pos_back = names
        .iter()
        .position(|&p| p == "CharaChip/aura_back.png")
        .unwrap();
    let pos_base = names
        .iter()
        .position(|&p| p == "CharaChip/aki.png")
        .unwrap();
    let pos_front = names
        .iter()
        .position(|&p| p == "CharaChip/akame_front.png")
        .unwrap();
    assert!(pos_back < pos_base && pos_base < pos_front);
    // Forced cell 16 (idx 15 on 6x4 grid => col 3, row 2 => u_min=0.5, v_min=0.5)
    let base_quad = quads
        .iter()
        .find(|q| matches!(&q.texture, TextureRef::ImagePath(p) if p == "CharaChip/aki.png"))
        .unwrap();
    assert!((base_quad.uv.u_min - 0.5).abs() < 1e-5);
    assert!((base_quad.uv.v_min - 0.5).abs() < 1e-5);
    // Event 5 quad carries masked == true
    let ev5_quad = quads
        .iter()
        .find(|q| matches!(&q.texture, TextureRef::ImagePath(p) if p == "CharaChip/npc.png"))
        .unwrap();
    assert!(ev5_quad.masked);

    // Clearing 0x51 with 0 and 0x331 slot 1 with "" restores normal state
    scene.execute_character_effect_290(
        0x51,
        &[0x51, 0, PLAYER_ACTOR_ID, 0, 0, 0, 0],
        "",
        VarContext::default(),
    );
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, PLAYER_ACTOR_ID, 0, 1, 0, 0],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.player.forced_cell, None);
    assert!(!scene.player.overlay_graphics.contains_key(&1));
    assert!(scene.player.overlay_graphics.contains_key(&-1));
}
