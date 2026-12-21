use super::*;

#[test]
fn wave13b_event_name_by_id_actor_names_sync_and_query_actor_18_to_30() {
    let mut world = WorldState::new();
    let mut ev1 = make_wave13_event(7, 2, 2, 0);
    ev1.name = ws("Helena");
    ev1.pages[0].movement.move_speed = 4;
    ev1.pages[0].movement.move_frequency = 2;
    ev1.pages[0].movement.animation_speed = 5;
    ev1.pages[0].graphic.opacity = 180;
    ev1.pages[0].flags = 0x08; // through = true
    let mut ev2 = make_wave13_event(8, 3, 2, 0);
    ev2.name = ws("Ghost");
    ev2.pages[0].graphic.name = ws(""); // graphicless!
    let map = sample_map(8, 8, 1, vec![ev1, ev2]);
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();

    // 1. event_name_by_id + world.actor_names sync
    assert_eq!(scene.event_name_by_id(7), Some("Helena"));
    assert_eq!(scene.event_name_by_id(8), Some("Ghost"));
    assert_eq!(scene.event_name_by_id(999), None);
    scene.sync_actor_props_to_world(&mut world);
    assert_eq!(
        world.actor_names.get(&7).map(String::as_str),
        Some("Helena")
    );
    assert_eq!(world.actor_names.get(&8).map(String::as_str), Some("Ghost"));

    // 2. query_actor selectors 18..=30 on graphic-bearing event 7
    {
        let a = &mut scene.events.get_mut(&7).unwrap().actor;
        a.frame = 2;
        a.offset_x = 13;
        a.offset_y = -7;
        a.height_offset = 10;
    }
    assert_eq!(scene.query_actor(7, 18).unwrap(), 3); // patterns
    assert_eq!(scene.query_actor(7, 19).unwrap(), 4); // chara direction rows
    assert_eq!(scene.query_actor(7, 20).unwrap(), 3); // dir=2 (row 0), frame=2 -> cell 3
    // Verify row = direction mapping (`Itsuka Mita Yume` `CE#381` icon replacement, IDA `sub_9B1FE0`):
    scene.events.get_mut(&7).unwrap().actor.direction = 4; // row 1
    assert_eq!(scene.query_actor(7, 20).unwrap(), 6); // 1*3 + 2 + 1 = 6
    scene.events.get_mut(&7).unwrap().actor.direction = 6; // row 2
    scene.events.get_mut(&7).unwrap().actor.frame = 1;
    assert_eq!(scene.query_actor(7, 20).unwrap(), 8); // 2*3 + 1 + 1 = 8
    scene.events.get_mut(&7).unwrap().actor.direction = 8; // row 3
    scene.events.get_mut(&7).unwrap().actor.frame = 0;
    assert_eq!(scene.query_actor(7, 20).unwrap(), 10); // 3*3 + 0 + 1 = 10
    // T.png / TX.png / $.png sheet modes & tile_id >= 0:
    scene.events.get_mut(&7).unwrap().actor.graphic = "CharaChip/HeroT.png".into();
    assert_eq!(scene.query_actor(7, 18).unwrap(), 4); // patterns + 1
    assert_eq!(scene.query_actor(7, 20).unwrap(), 13); // idle standing col 0, row 3 -> 3*4 + 0 + 1
    scene.events.get_mut(&7).unwrap().actor.graphic = "CharaChip/Hero$.png".into();
    assert_eq!(scene.query_actor(7, 18).unwrap(), 1);
    assert_eq!(scene.query_actor(7, 19).unwrap(), 1);
    assert_eq!(scene.query_actor(7, 20).unwrap(), 1);
    scene.events.get_mut(&7).unwrap().actor.graphic = "CharaChip/helena.png".into();
    scene.events.get_mut(&7).unwrap().actor.direction = 2;
    scene.events.get_mut(&7).unwrap().actor.frame = 2;
    scene.events.get_mut(&7).unwrap().actor.forced_cell = Some(9);
    assert_eq!(scene.query_actor(7, 20).unwrap(), 9); // honors forced_cell within cols*rows
    assert_eq!(scene.query_actor(7, 21).unwrap(), 13); // offset_x
    assert_eq!(scene.query_actor(7, 22).unwrap(), -7); // offset_y
    assert_eq!(scene.query_actor(7, 23).unwrap(), 4); // move_speed
    assert_eq!(scene.query_actor(7, 24).unwrap(), 2); // move_frequency
    assert_eq!(scene.query_actor(7, 25).unwrap(), 5); // anim_speed
    assert_eq!(scene.query_actor(7, 26).unwrap(), 180); // opacity
    assert_eq!(scene.query_actor(7, 27).unwrap(), 1); // through

    // Graphicless event 8 returns 0 for graphic-dependent selectors 18..=22
    scene.events.get_mut(&8).unwrap().actor.offset_x = 99;
    scene.events.get_mut(&8).unwrap().actor.offset_y = -44;
    for sel in 18..=22 {
        assert_eq!(
            scene.query_actor(8, sel).unwrap(),
            0,
            "graphicless sel {sel} must be 0"
        );
    }

    // 3. Selectors 28/29 apply zoom around center + screen shake (`GamePro.exe 0xa00408`)
    let raw_x = scene.query_actor(7, 6).unwrap();
    let raw_y = scene.query_actor(7, 7).unwrap() - 10; // minus height_offset
    let zoom = SceneZoom {
        center: [0.0, 0.0],
        scale_percent: 200.0,
    };
    assert_eq!(
        scene.query_actor_with_zoom(7, 28, Some(zoom)).unwrap(),
        raw_x * 2
    );
    assert_eq!(
        scene.query_actor_with_zoom(7, 29, Some(zoom)).unwrap(),
        raw_y * 2
    );

    // 4. Selector 30 directional passability bitmask (all 4 directions open in middle of map)
    assert_eq!(scene.query_actor(7, 30).unwrap(), 0b1111);
}

