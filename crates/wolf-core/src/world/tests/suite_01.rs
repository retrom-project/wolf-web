use super::*;

#[test]
fn database_250_read_write_reset_names_and_counts() {
    let mut world = sample_world_with_databases();
    let ctx = VarContext::default();

    // Read UserDB cell by name: Items / Ether / Price -> V[1]
    let read_cmd = raw_cmd(
        250,
        vec![
            0,
            0,
            0,
            0x1000 | 0x200 | 0x10000 | 0x20000 | 0x40000,
            2_000_001,
        ],
        vec!["", "Items", "Ether", "Price"],
    );
    world.execute_database_command(&read_cmd, ctx).unwrap();
    assert_eq!(world.globals.number(1), 250);

    // Read SystemDB type 1 row count (-1): 14 - 10 reserved = 4
    let count_cmd = raw_cmd(250, vec![1, -1, 0, 0x1000 | 0x100, 2_000_002], vec![]);
    world.execute_database_command(&count_cmd, ctx).unwrap();
    assert_eq!(world.globals.number(2), 4);

    // Read UserDB row name (-3): row 1 -> S[1] = "Ether"
    let name_cmd = raw_cmd(250, vec![0, 1, -3, 0x1000 | 0x200, 3_000_001], vec![]);
    world.execute_database_command(&name_cmd, ctx).unwrap();
    assert_eq!(world.globals.string(1), "Ether");

    // Mutable DB read beyond row vector returns project default (77)
    let oob_read = DatabaseAddress {
        kind: DatabaseKind::Mutable,
        type_id: 0,
        row: 3,
        field: 0,
    };
    assert_eq!(world.databases.read_number(oob_read).unwrap(), 77);

    // Mutable DB write beyond row vector auto-resizes and applies operator `+=` (op=1)
    let write_add = raw_cmd(250, vec![0, 3, 0, 0x0010, 23], vec![]);
    world.execute_database_command(&write_add, ctx).unwrap();
    assert_eq!(world.databases.read_number(oob_read).unwrap(), 100);
    // Other column on auto-created row got its project default (5)
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 3,
                field: 2,
            })
            .unwrap(),
        5
    );

    // Single row reset (field == -2) restores project default 77
    let reset_row = raw_cmd(250, vec![0, 3, -2, 0, 0], vec![]);
    world.execute_database_command(&reset_row, ctx).unwrap();
    assert_eq!(world.databases.read_number(oob_read).unwrap(), 77);

    // Whole type reset (row == -2) restores initial `.dat` row count (1, #93: not stale row_names.len())
    // and fills CDB fields with `.project` default values (77).
    let reset_type = raw_cmd(250, vec![0, -2, 0, 0, 0], vec![]);
    world.execute_database_command(&reset_type, ctx).unwrap();
    assert_eq!(
        world.databases.row_count(DatabaseKind::Mutable, 0).unwrap(),
        1
    );
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        77
    );

    // Native `GamePro.exe` (`0xa350cf`): runtime in-memory `250` writes succeed on UserDB & SysDB
    // (tracked transiently in `dirty_static_tables` and resettable via `-2`), while `op=252`
    // row structural ops remain Mutable/CDB-only (`0xa38644`).
    let user_write = raw_cmd(250, vec![0, 0, 0, 0x200, 123], vec![]);
    world.execute_database_command(&user_write, ctx).unwrap();
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        123
    );
    let sys_write = raw_cmd(250, vec![0, 0, 0, 0x100, 77], vec![]);
    world.execute_database_command(&sys_write, ctx).unwrap();
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        77
    );
    let ro_252 = raw_cmd(252, vec![0, 0, 0, 0x100, 1], vec![]);
    assert!(matches!(
        world.execute_database_row_op_252(&ro_252, ctx),
        Err(WorldError::ReadOnlyBank(DatabaseKind::System))
    ));
}

