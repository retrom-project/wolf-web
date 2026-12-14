use super::*;

#[test]
fn phase2_op122_directives_ms_voice_costmap_find_path_data_to_xy_mapev_and_parity() {
    use crate::host::{AssetHost, HostError, InMemorySaveStore};
    use crate::picture::PictureManager;
    use crate::save::SaveReadCache;
    use crate::scene::MapScene;
    use wolf_data::{Map, MapEvent, Page, Span, TileSet};

    struct DummyAssets;
    impl AssetHost for DummyAssets {
        fn exists(&self, _path: &str) -> bool {
            false
        }
        fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
            Err(HostError::NotFound(path.to_owned()))
        }
        fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            Err(HostError::NotFound(path.to_owned()))
        }
    }

    let mut world = WorldState::new();
    let ctx = VarContext::default();
    let mut assets = DummyAssets;
    let mut saves = InMemorySaveStore::default();
    let mut cache = SaveReadCache::new();
    let pics = PictureManager::new(320, 240).unwrap();

    let make_page = |graphic: &str, tile_id: i32| Page {
        span: Span::new(0, 0),
        graphic: wolf_data::PageGraphic {
            name: ws(graphic),
            tile_id,
            direction: 2,
            frame: 1,
            opacity: 255,
            render_mode: 0,
        },
        conditions: wolf_data::PageConditions {
            trigger: 0,
            conditions: [wolf_data::PageCondition {
                op: 0,
                var: 0,
                value: 0,
            }; 4],
            raw: vec![0; 37],
        },
        movement: wolf_data::PageMovement {
            animation_speed: 3,
            move_speed: 3,
            move_frequency: 3,
            move_type: 0,
        },
        flags: 0,
        route_flags: 0,
        routes: vec![],
        commands: vec![],
        features_count: 4,
        shadow_graphic: 0,
        collision_width: 0,
        collision_height: 0,
        page_transfer: None,
        extra_features: vec![],
    };
    let mut map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("M"),
        tileset: 0,
        width: 3,
        height: 2,
        unknown: None,
        layers: 1,
        tiles_span: Span::new(0, 0),
        tiles: Some(vec![0, 1, 0, 1, 0, 0]), // col-major (x*2+y): (0,0)=0,(0,1)=1,(1,0)=0,(1,1)=1,(2,0)=0,(2,1)=0
        events: vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 1,
                name: ws("HeroNPC"),
                x: 1,
                y: 0,
                pages: vec![make_page("CharaChip/npc.png", -1)],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 2,
                name: ws("TileEv"),
                x: 2,
                y: 0,
                pages: vec![make_page("", 5)],
            },
        ],
    };
    let mut ts = TileSet {
        span: Span::new(0, 0),
        name: ws("TS"),
        images: vec![ws(""); 16],
        tags: vec![0; 64],
        flags_marker: 0xFF,
        flags: vec![0; 64],
    };
    // WOLF 2.x 16-slot tileset: base tile 1 is at index 17 -> solid wall + terrain tag 7.
    ts.flags[17] = 0x0F;
    ts.tags[17] = 7;
    let mut scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();
    // Add an extra overlay graphic on event 1 at layer 10.
    scene
        .actor_mut(1)
        .unwrap()
        .overlay_graphics
        .insert(10, "CharaChip/hat.png".into());
    let _ = &mut map;

    let run_q = |world: &mut WorldState,
                 scene: &mut MapScene,
                 assets: &mut DummyAssets,
                 saves: &mut InMemorySaveStore,
                 cache: &mut SaveReadCache,
                 query: &str|
     -> String {
        world
            .execute_string_command_with_context(
                &raw_cmd(122, vec![3_000_000, 0x40200], vec![query]),
                ctx,
                Some(saves),
                Some(assets),
                SpecialQueryContext {
                    scene: Some(scene),
                    pictures: Some(&pics),
                    save_read_cache: Some(cache),
                },
            )
            .unwrap();
        world.globals.string(0).to_owned()
    };

    // 1. <<MS_VOICE_PLAY...>> clean no-op returning "1" in Strict mode.
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<MS_VOICE_PLAY/VOL=80/SPEED=2/VOICE=1/ABS>>こんにちは"
        ),
        "1"
    );

    // 2. <<XY_MAKE_COSTMAP_DIR4>> with OX_XY, DIR_XY bit remap, COST_XY, MAX_COST, -1 unreachable, OUTPUT_XY.
    // Note: XY arrays are indexed `grid[x][y]` (column-major).
    // 3x2 grid: (1,0) blocked by OX=1; (0,1)->(1,1) blocked by DIR_XY (bit 2 = Right cleared);
    // (1,1) and (2,0) and (2,1) unreachable -> -1!
    world.xy_arrays_num.insert(
        1,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 0), (1, 0)])),
            (1, BTreeMap::from([(0, 1), (1, 0)])), // (1,0) blocked
            (2, BTreeMap::from([(0, 0), (1, 0)])),
        ]),
    );
    world.xy_arrays_num.insert(
        2,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 0x0F), (1, 0x0B)])), // (0,1): Up|Left|Down passable, Right (0x04) blocked!
            (1, BTreeMap::from([(0, 0x0F), (1, 0x0F)])),
            (2, BTreeMap::from([(0, 0x0F), (1, 0x0F)])),
        ]),
    );
    world.xy_arrays_num.insert(
        3,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 1), (1, 3)])), // stepping into (0,1) costs 3
            (1, BTreeMap::from([(0, 1), (1, 1)])),
            (2, BTreeMap::from([(0, 1), (1, 1)])),
        ]),
    );
    let csv = run_q(
        &mut world,
        &mut scene,
        &mut assets,
        &mut saves,
        &mut cache,
        "<<XY_MAKE_COSTMAP_DIR4/MAX_COST=10/SX=0/SY=0/OX_XY=1/DIR_XY=2/COST_XY=3/OUTPUT_XY=9>>",
    );
    assert_eq!(csv, "0,-1,-1,\n3,-1,-1,\n");
    assert_eq!(world.xy_arrays_num[&9][&0][&0], 0);
    assert_eq!(world.xy_arrays_num[&9][&0][&1], 3);
    assert_eq!(world.xy_arrays_num[&9][&1][&1], -1);

    // 3. DIR8 (both flanks clear) vs DIR8+ (at least 1 flank clear) vs DIR8++ (neither flank required).
    // 2x2 grid: (1,0) blocked, (0,1) open, (1,1) open. From (0,0) diagonal to (1,1):
    // DIR8 forbids diagonal (cost 2 via (0,1)); DIR8+ allows diagonal (cost 1)!
    world.xy_arrays_num.insert(
        4,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 0), (1, 0)])),
            (1, BTreeMap::from([(0, 1), (1, 0)])), // (1,0) blocked
        ]),
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_MAKE_COSTMAP_DIR8/MAX_COST=10/SX=0/SY=0/OX_XY=4>>"
        ),
        "0,-1,\n1,2,\n"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_MAKE_COSTMAP_DIR8+/MAX_COST=10/SX=0/SY=0/OX_XY=4>>"
        ),
        "0,-1,\n1,1,\n"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_FIND_PATH_DIR8/OX_XY=4/SX=0/SY=0/EX=1/EY=1>>"
        ),
        "26"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_FIND_PATH_DIR8+/OX_XY=4/SX=0/SY=0/EX=1/EY=1>>"
        ),
        "3"
    );
    // Both flanks blocked (`(1,0)=1` and `(0,1)=1`): DIR8+ cannot reach `(1,1)` while DIR8++ can!
    world.xy_arrays_num.insert(
        5,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 0), (1, 1)])), // (0,1) blocked
            (1, BTreeMap::from([(0, 1), (1, 0)])), // (1,0) blocked
        ]),
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_MAKE_COSTMAP_DIR8+/MAX_COST=10/SX=0/SY=0/OX_XY=5>>"
        ),
        "0,-1,\n-1,-1,\n"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_MAKE_COSTMAP_DIR8++/MAX_COST=10/SX=0/SY=0/OX_XY=5>>"
        ),
        "0,-1,\n-1,1,\n"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<XY_FIND_PATH_DIR8++/OX_XY=5/SX=0/SY=0/EX=1/EY=1>>"
        ),
        "3"
    );

    // 4. <<DATA_TO_XY/...>> native grammar: NUM=, MAP_OX, MAP_TAG, TO+=, "1 <<OK>>\n..."
    let res_ox = run_q(
        &mut world,
        &mut scene,
        &mut assets,
        &mut saves,
        &mut cache,
        "<<DATA_TO_XY/MAP_OX/TO/TARGET_XY=20>>",
    );
    assert!(res_ox.starts_with("1 <<OK>>"), "got {res_ox}");
    assert_eq!(world.xy_arrays_num[&20][&0][&0], 0);
    assert_eq!(world.xy_arrays_num[&20][&0][&1], 1); // blocked tile at (x=0, y=1)
    let res_add = run_q(
        &mut world,
        &mut scene,
        &mut assets,
        &mut saves,
        &mut cache,
        "<<DATA_TO_XY/NUM=5/TO+=/TARGET_XY=20>>",
    );
    assert!(res_add.starts_with("1 <<OK>>"), "got {res_add}");
    assert_eq!(world.xy_arrays_num[&20][&0][&0], 5);
    assert_eq!(world.xy_arrays_num[&20][&0][&1], 6);

    // 5. <<GET_MAPEV_FILENAME>> & <<GET_MAPEV_FILENAME_WITH_LAYER>> + <TILE><id+32>
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_MAPEV_FILENAME>>1"
        ),
        "CharaChip/npc.png\nCharaChip/hat.png"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_MAPEV_FILENAME_WITH_LAYER>>1"
        ),
        "0:CharaChip/npc.png\n10:CharaChip/hat.png"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_MAPEV_FILENAME>>2"
        ),
        "<TILE>37"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_MAPEV_FILENAME>>999"
        ),
        "<<NotFound>>"
    );

    // 6. Return parity: GET_FILENAME_FROM_PICTURE, GET_TILE_FILENAME, SET_EVENT_NAME_ID=,
    //    DELETE_SAVE_CACHE evicted count, GET_STRING_BYTE_COUNT UTF-8 vs CP932.
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_FILENAME_FROM_PICTURE>>555"
        ),
        "<<NotFound>>"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_TILE_FILENAME>>999"
        ),
        "<<NotFound>>"
    );
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<SET_EVENT_NAME_ID=1>>RenamedNPC"
        ),
        "1 <<OK>>"
    );
    assert_eq!(scene.events[&1].event.name.as_str(), "RenamedNPC");

    // Cache eviction returns exact count string.
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<DELETE_SAVE_CACHE>>"
        ),
        "0"
    );

    // Byte count: "あA" is 4 bytes in UTF-8, 3 bytes in CP932!
    world.is_utf8 = true;
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_STRING_BYTE_COUNT>>あA"
        ),
        "4"
    );
    world.is_utf8 = false;
    assert_eq!(
        run_q(
            &mut world,
            &mut scene,
            &mut assets,
            &mut saves,
            &mut cache,
            "<<GET_STRING_BYTE_COUNT>>あA"
        ),
        "3"
    );
}

