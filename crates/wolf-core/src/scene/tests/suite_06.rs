use super::*;

#[test]
fn cmp3x_commit5a_sliced_sysdb9_shadows_zero_based_and_pixel_trail_followers() {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut world = WorldState::new();
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: Vec::new(),
        rows: Vec::new(),
    };
    let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_type()).collect();
    types[9] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: Vec::new(),
            strings: vec![ws("CharaChip\\shadow_sheet.png")],
        }],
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
    // Sys[36] = 0 -> 0-based SysDB[9][0]; Sys[87] = -1 inherits; Sys[88] = -2 hides.
    world.systems.set_number(36, 0);
    world.systems.set_number(87, -1);
    world.systems.set_number(88, -2);
    world.systems.set_number(37, 1);

    let ev_with_shadow = make_wave13_event(1, 6, 5, 0);
    let ev_no_shadow = make_wave13_event(2, 7, 5, 0xFF);
    let map = sample_map(20, 20, 3, vec![ev_with_shadow, ev_no_shadow]);
    let mut ts = make_tileset(16);
    ts.images[0] = ws("MapChip/base.png");
    let mut cfg_bytes = vec![0; 42];
    cfg_bytes[0] = 32;
    cfg_bytes[1] = 4;
    cfg_bytes[2] = 4;
    cfg_bytes[5] = 1;
    cfg_bytes[7] = 3; // 3 patterns -> 3x4 sheet
    cfg_bytes[8] = 1;
    let cfg = make_wave13_config(cfg_bytes);

    let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [8, 8], &world).unwrap();
    scene.party_followers.get_mut(&-3).unwrap().graphic = "CharaChip/ally1.png".into();
    scene.party_followers.get_mut(&-4).unwrap().graphic = "CharaChip/ally2.png".into();
    scene.update_camera([320, 240]);

    let dims = |p: &str| -> Result<[u32; 2], String> {
        if p == "MapChip/base.png" {
            Ok([256, 256])
        } else {
            Ok([96, 128])
        }
    };
    let quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    let shadows: Vec<_> = quads
        .iter()
        .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_sheet.png".into()))
        .collect();
    // Player (Sys[36]=0) + Follower -3 (Sys[87]=-1) + Event 1 (shadow_graphic=0) = 3;
    // Follower -4 (Sys[88]=-2) and Event 2 (shadow_graphic=0xFF) emit NO shadow.
    assert_eq!(shadows.len(), 3);
    for q in &shadows {
        assert!((q.uv.u_max - q.uv.u_min - (1.0 / 3.0)).abs() < 1e-4);
        assert!((q.uv.v_max - q.uv.v_min - 0.25).abs() < 1e-4);
    }

    // Pixel-move caterpillar trail (`move_actor_pixels` -> follower -3 tracks player).
    let start_f3 = scene.party_followers[&-3].render_quarters;
    for _ in 0..8 {
        scene.move_actor_pixels(PLAYER_ACTOR_ID, 2, 0);
        scene.update_caterpillar_followers(&world);
    }
    let end_f3 = scene.party_followers[&-3].render_quarters;
    assert!(
        end_f3[0] > start_f3[0],
        "follower must trail player pixel movement"
    );
}

