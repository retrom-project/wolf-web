use super::*;

fn build_milestone6_fixture() -> (Map, TileSet, GameConfig) {
    let mut ts = make_tileset(WOLF2_TILESET_SLOTS);
    // Base tile 1 (slot 17): 0x20 | 0x0C (Top-Left + Top-Right blocked, Bottom open)
    ts.flags[17] = 0x20 | 0x0C;
    // Base tile 2 (slot 18): 0x122 (Bottom-Left blocked)
    ts.flags[18] = 0x122;
    // Base tile 3 (slot 19): 0x028 (Top-Left blocked)
    ts.flags[19] = 0x028;

    // Event 1: move_type=1 WITH custom route (step UP, repeat, freq=0 continuous)
    let mut p_route = make_page(0, 0, 0, 0, 8);
    p_route.movement.move_type = 1;
    p_route.movement.move_frequency = 0;
    p_route.movement.move_speed = 6;
    p_route.route_flags = 1; // repeat
    p_route.routes = vec![RouteCommand {
        span: Span::new(0, 0),
        opcode: 3, // step UP
        args: vec![],
    }];
    // Event 2: move_type=1 WITH EMPTY routes (must stay fixed, NEVER wander!)
    let mut p_empty = make_page(0, 0, 0, 0, 2);
    p_empty.movement.move_type = 1;
    p_empty.movement.move_frequency = 0;
    p_empty.movement.move_speed = 6;
    // Event 3: move_type=3 (Approach Player)
    let mut p_approach = make_page(0, 0, 0, 0, 2);
    p_approach.movement.move_type = 3;
    p_approach.movement.move_frequency = 0;
    p_approach.movement.move_speed = 6;

    let ev1 = MapEvent {
        span: Span::new(0, 0),
        id: 1,
        name: ws("Pedestrian"),
        x: 5,
        y: 5,
        pages: vec![p_route],
    };
    let ev2 = MapEvent {
        span: Span::new(0, 0),
        id: 2,
        name: ws("DeskStudent"),
        x: 7,
        y: 5,
        pages: vec![p_empty],
    };
    let ev3 = MapEvent {
        span: Span::new(0, 0),
        id: 3,
        name: ws("Chaser"),
        x: 9,
        y: 2,
        pages: vec![p_approach],
    };

    let mut map = sample_map(12, 10, 1, vec![ev1, ev2, ev3]);
    let tiles = map.tiles.as_mut().unwrap();
    // Place 0x20|0x0C at (2, 2); 0x122 at (3, 4); 0x028 at (3, 5)
    tiles[2 * 10 + 2] = 1;
    tiles[3 * 10 + 4] = 2;
    tiles[3 * 10 + 5] = 3;

    // GameConfig with cfg[8]=0 (half-tile step), cfg[9]=0 (half-height=false)
    let mut cfg_bytes = vec![0u8; 40];
    cfg_bytes[0] = 32;
    cfg_bytes[1] = 4;
    cfg_bytes[7] = 3;
    cfg_bytes[8] = 0;
    cfg_bytes[9] = 0;
    let cfg = GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: cfg_bytes,
        string_count: 8,
        title: ws("T"),
        decrypt_key_len: 0,
        font: ws("F"),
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
    (map, ts, cfg)
}

