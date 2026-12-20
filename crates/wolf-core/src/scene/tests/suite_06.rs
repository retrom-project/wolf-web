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