#[test]
fn erase_event_and_inactive_page_preserve_shadow_graphic_query_while_suppressing_render() {
    use wolf_data::{Database, DatabaseRow, DatabaseType, PageCondition};

    let mut world = WorldState::new();
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: Vec::new(),
        rows: Vec::new(),
    };
    let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_type()).collect();
    types[9] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![
            DatabaseRow {
                span: Span::new(0, 0),
                integers: Vec::new(),
                strings: vec![ws("CharaChip\\shadow_sheet.png")],
            },
            DatabaseRow {
                span: Span::new(0, 0),
                integers: Vec::new(),
                strings: vec![ws("CharaChip\\shadow_sheet.png")],
            },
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
    world.systems.set_number(36, -1); // no player shadow

    // Event 1 has shadow_graphic=1 (monster marker pattern like `竜姫ははらぺこなので` CE#180).
    let mut ev1 = make_wave13_event(1, 3, 3, 1);
    ev1.pages[0].conditions.conditions[0] = PageCondition {
        op: 0x21, // enabled (bit 0) + == (2 << 4)
        var: 2_000_005,
        value: 1,
    };
    world.globals.set_number(5, 1);

    let ev2 = make_wave13_event(2, 5, 3, 1);
    let map = sample_map(12, 12, 1, vec![ev1, ev2]);
    let ts = make_tileset(32);
    let mut scene = MapScene::load(0, &map, ts, None, [8, 8], &world).unwrap();
    scene.update_camera([320, 240]);

    assert_eq!(scene.query_actor(1, 8).unwrap(), 1);
    assert_eq!(scene.query_actor(2, 8).unwrap(), 1);

    // `op=173` (`execute_erase_event`) on Event 2 must preserve `shadow_graphic` for
    // `op=124 (0x1000, sel=8)` even after `reselect_all_pages`, while suppressing shadow quads.
    scene.execute_erase_event(2).unwrap();
    scene.reselect_all_pages(&world, true).unwrap();
    assert_eq!(
        scene.query_actor(2, 8).unwrap(),
        1,
        "erased event must preserve shadow_graphic (Game.exe sub_44B530 + sub_45DE60 case 8)"
    );
    assert_eq!(scene.query_actor(2, 12).unwrap(), 0); // active_page becomes 0

    // Deactivating Event 1's page via condition change must also preserve `shadow_graphic`.
    world.globals.set_number(5, 0);
    scene.reselect_all_pages(&world, true).unwrap();
    assert_eq!(scene.query_actor(1, 8).unwrap(), 1);
    assert_eq!(scene.query_actor(1, 12).unwrap(), 0);

    // Neither inactive Event 1 nor erased Event 2 may emit a shadow quad when rendered.
    let dims = |p: &str| {
        if p == "MapChip/base.png" {
            Ok([256, 256])
        } else {
            Ok([96, 128])
        }
    };
    let quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    let shadows: Vec<_> = quads
        .iter()
        .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_sheet.png".into()))
        .collect();
    assert_eq!(shadows.len(), 0);
}

#[test]
fn player_touch_step_start_expansion_reaches_two_tiles_and_collects_multiple_events() {
    use crate::host::InputState;

    let mut world = WorldState::new();
    let make_npc = |id: u32, x: u32, y: u32, exp: (u8, u8)| {
        let mut pg = make_page(3, 0, 0, 0, 2);
        pg.graphic.name = ws("CharaChip/npc.png");
        pg.flags = 0x23; // solid, half_height = true
        pg.collision_width = exp.0;
        pg.collision_height = exp.1;
        MapEvent {
            span: Span::new(0, 0),
            id,
            name: ws(&format!("Npc{id}")),
            x,
            y,
            pages: vec![pg],
        }
    };
    // Passable floor warp (graphic empty, through=false, exp=(0,0)) must NOT fire on step-start
    // before landing, only on step-end overlap (`sub_447900`).
    let mut warp_pg = make_page(3, 0, 0, 0, 2);
    warp_pg.graphic.name = ws("");
    warp_pg.flags = 0x00;
    let warp_ev = MapEvent {
        span: Span::new(0, 0),
        id: 20,
        name: ws("FloorWarp"),
        x: 15,
        y: 10,
        pages: vec![warp_pg],
    };

    let map = sample_map(
        25,
        25,
        1,
        vec![
            make_npc(1, 10, 10, (3, 3)),
            make_npc(2, 12, 10, (3, 3)),
            warp_ev,
        ],
    );
    let mut scene = MapScene::load(1, &map, make_tileset(32), None, [11, 10], &world).unwrap();
    scene.player.half_height = true;
    scene.player.step_width = 2;

    // Step Right from (11,10) -> (12,10) would bump into Npc2 (12,10), so place player at (11,11)
    // and step Down to (11,12) -> distance to Npc1 (10,10) is dx=2, dy=4 half-tiles (2 full tiles).
    scene.player.position = [22, 22];
    let mut down = InputState::default();
    down.logical.directions[3] = 1;
    scene
        .tick_with_options(
            &mut world,
            [640, 480],
            Some(&down),
            InputPolicy::default(),
            true,
            true,
        )
        .unwrap();
    assert_eq!(scene.player.position, [22, 24]);
    let ids: Vec<u32> = scene
        .scan_touch_triggers()
        .into_iter()
        .map(|t| t.event_id)
        .collect();
    assert_eq!(
        ids,
        vec![1, 2],
        "sub_4486C0 must fire BOTH overlapping exp=(3,3) solid NPCs at 2-tile vertical distance"
    );

    // Stepping straight Right from (11,10) -> (12,10) on a map with only Npc1 at (10,10):
    // dx = 4 half-tiles (2 full tiles) <= ex + 1 (4) MUST still fire Npc1 on step-start.
    let single_map = sample_map(
        25,
        25,
        1,
        vec![make_npc(1, 10, 10, (3, 3)), make_npc(99, 1, 1, (0, 0))],
    );
    let mut single_scene =
        MapScene::load(2, &single_map, make_tileset(32), None, [11, 10], &world).unwrap();
    single_scene.player.half_height = true;
    single_scene.player.step_width = 2;
    let mut right = InputState::default();
    right.logical.directions[5] = 1;
    single_scene
        .tick_with_options(
            &mut world,
            [640, 480],
            Some(&right),
            InputPolicy::default(),
            true,
            true,
        )
        .unwrap();
    assert_eq!(single_scene.player.position, [24, 20]);
    let ids_x: Vec<u32> = single_scene
        .scan_touch_triggers()
        .into_iter()
        .map(|t| t.event_id)
        .collect();
    assert_eq!(
        ids_x,
        vec![1],
        "sub_4486C0 must fire exp=(3,3) solid NPC at 2-tile horizontal distance (dx=4 <= 3+1)"
    );

    // Stepping onto passable FloorWarp at (15,10) from (14,10): must NOT fire at step-start,
    // and MUST fire once the step finishes (`moved_this_tick`).
    scene.player.position = [28, 20];
    scene.player.step = None;
    scene
        .tick_with_options(
            &mut world,
            [640, 480],
            Some(&right),
            InputPolicy::default(),
            true,
            true,
        )
        .unwrap();
    assert!(
        !scene.scan_touch_triggers().iter().any(|t| t.event_id == 20),
        "passable floor trigger must wait until step completes (`sub_449E50`)"
    );
    let mut fired_on_arrive = false;
    for _ in 0..30 {
        scene
            .tick_with_options(
                &mut world,
                [640, 480],
                None,
                InputPolicy::default(),
                true,
                true,
            )
            .unwrap();
        if scene.scan_touch_triggers().iter().any(|t| t.event_id == 20) {
            fired_on_arrive = true;
            break;
        }
    }
    assert!(
        fired_on_arrive,
        "passable floor trigger must fire via sub_447900 on step completion"
    );
}