#[test]
fn sys49_chara_y_offset_and_sys50_immediate_route_bypass() {
    let mut world = WorldState::new();
    let ev1 = make_wave13_event(7, 2, 2, 0);
    let map = sample_map(8, 8, 1, vec![ev1]);
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [1, 1], &world).unwrap();

    let dims = |path: &str| {
        if path.contains("base.png") {
            Ok([256, 256])
        } else {
            Ok([96, 128])
        }
    };
    let base_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    let base_y = base_quads
        .iter()
        .find_map(|q| match (&q.texture, &q.geometry) {
            (TextureRef::ImagePath(p), QuadGeometry::Rect { y, .. }) if p.contains("npc.png") => {
                Some(*y)
            }
            _ => None,
        })
        .expect("npc quad present");

    world.systems.set_number(49, -8);
    scene.sync_camera_center_offset(&world);
    let shifted_quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    let shifted_y = shifted_quads
        .iter()
        .find_map(|q| match (&q.texture, &q.geometry) {
            (TextureRef::ImagePath(p), QuadGeometry::Rect { y, .. }) if p.contains("npc.png") => {
                Some(*y)
            }
            _ => None,
        })
        .expect("shifted npc quad present");
    assert!(
        (shifted_y - (base_y - 8.0)).abs() < 1e-3,
        "Sys[49]=-8 must shift character quad Y by -8px (base={base_y}, shifted={shifted_y})"
    );
}

#[test]
fn issues27_29_35_small_map_camera_zero_and_actor_query_selectors_8_and_11_to_17() {
    let world = WorldState::new();
    let mut ev = make_wave13_event(5, 2, 2, 4);
    ev.pages[0].conditions.trigger = 3; // PlayerTouch
    ev.pages[0].collision_width = 1;
    ev.pages[0].collision_height = 2;
    // 15x12 map with tile16 = 240x192 inside 1280x720 viewport (Nasu / Kioku small map)
    let map = sample_map(15, 12, 1, vec![ev]);
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [7, 8], &world).unwrap();
    scene.refresh_camera_position([1280, 720]);
    assert_eq!(scene.camera.position, [0, 0]);

    // #27: `124 0x1000` native selectors 8, 11..=17
    assert_eq!(scene.query_actor(5, 8).unwrap(), 4); // shadow_graphic (NOT opacity 255!)
    assert_eq!(
        scene
            .query_actor_with_context(5, 11, None, Some([1280, 720]))
            .unwrap(),
        1
    ); // on-screen
    assert_eq!(scene.query_actor(5, 12).unwrap(), 1); // 1-based active page
    assert_eq!(scene.query_actor(5, 13).unwrap(), 3); // PlayerTouch trigger
    assert_eq!(scene.query_actor(5, 14).unwrap(), 1); // trigger_expansion[0]
    assert_eq!(scene.query_actor(5, 15).unwrap(), 2); // trigger_expansion[1]
    assert_eq!(scene.query_actor(5, 16).unwrap(), 1); // standing frame
    assert_eq!(scene.query_actor(5, 17).unwrap(), 0); // stationary

    // Party actor returns 0 for event-only selectors 12..=15
    assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 12).unwrap(), 0);
    assert_eq!(scene.query_actor(PLAYER_ACTOR_ID, 13).unwrap(), 0);
}