#[test]
fn string_122_all_operations_and_virtual_save_store() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();
    let mut store = InMemorySaveStore::new();

    // Set & Append
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x000], vec!["alpha\nbeta"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "alpha\nbeta");
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x100], vec!["\ngamma"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "alpha\nbeta\ngamma");

    // Consume first line from S[0] -> S[1]
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_001, 0x301, 3_000_000], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "alpha");
    assert_eq!(world.globals.string(0), "beta\ngamma");

    // Consume first UTF-8 char (multi-byte Japanese)
    world.globals.set_string(2, "あいう".into()).unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_003, 0x401, 3_000_002], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(3), "あ");
    assert_eq!(world.globals.string(2), "いう");

    // Remove all (restarting at 0: "aabb" removing "ab" collapses completely to "")
    world.globals.set_string(4, "aabb".into()).unwrap();
    world
        .execute_string_command(&raw_cmd(122, vec![3_000_004, 0x800], vec!["ab"]), ctx, None)
        .unwrap();
    assert_eq!(world.globals.string(4), "");

    // Replace all
    world.globals.set_string(4, "foo-bar-foo".into()).unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_004, 0x900], vec!["foo", "baz"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(4), "baz-bar-baz");

    // Slice before & after + <<NotFound>>
    world.globals.set_string(5, "key=value".into()).unwrap();
    world
        .execute_string_command(&raw_cmd(122, vec![3_000_005, 0xA00], vec!["="]), ctx, None)
        .unwrap();
    assert_eq!(world.globals.string(5), "key");

    world.globals.set_string(5, "key=value".into()).unwrap();
    world
        .execute_string_command(&raw_cmd(122, vec![3_000_005, 0xB00], vec!["="]), ctx, None)
        .unwrap();
    assert_eq!(world.globals.string(5), "value");

    world
        .execute_string_command(&raw_cmd(122, vec![3_000_005, 0xB00], vec![":"]), ctx, None)
        .unwrap();
    assert_eq!(world.globals.string(5), "<<NotFound>>");

    // Numeric destination parses via atoi
    world
        .execute_string_command(
            &raw_cmd(122, vec![2_000_010, 0x000], vec!["  -42px"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.number(10), -42);

    // Virtual file read missing -> <NoFile>, write -> exists=1 -> read back
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_006, 0x500], vec!["Save/note.txt"]),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(6), "<NoFile>");

    world.globals.set_string(7, "hello save".into()).unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_007, 0x600], vec!["Save/note.txt"]),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![2_000_011, 0x40200],
                vec!["<<GET_FILE_EXIST>>Save/note.txt"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.number(11), 1);
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_008, 0x40200],
                vec!["<<GET_FILE_EXIST>>Save/absent.txt"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(8), "0");
    assert!(matches!(
        world.execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_008, 0x40200],
                vec!["<<UNKNOWN>>Save/note.txt"]
            ),
            ctx,
            Some(&mut store),
        ),
        Err(WorldError::InvalidCommand { opcode: 122, .. })
    ));
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_006, 0x500], vec!["Save/note.txt"]),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(6), "hello save");

    // Protected BasicData/*.dat write rejected
    assert!(matches!(
        world.execute_string_command(
            &raw_cmd(122, vec![3_000_007, 0x600], vec!["BasicData/Game.dat"]),
            ctx,
            Some(&mut store),
        ),
        Err(WorldError::ProtectedPath(_))
    ));
}

#[test]
fn variable_expansion_covers_all_token_families_and_nested_db() {
    let mut world = sample_world_with_databases();
    world.globals.set_number(0, 1);
    world.globals.set_string(2, "Hero".into()).unwrap();
    world.commons.set_number(300, 99);
    world.commons.set_string(305, "Blade".into()).unwrap();
    world.systems.set_number(11, 60);
    world.systems.set_string(60, "MyGame".into()).unwrap();
    world.set_active_map(5);
    world.set_map_event_number(5, 7, 2, 123);

    let ctx = VarContext {
        map_id: Some(5),
        event_id: Some(7),
        common_event: Some(3),
    };
    let expanded = world
        .expand_text(
            "\\f[20]\\s[2] (#\\v[0]) \\cself[0] \\cself[5] self=\\self[2] sys=\\sys[11]/\\sysS[60] udb=\\udb[0:\\v[0]:1] cdb=\\cdb[Items:Potion:Label] sdb=\\sdb[0:0:1]",
            ctx,
        )
        .unwrap();
    assert_eq!(
        expanded,
        "\\f[20]Hero (#1) 99 Blade self=123 sys=60/MyGame udb=Blue Ether cdb=Start sdb=SysRow0"
    );
}