#[test]
fn full_tile_step_ignores_half_shifted_solid_event_above_floor_touch() {
    use crate::host::InputState;

    let mut world = WorldState::new();

    // Reproduces Chevalier Historie Map010 Ev#17 ("move" at (11,4), gfx="", trig=3, flags=0x23)
    // paired with Ev#21 ("KABEJIRI" at (11,4), gfx="kabejiri.png", trig=0, flags=0x63 -> 0x40 shifts
    // Y up by 1 half-tile to [22, 7]). In native `sub_445390`, `step_width == 2` must NOT check
    // `to[1] - 1`, so walking UP from [22, 10] -> [22, 8] succeeds and fires Ev#17 on arrival.
    let mut hole_pg = make_page(3, 0, 0, 0, 2);
    hole_pg.graphic.name = ws("");
    hole_pg.flags = 0x23;
    let hole_ev = MapEvent {
        span: Span::new(0, 0),
        id: 17,
        name: ws("move"),
        x: 11,
        y: 4,
        pages: vec![hole_pg],
    };

    let mut wall_pg = make_page(0, 0, 0, 0, 2);
    wall_pg.flags = 0x63; // 0x40 (Y - 1 half-tile -> [22, 7]) | 0x20 (half_height) | solid
    wall_pg.graphic.name = ws("CharaChip/kabejiri.png");
    let wall_ev = MapEvent {
        span: Span::new(0, 0),
        id: 21,
        name: ws("KABEJIRI"),
        x: 11,
        y: 4,
        pages: vec![wall_pg],
    };

    let map = sample_map(25, 25, 1, vec![hole_ev, wall_ev]);
    let mut scene = MapScene::load(10, &map, make_tileset(32), None, [11, 5], &world).unwrap();
    scene.player.half_height = true;
    scene.player.step_width = 2;
    assert_eq!(scene.events[&17].actor.position, [22, 8]);
    assert_eq!(scene.events[&21].actor.position, [22, 7]);

    // Half-tile movement (`step_width == 1`) with `half_height == true` MUST still be blocked by [22, 7].
    assert!(!scene.can_step(
        PLAYER_ACTOR_ID,
        [22, 9],
        [22, 8],
        8,
        StepCheckOptions {
            through: false,
            half_height: true,
            step_width: 1,
            avoid_events: true,
        },
    ));

    // Full-tile movement (`step_width == 2`) with `half_height == true` MUST step onto [22, 8]
    // and trigger Ev#17 on arrival.
    let mut up = InputState::default();
    up.logical.directions[2] = 1;
    scene
        .tick_with_options(
            &mut world,
            [640, 480],
            Some(&up),
            InputPolicy::default(),
            true,
            true,
        )
        .unwrap();
    assert_eq!(
        scene.player.position,
        [22, 8],
        "full-tile player must step onto [22, 8] without being blocked by 0x40-shifted Ev#21 at [22, 7]"
    );
    let mut fired_hole = false;
    for _ in 0..30 {
        scene
            .tick_with_options(
                &mut world,
                [640, 480],
                None,
                InputPolicy::default(),
                true,
                true,
            )
            .unwrap();
        if scene.scan_touch_triggers().iter().any(|t| t.event_id == 17) {
            fired_hole = true;
            break;
        }
    }
    assert!(
        fired_hole,
        "passable floor PlayerTouch Ev#17 at [22, 8] must trigger when step completes"
    );
}