#[test]
fn issue36_make_event_copy_rename_delete_and_find_path_dir() {
    let mut world = WorldState::new();
    let src_ev = make_wave13_event(5, 1, 1, 0);
    let map = sample_map(8, 8, 1, vec![src_ev]);
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
    let ctx = VarContext::default();

    // Double-slash `<<MAKE_EVENT_X=3/Y=2//COPY=5/SHADE=180>>` (Alice treasure tower pattern)
    world
        .execute_string_command_with_context(
            &RawCommand {
                span: Span { start: 0, end: 0 },
                opcode: 122,
                indent: 0,
                args: vec![3_000_000, 0x40200],
                strings: vec![WolfString {
                    text: "<<MAKE_EVENT_X=3/Y=2//COPY=5/SHADE=180>>".into(),
                    raw: Vec::new(),
                    encoding: TextEncoding::Utf8,
                    span: Span { start: 0, end: 0 },
                }],
                terminator: 0,
                movement: None,
                extension: None,
            },
            ctx,
            None,
            None,
            crate::world::SpecialQueryContext {
                scene: Some(&mut scene),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "0");
    assert_eq!(scene.program_event_id_for(0), 5);
    assert_eq!(scene.events[&0].actor.position, [6, 4]);
    // IDA `0xa2294b..0xa229de`: `/SHADE=180` sets `shadow_graphic` (`180`), leaving `opacity == 255`.
    assert_eq!(scene.events[&0].actor.shadow_graphic, 180);
    assert_eq!(scene.events[&0].actor.opacity, 255);

    // `/COPY=-1` clones current `ctx.event_id`, `/TR=2` maps to `3` (PlayerTouch),
    // `/1X1SIZE` sets `flags |= 0x20` (`half_height`), and `/HALF` does not set `0x40`.
    let copy_self_ctx = VarContext {
        map_id: Some(0),
        event_id: Some(5),
        common_event: None,
    };
    world
        .execute_string_command_with_context(
            &RawCommand {
                span: Span { start: 0, end: 0 },
                opcode: 122,
                indent: 0,
                args: vec![3_000_002, 0x40200],
                strings: vec![WolfString {
                    text: "<<MAKE_EVENT_X=5/Y=4/HALF/1X1SIZE/TR=2/COPY=-1>>".into(),
                    raw: Vec::new(),
                    encoding: TextEncoding::Utf8,
                    span: Span { start: 0, end: 0 },
                }],
                terminator: 0,
                movement: None,
                extension: None,
            },
            copy_self_ctx,
            None,
            None,
            crate::world::SpecialQueryContext {
                scene: Some(&mut scene),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(world.globals.string(2), "1");
    assert_eq!(scene.program_event_id_for(1), 5);
    assert_eq!(scene.events[&1].actor.position, [5, 4]);
    assert_eq!(scene.events[&1].event.pages[0].conditions.trigger, 3);
    assert_eq!(scene.events[&1].event.pages[0].flags & 0xE0, 0x20);

    // Rename + lookup ID by name
    world
        .execute_string_command_with_context(
            &RawCommand {
                span: Span { start: 0, end: 0 },
                opcode: 122,
                indent: 0,
                args: vec![3_000_001, 0x40200],
                strings: vec![WolfString {
                    text: "<<SET_EVENT_NAME_ID=0>>Chest01".into(),
                    raw: Vec::new(),
                    encoding: TextEncoding::Utf8,
                    span: Span { start: 0, end: 0 },
                }],
                terminator: 0,
                movement: None,
                extension: None,
            },
            ctx,
            None,
            None,
            crate::world::SpecialQueryContext {
                scene: Some(&mut scene),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "1 <<OK>>");
    assert_eq!(scene.events[&0].event.name.text, "Chest01");

    // `<<FIND_PATH_DIR4/SX=0/SY=0/EX=2/EY=0>>` -> "66" (right, right)
    assert_eq!(
        scene.find_path_dir_query(PLAYER_ACTOR_ID, [0, 0], [2, 0], false, false, None),
        "66"
    );

    // Delete dynamic event 0 succeeds; static event 5 cannot be deleted!
    assert_eq!(scene.delete_dynamic_event(0), Ok(0));
    assert_eq!(
        scene.delete_dynamic_event(5),
        Err("<<CanNotDelete>> Not <<MAKE_EVENT..>> Event")
    );
}

#[test]
fn owh_sys104_sys105_camera_writes_clamp_and_persist_when_locked() {
    let mut world = WorldState::new();
    let ev = make_wave13_event(3, 5, 5, 0);
    let map = sample_map(40, 30, 1, vec![ev]);
    let ts = make_tileset(32);
    let mut scene = MapScene::load(0, &map, ts, None, [2, 2], &world).unwrap();
    scene.update_camera([640, 480]);
    assert_eq!(scene.camera.position, [0, 0]);

    // 1. Lock camera (`281 mode=2`) and write `Sys[104]=500`, `Sys[105]=300`:
    //    clamps into `[0..=40*32-640=640, 0..=30*32-480=480]` and persists across ticks!
    let lock_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 281,
        args: vec![2, 0, 0],
        indent: 0,
        strings: Vec::new(),
        terminator: 0,
        movement: None,
        extension: None,
    };
    scene
        .execute_camera_command(&lock_cmd, &world, VarContext::default())
        .unwrap();
    world
        .write_number(
            crate::arithmetic::VarAddress::System(104),
            500,
            VarContext::default(),
        )
        .unwrap();
    world
        .write_number(
            crate::arithmetic::VarAddress::System(105),
            9999,
            VarContext::default(),
        )
        .unwrap();
    scene.apply_pending_world_writes(&mut world);
    assert_eq!(scene.camera.position, [500, 480]);
    assert_eq!(world.systems.number(104), 500);
    assert_eq!(world.systems.number(105), 480);

    // Persists across end-of-tick refresh AND next tick's `update_camera` while locked!
    scene.refresh_camera_position([640, 480]);
    assert_eq!(scene.camera.position, [500, 480]);
    scene.update_camera([640, 480]);
    assert_eq!(scene.camera.position, [500, 480]);

    // 2. Looping axis bounds match `Game.exe` `sub_440F10`:
    //    X in `[-vp/2 + 1 ..= map_px - vp/2]`, Y in `[-vp/2 - 1 ..= map_px - vp/2 + 1]`.
    scene.loop_axes = [true, true];
    scene.write_camera_axis(0, -500, &mut world);
    scene.write_camera_axis(1, -500, &mut world);
    assert_eq!(scene.camera.position, [-319, -241]);

    // 3. `write_actor_graphic` updates map event, clears `tile_id`, syncs `world.actor_graphics`,
    //    and also supports player (`SysS[10]`) & follower slots.
    scene.events.get_mut(&3).unwrap().actor.tile_id = 42;
    scene.write_actor_graphic(3, "CharaChip/King.png".into(), &mut world);
    assert_eq!(scene.events[&3].actor.graphic, "CharaChip/King.png");
    assert_eq!(scene.events[&3].actor.tile_id, -1);
    assert_eq!(
        world.actor_graphics.get(&3).map(String::as_str),
        Some("CharaChip/King.png")
    );
    scene.write_actor_graphic(PLAYER_ACTOR_ID, "CharaChip/Hero.png".into(), &mut world);
    assert_eq!(scene.player.graphic, "CharaChip/Hero.png");
    assert_eq!(world.systems.string(10), "CharaChip/Hero.png");
}

fn setup_phase2_query_tile_scene() -> MapScene {
    let world = WorldState::new();
    let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
    // Autotile slot 1 (`raw = 200_000..299_999`) lives at `images[1]`
    ts.images[1] = ws("MapChip/water_FRAME=10.png");
    // For WOLF3 (`slots = 32`), base tile `k` uses tileset slot `32 + k`:
    let slot_of = |base: usize| WOLF3_TILESET_SLOTS + base;
    // base 10: passable floor, tag 3, counter (0x80)
    ts.flags[slot_of(10)] = 0x80;
    ts.tags[slot_of(10)] = 3;
    // base 11: blocked wall (0x0F) + above-char bit (0x10 -> sel 17 bit 0 = +1), tag 5
    ts.flags[slot_of(11)] = 0x0F | 0x10;
    ts.tags[slot_of(11)] = 5;
    // base 12: all 5 attribute bits set (0x10 | 0x40 | 0x80 | 0x100 | 0x200) -> 1+8+16+2+4 = 31
    ts.flags[slot_of(12)] = 0x10 | 0x40 | 0x80 | 0x100 | 0x200;
    ts.tags[slot_of(12)] = 9;
    // base 13: star pass-through (0x200) + dir blocks Up(0x08) & Right(0x04)
    ts.flags[slot_of(13)] = 0x200 | 0x08 | 0x04;
    // base 14: quadrant passable tile (0x20) + Down(0x01) blocked
    ts.flags[slot_of(14)] = 0x20 | 0x01;
    // base 15: layer-4 tag 11, 0x40 => bit 3 (+8)
    ts.flags[slot_of(15)] = 0x40;
    ts.tags[slot_of(15)] = 11;

    // Events:
    // ev 2 at full-tile (3, 2) -> half (6, 4), solid, half_height = false (lower half hitbox), collision_width=2, collision_height=2
    let mut ev2 = make_wave13_event(2, 3, 2, 0);
    ev2.pages[0].flags = 0;
    ev2.pages[0].graphic.name = ws("CharaChip/npc.png");
    ev2.pages[0].collision_width = 2;
    ev2.pages[0].collision_height = 2;
    // ev 4 at full-tile (3, 2) as well (higher ID -> ev 2 wins tie-break!)
    let mut ev4 = make_wave13_event(4, 3, 2, 0);
    ev4.pages[0].flags = 0;
    ev4.pages[0].graphic.name = ws("CharaChip/npc.png");
    // ev 6 at full-tile (4, 2) -> half (8, 4), through (0x08) + full-height (0x20)
    let mut ev6 = make_wave13_event(6, 4, 2, 0);
    ev6.pages[0].flags = 0x08 | 0x20;
    ev6.pages[0].graphic.name = ws("CharaChip/npc.png");

    // 5-layer 8x8 map (WOLF `Map.tiles` is column-major: `layer * (w * h) + x * h + y`;
    // upper layers default to `100_000` transparent autotile slot 0 so layer 0 is not masked!)
    let mut map = sample_map(8, 8, 5, vec![ev2, ev4, ev6]);
    let tiles = map.tiles.as_mut().unwrap();
    for t in &mut tiles[64..] {
        *t = 100_000;
    }
    let idx = |layer: usize, x: usize, y: usize| layer * 64 + x * 8 + y;
    // (1, 1): layer0=base 10 (counter), layer1=200_000 (autotile slot 1), layer3=base 12, layer4=base 15
    tiles[idx(0, 1, 1)] = 10;
    tiles[idx(1, 1, 1)] = 200_000;
    tiles[idx(3, 1, 1)] = 12;
    tiles[idx(4, 1, 1)] = 15;
    // (2, 1): wall on layer 0 (base 11)
    tiles[idx(0, 2, 1)] = 11;
    // (5, 5): layer0=base 14 (0x20 quadrant + Down 0x01), layer1=base 13 (star 0x200 + Up 0x08 + Right 0x04)
    tiles[idx(0, 5, 5)] = 14;
    tiles[idx(1, 5, 5)] = 13;

    let mut scene = MapScene::load(1, &map, ts, None, [0, 0], &world).unwrap();
    scene.set_autotile_anim_frames(1, 4);
    scene
}

fn assert_phase2_autotile_and_base_flags(scene: &mut MapScene) {
    let slot_of = |base: usize| WOLF3_TILESET_SLOTS + base;
    // sel 3: tile + solid event passability (0 = passable, 1 = blocked)
    assert_eq!(scene.query_tile_124(0x0003_2000, 1, 1), 0); // open tile
    assert_eq!(scene.query_tile_124(0x0003_2000, 2, 1), 1); // blocked by wall tile
    assert_eq!(scene.query_tile_124(0x0003_2000, 3, 2), 1); // blocked by solid event 2
    assert_eq!(scene.query_tile_124(0x0003_2000, 4, 2), 0); // through event 6 does not block

    // sel 11..=16: autotile queries on (1, 1) (slot 1, 4 frames, _FRAME=10; bit 0x20 = half-tile)
    assert_eq!(scene.query_tile_124(0x000B_2000, 1, 1), 1111); // full-tile pattern (0000 + 1111)
    assert_eq!(scene.query_tile_124(0x000B_2020, 2, 2), 1); // half-tile pattern
    assert_eq!(scene.query_tile_124(0x000C_2000, 1, 1), 1); // tick 0 -> 1-based frame 1
    scene.tick = 10;
    assert_eq!(scene.query_tile_124(0x000C_2000, 1, 1), 2); // tick 10 -> frame 2
    scene.tick = 40;
    assert_eq!(scene.query_tile_124(0x000C_2000, 1, 1), 1); // wraps back to frame 1
    assert_eq!(scene.query_tile_124(0x000D_2000, 1, 1), 4); // frame count
    assert_eq!(scene.query_tile_124(0x000E_2000, 1, 1), -1); // full-tile mode -> -1
    assert!(scene.query_tile_124(0x000E_2020, 2, 2) >= 0); // half-tile sheet cell index
    assert_eq!(scene.query_tile_124(0x000F_2000, 1, 1), 80); // 20 * 4
    assert_eq!(scene.query_tile_124(0x0010_2000, 1, 1), 1); // topmost autotile slot ID = 1
    // Non-autotile coordinate -> -1
    assert_eq!(scene.query_tile_124(0x0010_2000, 0, 0), -1);
    assert_eq!(scene.query_tile_124(0x000D_2000, 0, 0), -1);

    // sel 17, 18, 19, 28, 29: BASE tileset attribute 5-bit mask (immune to op=240!)
    assert_eq!(scene.query_tile_124(0x0011_2000, 1, 1), 16); // layer 0 base 10: 0x80 -> +16
    assert_eq!(scene.query_tile_124(0x0011_2000, 2, 1), 1); // layer 0 base 11: 0x10 -> +1
    assert_eq!(scene.query_tile_124(0x001C_2000, 1, 1), 31); // layer 3 base 12: all 5 bits -> 31
    assert_eq!(scene.query_tile_124(0x001D_2000, 1, 1), 8); // layer 4 base 15: 0x40 -> +8
    // Mutate live tileset flags (op=240 override) — base attribute mask MUST remain unchanged!
    scene.tileset.flags[slot_of(11)] = 0;
    assert_eq!(scene.query_tile_124(0x0011_2000, 2, 1), 1);
    scene.tileset.flags[slot_of(11)] = 0x0F | 0x10;
    // OOB returns -1 for base attribute mask
    assert_eq!(scene.query_tile_124(0x0011_2000, -1, 0), -1);
}

fn assert_phase2_passability_and_layers(scene: &mut MapScene) {
    let slot_of = |base: usize| WOLF3_TILESET_SLOTS + base;
    // sel 20: 4-dir step passability bitmask (+1 U, +2 L, +4 R, +8 D)
    // Full-tile (1, 1): Right=(2,1) is blocked wall; Up/Left/Down open => 1 + 2 + 8 = 11
    assert_eq!(scene.query_tile_124(0x0014_2000, 1, 1), 1 | 2 | 8);
    scene.player.half_height = true;
    let mask_half_fullh = scene.query_tile_124(0x0014_2020, 2, 2);
    assert_eq!(mask_half_fullh & 4, 0); // Right into wall blocked
    assert_ne!(mask_half_fullh & 2, 0); // Left open
    scene.player.half_height = false;
    let mask_half_halfh = scene.query_tile_124(0x0014_2020, 2, 2);
    assert_eq!(mask_half_halfh & 4, 0); // Right into wall blocked
    assert_ne!(mask_half_halfh & 2, 0); // Left open

    // sel 21: counter tile (0x80)
    assert_eq!(scene.query_tile_124(0x0015_2000, 1, 1), 1);
    assert_eq!(scene.query_tile_124(0x0015_2000, 0, 0), 0);

    // sel 24, 25, 26, 27: layers 3 & 4 tile number (external slot) and terrain tag
    assert_eq!(scene.query_tile_124(0x0018_2000, 1, 1), slot_of(12) as i32); // layer 3 tile
    assert_eq!(scene.query_tile_124(0x0019_2000, 1, 1), slot_of(15) as i32); // layer 4 tile
    assert_eq!(scene.query_tile_124(0x001A_2000, 1, 1), 9); // layer 3 tag
    assert_eq!(scene.query_tile_124(0x001B_2000, 1, 1), 11); // layer 4 tag
    // OOB fallback is 0 (NOT -1!)
    assert_eq!(scene.query_tile_124(0x0018_2000, 99, 99), 0);
    assert_eq!(scene.query_tile_124(0x001B_2000, 99, 99), 0);

    // sel 30: in-place stacked directional passability at (5, 5):
    assert_eq!(scene.query_tile_124(0x001E_2000, 5, 5), 0);
    let stacked_half = scene.query_tile_124(0x001E_2020, 10, 10);
    assert_eq!(stacked_half & 1, 0); // Up blocked by layer 1 (0x08)
    assert_eq!(stacked_half & 4, 0); // Right blocked by layer 1 (0x04)
    assert_ne!(stacked_half & 2, 0); // Left passable
    assert_ne!(stacked_half & 8, 0); // Down passable
    assert_eq!(scene.query_tile_124(0x001E_2020, 11, 11), 0);
}

fn assert_phase2_screen_queries(scene: &mut MapScene) {
    // sel 22, 23: tile center -> logical screen X/Y with camera & zoom (tile_px = 32)
    scene.camera.position = [16, 8];
    let zoom = Some(SceneZoom {
        center: [160.0, 120.0],
        scale_percent: 200.0,
    });
    assert_eq!(scene.query_tile_124_ext(0x0016_2000, 1, 1, None), 32);
    assert_eq!(scene.query_tile_124_ext(0x0017_2000, 1, 1, None), 40);
    assert_eq!(scene.query_tile_124_ext(0x0016_2000, 1, 1, zoom), -96);
    assert_eq!(scene.query_tile_124_ext(0x0017_2000, 1, 1, zoom), -40);

    // sel 150, 151: screen (x, y) -> event ID
    assert_eq!(scene.query_tile_124_ext(0x0096_2000, 90, 60, None), -1);
    assert_eq!(scene.query_tile_124_ext(0x0096_2000, 90, 76, None), 2);
    assert_eq!(scene.query_tile_124_ext(0x0097_2000, 60, 76, None), 2);
    assert_eq!(scene.query_tile_124_ext(0x0096_2000, 60, 76, None), -1);
    assert_eq!(scene.query_tile_124_ext(0x0096_2000, 120, 60, None), 6);

    // sel 152..=155, 161, 162: screen (x, y) -> map tile / half-tile / world pixel
    assert_eq!(scene.query_tile_124_ext(0x0098_2000, 32, 40, None), 1);
    assert_eq!(scene.query_tile_124_ext(0x0099_2000, 32, 40, None), 1);
    assert_eq!(scene.query_tile_124_ext(0x009A_2000, 32, 40, None), 3);
    assert_eq!(scene.query_tile_124_ext(0x009B_2000, 32, 40, None), 3);
    assert_eq!(scene.query_tile_124_ext(0x00A1_2000, 32, 40, None), 48);
    assert_eq!(scene.query_tile_124_ext(0x00A2_2000, 32, 40, None), 48);
    assert_eq!(scene.query_tile_124_ext(0x00A1_2000, -96, -40, zoom), 48);
    assert_eq!(scene.query_tile_124_ext(0x00A2_2000, -96, -40, zoom), 48);

    // Unknown 0x2000 selectors (31..=149, >= 163) return 0 (NOT -1!)
    assert_eq!(scene.query_tile_124(0x001F_2000, 1, 1), 0);
    assert_eq!(scene.query_tile_124(0x0095_2000, 1, 1), 0);
    assert_eq!(scene.query_tile_124(0x00A3_2000, 1, 1), 0);
}

#[test]
fn phase2_query_tile_124_selectors_3_11_to_30_150_to_162() {
    let mut scene = setup_phase2_query_tile_scene();
    assert_phase2_autotile_and_base_flags(&mut scene);
    assert_phase2_passability_and_layers(&mut scene);
    assert_phase2_screen_queries(&mut scene);
}

fn assert_phase2_walk_cycle_make_event_and_mask(scene: &mut MapScene, world: &WorldState) {
    // 6. Sys[34] char_y_offset clamped to `[1 - tile_px, 0]`, applies to non-tile chara only
    let quad_y = |sc: &MapScene, tex: &str| -> f32 {
        let quads = sc
            .emit_draw_quads([320, 240], |path| {
                if path.starts_with("MapChip/") {
                    Ok([256, 128])
                } else {
                    Ok([128, 128])
                }
            })
            .unwrap();
        quads
            .iter()
            .find_map(|q| match (&q.texture, q.geometry) {
                (TextureRef::ImagePath(p), QuadGeometry::Rect { y, .. }) if p == tex => Some(y),
                _ => None,
            })
            .unwrap()
    };
    let hero_y_default = quad_y(scene, "CharaChip/hero.png");
    scene.set_char_y_offset(-999); // clamps to 1 - 32 = -31
    let hero_y_shifted = quad_y(scene, "CharaChip/hero.png");
    assert!((hero_y_shifted - (hero_y_default - 31.0)).abs() < 0.01);
    scene.set_char_y_offset(50); // clamps to 0
    assert!((quad_y(scene, "CharaChip/hero.png") - hero_y_default).abs() < 0.01);

    // 7. cfg[34] walk_anim_cyclic: ping-pong vs cyclic over 3 patterns
    scene.patterns = 3;
    scene.player.frame = 0;
    scene.player.anim_reverse = false;
    scene.set_walk_anim_cyclic(false);
    let mut ping_pong = Vec::new();
    for _ in 0..4 {
        advance_walk_frame(&mut scene.player, 3, false);
        ping_pong.push(scene.player.frame);
    }
    assert_eq!(ping_pong, vec![1, 2, 1, 0]);
    scene.player.frame = 0;
    scene.set_walk_anim_cyclic(true);
    let mut cyclic = Vec::new();
    for _ in 0..4 {
        advance_walk_frame(&mut scene.player, 3, true);
        cyclic.push(scene.player.frame);
    }
    assert_eq!(cyclic, vec![1, 2, 0, 1]);

    // 8. MAKE_EVENT `<TILE><N>` rejects N < 32 with exact double-space error
    let make_params = |graphic: &str| MakeEventParams {
        x: 0,
        y: 0,
        half: false,
        explicit_id: None,
        trigger: None,
        extend: None,
        copy_from: None,
        shade: None,
        one_by_one: false,
        graphic: graphic.to_owned(),
    };
    assert_eq!(
        scene.make_dynamic_event(make_params("<TILE>31"), world),
        Err("<<Error>>  <TILE> must be >= 32".to_owned())
    );
    let (made_id, _, _) = scene
        .make_dynamic_event(make_params("<TILE>32"), world)
        .unwrap();
    assert_eq!(scene.events[&made_id].actor.tile_id, 0);

    // 9. map_masked tags map tile quads without modifying actor.masked
    scene.set_map_masked(true);
    assert!(scene.map_masked());
    let masked_quads = scene
        .emit_draw_quads([320, 240], |path| {
            if path.starts_with("MapChip/") {
                Ok([256, 128])
            } else {
                Ok([128, 128])
            }
        })
        .unwrap();
    assert!(
        masked_quads
            .iter()
            .any(|q| matches!(q.layer, RenderLayer::MapTilePriority0) && q.masked)
    );
    let hero_q = masked_quads
        .iter()
        .find(|q| matches!(&q.texture, TextureRef::ImagePath(p) if p == "CharaChip/hero.png"))
        .unwrap();
    assert!(!hero_q.masked);

    // 10. actor_screen_position vs actor_ground_screen_position during jump
    scene.player.jump = Some(JumpState {
        total_ticks: 10,
        remaining_ticks: 5,
        from_quarters: scene.player.render_quarters,
        to_quarters: scene.player.render_quarters,
    });
    let air = scene.actor_screen_position(PLAYER_ACTOR_ID).unwrap();
    let ground = scene.actor_ground_screen_position(PLAYER_ACTOR_ID).unwrap();
    assert_eq!(air[0], ground[0]);
    assert!(
        air[1] < ground[1],
        "jumping actor screen Y ({air:?}) must be above ground ({ground:?})"
    );
}

#[test]
fn phase2_chara_290_pixel_move_overlays_sys34_cfg34_map_mask_and_tile_validation() {
    let mut world = WorldState::new();
    let mut ts = make_tileset(WOLF3_TILESET_SLOTS);
    ts.flags[WOLF3_TILESET_SLOTS + 11] = 0x0F; // solid wall (base tile 11)

    let mut ev1 = make_wave13_event(1, 2, 2, 0);
    ev1.pages[0].graphic.name = ws("CharaChip/npc.png");
    let mut ev_tile = make_wave13_event(2, 6, 2, 0);
    ev_tile.pages[0].graphic.tile_id = 5; // tile event -> "<TILE>37"

    let mut map = sample_map(10, 10, 1, vec![ev1, ev_tile]);
    // Column-major: wall at full (x=4, y=2), leaving 1 open tile (3, 2) to the right of ev1 at (2, 2)
    map.tiles.as_mut().unwrap()[4 * 10 + 2] = 11;
    let mut scene = MapScene::load(1, &map, ts, None, [0, 0], &world).unwrap();
    scene.player.graphic = "CharaChip/hero.png".into();

    // 1. 0x071 collision-checked pixel movement: ev1 at full (2,2) = half (4,4) = px (64,64).
    //    Wall is at full (4,2) = half (8,4) = px 128. Moving +40px moves +32px and stops cleanly before wall!
    let moved = scene.move_actor_pixels(1, 40, 0);
    assert_eq!(
        moved,
        [32, 0],
        "expected exact 32px partial stop before wall at (4,2)"
    );
    assert_eq!(scene.events[&1].actor.render_quarters[0] / 4, 96);
    assert_eq!(scene.events[&1].actor.recent_movement, 4);

    // 2. 0x011 shake: dur=0 clamps leg to 1 (does NOT clear while count > 0); count >= 100_000 loops forever!
    scene.execute_character_effect_290(
        0x11,
        &[0x11, 0, PLAYER_ACTOR_ID, 0, 4, 0, 100_000],
        "",
        VarContext::default(),
    );
    assert!(scene.player.shake.is_some());
    for _ in 0..20 {
        scene
            .tick(&mut world, [320, 240], None, InputPolicy::default(), false)
            .unwrap();
    }
    assert!(scene.player.shake.is_some()); // still oscillating infinitely!
    scene.execute_character_effect_290(
        0x11,
        &[0x11, 2, PLAYER_ACTOR_ID, 0, 4, 0, 0], // count <= 0 clears
        "",
        VarContext::default(),
    );
    assert!(scene.player.shake.is_none());

    // 3. 0x041 unclamped opacity delta (clamped at render in effective_opacity)
    scene.execute_character_effect_290(
        0x41,
        &[0x41, 0, 1, 0, -300, 0, 0],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.events[&1].actor.opacity_offset, -300);
    assert_eq!(scene.events[&1].actor.effective_opacity(), 0);

    // 4. 0x131 sets 1-based standing_frame & frame unconditionally (3 -> 0-based frame 2)
    scene.execute_character_effect_290(
        0x131,
        &[0x131, 0, 1, 0, 3, 0, 0],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.events[&1].actor.standing_frame, 2);
    assert_eq!(scene.events[&1].actor.frame, 2);

    // 5. 0x331 multi-layer overlays + "<CLEAR>" + slot 0 base replace + actor_overlay_layers
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, 1, 0, -1, 0, 0],
        "CharaChip/cape.png",
        VarContext::default(),
    );
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, 1, 0, 2, 0, 0],
        "CharaChip/hat.png",
        VarContext::default(),
    );
    assert_eq!(
        scene.actor_overlay_layers(1),
        Some(vec![
            (-1, "CharaChip/cape.png".into()),
            (0, "CharaChip/npc.png".into()),
            (2, "CharaChip/hat.png".into()),
        ])
    );
    // Tile event emits "<TILE>{tile_id+32}" on layer 0!
    assert_eq!(
        scene.actor_overlay_layers(2),
        Some(vec![(0, "<TILE>37".into())])
    );
    // "<CLEAR>" wipes overlays while preserving base graphic!
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, 1, 0, 0, 0, 0],
        "<CLEAR>",
        VarContext::default(),
    );
    assert_eq!(
        scene.actor_overlay_layers(1),
        Some(vec![(0, "CharaChip/npc.png".into())])
    );
    // slot == 0 replaces base graphic; 0x321 "" clears graphic & overlays when ver >= 340
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, 1, 0, 0, 0, 0],
        "CharaChip/npc2.png",
        VarContext::default(),
    );
    assert_eq!(scene.events[&1].actor.graphic, "CharaChip/npc2.png");
    scene.execute_character_effect_290(
        0x331,
        &[0x331, 0, 1, 0, 1, 0, 0],
        "CharaChip/aura.png",
        VarContext::default(),
    );
    scene.set_behavior_version(350);
    scene.execute_character_effect_290(
        0x321,
        &[0x321, 0, 1, 0, 0, 0, 0],
        "",
        VarContext::default(),
    );
    assert_eq!(scene.events[&1].actor.graphic, "");
    assert!(scene.events[&1].actor.overlay_graphics.is_empty());

    assert_phase2_walk_cycle_make_event_and_mask(&mut scene, &world);
}