#[test]
fn system_variable_clamping_collision_exchange_and_map_scoping() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();
    world.write_number(VarAddress::System(33), 99, ctx).unwrap();
    assert_eq!(world.systems.number(33), 2);
    world
        .write_number(VarAddress::System(100), -10, ctx)
        .unwrap();
    assert_eq!(world.systems.number(100), 0);
    world.write_number(VarAddress::System(138), 1, ctx).unwrap();
    world.write_number(VarAddress::System(138), 9, ctx).unwrap();
    assert_eq!(world.systems.number(138), 1);

    // Collision swap & GamePro.exe `0x9b15e0` (`9BD760`) invalid-code guard in `Sys[52..=57]`
    world.systems.set_number(52, 144);
    world.systems.set_number(53, 145);
    world.systems.set_number(54, 146);
    world.systems.set_number(55, 301);
    world.systems.set_number(56, 302);
    world.systems.set_number(57, 303);
    world
        .write_number(VarAddress::System(52), 145, ctx)
        .unwrap();
    assert_eq!(world.systems.number(52), 145);
    assert_eq!(world.systems.number(53), 144);
    // Invalid keyboard (`0`, `-1`, `99`, `356`) and pad (`0`, `300`, `321`) codes are ignored!
    for bad_kb in [0, -1, 99, 356] {
        world
            .write_number(VarAddress::System(52), bad_kb, ctx)
            .unwrap();
    }
    assert_eq!(world.systems.number(52), 145);
    assert_eq!(world.systems.number(53), 144);
    for bad_pad in [0, -1, 300, 321] {
        world
            .write_number(VarAddress::System(55), bad_pad, ctx)
            .unwrap();
    }
    assert_eq!(world.systems.number(55), 301);
    // Valid pad swap (`302` -> `Sys[55]`) exchanges with `Sys[56]`.
    world
        .write_number(VarAddress::System(55), 302, ctx)
        .unwrap();
    assert_eq!(world.systems.number(55), 302);
    assert_eq!(world.systems.number(56), 301);

    // Map-scoped event self variables persist across map switches
    world.set_active_map(1);
    world
        .write_number(
            VarAddress::Event(3),
            42,
            VarContext {
                map_id: Some(1),
                event_id: Some(4),
                common_event: None,
            },
        )
        .unwrap();
    world.set_active_map(2);
    assert_eq!(
        world
            .read_number(
                VarAddress::Event(3),
                VarContext {
                    map_id: Some(2),
                    event_id: Some(4),
                    common_event: None,
                },
            )
            .unwrap(),
        0
    );
    world.set_active_map(1);
    assert_eq!(
        world
            .read_number(
                VarAddress::Event(3),
                VarContext {
                    map_id: Some(1),
                    event_id: Some(4),
                    common_event: None,
                },
            )
            .unwrap(),
        42
    );
}

struct Milestone2MockAssets {
    files: BTreeMap<String, Vec<u8>>,
}

impl AssetHost for Milestone2MockAssets {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }
    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        Err(HostError::NotFound(path.to_owned()))
    }
    fn list_paths(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }
}