#[test]
fn decide_triggers_collect_under_player_and_solid_front_without_shadowing() {
    let world = WorldState::new();
    let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
    ts.flags[33] = 0x80; // base tile 1 is a counter tile

    // Ev#11: invisible, `through = true` (`0x08`) Decide placeholder at (10, 9) under player.
    let mut p_under = make_page(0, 0, 0, 0, 2);
    p_under.graphic.name = ws("");
    p_under.flags = 0x23; // through (0x08)? wait: 0x08 is through; 0x23 = no graphic on passable tile
    let ev_under = MapEvent {
        span: Span::new(0, 0),
        id: 11,
        name: ws("TutorialFairy"),
        x: 10,
        y: 9,
        pages: vec![p_under],
    };
    // Ev#12: solid Decide door directly in front at (10, 10).
    let p_door = make_page(0, 0, 0, 0, 2);
    let ev_door = MapEvent {
        span: Span::new(0, 0),
        id: 12,
        name: ws("YellowDoor"),
        x: 10,
        y: 10,
        pages: vec![p_door],
    };
    // Ev#13: passable Decide floor marker 1 half-tile right of player (not overlapping ex=0).
    let mut p_side = make_page(0, 0, 0, 0, 2);
    p_side.graphic.name = ws("");
    p_side.flags = 0x08;
    let ev_side = MapEvent {
        span: Span::new(0, 0),
        id: 13,
        name: ws("AdjacentFloor"),
        x: 11,
        y: 9,
        pages: vec![p_side],
    };
    // Ev#14: passable Decide marker sitting on counter tile (12, 9); Ev#15: solid NPC behind at (13, 9).
    let mut p_on_counter = make_page(0, 0, 0, 0, 2);
    p_on_counter.graphic.name = ws("");
    p_on_counter.flags = 0x08;
    let ev_on_counter = MapEvent {
        span: Span::new(0, 0),
        id: 14,
        name: ws("CounterOverlay"),
        x: 12,
        y: 9,
        pages: vec![p_on_counter],
    };
    let ev_behind_counter = MapEvent {
        span: Span::new(0, 0),
        id: 15,
        name: ws("Shopkeeper"),
        x: 13,
        y: 9,
        pages: vec![make_page(0, 0, 0, 0, 2)],
    };

    let mut map = sample_map(
        20,
        15,
        1,
        vec![ev_under, ev_door, ev_side, ev_on_counter, ev_behind_counter],
    );
    map.tiles.as_mut().unwrap()[(12 * 15) + 9] = 1; // counter tile at (12, 9)

    let mut scene = MapScene::load(7, &map, ts, None, [10, 9], &world).unwrap();
    scene.player.direction = 2; // facing down toward Ev#12 at (10, 10)
    // Shift Ev#13 to 1 half-tile right of player (`[21, 18]`) to verify exact `dx <= ex` under-player bound.
    scene.events.get_mut(&13).unwrap().actor.position = [21, 18];

    let hits = scene.scan_decide_triggers();
    let ids: Vec<u32> = hits.iter().map(|t| t.event_id).collect();
    assert_eq!(
        ids,
        vec![11, 12],
        "sub_449FA0 must collect both under-player Ev#11 and solid front Ev#12 without matching 1-half-tile side Ev#13"
    );

    // Move player to (11, 9) facing right (6) toward counter (12, 9): passable Ev#14 on counter
    // must be skipped (`!sub_44B4A0`) so counter reach-over triggers solid Ev#15 at (13, 9).
    scene.player.position = [22, 18];
    scene.player.direction = 6;
    scene.events.get_mut(&13).unwrap().actor.position = [0, 0];
    let counter_hits = scene.scan_decide_triggers();
    let counter_ids: Vec<u32> = counter_hits.iter().map(|t| t.event_id).collect();
    assert_eq!(
        counter_ids,
        vec![15],
        "passable front event on counter tile must not block solid counter reach-over target"
    );
}