#[test]
fn milestone6_move_type_enum_quadrant_y_parity_half_height_125_walk_and_camera_281_clamp() {
    let mut world = WorldState::new();
    let (map, ts, cfg) = build_milestone6_fixture();

    let mut scene = MapScene::load(0, &map, ts.clone(), Some(&cfg), [1, 2], &world).unwrap();
    assert!(!scene.player.half_height);
    assert_eq!(scene.player.step_width(), 1);
    // Autonomous custom route installed for Ev 1 (`forced == false`), NOT blocking `202`!
    assert!(
        scene.events[&1]
            .actor
            .route
            .as_ref()
            .is_some_and(|r| !r.forced)
    );
    assert!(scene.events[&2].actor.route.is_none());
    assert!(scene.wait_for_move_complete());

    // 1. Quadrant Y-parity check (`sample_y = y2 + 1`):
    // Tile (2,2) `0x20|0x0C` (TL+TR): top half (`y2=3, sample_y=4`) blocked, bottom (`y2=4, sample_y=5`) open!
    assert!(!scene.passable_direction(4, 3, false, 0, 1));
    assert!(scene.passable_direction(4, 4, false, 0, 1));
    // Seam (3,4) `0x122` (BL) + (3,5) `0x028` (TL): `y2=8` (BL of 3,4) and `y2=9` (TL of 3,5) blocked,
    // `y2=10` (BL of 3,5) open!
    assert!(!scene.passable_direction(6, 8, false, 0, 1));
    assert!(!scene.passable_direction(6, 9, false, 0, 1));
    assert!(scene.passable_direction(6, 10, false, 0, 1));

    // 2. Full-height player (`cfg[9] == 1`) initializes `half_height = true` and checks `to[1] - 1`
    let mut cfg_full = cfg.clone();
    cfg_full.configuration[9] = 1;
    let scene_full = MapScene::load(0, &map, ts, Some(&cfg_full), [1, 2], &world).unwrap();
    assert!(scene_full.player.half_height);
    // Stepping to `(4, 4)` (bottom of tile 2,2) with full height checks `(4, 3)` (top of 2,2 = blocked!)
    assert!(!scene_full.can_step(
        PLAYER_ACTOR_ID,
        [4, 5],
        [4, 4],
        8,
        StepCheckOptions {
            through: false,
            half_height: true,
            step_width: 1,
            avoid_events: false,
        },
    ));
    // Whereas half-height (`false`) CAN stand at `(4, 4)`!
    assert!(scene.can_step(
        PLAYER_ACTOR_ID,
        [4, 5],
        [4, 4],
        8,
        StepCheckOptions {
            through: false,
            half_height: false,
            step_width: 1,
            avoid_events: false,
        },
    ));

    // 3. Step simulation: Ev 1 walks UP along custom route, Ev 2 stays FIXED, Ev 3 approaches player!
    // Run 6 ticks so fast move_speed=6 Chaser steps noticeably left without yet blocking `[3, 4]`.
    let ev1_start_y = scene.events[&1].actor.position[1];
    let ev2_start = (
        scene.events[&2].actor.position,
        scene.events[&2].actor.direction,
    );
    let ev3_start_x = scene.events[&3].actor.position[0];
    for _ in 0..6 {
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert!(
        scene.events[&1].actor.position[1] < ev1_start_y,
        "move_type=1 route must step UP"
    );
    assert_eq!(
        (
            scene.events[&2].actor.position,
            scene.events[&2].actor.direction
        ),
        ev2_start,
        "move_type=1 with empty routes must stay fixed"
    );
    assert!(
        scene.events[&3].actor.position[0] < ev3_start_x,
        "move_type=3 must approach player"
    );

    // 4. `125` simulated directional input moves player when `player_mask` allows it,
    //    and is blocked when `op=126` sets `player_mask == 0x00` (`いつか見た夢` modal BanInput).
    let p_start = scene.player.position;
    let inp = InputState::default();
    let masked_with_sim = InputPolicy {
        player_mask: 0x00,
        simulated_buttons: 0x40, // Right
        ..InputPolicy::default()
    };
    scene
        .tick(&mut world, [320, 240], Some(&inp), masked_with_sim, true)
        .unwrap();
    assert_eq!(scene.player.position[0], p_start[0]);
    let allowed_with_sim = InputPolicy {
        simulated_buttons: 0x40, // Right
        ..InputPolicy::default()
    };
    scene
        .tick(&mut world, [320, 240], Some(&inp), allowed_with_sim, true)
        .unwrap();
    assert_eq!(scene.player.position[0], p_start[0] + 1);

    // 5. `281` camera scroll clamps to non-looping map bounds (`12*32 - 320 = 64`)
    let scroll_oob = RawCommand {
        span: Span::new(0, 0),
        opcode: 281,
        args: vec![0xF0, 15, 0], // mode 0, speed 15, +15 tiles (+480px)
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    scene
        .execute_camera_command(&scroll_oob, &world, VarContext::default())
        .unwrap();
    for _ in 0..20 {
        scene.update_camera([320, 240]);
    }
    assert_eq!(scene.camera.position[0], 64);
    assert_eq!(scene.camera.scroll_target, None);

    // 6. Checkpoint backward-compatibility (`#316`): ActiveRoute without `"forced"` deserializes cleanly
    let legacy_route_json = r#"{"commands":[],"cursor":0,"repeat":false,"skip_blocked":false,"wait_frames":0,"path_goal":null,"path_nodes":[]}"#;
    let legacy_route: ActiveRoute = serde_json::from_str(legacy_route_json).unwrap();
    assert!(!legacy_route.forced);
}

#[test]
fn wave2_standing_frame_half_tile_flags_route58_camera281_offset_and_legacy_serde() {
    let mut world = WorldState::new();
    let ts = make_tileset(WOLF3_TILESET_SLOTS);
    // Event 1: page.flags = 0xC0 (0x40 -0.5Y & 0x80 -0.5X) and initial page.graphic.frame = 0
    let mut p0 = make_page(0, 0, 0, 0, 2);
    p0.flags = 0xC0;
    p0.graphic.frame = 0;
    let ev1 = MapEvent {
        span: Span::new(0, 0),
        id: 1,
        name: ws("HalfTile"),
        x: 5,
        y: 4,
        pages: vec![p0],
    };
    let map = sample_map(38, 15, 1, vec![ev1]);
    let mut scene = MapScene::load(6, &map, ts, None, [19, 9], &world).unwrap();

    // 1. Half-tile initial offset from page.flags 0x40/0x80: (5*2 - 1, 4*2 - 1) = (9, 7)
    assert_eq!(scene.events[&1].actor.position, [9, 7]);
    assert_eq!(scene.events[&1].actor.standing_frame, 0);
    assert_eq!(scene.events[&1].actor.frame, 0);

    // 2. Jump (`route 21 [0, 0]`) preserves per-actor `standing_frame == 0` (no forced reset to 1!)
    let mk_rc = |opcode: u8, args: Vec<i32>| RouteCommand {
        span: Span::new(0, 0),
        opcode,
        args,
    };
    let mut route_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![1, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags: 0,
            routes: vec![mk_rc(21, vec![0, 0])],
        })),
        extension: None,
    };
    scene
        .execute_route_command(&route_cmd, &mut world, VarContext::default())
        .unwrap();
    scene
        .tick(&mut world, [640, 360], None, InputPolicy::default(), false)
        .unwrap();
    assert_eq!(scene.events[&1].actor.frame, 0);

    // Route 52 updates both `standing_frame` & `frame` to 2; route 58 [9] sets `height_offset = 9`
    for _ in 0..20 {
        scene
            .tick(&mut world, [640, 360], None, InputPolicy::default(), false)
            .unwrap();
    }
    route_cmd.movement.as_mut().unwrap().routes = vec![mk_rc(52, vec![]), mk_rc(58, vec![9])];
    scene
        .execute_route_command(&route_cmd, &mut world, VarContext::default())
        .unwrap();
    assert_eq!(scene.events[&1].actor.standing_frame, 2);
    assert_eq!(scene.events[&1].actor.frame, 2);
    assert_eq!(scene.events[&1].actor.height_offset, 9);

    assert_wave2_camera281_and_legacy_serde(&mut scene, &mut world);
}

