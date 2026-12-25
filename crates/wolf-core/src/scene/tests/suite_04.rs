use super::*;

fn setup_fog_world() -> WorldState {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let make_row = |ints: Vec<i32>, strs: Vec<&str>| DatabaseRow {
        span: Span::new(0, 0),
        integers: ints,
        strings: strs.into_iter().map(ws).collect(),
    };
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: Vec::new(),
        rows: Vec::new(),
    };

    let mut world = WorldState::new();
    // Native boot defaults (`imouto_game.exe` `0x471eaf..0x471ee3`)
    world.systems.set_number(61, -1);
    world.systems.set_number(62, 0);
    world.systems.set_number(63, 0);
    world.systems.set_number(64, 0);
    world.systems.set_number(65, 255);

    let mut types: Vec<DatabaseType> = (0..14).map(|_| empty_type()).collect();
    // SysDB[13] (`遠景画像`, shared by Parallax & Fog):
    // row 0: Picture/effect_fog.png, scroll_x=8, scroll_y=-16, map_sync=2
    // row 1: bare_cloud.png (tests Picture/ fallback), scroll_x=1, scroll_y=1, map_sync=0
    // row 2: Data/SystemGraphic/pipo-fog014.png (tests Data/ strip), scroll_x=0, scroll_y=0, map_sync=1
    types[13] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000, 1000, 1001, 1002],
        rows: vec![
            make_row(vec![8, -16, 2], vec!["Picture\\effect_fog.png"]),
            make_row(vec![1, 1, 0], vec!["bare_cloud.png"]),
            make_row(vec![0, 0, 1], vec!["Data/SystemGraphic/pipo-fog014.png"]),
        ],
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
    world
}

fn assert_fog_blend_opacity_and_fallbacks(fog: &mut MapFogState, world: &mut WorldState) {
    let mut quads = Vec::new();
    // 4. All 4 native blend modes (`<=0` Normal, `1` Add, `2` Sub, `>=3` Multiply) & opacity clamping
    for (raw, expected) in [
        (-5, BlendMode::Normal),
        (0, BlendMode::Normal),
        (1, BlendMode::Add),
        (2, BlendMode::Sub),
        (3, BlendMode::Multiply),
        (99, BlendMode::Multiply),
    ] {
        world.systems.set_number(64, raw);
        fog.sync_from_world(world);
        assert_eq!(fog.effective_blend_mode(), expected);
    }
    world.systems.set_number(65, 400);
    fog.sync_from_world(world);
    assert_eq!(fog.effective_opacity(), 255);
    world.systems.set_number(65, 0);
    fog.sync_from_world(world);
    quads.clear();
    fog.emit_quads([64, 64], [0, 0], &mut |_| Ok([64, 64]), &mut quads);
    assert!(quads.is_empty(), "opacity == 0 must skip emitting quads");
    world.systems.set_number(65, -25);
    fog.sync_from_world(world);
    assert_eq!(fog.effective_opacity(), 0);

    // 5. `Picture/` and `Data/` path fallback + 1x1 stretch
    world.systems.set_number(65, 180);
    world.systems.set_number(64, 2);
    world.systems.set_number(61, 1);
    fog.sync_from_world(world);
    quads.clear();
    fog.emit_quads(
        [160, 120],
        [0, 0],
        &mut |p| {
            if p == "Picture/bare_cloud.png" {
                Ok([1, 1])
            } else {
                Err("not found".into())
            }
        },
        &mut quads,
    );
    assert_eq!(quads.len(), 1);
    assert_eq!(
        quads[0].texture,
        TextureRef::ImagePath("Picture/bare_cloud.png".into())
    );
    assert_eq!(quads[0].blend, BlendMode::Sub);
    assert_eq!(quads[0].opacity, 180);
    assert_eq!(
        quads[0].geometry,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 160.0,
            height: 120.0,
        }
    );

    world.systems.set_number(61, 2);
    fog.sync_from_world(world);
    quads.clear();
    fog.emit_quads(
        [64, 64],
        [0, 0],
        &mut |p| {
            if p == "SystemGraphic/pipo-fog014.png" {
                Ok([64, 64])
            } else {
                Err("not found".into())
            }
        },
        &mut quads,
    );
    assert_eq!(quads.len(), 1);
    assert_eq!(
        quads[0].texture,
        TextureRef::ImagePath("SystemGraphic/pipo-fog014.png".into())
    );
}