fn verify_milestone2_db250_metadata(world: &mut WorldState, ctx: VarContext) {
    // 1. 250 4-arg literal string write into Mutable DB row 0, field 1 (Label)
    world
        .execute_database_command(
            &raw_cmd(250, vec![0, 0, 1, 0x0002], vec!["UpdatedLabel"]),
            ctx,
        )
        .unwrap();
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        "UpdatedLabel"
    );

    // 2. 250 Read -3 metadata queries: type name & index, row index by name, field name & index
    // (-3, -3) with numeric type 0 -> type name ("Items") into S[10]
    world
        .execute_database_command(
            &raw_cmd(250, vec![0, -3, -3, 0x1200, 3_000_010], vec![]),
            ctx,
        )
        .unwrap();
    assert_eq!(world.globals.string(10), "Items");

    // (-3, -3) with named type ("Items", flag 0x10000) -> type index 0 into V[10]
    world
        .execute_database_command(
            &raw_cmd(250, vec![99, -3, -3, 0x11200, 2_000_010], vec!["", "Items"]),
            ctx,
        )
        .unwrap();
    assert_eq!(world.globals.number(10), 0);

    // (named row "Ether", -3) -> row index 1 into V[11]
    world
        .execute_database_command(
            &raw_cmd(
                250,
                vec![0, 0, -3, 0x21200, 2_000_011],
                vec!["", "", "Ether"],
            ),
            ctx,
        )
        .unwrap();
    assert_eq!(world.globals.number(11), 1);

    // (-3, numeric field 2) -> field name ("Power") into S[11]
    world
        .execute_database_command(
            &raw_cmd(250, vec![0, -3, 2, 0x1200, 3_000_011], vec![]),
            ctx,
        )
        .unwrap();
    assert_eq!(world.globals.string(11), "Power");

    // (-3, named field "Label") -> field index 1 into V[12] via indirect destination (source_mode=1)
    world.globals.set_number(20, 2_000_012);
    world
        .execute_database_command(
            &raw_cmd(
                250,
                vec![0, -3, 0, 0x41201, 2_000_020],
                vec!["", "", "", "Label"],
            ),
            ctx,
        )
        .unwrap();
    assert_eq!(world.globals.number(12), 1);
}