fn assert_wave2_camera281_and_legacy_serde(scene: &mut MapScene, world: &mut WorldState) {
    // 3. `281 mode=0` (`[0x0120, +10, 0]` then `[0x0120, -10, 0]` on 38x15 map, vp 640x360):
    //    NEVER locks `lock_mask`, clamps visual pan at east wall `576`, returns to exact `304` (ZERO overshoot!),
    //    and follows player afterward!
    scene.update_camera([640, 360]);
    assert_eq!(scene.camera.position[0], 304);
    let mk_281 = |flags: i32, dx: i32, dy: i32| RawCommand {
        span: Span::new(0, 0),
        opcode: 281,
        args: vec![flags, dx, dy],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    scene
        .execute_camera_command(&mk_281(0x0120, 10, 0), world, VarContext::default())
        .unwrap();
    assert_eq!(scene.camera.lock_mask, 0);
    assert!(scene.is_camera_scrolling());
    for _ in 0..80 {
        scene.update_camera([640, 360]);
    }
    assert!(!scene.is_camera_scrolling());
    assert_eq!(scene.camera.scroll_offset, [320, 0]);
    assert_eq!(scene.camera.position[0], 576); // clamped to east wall 38*32 - 640 = 576
    scene
        .execute_camera_command(&mk_281(0x0120, -10, 0), world, VarContext::default())
        .unwrap();
    for _ in 0..80 {
        scene.update_camera([640, 360]);
    }
    assert_eq!(scene.camera.scroll_offset, [0, 0]);
    assert_eq!(scene.camera.position[0], 304); // ZERO overshoot!
    assert_eq!(scene.camera.lock_mask, 0);

    // `mode=2` locks without clobbering `scroll_offset`; `mode=3` unlocks; `mode=1` smoothly returns
    scene
        .execute_camera_command(&mk_281(0x0080, 2, 0), world, VarContext::default())
        .unwrap(); // instant +64px
    scene.refresh_camera_position([640, 360]);
    assert_eq!(scene.camera.position[0], 368);
    scene
        .execute_camera_command(&mk_281(0x0121, 0, 0), world, VarContext::default())
        .unwrap(); // smooth return at 4px/tick (16 ticks)
    assert!(scene.is_camera_scrolling());
    for _ in 0..16 {
        scene.update_camera([640, 360]);
    }
    assert!(!scene.is_camera_scrolling());
    assert_eq!(scene.camera.position[0], 304);

    // 4. `Sys[35]` tracks player stepping state (`0` idle, `1` stepping)
    scene.sync_actor_props_to_world(world);
    assert_eq!(world.systems.number(35), 0);
    assert!(scene.try_start_step(PLAYER_ACTOR_ID, 6, false));
    scene.sync_actor_props_to_world(world);
    assert_eq!(world.systems.number(35), 1);

    // 5. Checkpoint backward-compatibility (`#316`): legacy `CameraState` & `ActorState` JSON
    let legacy_cam: CameraState = serde_json::from_str(
        r#"{"position":[100,20],"lock_mask":0,"scroll_target":null,"scroll_speed":4}"#,
    )
    .unwrap();
    assert_eq!(legacy_cam.scroll_offset, [0, 0]);
    assert_eq!(legacy_cam.scroll_offset_target, None);
    assert_eq!(legacy_cam.locked_base, None);

    let actor_json = serde_json::to_string(&scene.player).unwrap();
    let legacy_actor_json = actor_json.replace(r#","standing_frame":1"#, "");
    assert!(!legacy_actor_json.contains("standing_frame"));
    let legacy_actor: ActorState = serde_json::from_str(&legacy_actor_json).unwrap();
    assert_eq!(legacy_actor.standing_frame, 1);
}

fn make_wave3_walk16_config() -> GameConfig {
    // 16px tile Game.dat (PARANOIAC layout): words[1..=14] = [1,1, 2,2, 4,4, 8,8, 16,16, 32,32, 64,64]
    let mut cfg_bytes = vec![0u8; 40];
    cfg_bytes[0] = 16; // tile_px = 16 -> 1 full tile = 64 qpx
    cfg_bytes[1] = 4;
    cfg_bytes[7] = 3;
    cfg_bytes[8] = 1; // full-tile step (step_w = 2)
    let mut words = [0i16; 24];
    for (i, sp) in [1i16, 2, 4, 8, 16, 32, 64].into_iter().enumerate() {
        words[i * 2 + 1] = sp; // player speed table
        words[i * 2 + 2] = sp; // event speed table
    }
    let unknown_words: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: cfg_bytes,
        string_count: 8,
        title: ws("Walk16"),
        decrypt_key_len: 0,
        font: ws("F"),
        fallback_fonts: vec![],
        default_character_graphic: ws("CharaChip/p.png"),
        extra_strings: vec![],
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words,
        internal_offsets: [0, 0],
        opaque_tail: vec![],
        opaque_tail_span: Span::new(0, 0),
    }
}

#[test]
fn wave3_game_dat_walk_speeds_zero_gap_idle_frame_reset_and_legacy_serde() {
    let mut world = WorldState::new();
    let ts = make_tileset(WOLF2_TILESET_SLOTS);
    // Event 1: step_anim=true (must keep animating while idle)
    let mut p_step = make_page(0, 0, 0, 0, 2);
    p_step.flags = 0x01; // step_anim ON
    let ev_step = MapEvent {
        span: Span::new(0, 0),
        id: 1,
        name: ws("StepAnim"),
        x: 2,
        y: 4,
        pages: vec![p_step],
    };
    // Event 2: custom standing_frame = 0 (must keep pose 0 when idle; step_anim OFF!)
    let mut p_pose0 = make_page(0, 0, 0, 0, 2);
    p_pose0.flags = 0x02; // walk_anim ON, step_anim OFF
    p_pose0.graphic.frame = 0;
    let ev_pose0 = MapEvent {
        span: Span::new(0, 0),
        id: 2,
        name: ws("PoseZero"),
        x: 4,
        y: 4,
        pages: vec![p_pose0],
    };
    let map = sample_map(12, 8, 1, vec![ev_step, ev_pose0]);
    let cfg = make_wave3_walk16_config();

    let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [1, 2], &world).unwrap();
    assert_eq!(scene.tile_px, 16);
    assert_eq!(scene.player_walking_speeds, [1, 2, 4, 8, 16, 32, 64]);
    assert_eq!(scene.event_walking_speeds, [1, 2, 4, 8, 16, 32, 64]);

    // 1. Player at move_speed=2 (4 qpx/tick) on 16px tile (64 qpx): 16 ticks/tile, ZERO gap tick!
    scene.player.move_speed = 2;
    let mut right_input = InputState::default();
    right_input.logical.directions[0] = 6;
    for t in 1..=32 {
        scene
            .tick(
                &mut world,
                [320, 240],
                Some(&right_input),
                InputPolicy::default(),
                true,
            )
            .unwrap();
        if t == 16 {
            assert_eq!(scene.player.position, [4, 4]);
            assert!(scene.player.step.is_none(), "tile 1 must finish on tick 16");
            assert_eq!(scene.player.render_quarters, [128, 128]);
        }
    }
    assert_eq!(
        scene.player.position,
        [6, 4],
        "32 ticks of held Right at 4 qpx/tick on 16px tile must walk 2 full tiles with 0 gap ticks"
    );
    assert!(scene.player.step.is_none());
    assert_eq!(scene.player.render_quarters, [192, 128]);

    // 2. Idle animation reset back to standing_frame after releasing movement mid-stride!
    scene.player.frame = 2; // simulate stopping mid-stride (standing_frame == 1)
    scene.player.anim_counter = 7;
    for _ in 0..5 {
        scene
            .tick(
                &mut world,
                [320, 240],
                Some(&InputState::default()),
                InputPolicy::default(),
                true,
            )
            .unwrap();
    }
    assert_eq!(
        scene.player.frame, scene.player.standing_frame,
        "idle player must reset back to standing_frame"
    );
    assert_eq!(scene.player.anim_counter, 0);
    assert_eq!(
        scene.events[&2].actor.frame, 0,
        "actor with custom standing_frame=0 must preserve pose 0 when idle"
    );

    // 3. Forced 201 MoveRoute (2 Right steps at move_speed=2) ALSO finishes in exactly 32 ticks (0 gap)!
    scene.player.position = [2, 4];
    scene.player.render_quarters = [64, 128];
    scene.player.route = Some(ActiveRoute {
        commands: vec![
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 2, // step Right
                args: vec![],
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 2, // step Right
                args: vec![],
            },
        ],
        cursor: 0,
        repeat: false,
        skip_blocked: false,
        wait_frames: 0,
        path_goal: None,
        path_nodes: VecDeque::new(),
        path_avoid_events: true,
        path_allow_diagonal: false,
        forced: true,
    });
    for _ in 0..32 {
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert_eq!(scene.player.position, [6, 4]);
    assert!(
        scene.player.step.is_none(),
        "2-step 201 route must finish on tick 32 with 0 gap"
    );

    // 4. Checkpoint backward-compatibility (`#316`): legacy MapScene & ActorState JSON without Wave 3 fields
    let mut scene_val = serde_json::to_value(&scene).unwrap();
    let obj = scene_val.as_object_mut().unwrap();
    obj.remove("player_walking_speeds");
    obj.remove("event_walking_speeds");
    obj.remove("diagonal_percent");
    let player_obj = obj.get_mut("player").unwrap().as_object_mut().unwrap();
    player_obj.remove("idle_ticks");
    player_obj.remove("recent_movement");
    let legacy_scene: MapScene = serde_json::from_value(scene_val).unwrap();
    assert_eq!(legacy_scene.player_walking_speeds, DEFAULT_WALKING_SPEEDS);
    assert_eq!(legacy_scene.event_walking_speeds, DEFAULT_WALKING_SPEEDS);
    assert_eq!(legacy_scene.diagonal_percent, [100, 100]);
    assert_eq!(legacy_scene.player.idle_ticks, 0);
    assert_eq!(legacy_scene.player.recent_movement, 0);
}