fn assert_fog_inline_and_scene_emit(fog: &mut MapFogState, world: &mut WorldState) {
    // 6. Direct `SysS[31]` 1-line write sets `Sys[61] = -2` and preserves Sys[62..=65] & map_sync
    world.systems.set_number(62, 5);
    world.systems.set_number(63, -3);
    world
        .systems
        .set_string(31, "Picture\\mist.png".into())
        .unwrap();
    fog.sync_from_world(world);
    assert_eq!(fog.fog_id, -2);
    assert_eq!(world.systems.number(61), -2);
    assert_eq!(fog.path, "Picture/mist.png");
    assert_eq!(world.systems.string(31), "Picture/mist.png");
    assert_eq!((fog.scroll_x, fog.scroll_y, fog.map_sync), (5, -3, 1));

    // 7. Direct `SysS[31]` 4-line inline spec sets path/scroll/map_sync (clamped -999..=999)
    // and writes normalized line 0 back to `SysS[31]` (`0x4ca187`).
    world
        .systems
        .set_string(31, "Picture\\storm.png\r\n4\r\n-6\r\n1500".into())
        .unwrap();
    fog.sync_from_world(world);
    assert_eq!(fog.fog_id, -2);
    assert_eq!(world.systems.number(61), -2);
    assert_eq!(fog.path, "Picture/storm.png");
    assert_eq!(world.systems.string(31), "Picture/storm.png");
    assert_eq!((fog.scroll_x, fog.scroll_y, fog.map_sync), (4, -6, 999));
    assert_eq!(
        (world.systems.number(62), world.systems.number(63)),
        (4, -6)
    );

    // 8. Clearing via `Sys[61] = -1` clears path & `SysS[31]` while keeping `Sys[64]`/`Sys[65]`
    // (`妹とご主人さま。 CE#258` pattern).
    world.systems.set_number(61, -1);
    world.systems.set_number(64, 1);
    world.systems.set_number(65, 100);
    fog.sync_from_world(world);
    assert!(fog.path.is_empty());
    assert_eq!(world.systems.string(31), "");
    assert_eq!(world.systems.number(64), 1);
    assert_eq!(world.systems.number(65), 100);

    // 9. Clearing custom fog via empty `SysS[31] = ""` resets `Sys[61] = -1`
    world
        .systems
        .set_string(31, "Picture/temp.png".into())
        .unwrap();
    fog.sync_from_world(world);
    assert_eq!(world.systems.number(61), -2);
    world.systems.set_string(31, String::new()).unwrap();
    fog.sync_from_world(world);
    assert_eq!(world.systems.number(61), -1);
    assert!(fog.path.is_empty());

    // 10. `#316` legacy JSON deserialization (empty JSON object defaults to fog_id=-1, opacity=255)
    let legacy_fog: MapFogState = serde_json::from_str("{}").unwrap();
    assert_eq!(legacy_fog, MapFogState::default());

    // Legacy `MapScene` JSON with `"fog"` key removed still deserializes cleanly, and
    // `emit_draw_quads_with_zoom` emits `RenderLayer::MapFog` strictly after tiles!
    let mut map = sample_map(2, 2, 3, Vec::new());
    let tiles = map.tiles.as_mut().unwrap();
    tiles[0] = 0;
    let mut ts = make_tileset(16);
    ts.images[0] = ws("MapChip/base.png");
    let mut scene = MapScene::load(0, &map, ts, None, [0, 0], world).unwrap();
    let mut val = serde_json::to_value(&scene).unwrap();
    assert!(val.as_object_mut().unwrap().remove("fog").is_some());
    let restored: MapScene = serde_json::from_value(val).unwrap();
    assert_eq!(restored.fog, MapFogState::default());

    // Enable fog on `scene`, advance 1 tick, and verify `RenderLayer::MapFog` quads emit!
    world.systems.set_number(61, 0);
    world.systems.set_number(64, 1);
    world.systems.set_number(65, 160);
    scene
        .tick_with_options(world, [64, 64], None, InputPolicy::default(), false, false)
        .unwrap();
    let scene_quads = scene
        .emit_draw_quads_with_zoom([64, 64], None, |p| {
            if p == "MapChip/base.png" {
                Ok([256, 256])
            } else {
                Ok([64, 64])
            }
        })
        .unwrap();
    let fog_quads: Vec<_> = scene_quads
        .iter()
        .filter(|q| q.layer == RenderLayer::MapFog)
        .collect();
    assert!(!fog_quads.is_empty());
    assert!(
        fog_quads
            .iter()
            .all(|q| q.blend == BlendMode::Add && q.opacity == 160)
    );
    // Verify MapFog emits after all tile quads
    let last_tile_idx = scene_quads
        .iter()
        .rposition(|q| {
            matches!(
                q.layer,
                RenderLayer::MapTilePriority0 | RenderLayer::MapTilePriority2
            )
        })
        .expect("expected map tile quads");
    let first_fog_idx = scene_quads
        .iter()
        .position(|q| q.layer == RenderLayer::MapFog)
        .expect("expected fog quads");
    assert!(first_fog_idx > last_tile_idx);
}