fn verify_milestone2_csv251_export_and_inline_vars(
    world: &mut WorldState,
    assets: &mut Milestone2MockAssets,
    ctx: VarContext,
) {
    // 251 Export (`flags & 0x1000`) -> SaveStore -> 251 Import (`flags & 0x0000`) round-trip
    let mut csv_store = InMemorySaveStore::new();
    assert!(
        world
            .execute_database_csv_251(
                &raw_cmd(251, vec![0, 0, 0, 0x1200, 2], vec!["Save/UDB0.csv"]),
                ctx,
                Some(assets),
                Some(&mut csv_store),
            )
            .unwrap()
    );
    // Overwrite row 0 in memory via 250, then re-import from SaveStore and confirm restoration
    world
        .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x200, 1], vec![]), ctx)
        .unwrap();
    assert!(
        world
            .execute_database_csv_251(
                &raw_cmd(251, vec![0, 0, 0, 0x200, 2], vec!["Save/UDB0.csv"]),
                ctx,
                Some(assets),
                Some(&mut csv_store),
            )
            .unwrap()
    );
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        DatabaseValue::Number(500)
    );
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        DatabaseValue::Text("Hi, Elixir".into())
    );
    // Missing CSV degrades cleanly to Ok(false)
    assert!(
        !world
            .execute_import_database_251(
                &raw_cmd(251, vec![0, 0, 0, 0x200, 1], vec!["Data/Absent.csv"]),
                ctx,
                Some(assets),
            )
            .unwrap()
    );

    // 4. 122 op 0x700 directory listing via AssetHost::list_paths & SaveStore
    world
        .execute_string_command_with_assets(
            &raw_cmd(122, vec![3_000_012, 0x700], vec!["Data/BGM/"]),
            ctx,
            None,
            Some(assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(12), "battle.ogg\ntitle.ogg");

    let mut save_store = InMemorySaveStore::new();
    save_store.write_slot(1, b"slot1").unwrap();
    save_store
        .write_named("Save/ShareData.sav", b"shared")
        .unwrap();
    world
        .execute_string_command_with_assets(
            &raw_cmd(122, vec![3_000_012, 0x700], vec!["Save/"]),
            ctx,
            Some(&mut save_store),
            Some(assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(12), "SaveData01.sav\nsharedata.sav");

    // 5. Inline RandomMax (8_000_000..=8_999_999) & ActorProp / ActorGraphic (9_100_000..=9_199_999)
    for _ in 0..16 {
        let v = world.resolve_operand_mut(8_000_010, ctx).unwrap();
        assert!((0..=10).contains(&v));
    }
    // Player actor_slot 8000 (`9_180_000..=9_180_009`) resolves to actor_id `-2` (`PLAYER_ACTOR_ID`).
    world
        .actor_props
        .insert(-2, [5, 7, 160, 224, 0, 8, 1, 2, 0]);
    world.actor_graphics.insert(-2, "CharaChip/hero.png".into());
    assert_eq!(world.resolve_operand(9_180_000, ctx).unwrap(), 5);
    assert_eq!(world.resolve_operand(9_180_005, ctx).unwrap(), 8);
    let graphic_addr = decode_string_address(9_180_009, None).unwrap();
    assert_eq!(
        world.read_string_with_ctx(graphic_addr, ctx).unwrap(),
        "CharaChip/hero.png"
    );
}

#[test]
fn milestone2_db250_4arg_name_lookup_csv251_dirlist122_and_inline_vars() {
    let mut world = sample_world_with_databases();
    let ctx = VarContext::default();
    verify_milestone2_db250_metadata(&mut world, ctx);

    // 3. 251 CSV import (UTF-8 BOM + column header skip + quoted comma field + row limit + Data/ prefix stripping)
    let mut assets = Milestone2MockAssets {
        files: BTreeMap::from([
            (
                "Other texts_EN.csv".into(),
                b"\xEF\xBB\xBFID,For Title Menu,Cost\n500,\"Hi, Elixir\",99\n750,Mega,120\n"
                    .to_vec(),
            ),
            (
                // Shift-JIS (CP932) with WOLF header line: `888,アイテム,44` ("アイテム" = 0x83 0x41 0x83 0x43 0x83 0x65 0x83 0x80)
                "Other texts_JP.csv".into(),
                b"ID,Name,Cost\n888,\x83\x41\x83\x43\x83\x65\x83\x80,44\n".to_vec(),
            ),
            ("BGM/battle.ogg".into(), vec![]),
            ("BGM/title.ogg".into(), vec![]),
            ("SE/click.ogg".into(), vec![]),
        ]),
    };
    // Import with row limit = 1: skips line 0 header ("For Title Menu") and writes ONLY row 0 (not row 1 = 750)
    assert!(
        world
            .execute_import_database_251(
                &raw_cmd(
                    251,
                    vec![0, 0, 0, 0x200, 1],
                    vec!["Data/Other texts_EN.csv"]
                ),
                ctx,
                Some(&mut assets),
            )
            .unwrap()
    );
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        DatabaseValue::Number(500)
    );
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        DatabaseValue::Text("Hi, Elixir".into())
    );
    // Row 1 must NOT have been overwritten by the second CSV row (`750`) because args[4] == 1
    assert_ne!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 1,
                field: 0,
            })
            .unwrap(),
        DatabaseValue::Number(750)
    );
    // Shift-JIS (CP932) CSV import via 251 decodes Japanese text without U+FFFD corruption
    assert!(
        world
            .execute_import_database_251(
                &raw_cmd(
                    251,
                    vec![0, 1, 0, 0x200, 1],
                    vec!["Data/Other texts_JP.csv"]
                ),
                ctx,
                Some(&mut assets),
            )
            .unwrap()
    );
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 1,
                field: 0,
            })
            .unwrap(),
        DatabaseValue::Number(888)
    );
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 1,
                field: 1,
            })
            .unwrap(),
        DatabaseValue::Text("アイテム".into())
    );
    verify_milestone2_csv251_export_and_inline_vars(&mut world, &mut assets, ctx);
}