#[test]
fn wave4_p0a_actor_prop_9100005_to_9100008_shadow_direction_offsets_and_writeback() {
    let mut world = WorldState::new();
    // Doorway event 0 (`shadow_graphic = 0`, `direction = 2` Down) vs Shadow event 13
    // (`shadow_graphic = 2`, `direction = 8` Up): mirrors PARANOIAC CE#42/CE#52/CE#54 scans!
    let mut door_page = make_page(3, 0, 0, 0, 2);
    door_page.graphic.name = ws("Door.png");
    door_page.shadow_graphic = 0;
    let mut shadow_page = make_page(4, 0, 0, 0, 8);
    shadow_page.graphic.name = ws("Shadow.png");
    shadow_page.shadow_graphic = 2;

    let map = sample_map(
        10,
        10,
        1,
        vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 0,
                name: ws("Doorway"),
                x: 2,
                y: 2,
                pages: vec![door_page],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 13,
                name: ws("Shadow"),
                x: 5,
                y: 4,
                pages: vec![shadow_page],
            },
        ],
    );
    let mut scene = MapScene::load(7, &map, make_tileset(32), None, [4, 4], &world).unwrap();
    scene.events.get_mut(&13).unwrap().actor.height_offset = 14;
    scene.events.get_mut(&13).unwrap().actor.offset_x = 11;
    scene.events.get_mut(&13).unwrap().actor.offset_y = -7;
    scene.sync_actor_props_to_world(&mut world);

    // Doorway ev=0: `9_100_005` MUST be shadow_graphic=0 (NOT direction=2!), `9_100_006` = direction=2!
    assert_eq!(
        world
            .resolve_operand(9_100_005, VarContext::default())
            .unwrap(),
        0
    );
    assert_eq!(
        world
            .resolve_operand(9_100_006, VarContext::default())
            .unwrap(),
        2
    );

    // Shadow ev=13: `9_100_130..=9_100_138` matches GamePro.exe `0x9d034b..0x9d0649`:
    // [0]=x_tile(5), [1]=y_tile(4), [2]=x_half(10), [3]=y_half(8), [4]=height(14),
    // [5]=shadow_graphic(2), [6]=direction(8), [7]=offset_x(11), [8]=offset_y(-7).
    assert_eq!(
        world
            .resolve_operand(9_100_130, VarContext::default())
            .unwrap(),
        5
    );
    assert_eq!(
        world
            .resolve_operand(9_100_131, VarContext::default())
            .unwrap(),
        4
    );
    assert_eq!(
        world
            .resolve_operand(9_100_132, VarContext::default())
            .unwrap(),
        10
    );
    assert_eq!(
        world
            .resolve_operand(9_100_133, VarContext::default())
            .unwrap(),
        8
    );
    assert_eq!(
        world
            .resolve_operand(9_100_134, VarContext::default())
            .unwrap(),
        14
    );
    assert_eq!(
        world
            .resolve_operand(9_100_135, VarContext::default())
            .unwrap(),
        2
    );
    assert_eq!(
        world
            .resolve_operand(9_100_136, VarContext::default())
            .unwrap(),
        8
    );
    assert_eq!(
        world
            .resolve_operand(9_100_137, VarContext::default())
            .unwrap(),
        11
    );
    assert_eq!(
        world
            .resolve_operand(9_100_138, VarContext::default())
            .unwrap(),
        -7
    );

    // `124 0x1000` (`query_actor`) native IDA layout (`sub_45BB90`): 5=dir, 8=shadow_graphic, 26=opacity!
    assert_eq!(scene.query_actor(13, 5).unwrap(), 8);
    assert_eq!(scene.query_actor(13, 8).unwrap(), 2);
    assert_eq!(scene.query_actor(13, 26).unwrap(), 255);

    // Writable `9_100_004..=8` fields update live ActorState & refresh `world.actor_props` immediately
    scene.write_actor_prop(13, 4, -6, &mut world);
    scene.write_actor_prop(13, 5, 5, &mut world);
    scene.write_actor_prop(13, 6, 4, &mut world);
    scene.write_actor_prop(13, 7, -3, &mut world);
    scene.write_actor_prop(13, 8, 9, &mut world);
    assert_eq!(scene.events[&13].actor.height_offset, -6);
    assert_eq!(scene.events[&13].actor.shadow_graphic, 5);
    assert_eq!(scene.events[&13].actor.direction, 4);
    assert_eq!(scene.events[&13].actor.offset_x, -3);
    assert_eq!(scene.events[&13].actor.offset_y, 9);
    assert_eq!(scene.events[&13].actor.effect_offset_pixels(), [-3, 9]);
    assert_eq!(
        world
            .resolve_operand(9_100_135, VarContext::default())
            .unwrap(),
        5
    );
    assert_eq!(
        world
            .resolve_operand(9_100_136, VarContext::default())
            .unwrap(),
        4
    );
    assert_eq!(
        world
            .resolve_operand(9_100_137, VarContext::default())
            .unwrap(),
        -3
    );
    assert_eq!(
        world
            .resolve_operand(9_100_138, VarContext::default())
            .unwrap(),
        9
    );

    // Checkpoint backward-compatibility (`#316`): legacy ActorState JSON without Wave 4 fields
    let mut val = serde_json::to_value(&scene.events[&13].actor).unwrap();
    let obj = val.as_object_mut().unwrap();
    obj.remove("shadow_graphic");
    obj.remove("offset_y");
    obj.remove("page_route");
    let legacy: ActorState = serde_json::from_value(val).unwrap();
    assert_eq!(legacy.shadow_graphic, 0);
    assert_eq!(legacy.offset_y, 0);
    assert!(legacy.page_route.is_none());
}