#[test]
fn native_map_fog_sys61_to_65_syss31_scroll_blend_and_legacy_serde() {
    let mut world = setup_fog_world();

    // 1. Default state is disabled with native boot opacity=255
    let mut fog = MapFogState::default();
    assert_eq!(fog.fog_id, -1);
    assert_eq!(fog.opacity, 255);
    assert_eq!(fog.blend_mode, 0);
    fog.sync_from_world(&mut world);
    let mut quads = Vec::new();
    fog.emit_quads([64, 64], [0, 0], &mut |_| Ok([64, 64]), &mut quads);
    assert!(quads.is_empty());

    // 2. Same-tick `Sys[61] = 0; Sys[64] = 1; Sys[65] = 150;` (Mermaid Swamp / Askgear pattern):
    // loads SysDB[13][0] into Sys[62..63]/SysS[31] WITHOUT clobbering Sys[64] or Sys[65]!
    world.systems.set_number(61, 0);
    world.systems.set_number(64, 1);
    world.systems.set_number(65, 150);
    fog.sync_from_world(&mut world);
    assert_eq!(fog.fog_id, 0);
    assert_eq!(fog.path, "Picture/effect_fog.png");
    assert_eq!(world.systems.string(31), "Picture/effect_fog.png");
    assert_eq!((fog.scroll_x, fog.scroll_y, fog.map_sync), (8, -16, 2));
    assert_eq!(
        (world.systems.number(62), world.systems.number(63)),
        (8, -16)
    );
    assert_eq!(world.systems.number(64), 1);
    assert_eq!(world.systems.number(65), 150);
    assert_eq!(fog.effective_blend_mode(), BlendMode::Add);
    assert_eq!(fog.effective_opacity(), 150);

    // 3. Scroll tick + map_sync=2 camera offset (`-20/2 = -10px` combined with `+1px` scroll = `-9px` -> `55px` -> `start_x = -9`)
    fog.image_size = [64, 64];
    fog.tick();
    quads.clear();
    fog.emit_quads([64, 64], [20, 0], &mut |_| Ok([64, 64]), &mut quads);
    assert_eq!(quads.len(), 4);
    assert!(quads.iter().all(|q| {
        q.layer == RenderLayer::MapFog && q.blend == BlendMode::Add && q.opacity == 150
    }));
    match quads[0].geometry {
        QuadGeometry::Rect { x, y, .. } => {
            assert!((x - (-9.0)).abs() < 1e-4, "expected x=-9.0, got {x}");
            assert!((y - (-2.0)).abs() < 1e-4, "expected y=-2.0, got {y}");
        }
        _ => panic!("expected rect"),
    }

    assert_fog_blend_opacity_and_fallbacks(&mut fog, &mut world);
    assert_fog_inline_and_scene_emit(&mut fog, &mut world);
}