#[test]
fn route61_deep_search_budget_and_route28_55_actor_prop_writes() {
    let mut world = WorldState::new();
    // Build a 40x32 serpentine maze whose shortest path from (0,0) to (0,2) winds >600 tiles,
    // exceeding Route 60's short budget (`2*(0^2+2^2)+500 = 508`) while succeeding under Route 61's
    // `+15_000` deep search budget (`GamePro.exe 0x42d263`).
    let mw = 40u32;
    let mh = 32u32;
    let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
    ts.flags[33] = 0x0F; // base tile 1 = solid wall
    let mut tiles = vec![1i32; (mw * mh) as usize];
    // Outer corridor along row 0 (x=0..39) and col 39 (y=0..31) -> enters zigzag at (38, 31)
    for x in 0..mw {
        tiles[(x * mh) as usize] = 0;
    }
    for y in 0..mh {
        tiles[((mw - 1) * mh + y) as usize] = 0;
    }
    tiles[(38 * mh + (mh - 1)) as usize] = 0;
    // Zigzag rows y = 31, 29, 27, ..., 3 across x = 1..=37 (15 rows * 37 = 555 tiles)
    let mut at_left = false;
    let mut row_y = mh - 1;
    loop {
        for x in 1..=37 {
            tiles[(x * mh + row_y) as usize] = 0;
        }
        if row_y == 3 {
            break;
        }
        let bridge_x = if at_left { 37 } else { 1 };
        tiles[(bridge_x * mh + (row_y - 1)) as usize] = 0;
        at_left = !at_left;
        row_y -= 2;
    }
    // Final step from (1, 3) -> (0, 3) -> goal (0, 2)
    tiles[3] = 0;
    tiles[2] = 0;

    let mut ev = make_wave13_event(1, 0, 0, 0);
    ev.pages[0].flags = 0;
    let mut map = sample_map(mw, mh, 1, vec![ev]);
    map.tiles = Some(tiles);
    let mut scene = MapScene::load(0, &map, ts, None, [20, 20], &world).unwrap();

    // Route 60 (short budget = 2*(0^2 + 2^2) + 500 = 508) MUST fail on the >600-tile maze.
    let route_60 = make_wave13_route_cmd(
        1,
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 60,
            args: vec![0, 2],
        }],
    );
    scene
        .execute_route_command(&route_60, &mut world, VarContext::default())
        .unwrap();
    assert_eq!(
        scene.events[&1].actor.position,
        [0, 0],
        "Route 60 short budget (~508) must not solve >600-tile maze"
    );

    // Route 61 (deep budget = +15_000) MUST find the path and begin stepping immediately!
    let route_61 = make_wave13_route_cmd(
        1,
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 61,
            args: vec![0, 2],
        }],
    );
    scene
        .execute_route_command(&route_61, &mut world, VarContext::default())
        .unwrap();
    assert_eq!(
        scene.events[&1].actor.position,
        [2, 0],
        "Route 61 (+15_000 budget) must solve >600-tile maze and take first cardinal step"
    );

    // Route 28 (`=`) & Route 55 (`+=`) writing `ActorProp` (`9_190_000` "This Event" bound to target)
    // AND reading live `9_190_004` into `V[10]`.
    let route_var_ops = make_wave13_route_cmd(
        1,
        vec![
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 28,
                args: vec![9_190_004, 12], // Ev#1 height_offset = 12
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 55,
                args: vec![9_190_004, 8], // Ev#1 height_offset += 8 -> 20
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 28,
                args: vec![2_000_010, 9_190_004], // V[10] = live Ev#1 height_offset (20)
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 55,
                args: vec![9_190_007, -5], // Ev#1 offset_x += -5
            },
        ],
    );
    scene.events.get_mut(&1).unwrap().actor.step = None;
    scene
        .execute_route_command(&route_var_ops, &mut world, VarContext::default())
        .unwrap();
    assert_eq!(scene.events[&1].actor.height_offset, 20);
    assert_eq!(scene.events[&1].actor.offset_x, -5);
    assert_eq!(world.globals.number(10), 20);
}