fn setup_wave4_p0b_world_and_scene() -> (WorldState, MapScene) {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut world = WorldState::new();
    // SysDB type 8 (character graphics): row 5 = "CharaChip/Shadow.png"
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
        rows: (0..6)
            .map(|r| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws(if r == 5 {
                    "CharaChip/Shadow.png"
                } else {
                    "CharaChip/Blank.png"
                })],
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

    // Shadow ev=13:
    // - Page 0: inactive (`Self[0] == 0`), move_type=0 (Fixed), shadow_graphic=2
    // - Page 1: active (`Self[0] == 1`), move_type=1 (Custom Route, Repeat+Skip, freq=0),
    //           routes=[RouteCommand { opcode: 17 }] (Approach Player), shadow_graphic=2
    let mut p0 = make_page(0, 0, 0, 0, 2);
    p0.graphic.name = ws("CharaChip/Blank.png");
    p0.shadow_graphic = 2;
    let mut p1 = make_page(4, 0x21, 1_100_000, 1, 2); // enabled (0x01) + op=2 (==), Self[0] == 1
    p1.graphic.name = ws("CharaChip/Shadow.png");
    p1.shadow_graphic = 2;
    p1.movement.move_type = 1;
    p1.movement.move_speed = 4;
    p1.movement.move_frequency = 0; // continuous (0 wait)
    p1.route_flags = 3; // Repeat + Skip
    p1.routes = vec![RouteCommand {
        span: Span::new(0, 0),
        opcode: 17, // Toward Player
        args: vec![],
    }];

    let map = sample_map(
        12,
        10,
        1,
        vec![MapEvent {
            span: Span::new(0, 0),
            id: 13,
            name: ws("Shadow"),
            x: 8,
            y: 4,
            pages: vec![p0, p1],
        }],
    );
    let scene = MapScene::load(7, &map, make_tileset(32), None, [4, 8], &world).unwrap();
    (world, scene)
}