#[test]
fn phase2_sys_vars_ro_guards_clock_utc_sys150_dirty_cfg37_coercion_and_xy_image() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();

    // 1. Read-only system variable writes are silently ignored.
    world.systems.set_number(13, 1);
    world.systems.set_number(114, 372);
    world.write_system_number(13, 0).unwrap();
    world.write_system_number(114, 100).unwrap();
    assert_eq!(world.systems.number(13), 1);
    assert_eq!(world.systems.number(114), 372);

    // 2. Clamped writable slots (`34`, `38`, `71/72`, `122`, `125`, `134..=136`, `140`, `163`).
    world.systems.set_number(118, 32);
    world.write_system_number(34, -99).unwrap();
    assert_eq!(world.systems.number(34), -31);
    world.write_system_number(34, 10).unwrap();
    assert_eq!(world.systems.number(34), 0);
    world.write_system_number(38, 9).unwrap();
    assert_eq!(world.systems.number(38), 3);
    world.write_system_number(71, 140).unwrap();
    world.write_system_number(72, 85).unwrap();
    assert_eq!(world.script_mouse_override, Some([Some(140), Some(85)]));
    world.write_system_number(125, 0).unwrap();
    assert_eq!(world.systems.number(125), 1);
    world.write_system_number(125, 99).unwrap();
    assert_eq!(world.systems.number(125), 10);
    world.write_system_number(136, -5).unwrap();
    assert_eq!(world.systems.number(136), 1000);
    world.write_system_number(136, 50).unwrap();
    assert_eq!(world.systems.number(136), 100);
    world.write_system_number(163, 7).unwrap();
    assert_eq!(world.systems.number(163), 1);

    // 3. `Sys[75]` UTC mode & `Sys[83]` clock offset seconds (never corrupting `Sys[87]`!).
    world.systems.set_number(87, 42);
    world.local_tz_offset_secs = 9 * 3600; // JST (+09:00)
    world.clock_base_secs = 0; // 2000-01-01 00:00:00 UTC -> 09:00 local
    world.refresh_clock_sys_vars();
    assert_eq!(world.systems.number(80), 9); // local hour = 9
    world.write_system_number(75, 1).unwrap(); // UTC mode
    assert_eq!(world.systems.number(80), 0); // UTC hour = 0
    assert_eq!(
        world.systems.number(87),
        42,
        "Sys[75] must not corrupt Sys[87]"
    );
    world.write_system_number(83, 3600).unwrap(); // +1 hour offset
    assert_eq!(world.systems.number(80), 1);
    assert_eq!(
        world.systems.number(87),
        42,
        "Sys[83] must not corrupt Sys[87]"
    );

    // 4. `Sys[150]` escape-disable + retroactive dirty-var expansion + serde roundtrip.
    world.globals.set_number(1, 99);
    world.write_system_number(150, 1).unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_005, 0x000], vec!["HP=\\v[1]"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(5), "HP=\\v[1]");
    assert!(
        world
            .dirty_unexpanded_strings
            .contains(&StringVarAddress::Global(5))
    );
    let serialized = serde_json::to_string(&world).unwrap();
    let mut restored: WorldState = serde_json::from_str(&serialized).unwrap();
    assert!(
        restored
            .dirty_unexpanded_strings
            .contains(&StringVarAddress::Global(5))
    );
    // Re-enable escape expansion (`Sys[150] = 0`): reading S[5] expands retroactively!
    restored.write_system_number(150, 0).unwrap();
    assert_eq!(
        restored
            .read_string_with_ctx(StringVarAddress::Global(5), ctx)
            .unwrap(),
        "HP=99"
    );
    restored
        .flush_dirty_string_if_needed(StringVarAddress::Global(5), ctx)
        .unwrap();
    assert_eq!(restored.globals.string(5), "HP=99");
    assert!(
        !restored
            .dirty_unexpanded_strings
            .contains(&StringVarAddress::Global(5))
    );

    // 5. `op=250` `cfg[37]` string<->int coercion (Mutable type 0 row 0 field 0 = 10).
    let mut db_world = sample_world_with_databases();
    db_world.globals.set_string(0, "32".into()).unwrap();
    // Disabled (`db_250_type_coercion == false`): writing string into numeric DB field fails.
    assert!(
        db_world
            .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x0010, 3_000_000], vec![]), ctx)
            .is_err()
    );
    // Enabled (`cfg[37] >= 1`): `+=` coerces "32" -> 32 => 10 + 32 = 42!
    db_world.db_250_type_coercion = true;
    db_world
        .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x0010, 3_000_000], vec![]), ctx)
        .unwrap();
    assert_eq!(
        db_world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        42
    );

    // 6. `<XY_IMAGE/...>` & `<CUT/...><XYN_IMAGE/...>` RGBA synthesis (`grid[x][y]` column-major).
    world.xy_arrays_num.insert(
        30,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 200)])),
            (1, BTreeMap::from([(0, 10)])),
        ]),
    );
    world.xy_arrays_num.insert(
        31,
        BTreeMap::from([
            (0, BTreeMap::from([(0, 50)])),
            (1, BTreeMap::from([(0, 128)])),
        ]),
    );
    let img = world
        .build_xy_image_rgba("<CUT/0,0,2,1><XY_IMAGE/XSIZE=2/YSIZE=1/R=30/A=31>")
        .expect("dynamic XY image");
    assert_eq!(img.width, 2);
    assert_eq!(img.height, 1);
    // Pixel (0,0): R=200, G=0, B=0, A=50; Pixel (1,0): R=10, G=0, B=0, A=128 (straight alpha!)
    assert_eq!(img.rgba, vec![200, 0, 0, 50, 10, 0, 0, 128]);
}