#[test]
fn op130_var_resolved_targets_and_preset_var_fields() {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut world = WorldState::new();
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: Vec::new(),
        rows: Vec::new(),
    };
    let mut types: Vec<DatabaseType> = (0..8).map(|_| empty_type()).collect();
    // SysDB[7] row 0 stores variable addresses `[V[1], V[2], V[3]]` for preset `-10001`!
    types[7] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![1000, 1001, 1002],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![2_000_001, 2_000_002, 2_000_003],
            strings: Vec::new(),
        }],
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
    world.globals.set_number(1, 9);
    world.globals.set_number(2, 6);
    world.globals.set_number(3, 7);

    let ev5 = make_wave13_event(5, 1, 1, 0);
    let map = sample_map(16, 16, 1, vec![ev5]);
    let mut scene = MapScene::load(2, &map, make_tileset(32), None, [2, 2], &world).unwrap();
    let raw = |opcode: u32, args: Vec<i32>, strs: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strs.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1. op=130 preset `-10001` resolves SysDB[7] variable addresses and multiplies x/y by 2 even with flags=1
    let preset_req = scene
        .execute_transfer_command(
            &raw(130, vec![-10_001, 0, 0, 0, 1], vec![]),
            &world,
            VarContext::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(preset_req.map_id, 9);
    assert_eq!([preset_req.x_half_tiles, preset_req.y_half_tiles], [12, 14]);

    // 2. op=130 variable-resolved `args[0]` (`V[4] = -2` -> Player forced onto CURRENT map 2 ignoring args[3]=99)
    world.globals.set_number(4, -2);
    let var_player_req = scene
        .execute_transfer_command(
            &raw(130, vec![2_000_004, 5, 6, 99, 0], vec![]),
            &world,
            VarContext::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        var_player_req.map_id, 2,
        "var-resolved -2 must stay on current map"
    );
    assert_eq!(scene.player.position, [10, 12]);

    // `V[4] = -1` -> ThisEvent (Ev#5 in ctx); `V[4] = -1000` -> no-op
    let ev5_ctx = VarContext {
        map_id: Some(2),
        event_id: Some(5),
        common_event: None,
    };
    world.globals.set_number(4, -1);
    assert!(
        scene
            .execute_transfer_command(
                &raw(130, vec![2_000_004, 3, 4, -1, 0], vec![]),
                &world,
                ev5_ctx,
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(scene.events[&5].actor.position, [6, 8]);
    world.globals.set_number(4, -1000);
    assert!(
        scene
            .execute_transfer_command(
                &raw(130, vec![2_000_004, 9, 9, -1, 0], vec![]),
                &world,
                ev5_ctx,
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(scene.events[&5].actor.position, [6, 8]);
}

#[test]
fn op270_overlays_indirect_var_shift_compact_and_save_restore() {
    let mut world = WorldState::new();
    let map = sample_map(16, 16, 1, vec![]);
    let mut scene = MapScene::load(2, &map, make_tileset(32), None, [2, 2], &world).unwrap();
    let raw = |opcode: u32, args: Vec<i32>, strs: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strs.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };
    let ctx = VarContext::default();

    scene
        .execute_party_command(&raw(270, vec![2, 1], vec!["CharaChip/p1.png"]), &world, ctx)
        .unwrap();
    scene
        .execute_party_command(&raw(270, vec![2, 2], vec!["CharaChip/p2.png"]), &world, ctx)
        .unwrap();
    scene
        .player
        .overlay_graphics
        .insert(1, "CharaChip/hat1.png".into());
    scene
        .player
        .overlay_graphics
        .insert(2, "CharaChip/cape.png".into());
    scene
        .actor_mut(-3)
        .unwrap()
        .overlay_graphics
        .insert(1, "CharaChip/hat2.png".into());

    // Save (116) captures base graphics + overlays; Insert (mode 1) shifts overlays.
    scene
        .execute_party_command(&raw(270, vec![116], vec![]), &world, ctx)
        .unwrap();
    scene
        .execute_party_command(
            &raw(270, vec![1, 1], vec!["CharaChip/new.png"]),
            &world,
            ctx,
        )
        .unwrap();
    assert!(scene.player.overlay_graphics.is_empty());
    assert_eq!(
        scene
            .actor(-3)
            .unwrap()
            .overlay_graphics
            .get(&1)
            .map(String::as_str),
        Some("CharaChip/hat1.png")
    );
    assert_eq!(
        scene
            .actor(-4)
            .unwrap()
            .overlay_graphics
            .get(&1)
            .map(String::as_str),
        Some("CharaChip/hat2.png")
    );

    // Mode 3 with 3-arg indirect string var removes matching overlay while keeping non-matching cape.
    world
        .globals
        .set_string(8, "CharaChip/hat1.png".into())
        .unwrap();
    world.globals.set_number(5, 3_000_008);
    scene
        .execute_party_command(&raw(270, vec![0x103, 0, 2_000_005], vec![]), &world, ctx)
        .unwrap();
    assert!(!scene.actor(-3).unwrap().overlay_graphics.contains_key(&1));
    assert_eq!(
        scene
            .actor(-3)
            .unwrap()
            .overlay_graphics
            .get(&2)
            .map(String::as_str),
        Some("CharaChip/cape.png")
    );

    // Clear slot 2 + compact (4) shifts slot 3 + `hat2` to slot 2; Clear all + Restore recovers saved.
    scene
        .execute_party_command(&raw(270, vec![0, 2], vec![]), &world, ctx)
        .unwrap();
    scene
        .execute_party_command(&raw(270, vec![4], vec![]), &world, ctx)
        .unwrap();
    assert_eq!(scene.actor(-3).unwrap().graphic, "CharaChip/p2.png");
    assert_eq!(
        scene
            .actor(-3)
            .unwrap()
            .overlay_graphics
            .get(&1)
            .map(String::as_str),
        Some("CharaChip/hat2.png")
    );
    assert!(scene.actor(-4).unwrap().overlay_graphics.is_empty());
    scene
        .execute_party_command(&raw(270, vec![20], vec![]), &world, ctx)
        .unwrap();
    scene
        .execute_party_command(&raw(270, vec![132], vec![]), &world, ctx)
        .unwrap();
    assert_eq!(scene.player.graphic, "CharaChip/p1.png");
    assert_eq!(
        scene.player.overlay_graphics.get(&1).map(String::as_str),
        Some("CharaChip/hat1.png")
    );
    assert_eq!(
        scene
            .actor(-3)
            .unwrap()
            .overlay_graphics
            .get(&1)
            .map(String::as_str),
        Some("CharaChip/hat2.png")
    );
}

#[test]
fn op280_speed_power_of_two_and_infinite_horizontal_vertical_shake() {
    let world = WorldState::new();
    let map = sample_map(16, 16, 1, vec![]);
    let mut scene = MapScene::load(2, &map, make_tileset(32), None, [2, 2], &world).unwrap();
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
    let ctx = VarContext::default();

    scene
        .execute_map_effect_command(&raw(280, vec![0x032, 99_999]), &world, ctx)
        .unwrap();
    assert_eq!(
        (
            scene.screen_shake.power,
            scene.screen_shake.speed,
            scene.screen_shake.remaining_ticks
        ),
        (4, 8, 100_000)
    );
    scene
        .execute_map_effect_command(&raw(280, vec![0x141, 99_999]), &world, ctx)
        .unwrap();
    assert_eq!(
        (
            scene.screen_shake.vertical_power,
            scene.screen_shake.vertical_speed,
            scene.screen_shake.vertical_remaining_ticks
        ),
        (2, 16, 100_000)
    );
    for _ in 0..500 {
        scene.screen_shake.tick();
    }
    assert_eq!(
        (
            scene.screen_shake.remaining_ticks,
            scene.screen_shake.vertical_remaining_ticks
        ),
        (100_000, 100_000)
    );
    scene
        .execute_map_effect_command(&raw(280, vec![0x200, 0]), &world, ctx)
        .unwrap();
    assert!(!scene.screen_shake.is_active());
}

#[test]
fn missing_scene_image_callback_skips_fallback_probes_and_reports_genuine_misses() {
    use crate::render_scene::{RenderLayer, TextureRef};

    let world = WorldState::new();
    let ev = make_wave13_event(1, 1, 1, 0);
    let map = sample_map(8, 8, 1, vec![ev]);
    let mut scene = MapScene::load(0, &map, make_tileset(32), None, [0, 0], &world).unwrap();
    scene.events.get_mut(&1).unwrap().actor.graphic = "CharaChip/missing_actor.png".into();
    scene.events.get_mut(&1).unwrap().actor.tile_id = -1;
    scene.events.get_mut(&1).unwrap().actor.shadow_graphic = u8::MAX;
    scene.player.graphic = "CharaChip/hero.png".into();
    scene.parallax.path = "Data/Picture/sky.png".into();
    scene.fog.path = "fog.png".into();
    scene.fog.opacity = 255;
    scene.shadows_enabled = true;
    scene.player_shadow_row = Some(0);
    scene.shadow_paths.insert(0, "Picture/shadow_ok.png".into());

    let dims = |path: &str| match path {
        "MapChip/base.png" => Ok([256, 128]),
        "CharaChip/hero.png" | "Picture/shadow_ok.png" => Ok([96, 128]),
        "Picture/sky.png" | "Picture/fog.png" => Ok([64, 64]),
        other => Err(format!("asset not found: {other}")),
    };
    let mut misses = Vec::new();
    let quads = scene
        .emit_draw_quads_with_zoom_and_missing([64, 64], None, dims, |path, _| {
            misses.push(path.to_owned());
        })
        .unwrap();
    assert!(quads.iter().any(|q| {
        q.layer == RenderLayer::MapParallax
            && q.texture == TextureRef::ImagePath("Picture/sky.png".into())
    }));
    assert!(quads.iter().any(|q| {
        q.layer == RenderLayer::MapFog
            && q.texture == TextureRef::ImagePath("Picture/fog.png".into())
    }));
    assert_eq!(
        misses,
        vec!["CharaChip/missing_actor.png".to_owned()],
        "fallback-resolved fog and parallax must not trigger missing-image callbacks"
    );

    // Genuinely missing parallax, fog, shadow, and actor graphics each report once.
    scene.parallax.path = "Data/Picture/no_sky.png".into();
    scene.fog.path = "no_fog.png".into();
    scene.shadow_paths.insert(0, "Picture/no_shadow.png".into());
    misses.clear();
    scene
        .emit_draw_quads_with_zoom_and_missing([64, 64], None, dims, |path, _| {
            misses.push(path.to_owned());
        })
        .unwrap();
    assert_eq!(
        misses,
        vec![
            "Data/Picture/no_sky.png".to_owned(),
            "CharaChip/missing_actor.png".to_owned(),
            "Picture/no_shadow.png".to_owned(),
            "no_fog.png".to_owned(),
        ]
    );
}

#[test]
fn route_target_remap_does_not_alias_out_of_range_dynamic_event_ids() {
    let mut world = WorldState::new();
    let ev1 = make_wave13_event(1, 2, 2, 0);
    let map = sample_map(8, 8, 1, vec![ev1]);
    let mut scene = MapScene::load(0, &map, make_tileset(32), None, [0, 0], &world).unwrap();
    scene
        .make_dynamic_event(
            MakeEventParams {
                x: 3,
                y: 3,
                half: false,
                explicit_id: Some(8_000),
                trigger: Some(0),
                extend: None,
                copy_from: None,
                shade: None,
                one_by_one: false,
                graphic: String::new(),
            },
            &world,
        )
        .unwrap();
    scene
        .make_dynamic_event(
            MakeEventParams {
                x: 4,
                y: 4,
                half: false,
                explicit_id: Some(8_001),
                trigger: Some(0),
                extend: None,
                copy_from: None,
                shade: None,
                one_by_one: false,
                graphic: String::new(),
            },
            &world,
        )
        .unwrap();
    // Ensure a follower at slot -3 exists to verify 8001 does not alias `9_180_014`.
    let party_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 270,
        args: vec![1, 2],
        indent: 0,
        strings: vec![ws("CharaChip/p2.png")],
        terminator: 0,
        movement: None,
        extension: None,
    };
    scene
        .execute_party_command(&party_cmd, &world, VarContext::default())
        .unwrap();

    for dyn_id in [8_000, 8_001] {
        let route_cmd = make_wave13_route_cmd(
            dyn_id,
            vec![RouteCommand {
                span: Span::new(0, 0),
                opcode: 28,
                args: vec![9_190_004, 99],
            }],
        );
        scene
            .execute_route_command(&route_cmd, &mut world, VarContext::default())
            .unwrap();
    }
    assert_eq!(
        scene.player.height_offset, 0,
        "event ID 8000 must not alias Player ActorProp 9_180_004"
    );
    assert_eq!(
        scene.actor(-3).unwrap().height_offset,
        0,
        "event ID 8001 must not alias Follower ActorProp 9_180_014"
    );

    // Valid event ID (< 8000) still binds `9_190_004` -> `9_100_014`.
    let valid_cmd = make_wave13_route_cmd(
        1,
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 28,
            args: vec![9_190_004, 17],
        }],
    );
    scene
        .execute_route_command(&valid_cmd, &mut world, VarContext::default())
        .unwrap();
    assert_eq!(scene.events[&1].actor.height_offset, 17);
}

#[test]
fn emit_draw_quads_memoizes_tile_dimensions_per_frame() {
    let map = sample_map(20, 15, 3, vec![]);
    let tileset = make_tileset(16);
    let world = WorldState::new();
    let scene = MapScene::load(1, &map, tileset, None, [0, 0], &world).unwrap();
    let mut dim_calls = 0usize;
    let quads = scene
        .emit_draw_quads_with_zoom_and_missing(
            [640, 480],
            None,
            |path| {
                dim_calls += 1;
                assert_eq!(path, "MapChip/base.png");
                Ok([256, 256])
            },
            |_, _| {},
        )
        .unwrap();
    assert!(
        quads.len() >= 300,
        "expected >=300 tile quads, got {}",
        quads.len()
    );
    assert_eq!(
        dim_calls, 1,
        "per-frame memoization must query host dimensions once per unique tileset path, not once per tile cell"
    );
}