#[test]
fn wave4_p0b_forced_201_preserves_and_restores_autonomous_page_route_and_resolves_vars() {
    let (mut world, mut scene) = setup_wave4_p0b_world_and_scene();
    assert_eq!(scene.events[&13].actor.active_page, Some(0));
    assert!(scene.events[&13].actor.page_route.is_none());

    let mk_201 = |target: i32, flags: u8, routes: Vec<RouteCommand>| RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![target],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags,
            routes,
        })),
        extension: None,
    };

    // 1. CE#42-style forced `201` on ev=13 sets Self[0]=1 (`28 [1_100_000, 1]`) + waits 2f (`47 [2]`).
    let (_, _, wait_spawn) = scene
        .execute_route_command(
            &mk_201(
                13,
                6, // Skip + Wait
                vec![
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 28,
                        args: vec![1_100_000, 1],
                    },
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 47,
                        args: vec![2],
                    },
                ],
            ),
            &mut world,
            VarContext {
                map_id: Some(7),
                event_id: None,
                common_event: Some(42),
            },
        )
        .unwrap();
    assert!(
        wait_spawn,
        "multi-tick wait route must wait until wait_frames drains"
    );
    assert_eq!(
        world
            .read_number(
                crate::arithmetic::VarAddress::MapEvent { event: 13, slot: 0 },
                VarContext::default()
            )
            .unwrap(),
        1
    );

    // Reselect pages WHILE forced `201` route is STILL waiting -> page switches 0 -> 1 and
    // stores autonomous `[17]` in `page_route` without clobbering the running forced route!
    scene.reselect_all_pages(&world, true).unwrap();
    assert_eq!(scene.events[&13].actor.active_page, Some(1));
    assert!(scene.events[&13].actor.page_route.is_some());
    assert!(scene.events[&13].actor.route.as_ref().unwrap().forced);

    // Drain the 2-frame wait -> forced route finishes AND automatically restores `page_route` (`[17]`)!
    for _ in 0..3 {
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert!(
        scene.wait_for_move_complete(),
        "autonomous page_route must not block 202/Wait"
    );
    assert!(
        scene.events[&13]
            .actor
            .route
            .as_ref()
            .is_some_and(|r| !r.forced && r.repeat && r.commands[0].opcode == 17),
        "finishing forced 201 route must restore page 1's autonomous [17] chase route"
    );
    let pos_before_chase = scene.events[&13].actor.position;

    // Tick 16 frames: Shadow actively chases left toward player at [4, 8]!
    for _ in 0..16 {
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    let pos_mid_chase = scene.events[&13].actor.position;
    assert!(
        pos_mid_chase[0] < pos_before_chase[0],
        "Shadow must advance toward player via restored autonomous [17]: {pos_before_chase:?} -> {pos_mid_chase:?}"
    );

    assert_wave4_p0b_flash_and_astar(&mut scene, &mut world, pos_mid_chase);
}

fn assert_wave4_p0b_flash_and_astar(
    scene: &mut MapScene,
    world: &mut WorldState,
    pos_mid_chase: [i32; 2],
) {
    let mk_201 = |target: i32, flags: u8, routes: Vec<RouteCommand>| RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        args: vec![target],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: Some(Box::new(MoveData {
            unknown: [0; 5],
            flags,
            routes,
        })),
        extension: None,
    };
    // 2. Mid-chase CE#54-style forced `201` (`flags=6` Skip+Wait, `44 [5]` graphic + `45 [cself[0]]` opacity):
    //    must bind caller common-self operand, not hang Wait, and restore `[17]` chase route!
    world
        .write_number(
            crate::arithmetic::VarAddress::Common {
                common_id: 54,
                slot: 0,
            },
            180,
            VarContext::default(),
        )
        .unwrap();
    let (_, _, wait_flash) = scene
        .execute_route_command(
            &mk_201(
                13,
                6,
                vec![
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 44,
                        args: vec![5],
                    },
                    RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 45,
                        args: vec![1_600_000], // caller CE#54 cself[0] == 180
                    },
                ],
            ),
            world,
            VarContext {
                map_id: Some(7),
                event_id: None,
                common_event: Some(54),
            },
        )
        .unwrap();
    if scene.events[&13].actor.step.is_none() {
        assert!(
            !wait_flash,
            "instant 44/45 forced route must not wait on restored repeating page_route"
        );
    }
    // Step another 40 ticks -> graphic/opacity applied AND Shadow continues chasing all the way to player!
    for _ in 0..40 {
        scene
            .tick(world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert_eq!(scene.events[&13].actor.graphic, "CharaChip/Shadow.png");
    assert_eq!(scene.events[&13].actor.opacity, 180);
    let pos_after_flash = scene.events[&13].actor.position;
    assert!(
        pos_after_flash[0] < pos_mid_chase[0],
        "Shadow must resume chasing after CE#54 flash 201: {pos_mid_chase:?} -> {pos_after_flash:?}"
    );

    // 3. Variable-resolved `160 [V[10], V[11]]` single-step A* toward dynamic tile coordinates
    world.globals.set_number(10, 9);
    world.globals.set_number(11, 4);
    scene.events.get_mut(&13).unwrap().actor.position = [12, 8]; // tile (6, 4)
    scene.events.get_mut(&13).unwrap().actor.render_quarters = half_to_quarters([12, 8], 32);
    scene.events.get_mut(&13).unwrap().actor.step = None;
    scene
        .execute_route_command(
            &mk_201(
                13,
                2,
                vec![RouteCommand {
                    span: Span::new(0, 0),
                    opcode: 160,
                    args: vec![2_000_010, 2_000_011],
                }],
            ),
            world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(
        scene.events[&13].actor.position,
        [14, 8],
        "160 [V[10], V[11]] must resolve variables and step 1 tile toward (9,4)"
    );
}