#[test]
fn milestone3_122_mode3_text_input_and_user_db_reset_and_palette() {
    let mut world = sample_world_with_databases();
    let ctx = VarContext::default();

    // 122 source mode 3 with prefill (`0x2003`): preserves existing string truncated to limit & sets Sys[39] = 0
    world.globals.set_string(1, "ABCDEFGH".into()).unwrap();
    world
        .execute_string_command(&raw_cmd(122, vec![3_000_001, 0x2003, 5], vec![]), ctx, None)
        .unwrap();
    assert_eq!(world.globals.string(1), "ABCDE");
    assert_eq!(world.systems.number(39), 0);

    // 122 source mode 3 cancelable without prefill (`0x1003`): clears & sets Sys[39] = -1
    world.globals.set_string(2, "OLD".into()).unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_002, 0x1003, 16], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(2), "");
    assert_eq!(world.systems.number(39), -1);

    // 250 write & -2 reset on User DB work in-memory
    world
        .execute_database_command(&raw_cmd(250, vec![0, 0, 0, 0x200, 999], vec![]), ctx)
        .unwrap();
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        999
    );
    // #93: UDB row reset restores initial `.dat` value (100), not `.project` field default (77).
    world
        .execute_database_command(&raw_cmd(250, vec![0, 0, -2, 0x200, 0], vec![]), ctx)
        .unwrap();
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        100
    );

    // Palette fallback returns standard 10-entry WOLF table when SysDB type 12 is absent
    let pal = world.text_color_palette();
    assert_eq!(pal[0], [255, 255, 255]);
    assert!(pal.len() >= 10);

    verify_milestone3_indirect_db_and_spare_banks(&mut world, ctx);
}

fn verify_milestone3_indirect_db_and_spare_banks(world: &mut WorldState, ctx: VarContext) {
    // 250 direct write (source_mode=0) from common-event string var (`\cself[5]`) and
    // indirect write (source_mode=1) into a Mutable string field
    let ce_ctx = VarContext {
        map_id: None,
        event_id: None,
        common_event: Some(145),
    };
    world
        .write_string(
            StringVarAddress::Common {
                common_id: 145,
                slot: 5,
            },
            "CharaChip/HeroF.png".to_owned(),
        )
        .unwrap();
    world
        .execute_database_command(
            &raw_cmd(250, vec![0, 0, 1, 0x0000, 1_600_005], vec![]),
            ce_ctx,
        )
        .unwrap();
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        "CharaChip/HeroF.png"
    );
    world.globals.set_number(9, 3_000_007);
    world
        .globals
        .set_string(7, "CharaChip/Indirect.png".to_owned())
        .unwrap();
    world
        .execute_database_command(&raw_cmd(250, vec![0, 0, 1, 0x0001, 2_000_009], vec![]), ctx)
        .unwrap();
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        "CharaChip/Indirect.png"
    );

    // 122 indirect write (`flags = 0x11`) into a UserDB string cell (`1_000_000_001` = User(0, 0, 1)),
    // plus 122 append (`0x110`) and indirect source read (`source_mode = 2`) from that DB string cell
    let user_str_encoded = DatabaseAddress {
        kind: DatabaseKind::User,
        type_id: 0,
        row: 0,
        field: 1,
    }
    .encode()
    .unwrap();
    world
        .write_number(
            VarAddress::Common {
                common_id: 145,
                slot: 10,
            },
            user_str_encoded,
            ce_ctx,
        )
        .unwrap();
    world
        .write_string(
            StringVarAddress::Common {
                common_id: 145,
                slot: 5,
            },
            "Grass".to_owned(),
        )
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_600_010, 0x11, 1_600_005], vec![]),
            ce_ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_600_010, 0x110], vec!["+Seed"]),
            ce_ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        "Grass+Seed"
    );
    // Indirect source mode `2` reading from DB string address stored in `\cself[10]`
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_008, 0x002, 1_600_010], vec![]),
            ce_ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(8), "Grass+Seed");

    // Spare variable banks `\v1[20]` / `\s2[3]` expand cleanly to `bank * 100_000 + idx`
    world.globals.set_number(100_020, 42);
    world
        .globals
        .set_string(200_003, "Clear!".to_owned())
        .unwrap();
    assert_eq!(
        world.expand_text(r"\v1[20]/\s2[3]", ctx).unwrap(),
        "42/Clear!"
    );
}