#[test]
fn issue57_sysdb_map_loop_axes_loaded_and_zoomed_title_map_centered() {
    // IDA `sub_9E4340` (`0x9e4e04..0x9e4e30`): `SysDB[0][map_id][3]` sets map loop axes:
    // 0 = none, 1 = X only, 2 = Y only, 3 = X & Y.
    let mut world = WorldState::new();
    let make_sysdb_with_loop = |loop_val: i32| wolf_data::Database {
        version: 196,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![wolf_data::DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![2000, 1000, 1001, 1002],
            rows: vec![wolf_data::DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![-1, -1, loop_val],
                strings: vec![ws("MapData/TitleMap.mps")],
            }],
        }],
        terminator: 0xC1,
    };

    let cfg = GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: vec![16, 8, 8, 1, 60, 1, 1, 3, 1, 1],
        string_count: 8,
        title: ws("Nemorial"),
        decrypt_key_len: 0,
        font: ws(""),
        fallback_fonts: Vec::new(),
        default_character_graphic: ws(""),
        extra_strings: Vec::new(),
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words: Vec::new(),
        internal_offsets: [0, 0],
        opaque_tail: Vec::new(),
        opaque_tail_span: Span::new(0, 0),
    };
    let ts = make_tileset(32);

    // 80x45 map at 16px tiles = 1280x720 (exact viewport size), forest placed at x=0..27, y=0..18.
    let mut tiles = vec![104_444_i32; 80 * 45];
    for x in 0..27usize {
        for y in 0..18usize {
            tiles[x * 45 + y] = 1;
        }
    }
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("Title"),
        tileset: 0,
        width: 80,
        height: 45,
        unknown: Some(3),
        layers: 1,
        tiles: Some(tiles),
        tiles_span: Span::new(0, 0),
        events: Vec::new(),
    };

    for (mode, expected) in [
        (0, [false, false]),
        (1, [true, false]),
        (2, [false, true]),
        (3, [true, true]),
    ] {
        world
            .databases
            .load(DatabaseKind::System, &make_sysdb_with_loop(mode), None)
            .unwrap();
        let scene = MapScene::load(0, &map, ts.clone(), Some(&cfg), [13, 9], &world).unwrap();
        assert_eq!(scene.loop_axes, expected, "SysDB[0][0][3]={mode}");
    }

    // With `SysDB[0][0][3] = 3` (both axes looping, matching `ネモリアール` Map 0),
    // camera centers on player `(13, 9)` at `(-424, -208)` instead of clamping to `(0, 0)`,
    // so 300% zoom centered at `(640, 360)` emits the full forest tile field instead of black.
    world
        .databases
        .load(DatabaseKind::System, &make_sysdb_with_loop(3), None)
        .unwrap();
    let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [13, 9], &world).unwrap();
    scene.refresh_camera_position([1280, 720]);
    assert_eq!(scene.camera.position, [-424, -208]);
    let quads = scene
        .emit_draw_quads_with_zoom(
            [1280, 720],
            Some(SceneZoom {
                center: [640.0, 360.0],
                scale_percent: 300.0,
            }),
            |_| Ok([128, 128]),
        )
        .unwrap();
    assert!(
        quads.len() >= 400,
        "300%-zoomed looping TitleMap must emit full visible forest tiles, got {}",
        quads.len()
    );
}