#[test]
fn cmp3x_p0_op250_and_text_expansion_resolve_dynamic_db_field_names() {
    use wolf_data::{
        Database, DatabaseProject, DatabaseProjectField, DatabaseProjectType, DatabaseRow,
        DatabaseType,
    };
    let pfield = |name: &str, field_type: u8| DatabaseProjectField {
        name: ws(name),
        field_type,
        memo: ws(""),
        string_args: vec![],
        int_args: vec![],
        default_value: 0,
    };

    // UserDB[0]: term table where row 0 = "HP", row 1 = "攻撃回数"
    // UserDB[1]: character stats where `.project` field names are `"\udb[0:0]"` and `"\udb[0:1]"`!
    let db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000],
                rows: vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("HP")],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("攻撃回数")],
                    },
                ],
            },
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![1200, 3],
                    strings: vec![ws("Hero")],
                }],
            },
        ],
        terminator: 0xC4,
    };
    let proj = DatabaseProject {
        types: vec![
            DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("用語"),
                description: ws(""),
                fields: vec![pfield("名前", 1)],
                row_names: vec![ws("HP"), ws("攻撃回数")],
                raw_field_type_list_size: 1,
            },
            DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("キャラ"),
                description: ws(""),
                fields: vec![
                    pfield("名前", 1),
                    pfield("\\udb[0:0]", 0),
                    pfield("\\udb[0:1]", 0),
                ],
                row_names: vec![ws("主人公")],
                raw_field_type_list_size: 3,
            },
        ],
    };

    let mut world = WorldState::new();
    world
        .databases
        .load(DatabaseKind::User, &db, Some(&proj))
        .unwrap();

    // op=250 by-name read with `flags = 0x200 (User) | 0x1000 (read) | 0x40000 (field by name)`
    // args = [type=1, row=0, field_fallback=0, flags, dst=V[0]], strings[3] = "\\udb[0:0]" -> "HP"
    let cmd_hp = raw_cmd(
        250,
        vec![1, 0, 0, 0x0004_1200, 2_000_000],
        vec!["", "", "", "\\udb[0:0]"],
    );
    world
        .execute_database_command(&cmd_hp, VarContext::default())
        .unwrap();
    assert_eq!(world.globals.number(0), 1200);

    let cmd_atk = raw_cmd(
        250,
        vec![1, 0, 0, 0x0004_1200, 2_000_001],
        vec!["", "", "", "\\udb[0:1]"],
    );
    world
        .execute_database_command(&cmd_atk, VarContext::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 3);

    // Text expansion `\udb[キャラ:主人公:攻撃回数]` also resolves expanded `.project` field names!
    assert_eq!(
        world
            .expand_text(
                "\\udb[キャラ:主人公:HP]/\\udb[キャラ:主人公:攻撃回数]",
                VarContext::default()
            )
            .unwrap(),
        "1200/3"
    );

    // Native Game.exe 3.72 `sub_9CC2F0`: negative / unmapped `op=300` string_arg_addr
    // (`0x8C00B100` / `0x8C005BA4`) silently returns `"<<ERROR>>"` in Compat mode.
    let neg_addr = 0x8C00_B100_u32 as i32;
    world.execution_mode = ExecutionMode::Compat;
    assert_eq!(
        world
            .read_encoded_as_text(neg_addr, VarContext::default())
            .unwrap(),
        "<<ERROR>>"
    );
    world.execution_mode = ExecutionMode::Strict;
    assert!(
        world
            .read_encoded_as_text(neg_addr, VarContext::default())
            .is_err()
    );
}