#[test]
fn database_250_name_lookup_uses_first_match_for_duplicate_dividers_and_compat_fallback() {
    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    let db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000, 2000],
            rows: vec![
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![10],
                    strings: vec![ws("row0")],
                },
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![31],
                    strings: vec![ws("row1")],
                },
                DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![99],
                    strings: vec![ws("row2")],
                },
            ],
        }],
        terminator: 0xC4,
    };
    let proj = DatabaseProject {
        types: vec![DatabaseProjectType {
            span: Span::new(0, 0),
            name: ws("基本ｼｽﾃﾑ用変数"),
            description: ws(""),
            fields: vec![
                DatabaseProjectField {
                    name: ws("Value"),
                    field_type: 0,
                    memo: ws(""),
                    string_args: vec![],
                    int_args: vec![],
                    default_value: 0,
                },
                DatabaseProjectField {
                    name: ws("Label"),
                    field_type: 1,
                    memo: ws(""),
                    string_args: vec![],
                    int_args: vec![],
                    default_value: 0,
                },
            ],
            row_names: vec![
                ws("Header"),
                ws("---------------------------"),
                ws("---------------------------"),
            ],
            raw_field_type_list_size: 2,
        }],
    };
    world
        .databases
        .load(DatabaseKind::Mutable, &db, Some(&proj))
        .unwrap();

    let ctx = VarContext::default();
    // Duplicate divider row name `"---------------------------"` matches first occurrence (row 1 -> value 31)
    world
        .execute_database_command(
            &raw_cmd(
                250,
                vec![0, 1, 0, 0x31000, 2_000_001],
                vec!["", "基本ｼｽﾃﾑ用変数", "---------------------------", ""],
            ),
            ctx,
        )
        .unwrap();
    assert_eq!(world.globals.number(1), 31);

    // Missing `.project` row name falls back to numeric `cmd.args[1]` (`2` -> value 99) in Compat mode
    world
        .execute_database_command(
            &raw_cmd(
                250,
                vec![0, 2, 0, 0x31000, 2_000_002],
                vec!["", "基本ｼｽﾃﾑ用変数", "LocalizedMissingName", ""],
            ),
            ctx,
        )
        .unwrap();
    assert_eq!(world.globals.number(2), 99);

    // Out-of-bounds Mutable string cell read, row_name, and single-row reset degrade cleanly (Drago Noka CDB[6:1:0])
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 10,
                field: 1,
            })
            .unwrap(),
        DatabaseValue::Text(String::new())
    );
    assert_eq!(
        world
            .databases
            .row_name(DatabaseKind::Mutable, 0, 10)
            .unwrap(),
        ""
    );
    world
        .databases
        .reset_table(DatabaseKind::Mutable, 0, Some(10))
        .unwrap();
}

#[test]
fn expand_text_parses_leading_ascii_digits_like_native_atoi() {
    let mut world = WorldState::new();
    let ctx = VarContext {
        map_id: None,
        event_id: None,
        common_event: Some(146),
    };
    world
        .write_number(
            VarAddress::Common {
                common_id: 146,
                slot: 11,
            },
            19,
            ctx,
        )
        .unwrap();
    world
        .write_number(
            VarAddress::Common {
                common_id: 146,
                slot: 10,
            },
            45,
            ctx,
        )
        .unwrap();
    world.globals.set_number(3, 7);

    // Trailing punctuation typo (`\cself[10:]`, `\v[3:]`) parses leading digits like `atoi`
    assert_eq!(
        world
            .expand_text(r"\cself[11]:\cself[10:] (\v[3:])", ctx)
            .unwrap(),
        "19:45 (7)"
    );

    // Empty, negative, non-numeric, and out-of-range indices still fail cleanly
    assert!(world.expand_text(r"\cself[]", ctx).is_err());
    assert!(world.expand_text(r"\cself[-1]", ctx).is_err());
    assert!(world.expand_text(r"\cself[abc]", ctx).is_err());
    assert!(world.expand_text(r"\cself[100]", ctx).is_err());
}