#[test]
fn cmp3x_p0_zoomed_non_looping_map_camera_clamping() {
    // Native WOLF (`GamePro.exe` `sub_6D5370` / `sub_6D9C10` / `sub_6D9D30` / `sub_6CD0E0`):
    // non-looping maps always clamp camera to `[0, (map_px - vp).max(0)]` regardless of
    // active `SceneZoom` (zoomed small maps like `ネモリアール Map005` use `SysDB[0][row][3] = 3`
    // map looping, whereas non-looping zoomed maps like `戦令姫レイシア Map151` 3600×1200 @ 300%
    // on 1280×960 rely on `cam_y` clamping at `1200 - 960 = 240`).
    let zoom = Some(SceneZoom {
        center: [640.0, 500.0],
        scale_percent: 300.0,
    });
    assert_eq!(
        MapScene::zoomed_camera_axis_bounds(944, 1280, zoom, 0),
        (0, 0)
    );
    assert_eq!(
        MapScene::zoomed_camera_axis_bounds(1200, 960, zoom, 1),
        (0, 240)
    );
    assert_eq!(
        MapScene::zoomed_camera_axis_bounds(944, 1280, None, 0),
        (0, 0)
    );

    let world = WorldState::new();
    let cfg = GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: vec![40, 8, 8, 1, 60, 1, 1, 3, 1, 1],
        string_count: 8,
        title: ws("ZoomClamp"),
        decrypt_key_len: 0,
        font: ws(""),
        fallback_fonts: Vec::new(),
        default_character_graphic: ws(""),
        extra_strings: Vec::new(),
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words: Vec::new(),
        internal_offsets: [0, 0],
        opaque_tail: Vec::new(),
        opaque_tail_span: Span::new(0, 0),
    };
    let ts = make_tileset(32);
    let map = Map {
        version: 101,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("Map151"),
        tileset: 0,
        width: 90,
        height: 30,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 90 * 30]),
        tiles_span: Span::new(0, 0),
        events: Vec::new(),
    };
    // Player at full tile (38, 22) -> world center (1540, 900).
    // Desired camera on 1280×960 is (900, 420), which must clamp Y to `1200 - 960 = 240`.
    let mut scene = MapScene::load(151, &map, ts, Some(&cfg), [38, 22], &world).unwrap();
    scene.set_scene_zoom(zoom);
    scene.refresh_camera_position([1280, 960]);
    assert_eq!(scene.camera.position, [900, 240]);
}