#[test]
fn cmp3x_commit5a_screen_size_class_and_sys52_57_label_sync() {
    assert_eq!(wolf_screen_size_class([320, 240]), 0);
    assert_eq!(wolf_screen_size_class([640, 480]), 1);
    assert_eq!(wolf_screen_size_class([800, 600]), 2);
    assert_eq!(wolf_screen_size_class([1024, 576]), -1);
    assert_eq!(wolf_screen_size_class([1280, 720]), -1);

    let mut world = WorldState::new();
    world.apply_native_boot_sys_defaults([1280, 720], 32);
    assert_eq!(world.systems.number(84), -1);
    assert_eq!(world.systems.string(4), "ボタン1");

    // Writing Sys[52..=54] updates SysS[1..=3] with DIK key names (e.g. A, Space, W)
    // and swaps labels on collision.
    world.write_system_number(52, 130).unwrap(); // DIK_A (30)
    assert_eq!(world.systems.string(1), "A");
    world.write_system_number(53, 157).unwrap(); // DIK_SPACE (57)
    assert_eq!(world.systems.string(2), "SPACE");
    world.write_system_number(54, 117).unwrap(); // DIK_W (17)
    assert_eq!(world.systems.string(3), "W");
    // Collide Sys[52] with Sys[54] (117): Sys[54] inherits old Sys[52] (130 -> "A").
    world.write_system_number(52, 117).unwrap();
    assert_eq!(world.systems.string(1), "W");
    assert_eq!(world.systems.string(3), "A");

    // Gamepad buttons 301..=320 sync SysS[4..=6].
    world.write_system_number(55, 320).unwrap();
    assert_eq!(world.systems.string(4), "ボタン20");
}