#[test]
fn wave13_op290_character_effects_all_13_new_submodes() {
    let mut world = WorldState::new();
    let map = sample_map(6, 6, 3, Vec::new());
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();
    scene.player.graphic = "CharaChip/hero.png".into();
    let ctx = VarContext::default();

    // 0x41: Additive opacity offset tween (`-100` over 4 ticks from base opacity 255 -> 155).
    scene.execute_character_effect_290(0x041, &[0x041, 4, PLAYER_ACTOR_ID, 0, -100], "", ctx);
    assert_eq!(scene.player.effective_opacity(), 255);
    for _ in 0..4 {
        scene.player.tick_effects();
    }
    assert_eq!(scene.player.opacity_offset, -100);
    assert_eq!(scene.player.effective_opacity(), 155);
    assert_eq!(scene.player.to_render_input(32).unwrap().opacity, 155);
    // Instant 0x41 clamp to 0
    scene.execute_character_effect_290(0x041, &[0x041, 0, PLAYER_ACTOR_ID, 0, -255], "", ctx);
    assert_eq!(scene.player.effective_opacity(), 0);
    scene.execute_character_effect_290(0x041, &[0x041, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
    assert_eq!(scene.player.effective_opacity(), 255);

    // 0x81: Force walk animation while stationary (`force_walk_anim && walk_anim`).
    scene.player.anim_speed = 5; // period = 3 ticks
    scene.player.frame = 1;
    scene.execute_character_effect_290(0x081, &[0x081, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
    assert!(scene.player.force_walk_anim);
    for _ in 0..3 {
        scene
            .tick_with_options(
                &mut world,
                [320, 240],
                None,
                InputPolicy::default(),
                false,
                false,
            )
            .unwrap();
    }
    assert_eq!(
        scene.player.frame, 2,
        "0x81 with walk_anim=true must advance idle frame"
    );
    // Disabling walk_anim while force_walk_anim=true freezes non-standing pose without resetting
    scene.execute_character_effect_290(0x0b1, &[0x0b1, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
    assert!(!scene.player.walk_anim);
    for _ in 0..6 {
        scene
            .tick_with_options(
                &mut world,
                [320, 240],
                None,
                InputPolicy::default(),
                false,
                false,
            )
            .unwrap();
    }
    assert_eq!(
        scene.player.frame, 2,
        "force_walk_anim must suppress idle reset"
    );
    // Clearing 0x81 restores normal idle reset to standing_frame
    scene.execute_character_effect_290(0x081, &[0x081, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
    for _ in 0..5 {
        scene
            .tick_with_options(
                &mut world,
                [320, 240],
                None,
                InputPolicy::default(),
                false,
                false,
            )
            .unwrap();
    }
    assert_eq!(scene.player.frame, scene.player.standing_frame);

    // 0x91..=0x131 flag/property setters
    scene.execute_character_effect_290(0x091, &[0x091, 0, PLAYER_ACTOR_ID, 0, 8], "", ctx);
    assert_eq!(scene.player.direction, 8);
    scene.execute_character_effect_290(0x091, &[0x091, 0, PLAYER_ACTOR_ID, 0, 5], "", ctx);
    assert_eq!(
        scene.player.direction, 8,
        "invalid direction 5 must be ignored"
    );

    scene.execute_character_effect_290(0x0a1, &[0x0a1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
    scene.execute_character_effect_290(0x0b1, &[0x0b1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
    scene.execute_character_effect_290(0x0c1, &[0x0c1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
    scene.execute_character_effect_290(0x0d1, &[0x0d1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
    scene.execute_character_effect_290(0x0e1, &[0x0e1, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
    assert!(scene.player.step_anim);
    assert!(scene.player.walk_anim);
    assert!(scene.player.direction_fix);
    assert!(scene.player.through);
    assert!(scene.player.above_player);

    scene.execute_character_effect_290(0x0f1, &[0x0f1, 0, PLAYER_ACTOR_ID, 0, 99], "", ctx);
    scene.execute_character_effect_290(0x101, &[0x101, 0, PLAYER_ACTOR_ID, 0, 4], "", ctx);
    scene.execute_character_effect_290(0x111, &[0x111, 0, PLAYER_ACTOR_ID, 0, 5], "", ctx);
    scene.execute_character_effect_290(0x121, &[0x121, 0, PLAYER_ACTOR_ID, 0, 0], "", ctx);
    scene.execute_character_effect_290(0x131, &[0x131, 0, PLAYER_ACTOR_ID, 0, 3], "", ctx);
    assert_eq!(scene.player.move_speed, 6);
    assert_eq!(scene.player.move_frequency, 4);
    assert_eq!(scene.player.anim_speed, 5);
    assert_eq!(scene.player.step_width, 1);
    assert_eq!(scene.player.standing_frame, 2);
    assert_eq!(scene.player.frame, 2);
    scene.execute_character_effect_290(0x121, &[0x121, 0, PLAYER_ACTOR_ID, 0, 1], "", ctx);
    assert_eq!(scene.player.step_width, 2);
}

#[test]
fn wave13_route_59_61_62_pathfinding_and_absolute_jump() {
    let mut world = WorldState::new();
    // 6x6 map: row y=1 has solid blocker NPC at tile (2, 1), surrounded by walls at y=0 and y=2
    // except on open lower area for diagonal test.
    let mut map = sample_map(6, 6, 1, Vec::new());
    let mut ts = make_tileset(16);
    // Tile 0 passable (flag 0), tile 1 solid wall (flag 0x0F at base slot 17 for 16-slot tileset)
    ts.flags[17] = 0x0F;
    if let Some(tiles) = map.tiles.as_mut() {
        for x in 0..6 {
            // Map tiles are column-major `(x * height + y)`!
            tiles[x * 6] = 1; // y=0 wall
            tiles[x * 6 + 2] = 1; // y=2 wall
        }
    }
    map.events = vec![
        make_wave13_event(1, 0, 1, 0), // Runner for Route 59
        make_wave13_event(2, 2, 1, 0), // Solid blocker inside 1-tile corridor
        make_wave13_event(3, 0, 3, 0), // Runner for Route 61 (8-way diagonal on 4-dir map!)
        make_wave13_event(4, 0, 4, 0), // Runner for Route 62 (absolute jump)
    ];
    let mut cfg_bytes = vec![0; 42];
    cfg_bytes[0] = 32;
    cfg_bytes[1] = 4; // player 4-dir
    cfg_bytes[2] = 4; // event 4-dir
    cfg_bytes[7] = 3;
    cfg_bytes[8] = 1; // full-tile steps
    let cfg = make_wave13_config(cfg_bytes);
    let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [5, 5], &world).unwrap();
    scene.native_version = Some(358);

    // 1. Route 60 is blocked by solid Event 2 inside corridor, whereas Route 59 ignores Event 2!
    assert!(
        scene
            .find_path_with_options(1, [0, 2], [4, 1], false, true, false, false)
            .is_none(),
        "avoid_events=true must be blocked by solid corridor NPC"
    );
    let route_59 = make_wave13_route_cmd(
        1,
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 59,
            args: vec![4, 1],
        }],
    );
    scene
        .execute_route_command(&route_59, &mut world, VarContext::default())
        .unwrap();
    for _ in 0..80 {
        scene
            .tick_with_options(
                &mut world,
                [320, 240],
                None,
                InputPolicy::default(),
                false,
                true,
            )
            .unwrap();
    }
    assert_eq!(
        scene.events[&1].actor.position,
        [8, 2],
        "Route 59 must ignore blocking NPC and reach tile (4,1)"
    );

    // 2. Route 61 respects cfg[2]=4 (cardinal movement, NOT forced diagonal per GamePro.exe
    //    `0xa00cc0`) while expanding the A* budget by +15_000 nodes; explicit 8-way helper still works.
    let diag_path = scene
        .find_path_with_options(3, [0, 6], [2, 5], false, true, false, true)
        .expect("8-way diagonal path should succeed");
    assert_eq!(diag_path.len(), 2, "expected 2 steps with diagonal move");
    let route_61 = make_wave13_route_cmd(
        3,
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 61,
            args: vec![2, 5],
        }],
    );
    scene
        .execute_route_command(&route_61, &mut world, VarContext::default())
        .unwrap();
    // On a 4-dir map (cfg[1]=cfg[2]=4), Route 61 first step from (0,3) is strictly cardinal.
    let first_pos = scene.events[&3].actor.position;
    assert!(
        first_pos == [2, 6] || first_pos == [0, 8],
        "Route 61 on 4-dir map must take a cardinal step, got {first_pos:?}"
    );
    for _ in 0..80 {
        scene
            .tick_with_options(
                &mut world,
                [320, 240],
                None,
                InputPolicy::default(),
                false,
                true,
            )
            .unwrap();
    }
    assert_eq!(scene.events[&3].actor.position, [4, 10]);

    // 3. Route 62 jumps directly to absolute tile [4, 4] and resets pixel offsets on v>=358!
    scene.events.get_mut(&4).unwrap().actor.offset_x = 9;
    scene.events.get_mut(&4).unwrap().actor.offset_y = -6;
    let route_62 = make_wave13_route_cmd(
        4,
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 62,
            args: vec![4, 4],
        }],
    );
    scene
        .execute_route_command(&route_62, &mut world, VarContext::default())
        .unwrap();
    let ev4 = &scene.events[&4].actor;
    assert!(
        ev4.jump.is_some(),
        "Route 62 must initiate parabolic JumpState"
    );
    assert_eq!(
        ev4.position,
        [8, 8],
        "Route 62 must land on absolute tile (4,4)"
    );
    assert_eq!(
        (ev4.offset_x, ev4.offset_y),
        (0, 0),
        "v>=358 Route 62 resets offsets"
    );
    assert_eq!(ev4.direction, 6);
}

#[test]
fn wave13_event_directions_cfg2_independent_from_player_cfg1() {
    let mut world = WorldState::new();
    let ev = make_wave13_event(1, 3, 3, 0);
    let map = sample_map(8, 8, 3, vec![ev]);
    let ts = make_tileset(16);

    // Native WOLF (`Game.exe` `sub_441780` / `sub_446270` / `sub_475DD0`, e.g. `LiEat`):
    // cfg[1]=4 (4-dir sprite sheets & facing), cfg[2]=8 (8-dir movement for player & events).
    let mut cfg_bytes = vec![0; 42];
    cfg_bytes[0] = 32;
    cfg_bytes[1] = 4;
    cfg_bytes[2] = 8;
    cfg_bytes[7] = 3;
    cfg_bytes[8] = 1;
    let cfg = make_wave13_config(cfg_bytes.clone());
    let mut scene = MapScene::load(0, &map, ts.clone(), Some(&cfg), [1, 1], &world).unwrap();
    assert_eq!(scene.directions, 4);
    assert_eq!(scene.effective_event_directions(), 8);
    assert_eq!(scene.directions_for_actor(PLAYER_ACTOR_ID), 8);
    assert_eq!(scene.directions_for_actor(1), 8);

    // Route 12 = face diagonal DL (1): both player and Event 1 fold facing to cardinal 2
    // on 4-dir sprite sheets (`cfg[1] == 4`) so sprite emission never receives invalid diagonals.
    let face_dl = |target: i32| {
        make_wave13_route_cmd(
            target,
            vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 12,
                args: vec![],
            }],
        )
    };
    scene
        .execute_route_command(&face_dl(PLAYER_ACTOR_ID), &mut world, VarContext::default())
        .unwrap();
    scene
        .execute_route_command(&face_dl(1), &mut world, VarContext::default())
        .unwrap();
    assert_eq!(
        scene.player.direction, 2,
        "4-dir sprite sheet must fold player DL facing to cardinal"
    );
    assert_eq!(
        scene.events[&1].actor.direction, 2,
        "4-dir sprite sheet must fold event DL facing to cardinal"
    );

    // Diagonal movement step (UR = 9) STILL moves diagonally `[+2, -2]` because `cfg[2] == 8`,
    // while keeping sprite facing cardinal (`8`) and rendering cleanly on 4-dir sheets.
    let ev_start = scene.events[&1].actor.position;
    assert!(scene.try_start_step(1, 9, false));
    assert_eq!(
        scene.events[&1].actor.position,
        [ev_start[0] + 2, ev_start[1] - 2]
    );
    assert!(matches!(scene.events[&1].actor.direction, 2 | 4 | 6 | 8));
    scene.events.get_mut(&1).unwrap().actor.graphic = "CharaChip/chou1.png".into();
    scene
        .emit_draw_quads([320, 240], |p| {
            if p.contains("CharaChip") {
                Ok([42, 80])
            } else {
                Ok([256, 256])
            }
        })
        .unwrap();

    // Reverse: cfg[1]=8 (8-dir sprite sheets & facing), cfg[2]=4 (4-dir movement)
    cfg_bytes[1] = 8;
    cfg_bytes[2] = 4;
    let cfg2 = make_wave13_config(cfg_bytes);
    let mut scene2 = MapScene::load(0, &map, ts, Some(&cfg2), [1, 1], &world).unwrap();
    scene2
        .execute_route_command(&face_dl(PLAYER_ACTOR_ID), &mut world, VarContext::default())
        .unwrap();
    scene2
        .execute_route_command(&face_dl(1), &mut world, VarContext::default())
        .unwrap();
    assert_eq!(
        scene2.player.direction, 1,
        "8-dir sprite sheet must keep player diagonal DL"
    );
    assert_eq!(
        scene2.events[&1].actor.direction, 1,
        "8-dir sprite sheet must keep event diagonal DL"
    );
}

#[test]
fn wave13_caterpillar_sys37_spacing_and_align_reset() {
    let mut world = WorldState::new();
    world.systems.set_number(37, 1);
    let map = sample_map(12, 6, 3, Vec::new());
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [1, 2], &world).unwrap();
    scene.player.move_speed = 6; // fast steps for concise tick loop
    let ctx = VarContext::default();
    // Native WOLF boots with party following active (`party_flag == true`) without needing `270 [148]`.
    assert!(scene.party_flag);
    assert!(!scene.caterpillar_enabled);
    // Verify `270 [164]` pauses and `270 [148]` resumes party following cleanly.
    scene
        .execute_party_command(&make_wave13_party_cmd(164), &world, ctx)
        .unwrap();
    assert!(!scene.party_flag);
    scene
        .execute_party_command(&make_wave13_party_cmd(148), &world, ctx)
        .unwrap();
    assert!(scene.party_flag);

    let step_right_once = |scene: &mut MapScene, world: &mut WorldState| {
        let mut input = InputState::default();
        input.logical.directions[0] = 6;
        scene
            .tick_with_options(
                world,
                [320, 240],
                Some(&input),
                InputPolicy::default(),
                true,
                false,
            )
            .unwrap();
        while scene.player.step.is_some()
            || scene.party_followers.values().any(|f| f.step.is_some())
        {
            scene
                .tick_with_options(
                    world,
                    [320, 240],
                    None,
                    InputPolicy::default(),
                    false,
                    false,
                )
                .unwrap();
        }
    };

    // Spacing = 1: walk 3 steps right ([2,4] -> [4,4] -> [6,4] -> [8,4])
    step_right_once(&mut scene, &mut world);
    assert_eq!(scene.player.position, [4, 4]);
    assert_eq!(scene.party_followers[&-3].position, [2, 4]);
    step_right_once(&mut scene, &mut world);
    assert_eq!(scene.player.position, [6, 4]);
    assert_eq!(scene.party_followers[&-3].position, [4, 4]);
    assert_eq!(scene.party_followers[&-4].position, [2, 4]);
    step_right_once(&mut scene, &mut world);
    assert_eq!(scene.player.position, [8, 4]);
    assert_eq!(scene.party_followers[&-3].position, [6, 4]);
    assert_eq!(scene.party_followers[&-4].position, [4, 4]);

    // Align caterpillar (270 [36]) clears breadcrumb trail and snaps followers to player
    scene
        .execute_party_command(&make_wave13_party_cmd(36), &world, ctx)
        .unwrap();
    assert!(scene.player_trail.is_empty());
    assert_eq!(scene.party_followers[&-3].position, [8, 4]);
    assert_eq!(scene.party_followers[&-4].position, [8, 4]);

    // Spacing = 2 (`Sys[37] = 2`): follower -3 lags 2 full steps behind player!
    world.systems.set_number(37, 2);
    step_right_once(&mut scene, &mut world); // [10, 4]
    assert_eq!(scene.party_followers[&-3].position, [8, 4]);
    step_right_once(&mut scene, &mut world); // [12, 4]
    assert_eq!(scene.party_followers[&-3].position, [8, 4]);
    step_right_once(&mut scene, &mut world); // [14, 4]
    assert_eq!(scene.party_followers[&-3].position, [10, 4]);
    assert_eq!(scene.party_followers[&-4].position, [8, 4]);

    // Parallel formation mode (270 [52]): follower -3 steps in the SAME direction simultaneously!
    scene
        .execute_party_command(&make_wave13_party_cmd(52), &world, ctx)
        .unwrap();
    step_right_once(&mut scene, &mut world); // player [14,4]->[16,4], follower -3 [10,4]->[12,4]
    assert_eq!(scene.player.position, [16, 4]);
    assert_eq!(scene.party_followers[&-3].position, [12, 4]);

    // Disable party following (270 [164]): followers stay stationary when player walks!
    scene
        .execute_party_command(&make_wave13_party_cmd(68), &world, ctx)
        .unwrap();
    scene
        .execute_party_command(&make_wave13_party_cmd(164), &world, ctx)
        .unwrap();
    step_right_once(&mut scene, &mut world); // player [16,4]->[18,4], followers stay put
    assert_eq!(scene.player.position, [18, 4]);
    assert_eq!(scene.party_followers[&-3].position, [12, 4]);
}

#[test]
fn wave13_character_shadows_cfg5_sysdb9_and_camera_center_sys131() {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let make_row = |path: &str| DatabaseRow {
        span: Span::new(0, 0),
        integers: Vec::new(),
        strings: vec![ws(path)],
    };
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: Vec::new(),
        rows: Vec::new(),
    };

    let mut world = WorldState::new();
    let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_type()).collect();
    types[9] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![
            make_row(""),
            make_row("CharaChip\\shadow_s.png"),
            make_row("CharaChip\\shadow_l.png"),
        ],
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
    world.systems.set_number(36, 1); // player shadow = 1
    for slot in 87..=91 {
        world.systems.set_number(slot, -1); // inherit player shadow
    }
    world.systems.set_number(88, 2); // follower -4 explicit shadow = 2

    let ev = make_wave13_event(1, 6, 5, 2);
    let map = sample_map(20, 20, 3, vec![ev]);
    let mut ts = make_tileset(16);
    ts.images[0] = ws("MapChip/base.png");
    let mut cfg_bytes = vec![0; 42];
    cfg_bytes[0] = 32;
    cfg_bytes[1] = 4;
    cfg_bytes[2] = 4;
    cfg_bytes[5] = 1; // shadows enabled!
    cfg_bytes[7] = 3;
    cfg_bytes[8] = 1;
    let cfg = make_wave13_config(cfg_bytes);

    let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [8, 8], &world).unwrap();
    scene.party_followers.get_mut(&-3).unwrap().graphic = "CharaChip/ally1.png".into();
    scene.party_followers.get_mut(&-4).unwrap().graphic = "CharaChip/ally2.png".into();
    scene.update_camera([320, 240]);

    let dims = |p: &str| -> Result<[u32; 2], String> {
        match p {
            "MapChip/base.png" => Ok([256, 256]),
            "CharaChip/shadow_s.png" | "CharaChip/shadow_l.png" => Ok([32, 16]),
            _ => Ok([96, 128]),
        }
    };
    let quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    let small_shadows: Vec<_> = quads
        .iter()
        .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_s.png".into()))
        .collect();
    let large_shadows: Vec<_> = quads
        .iter()
        .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_l.png".into()))
        .collect();
    assert_eq!(
        small_shadows.len(),
        2,
        "player + follower -3 (Sys[87]=-1) must share shadow_s"
    );
    assert_eq!(
        large_shadows.len(),
        2,
        "follower -4 (Sys[88]=2) + event 1 must use shadow_l"
    );
    assert!(
        small_shadows.iter().all(
            |q| matches!(q.layer, RenderLayer::MapInterleaved { sub_order, .. } if sub_order < 0)
        ),
        "shadow quads must render strictly below actors (sub_order < 0)"
    );

    // Lifting player via height_offset shrinks shadow while keeping it grounded
    let QuadGeometry::Rect { width: base_w, .. } = small_shadows[0].geometry else {
        panic!("expected rect");
    };
    scene.player.height_offset = 32;
    let lifted_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    let lifted_shadow = lifted_quads
        .iter()
        .find(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_s.png".into()))
        .unwrap();
    let QuadGeometry::Rect {
        width: lifted_w, ..
    } = lifted_shadow.geometry
    else {
        panic!("expected rect");
    };
    assert!(
        lifted_w < base_w,
        "shadow must shrink gently as actor rises ({lifted_w} < {base_w})"
    );

    // Bidirectional ActorProp field 5 sync with Sys[36] / Sys[87]
    scene.write_actor_prop(PLAYER_ACTOR_ID, 5, 2, &mut world);
    scene.write_actor_prop(-3, 5, 2, &mut world);
    assert_eq!(world.systems.number(36), 2);
    assert_eq!(world.systems.number(87), 2);

    // Disabled cfg[5]=0 emits zero shadow quads
    scene.shadows_enabled = false;
    let no_shadow_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    assert!(
        no_shadow_quads.iter().all(|q| q.texture
            != TextureRef::ImagePath("CharaChip/shadow_s.png".into())
            && q.texture != TextureRef::ImagePath("CharaChip/shadow_l.png".into())),
        "cfg[5]==0 must suppress character shadow quads"
    );

    // Sys[131..=132] camera center X/Y pixel offset
    let base_cam = scene.camera.position;
    world.systems.set_number(131, 24);
    world.systems.set_number(132, -16);
    scene.sync_camera_center_offset(&world);
    scene.refresh_camera_position([320, 240]);
    assert_eq!(scene.camera.position, [base_cam[0] + 24, base_cam[1] - 16]);
}

#[test]
fn wave13_legacy_316_serde_compat_all_new_fields() {
    let world = WorldState::new();
    let map = sample_map(4, 4, 3, vec![make_wave13_event(1, 2, 2, 0)]);
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();
    scene.shadow_paths.insert(1, "CharaChip/shadow.png".into());
    scene.player_trail.push_front(([2, 2], 6));
    scene.player.route = Some(ActiveRoute {
        commands: vec![],
        cursor: 0,
        repeat: false,
        skip_blocked: false,
        wait_frames: 0,
        path_goal: None,
        path_nodes: VecDeque::new(),
        path_avoid_events: false,
        path_allow_diagonal: true,
        forced: true,
    });
    let mut val = serde_json::to_value(&scene).unwrap();
    let obj = val.as_object_mut().unwrap();
    for key in [
        "event_directions",
        "shadows_enabled",
        "shadow_paths",
        "camera_center_offset",
        "player_trail",
        "last_player_step_dir",
    ] {
        assert!(obj.remove(key).is_some(), "expected MapScene key {key}");
    }
    let player_obj = obj.get_mut("player").unwrap().as_object_mut().unwrap();
    for key in ["opacity_offset", "opacity_offset_tween", "force_walk_anim"] {
        assert!(
            player_obj.remove(key).is_some(),
            "expected ActorState key {key}"
        );
    }
    let route_obj = player_obj
        .get_mut("route")
        .unwrap()
        .as_object_mut()
        .unwrap();
    for key in ["path_avoid_events", "path_allow_diagonal"] {
        assert!(
            route_obj.remove(key).is_some(),
            "expected ActiveRoute key {key}"
        );
    }
    let restored: MapScene = serde_json::from_value(val).unwrap();
    assert_eq!(restored.effective_event_directions(), restored.directions);
    assert!(!restored.shadows_enabled);
    assert!(restored.shadow_paths.is_empty());
    assert_eq!(restored.camera_center_offset, [0, 0]);
    assert!(restored.player_trail.is_empty());
    assert_eq!(restored.player.opacity_offset, 0);
    assert!(!restored.player.force_walk_anim);
    let restored_route = restored.player.route.as_ref().unwrap();
    assert!(restored_route.path_avoid_events);
    assert!(!restored_route.path_allow_diagonal);
}