#[test]
fn tx_and_t_sheets_keep_idle_columns_when_stationary_step_anim_enabled() {
    let mut world = WorldState::new();
    let mut ev_tx = make_wave13_event(1, 3, 2, 0);
    ev_tx.pages[0].graphic.name = ws("CharaChip/npcTX.png");
    ev_tx.pages[0].graphic.direction = 8; // row 3
    ev_tx.pages[0].graphic.frame = 1;
    ev_tx.pages[0].flags = 0x01 | 0x02; // step_anim + walk_anim
    ev_tx.pages[0].movement.animation_speed = 5; // 3-tick period

    let mut ev_t = make_wave13_event(2, 4, 2, 0);
    ev_t.pages[0].graphic.name = ws("CharaChip/npcT.png");
    ev_t.pages[0].graphic.direction = 2; // row 0
    ev_t.pages[0].graphic.frame = 2;
    ev_t.pages[0].flags = 0x01 | 0x02; // step_anim + walk_anim

    let map = sample_map(8, 8, 1, vec![ev_tx, ev_t]);
    let ts = make_tileset(16);
    let mut scene = MapScene::load(0, &map, ts, None, [1, 2], &world).unwrap();
    scene.player.graphic = "CharaChip/heroTX.png".into();
    scene.player.direction = 8; // row 3
    scene.player.frame = 1;
    scene.player.step_anim = true;

    let dims = |path: &str| {
        if path.contains("TX.png") {
            Ok([480, 640]) // 6 cols × 4 rows (80×160 cell)
        } else if path.contains("T.png") {
            Ok([320, 640]) // 4 cols × 4 rows (80×160 cell)
        } else {
            Ok([256, 256])
        }
    };

    // 1. Stationary TX.png with `step_anim=true` must stay in idle half (cols 0..3, u_min < 0.5)
    //    while cycling `frame`, and `op=124 sel=20` must report row 3 idle cell (19..=21, not 22..=24).
    assert_eq!(scene.query_actor(1, 18).unwrap(), 6);
    assert_eq!(scene.query_actor(1, 20).unwrap(), 3 * 6 + 1 + 1); // col 1, not col 4
    assert_eq!(
        scene.query_actor(PLAYER_ACTOR_ID, 20).unwrap(),
        3 * 6 + 1 + 1
    );

    // T.png with `step_anim=true` stays on standing col 0 while stationary.
    assert_eq!(scene.query_actor(2, 18).unwrap(), 4);
    assert_eq!(scene.query_actor(2, 20).unwrap(), 1); // row 0, col 0 -> 1-based cell 1

    let quads_idle = scene.emit_draw_quads([320, 240], dims).unwrap();
    let npc_tx_quad = quads_idle
        .iter()
        .find(|q| q.texture == TextureRef::ImagePath("CharaChip/npcTX.png".into()))
        .expect("npcTX quad");
    assert!(
        npc_tx_quad.uv.u_max <= 0.5 + 1e-4,
        "stationary TX.png with step_anim must draw idle left half, got {:?}",
        npc_tx_quad.uv
    );

    // Tick 3 times so `step_anim` advances `frame` from 1 -> 2, still inside idle half (col 2)!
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
    assert_eq!(scene.events[&1].actor.frame, 2);
    assert_eq!(scene.query_actor(1, 20).unwrap(), 3 * 6 + 2 + 1);

    // 2. While physically moving (`step.is_some()` or completion tick `moved_this_tick`), TX.png
    //    switches to walking columns (cols 3..6, u_min >= 0.5), then returns to idle on next tick.
    assert!(scene.try_start_step(PLAYER_ACTOR_ID, 6, true));
    assert!(scene.player.step.is_some());
    assert!(
        scene.query_actor(PLAYER_ACTOR_ID, 20).unwrap() > 2 * 6 + 3,
        "moving player TX.png must select walking right half"
    );
    let quads_moving = scene.emit_draw_quads([320, 240], dims).unwrap();
    let player_quad = quads_moving
        .iter()
        .find(|q| q.texture == TextureRef::ImagePath("CharaChip/heroTX.png".into()))
        .expect("heroTX quad");
    assert!(
        player_quad.uv.u_min >= 0.5 - 1e-4,
        "moving TX.png must draw walking right half, got {:?}",
        player_quad.uv
    );

    // Complete step and advance one stationary tick so `moved_this_tick` clears.
    while scene.player.step.is_some() {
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
    // Completion tick keeps 1-frame motion hysteresis (`sub_4907E0`).
    assert!(scene.player.moved_this_tick);
    assert!(scene.player.is_moving_for_sheet());
    // Next stationary tick clears `moved_this_tick` and returns to idle left half.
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
    assert!(!scene.player.moved_this_tick);
    assert!(!scene.player.is_moving_for_sheet());

    // 3. Party follower `moved_this_tick` also clears on stationary ticks.
    if let Some(f) = scene.party_followers.get_mut(&-3) {
        f.graphic = "CharaChip/followerTX.png".into();
        f.moved_this_tick = true;
    }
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
    assert!(!scene.party_followers[&-3].moved_this_tick);
    assert!(!scene.party_followers[&-3].is_moving_for_sheet());

    // 4. WOLF 3.x `op=290 0x081` (`force_walk_anim && walk_anim`) still forces walking columns.
    scene.player.force_walk_anim = true;
    scene.player.walk_anim = true;
    assert!(scene.player.is_moving_for_sheet());
}

#[test]
fn tileless_wolf3x_map_allows_walking_within_bounds() {
    // WOLF 3.x maps with the `-1` (`0xFFFFFFFF`) no-tiles sentinel parse with `tiles == None`
    // (e.g. character-select / cutscene backdrop maps). Actors must walk freely inside map bounds
    // while still respecting map boundaries.
    let mut map = sample_map(32, 24, 3, Vec::new());
    map.tiles = None;
    let ts = make_tileset(32);
    let mut world = WorldState::new();
    let mut scene = MapScene::load(2, &map, ts, None, [31, 12], &world).unwrap();
    assert_eq!(scene.top_tile_number(30, 24), Some(0));
    assert!(
        scene.passable_direction(60, 24, false, 4, 2),
        "in-bounds tileless map coordinates must be passable"
    );
    assert!(
        !scene.passable_direction(-2, 24, false, 4, 2),
        "out-of-bounds tileless map coordinates must still be blocked"
    );

    // Step left 16 full tiles across the tileless map (`x=31 -> x=15`, half-tile `62 -> 30`).
    for _ in 0..16 {
        assert!(
            scene.try_start_step(PLAYER_ACTOR_ID, 4, true),
            "player step left on tileless WOLF 3.x map must succeed"
        );
        while scene.player.step.is_some() {
            scene
                .tick_with_options(
                    &mut world,
                    [1280, 960],
                    None,
                    InputPolicy::default(),
                    false,
                    false,
                )
                .unwrap();
        }
    }
    assert_eq!(
        scene.player.position,
        [30, 24],
        "player must complete all 16 MoveLeft steps across a tileless WOLF 3.x map"
    );
}
