use super::*;

#[test]
fn wave13_op252_cdb_insert_delete_copy_and_sort_modes() {
    let mut world = sample_world_with_databases();
    // Seed row 1 ("Elixir", Price=250, Power=90) alongside initial row 0 ("Herb", Price=100, Power=10).
    world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 1,
                field: 0,
            },
            DatabaseValue::Number(250),
        )
        .unwrap();
    world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 1,
                field: 1,
            },
            DatabaseValue::Text("Elixir".into()),
        )
        .unwrap();
    world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 1,
                field: 2,
            },
            DatabaseValue::Number(90),
        )
        .unwrap();
    let ctx = VarContext::default();

    // Mode 0: Insert 2 default rows (Price=77, Label="", Power=0) at row 1.
    let ins = raw_cmd(252, vec![0, 1, 0, 0x0000, 2], vec![]);
    world.execute_database_row_op_252(&ins, ctx).unwrap();
    assert_eq!(
        world.databases.row_count(DatabaseKind::Mutable, 0).unwrap(),
        4
    );
    assert_eq!(
        world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 1,
                field: 0,
            })
            .unwrap(),
        77
    );
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 3,
                field: 1,
            })
            .unwrap(),
        "Elixir"
    );

    // Mode 2: Copy `src_row` (`args[4]` = 3 "Elixir") INTO `dst_row` (`args[1]` = 1).
    let copy = raw_cmd(252, vec![0, 1, 0, 0x2000, 3], vec![]);
    world.execute_database_row_op_252(&copy, ctx).unwrap();
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 1,
                field: 1,
            })
            .unwrap(),
        "Elixir"
    );

    // Mode 1: Delete 1 row at index 3 (duplicate Elixir).
    let del = raw_cmd(252, vec![0, 3, 0, 0x1000, 1], vec![]);
    world.execute_database_row_op_252(&del, ctx).unwrap();
    assert_eq!(
        world.databases.row_count(DatabaseKind::Mutable, 0).unwrap(),
        3
    );

    // Rows are now: [0: 10 "Start", 1: 250 "Elixir", 2: 77 ""]
    // Mode 3: Sort ascending by numeric field 0 ("Price") via name selectors `0x50000`!
    let sort_asc = raw_cmd(
        252,
        vec![0, 0, 0, 0x053000, 3],
        vec!["", "Items", "", "Price"],
    );
    world.execute_database_row_op_252(&sort_asc, ctx).unwrap();
    let prices_asc: Vec<i32> = (0..3)
        .map(|r| {
            world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: r,
                    field: 0,
                })
                .unwrap()
        })
        .collect();
    assert_eq!(prices_asc, vec![10, 77, 250]);

    // Mode 3: Sort descending (`0x100000`) by string field 1 ("Label").
    let sort_desc = raw_cmd(252, vec![0, 0, 1, 0x103000, 3], vec![]);
    world.execute_database_row_op_252(&sort_desc, ctx).unwrap();
    let labels_desc: Vec<String> = (0..3)
        .map(|r| {
            world
                .databases
                .read_text(DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: r,
                    field: 1,
                })
                .unwrap()
        })
        .collect();
    assert_eq!(labels_desc, vec!["Start", "Elixir", ""]);
}

#[test]
fn wave13_op255_xy_array_read_write_clear_size_and_serde() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();

    // Write numeric-keyed array `0` cells `(2, 1) = 40`, `(2, 1) += 2`, `(0, 4) = 99`.
    let w1 = raw_cmd(255, vec![0, 2, 1, 0x0000, 40], vec![]);
    let w2 = raw_cmd(255, vec![0, 2, 1, 0x0010, 2], vec![]);
    let w3 = raw_cmd(255, vec![0, 0, 4, 0x0000, 99], vec![]);
    world.execute_xy_array_255(&w1, ctx).unwrap();
    world.execute_xy_array_255(&w2, ctx).unwrap();
    world.execute_xy_array_255(&w3, ctx).unwrap();

    // Separate string-keyed namespace `"0"` does NOT collide with integer key `0`.
    let ws_write = raw_cmd(255, vec![0, 2, 1, 0x10000, 777], vec!["", "0"]);
    world.execute_xy_array_255(&ws_write, ctx).unwrap();

    // Read cell (2, 1) from integer array 0 -> V[0] == 42; string array "0" -> V[1] == 777.
    let r_num = raw_cmd(255, vec![0, 2, 1, 0x1000, 2_000_000], vec![]);
    let r_str = raw_cmd(255, vec![0, 2, 1, 0x11000, 2_000_001], vec!["", "0"]);
    world.execute_xy_array_255(&r_num, ctx).unwrap();
    world.execute_xy_array_255(&r_str, ctx).unwrap();
    assert_eq!(world.globals.number(0), 42);
    assert_eq!(world.globals.number(1), 777);

    // Size queries: `x == -1` -> X length (3), `y == -1` -> max Y length across rows (5).
    let r_xlen = raw_cmd(255, vec![0, -1, 0, 0x1000, 2_000_002], vec![]);
    let r_ylen = raw_cmd(255, vec![0, 0, -1, 0x1000, 2_000_003], vec![]);
    world.execute_xy_array_255(&r_xlen, ctx).unwrap();
    world.execute_xy_array_255(&r_ylen, ctx).unwrap();
    assert_eq!(world.globals.number(2), 3);
    assert_eq!(world.globals.number(3), 5);

    // #316 Serde round-trip preserves XY arrays AND legacy JSON missing them deserializes cleanly.
    let json = serde_json::to_string(&world).unwrap();
    let restored: WorldState = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.xy_arrays_num, world.xy_arrays_num);
    assert_eq!(restored.xy_arrays_str, world.xy_arrays_str);

    // Clear row `x = 0` (`y == -2`) -> max Y drops from 5 to 2; clear whole array (`x == -2`) -> 0.
    let clear_row = raw_cmd(255, vec![0, 0, -2, 0x0000, 0], vec![]);
    world.execute_xy_array_255(&clear_row, ctx).unwrap();
    world.execute_xy_array_255(&r_ylen, ctx).unwrap();
    assert_eq!(world.globals.number(3), 2);

    let clear_all = raw_cmd(255, vec![0, -2, 0, 0x0000, 0], vec![]);
    world.execute_xy_array_255(&clear_all, ctx).unwrap();
    world.execute_xy_array_255(&r_xlen, ctx).unwrap();
    assert_eq!(world.globals.number(2), 0);
}

#[test]
fn wave13_map_event_cself_write_compat_noop_vs_strict_error() {
    let map_ctx = VarContext {
        map_id: Some(1),
        event_id: Some(2),
        common_event: None,
    };
    let cmd_122_str = raw_cmd(122, vec![1_600_005, 0x000], vec!["hello"]);
    let cmd_122_num = raw_cmd(122, vec![1_600_000, 0x000], vec!["123"]);
    let cmd_255_read = raw_cmd(255, vec![0, 0, 0, 0x1000, 1_600_000], vec![]);

    let mut strict = WorldState::new();
    strict.execution_mode = ExecutionMode::Strict;
    assert!(
        strict
            .execute_string_command(&cmd_122_str, map_ctx, None)
            .is_err()
    );
    assert!(
        strict
            .execute_string_command(&cmd_122_num, map_ctx, None)
            .is_err()
    );
    assert!(strict.execute_xy_array_255(&cmd_255_read, map_ctx).is_err());

    let mut compat = WorldState::new();
    compat.execution_mode = ExecutionMode::Compat;
    compat
        .execute_string_command(&cmd_122_str, map_ctx, None)
        .unwrap();
    compat
        .execute_string_command(&cmd_122_num, map_ctx, None)
        .unwrap();
    compat.execute_xy_array_255(&cmd_255_read, map_ctx).unwrap();
}

#[test]
fn wave13b_122_get_mapevent_name_from_id_and_4arg_file_encoding() {
    let mut world = WorldState::new();
    world.actor_names.insert(5, "Door_A".into());
    world.actor_names.insert(12, "看板".into());
    let ctx = VarContext {
        map_id: Some(1),
        event_id: None,
        common_event: Some(22),
    };
    world
        .write_number(
            VarAddress::Common {
                common_id: 22,
                slot: 11,
            },
            12,
            ctx,
        )
        .unwrap();

    // `0x500` query with variable expansion (`<<GET_MAPEVENT_NAME_FROM_ID>>\cself[11]`).
    let q_500 = raw_cmd(
        122,
        vec![3_000_000, 0x500, 0, 1],
        vec![r"<<GET_MAPEVENT_NAME_FROM_ID>>\cself[11]"],
    );
    world.execute_string_command(&q_500, ctx, None).unwrap();
    assert_eq!(world.globals.string(0), "看板");

    // `0x40200` query for existing event ID 5.
    let q_ext = raw_cmd(
        122,
        vec![3_000_001, 0x40200],
        vec!["<<GET_MAPEVENT_NAME_FROM_ID>>5"],
    );
    world.execute_string_command(&q_ext, ctx, None).unwrap();
    assert_eq!(world.globals.string(1), "Door_A");

    // Missing or negative ID yields `<<NotFound>>`.
    let q_missing = raw_cmd(
        122,
        vec![3_000_002, 0x500],
        vec!["<<GET_MAPEVENT_NAME_FROM_ID>>999"],
    );
    world.execute_string_command(&q_missing, ctx, None).unwrap();
    assert_eq!(world.globals.string(2), "<<NotFound>>");

    let q_neg = raw_cmd(
        122,
        vec![3_000_003, 0x40200],
        vec!["<<GET_MAPEVENT_NAME_FROM_ID>>-2"],
    );
    world.execute_string_command(&q_neg, ctx, None).unwrap();
    assert_eq!(world.globals.string(3), "<<NotFound>>");

    // 4-arg `0x600` write with `args[3] == 1` writes UTF-8 with BOM; `args[3] == 0` writes no BOM.
    let mut store = InMemorySaveStore::new();
    world.globals.set_string(4, "テスト\nLine2".into()).unwrap();
    let w_bom = raw_cmd(122, vec![3_000_004, 0x600, 0, 1], vec!["Save/bom.txt"]);
    world
        .execute_string_command(&w_bom, ctx, Some(&mut store))
        .unwrap();
    let raw_bom = store.read_named("Save/bom.txt").unwrap().unwrap();
    assert!(raw_bom.starts_with(&[0xEF, 0xBB, 0xBF]));

    let w_plain = raw_cmd(122, vec![3_000_004, 0x600, 0, 0], vec!["Save/plain.txt"]);
    world
        .execute_string_command(&w_plain, ctx, Some(&mut store))
        .unwrap();
    let raw_plain = store.read_named("Save/plain.txt").unwrap().unwrap();
    assert!(!raw_plain.starts_with(&[0xEF, 0xBB, 0xBF]));

    // 4-arg `0x500` read with `args[3] == 1` (UTF-8) strips BOM cleanly.
    let r_utf8 = raw_cmd(122, vec![3_000_005, 0x500, 0, 1], vec!["Save/bom.txt"]);
    world
        .execute_string_command(&r_utf8, ctx, Some(&mut store))
        .unwrap();
    assert_eq!(world.globals.string(5), "テスト\nLine2");

    // 4-arg `0x500` read with `args[3] == 2` decodes explicit Shift-JIS (`テスト` = 83 65 83 58 83 67).
    store
        .write_named("Save/sjis.txt", &[0x83, 0x65, 0x83, 0x58, 0x83, 0x67])
        .unwrap();
    let r_sjis = raw_cmd(122, vec![3_000_006, 0x500, 0, 2], vec!["Save/sjis.txt"]);
    world
        .execute_string_command(&r_sjis, ctx, Some(&mut store))
        .unwrap();
    assert_eq!(world.globals.string(6), "テスト");
}

#[test]
fn wave13b_250_read_literal_dst_compat_noop_vs_strict_error() {
    let mut strict = sample_world_with_databases();
    strict.execution_mode = ExecutionMode::Strict;
    let ctx = VarContext::default();
    // Mutable DB (0x0100) Read (0x1000) into literal non-address `530` (matching Wonderland CE#72[23]).
    let bad_read = raw_cmd(250, vec![0, 0, 0, 0x1100, 530], vec![]);
    assert!(
        strict
            .execute_database_command_with_outcome(&bad_read, ctx)
            .is_err()
    );

    let mut compat = sample_world_with_databases();
    compat.execution_mode = ExecutionMode::Compat;
    let outcome = compat
        .execute_database_command_with_outcome(&bad_read, ctx)
        .unwrap();
    assert!(outcome.actor_write.is_none());
    let (code, msg) = outcome
        .warning
        .expect("expected DB_250_LITERAL_DST warning");
    assert_eq!(code, "DB_250_LITERAL_DST");
    assert!(msg.contains("530"), "msg={msg}");
}

#[test]
fn issue16_18_19_basicdata_custom_write_two_seg_db_expand_and_ext_40100() {
    let mut world = sample_world_with_databases();
    let ctx = VarContext::default();
    let mut store = InMemorySaveStore::new();

    // Issue #16: custom non-.dat/.project files under Data/BasicData/ virtualize in SaveStore
    // and round-trip via op=122 0x600 / 0x500, while BasicData/*.dat and *.project stay protected.
    world
        .globals
        .set_string(0, "drive=1\nmode=fast".into())
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_000, 0x600],
                vec!["Data/BasicData/DestinyDrive.program"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_001, 0x500],
                vec!["Data/BasicData/DestinyDrive.program"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "drive=1\nmode=fast");
    assert!(matches!(
        world.execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x600], vec!["Data/BasicData/Game.dat"],),
            ctx,
            Some(&mut store),
        ),
        Err(WorldError::ProtectedPath(_))
    ));
    assert!(matches!(
        world.execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x600], vec!["Save/DataBase.project"],),
            ctx,
            Some(&mut store),
        ),
        Err(WorldError::ProtectedPath(_))
    ));

    // Issue #18: two-segment `\udb[type:row]` resolves native row display name (`row_name`),
    // and OOB/malformed payloads degrade cleanly to "" in Compat mode.
    assert_eq!(world.expand_text(r"\udb[0:0]", ctx).unwrap(), "Potion");
    assert_eq!(world.expand_text(r"\udb[0:1]", ctx).unwrap(), "Ether");
    world.execution_mode = ExecutionMode::Strict;
    assert!(world.expand_text(r"\udb[18:0]", ctx).is_err());
    assert!(world.expand_text(r"\udb[18]", ctx).is_err());
    world.execution_mode = ExecutionMode::Compat;
    assert_eq!(world.expand_text(r"\udb[18:0]", ctx).unwrap(), "");
    assert_eq!(world.expand_text(r"\udb[18]", ctx).unwrap(), "");

    // Issue #19: op=122 extended 0x40100/0x40101 consumes trailing UTF-8 character from source.
    world.globals.set_string(2, "勇者ABCあ".into()).unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_003, 0x40101, 3_000_002], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(3), "あ");
    assert_eq!(world.globals.string(2), "勇者ABC");

    // Literal source (`0x40100`) extracts last char without mutating any variable.
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_004, 0x40100], vec!["hello!"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(4), "!");

    // Empty source yields empty string cleanly.
    world.globals.set_string(5, String::new()).unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_004, 0x40101, 3_000_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(4), "");
    assert_eq!(world.globals.string(5), "");
}

#[test]
fn sys75_and_sys83_clock_mode_and_offset_refresh_clock_vars_immediately() {
    let mut world = WorldState::new();
    world.sync_deterministic_clock(0);
    let base_hour = world.systems.number(80);
    let base_sec = world.systems.number(82);

    // Sys[83] shifts the active clock immediately (+3661s = +1h 1m 1s).
    world
        .write_number(VarAddress::System(83), 3661, VarContext::default())
        .unwrap();
    assert_eq!(world.systems.number(80), (base_hour + 1) % 24);
    assert_eq!(world.systems.number(82), (base_sec + 1) % 60);

    // Sys[75] = 1 switches to GMT mode cleanly without crashing or regressing date fields.
    world
        .write_number(VarAddress::System(75), 1, VarContext::default())
        .unwrap();
    assert!(world.systems.number(77) >= 2026);
    assert!((1..=12).contains(&world.systems.number(78)));
    assert!((1..=31).contains(&world.systems.number(79)));
}

#[test]
fn issue30_event_self_vars_preserve_origin_map_after_transfer() {
    let mut world = WorldState::new();
    world.set_active_map(2);
    let origin_ctx = VarContext {
        map_id: Some(2),
        event_id: Some(0),
        common_event: None,
    };
    world
        .write_number(VarAddress::Event(0), 1, origin_ctx)
        .unwrap();
    // Transfer to Map 3 while Map 2 Ev#0 continues running.
    world.set_active_map(3);
    world
        .write_number(VarAddress::Event(0), 10, origin_ctx)
        .unwrap();
    // Map 3's Ev#0 Self[0] MUST remain untouched (0), while Map 2's Ev#0 Self[0] updated to 10.
    assert_eq!(world.map_event_number(3, 0, 0), 0);
    assert_eq!(world.map_event_number(2, 0, 0), 10);
    assert_eq!(
        world.read_number(VarAddress::Event(0), origin_ctx).unwrap(),
        10
    );
}

#[test]
fn wolf35_op122_0x40000_strip_codes_op256_257_xy_array_and_compat_dst_zero() {
    let mut world = WorldState::new();
    world.behavior_version = Some(372);
    let ctx = VarContext::default();

    // #45: `op=122 flags=0x40001` strips WOLF control codes including 3.56+ `\m[]` & `\A+`
    world
        .globals
        .set_string(1, "\\f[20]\\c[3]Hello\\m[4]\\A+\\- World\\space[2]!".into())
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x40001, 3_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "Hello World!");

    // #42: `op=256` CSV import/export into XY array + `\xy[]` expansion + `op=257` X-row sort
    // Native `GamePro.exe` (`0xa9dbe0` / `0xaa66a0`): line 0 is header `"Array Data,\r\n"`,
    // export prefixes UTF-8 BOM and appends trailing `,` to every column cell.
    let mut store = InMemorySaveStore::default();
    store
        .write_named(
            "scores.csv",
            b"\xEF\xBB\xBFArray Data,\r\n30,3,\r\n10,1,\r\n20,2,\r\n",
        )
        .unwrap();
    // op=256: `[key=5, start_x=0, unused=0, flags=0x0000 (import), max_rows=3]`, path="scores.csv"
    world
        .execute_xy_array_csv_256(
            &raw_cmd(256, vec![5, 0, 0, 0x0000, 3], vec!["scores.csv"]),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        world.expand_text("\\xy[5:0:0],\\xy[5:2:1]", ctx).unwrap(),
        "30,2"
    );

    // op=257: sort X-rows `0..=2` ascending by column `Y=0` (`mode=3 -> flags=0x3000`)
    world
        .execute_xy_array_row_op_257(&raw_cmd(257, vec![5, 0, 0, 0x3000, 3], vec![]), ctx)
        .unwrap();
    assert_eq!(
        world
            .expand_text("\\xy[5:0:0],\\xy[5:1:0],\\xy[5:2:0]", ctx)
            .unwrap(),
        "10,20,30"
    );
    // Export sorted rows back via `op=256` (`flags=0x1000`)
    world
        .execute_xy_array_csv_256(
            &raw_cmd(256, vec![5, 0, 0, 0x1000, 3], vec!["sorted.csv"]),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        store.read_named("sorted.csv").unwrap().as_deref(),
        Some(b"\xEF\xBB\xBFArray Data,\r\n10,1,\r\n20,2,\r\n30,3,\r\n".as_slice())
    );

    // #32: Compat mode degrades `InvalidAddress(0)` cleanly in `op=122`
    world.execution_mode = ExecutionMode::Compat;
    world
        .execute_string_command(&raw_cmd(122, vec![0, 0x00], vec!["ignored"]), ctx, None)
        .unwrap();
}

struct MockMediaHost {
    files: BTreeMap<String, Vec<u8>>,
}

impl AssetHost for MockMediaHost {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }
    fn list_paths(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }
    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        let b = self.read_bytes(path)?;
        if b.len() >= 8 {
            let w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let h = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
            return Ok([w, h]);
        }
        Err(HostError::NotFound(path.to_owned()))
    }
    fn decode_image_rgba(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        if bytes.len() < 8 {
            return Ok(None);
        }
        let w = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let h = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        Ok(Some((w, h, bytes[8..].to_vec())))
    }
    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        let mut out = Vec::with_capacity(8 + rgba.len());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(rgba);
        Ok(Some(out))
    }
    fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
        Ok(self.files.contains_key(path).then_some(2345))
    }
}

fn run_wolf35_media_query(
    w: &mut WorldState,
    h: &mut MockMediaHost,
    st: &mut InMemorySaveStore,
    p: &crate::picture::PictureManager,
    q: &str,
) -> String {
    w.execute_string_command_with_context(
        &raw_cmd(122, vec![3_000_000, 0x40200], vec![q]),
        VarContext::default(),
        Some(st),
        Some(h),
        SpecialQueryContext {
            pictures: Some(p),
            ..Default::default()
        },
    )
    .unwrap();
    w.globals.string(0).to_owned()
}

fn verify_wolf35_string_and_path_queries(
    world: &mut WorldState,
    host: &mut MockMediaHost,
    store: &mut InMemorySaveStore,
    pics: &crate::picture::PictureManager,
) {
    // 3. String width, byte count, cut, line cut, auto-return
    assert_eq!(
        run_wolf35_media_query(
            world,
            host,
            store,
            pics,
            "<<GET_STRING_WIDTH_COUNT>>\\c[2]Aあｱ"
        ),
        "4"
    );
    assert_eq!(
        run_wolf35_media_query(world, host, store, pics, "<<CUT_STRING_WIDTH_COUNT=3>>AあB"),
        "Aあ"
    );
    assert_eq!(
        run_wolf35_media_query(
            world,
            host,
            store,
            pics,
            "<<CUT_LINE_STRING_1_2>>L0\nL1\nL2\nL3"
        ),
        "L1\nL2"
    );
    assert_eq!(
        run_wolf35_media_query(
            world,
            host,
            store,
            pics,
            "<<AUTO_RETURN_STRING_WIDTH_COUNT=4>>あああ"
        ),
        "ああ\nあ"
    );

    // 4. DATA_TO_XY & XY_FIND_PATH_DIR4
    assert_eq!(
        run_wolf35_media_query(world, host, store, pics, "<<GET_XY_LIST>>"),
        "10\n11\n12\n13"
    );
    world.xy_arrays_str.insert(
        "grid".into(),
        BTreeMap::from([
            (0, BTreeMap::from([(0, 0), (1, 0), (2, 0)])),
            (1, BTreeMap::from([(0, -1), (1, -1), (2, 0)])),
            (2, BTreeMap::from([(0, 0), (1, 0), (2, 0)])),
        ]),
    );
    assert_eq!(
        run_wolf35_media_query(
            world,
            host,
            store,
            pics,
            "<<XY_FIND_PATH_DIR4/XYN=grid/SX=0/SY=0/EX=2/EY=0>>"
        ),
        "226688"
    );
}

#[test]
fn wolf35_op122_0x40200_image_xy_string_db_and_path_queries() {
    // Build a synthetic 2x1 RGBA image: pixel(0,0)=(10,20,30,255), pixel(1,0)=(40,50,60,128).
    let mut raw_img = Vec::new();
    raw_img.extend_from_slice(&2u32.to_le_bytes());
    raw_img.extend_from_slice(&1u32.to_le_bytes());
    raw_img.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
    let mut host = MockMediaHost {
        files: BTreeMap::from([
            ("Picture/btn.png".to_owned(), raw_img),
            ("SE/click.ogg".to_owned(), vec![1, 2, 3]),
        ]),
    };
    let mut store = InMemorySaveStore::default();
    let mut pics = crate::picture::PictureManager::new(640, 480).unwrap();
    let show = [0x00, 7, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    pics.execute(150, &show, &show, "Picture/btn.png", |_| Ok([2, 1]))
        .unwrap();

    let mut world = WorldState::new();
    world.actor_names.insert(5, "ShopKeeper".into());
    let ctx = VarContext::default();

    // 1. GET_IMAGE_SIZE & GET_IMAGE_ARGB_X=.../Y=...
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<GET_IMAGE_SIZE>>Picture/btn.png"
        ),
        "2\n1"
    );
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<GET_IMAGE_ARGB_X=1/Y=0>>Picture/btn.png"
        ),
        "128\n40\n50\n60"
    );
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<GET_IMAGE_ARGB_X=5/Y=0>>Picture/btn.png"
        ),
        "<<X_Y_Over>> maxX=2/maxY=1"
    );
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<GET_FILENAME_FROM_PICTURE>>7"
        ),
        "Picture/btn.png"
    );
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<GET_MAPEVENT_ID_FROM_NAME>>ShopKeeper"
        ),
        "5"
    );
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<GET_SOUNDTIME>>SE/click.ogg"
        ),
        "2345"
    );

    // 2. LOAD_IMAGE_TO_XY & SAVE_PNG_FROM_XY roundtrip through SaveStore!
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<LOAD_IMAGE_TO_XY/A=10/R=11/G=12/B=13>>Picture/btn.png"
        ),
        "1"
    );
    assert_eq!(
        world
            .expand_text("\\xy[10:1:0],\\xy[11:0:0],\\xy[13:1:0]", ctx)
            .unwrap(),
        "128,10,60"
    );
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<SAVE_PNG_FROM_XY/A=10/R=11/G=12/B=13>>Save/copy.png"
        ),
        "1"
    );
    assert_eq!(
        run_wolf35_media_query(
            &mut world,
            &mut host,
            &mut store,
            &pics,
            "<<GET_IMAGE_ARGB_X=0/Y=0>>Save/copy.png"
        ),
        "255\n10\n20\n30"
    );

    verify_wolf35_string_and_path_queries(&mut world, &mut host, &mut store, &pics);
}

#[test]
fn owh_op122_empty_file_read_returns_no_file_and_write_is_noop() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();

    // Empty literal read (`op=0x500`, e.g. OneWayHeroics CE#312 [0282]) yields `"<NoFile>"` cleanly.
    world
        .execute_string_command(&raw_cmd(122, vec![3_000_000, 0x500], vec![""]), ctx, None)
        .unwrap();
    assert_eq!(world.globals.string(0), "<NoFile>");

    // Empty variable-sourced read (`op=0x501`) also yields `"<NoFile>"`.
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_001, 0x501, 3_000_002], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "<NoFile>");

    // Empty write (`op=0x600`) is a clean no-op without throwing `ProtectedPath`.
    let mut store = InMemorySaveStore::default();
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x600], vec!["   "]),
            ctx,
            Some(&mut store),
        )
        .unwrap();

    // Traversal and protected BasicData writes remain strictly rejected!
    assert!(matches!(
        world.execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x500], vec!["../secret.txt"]),
            ctx,
            Some(&mut store),
        ),
        Err(WorldError::ProtectedPath(_))
    ));
    assert!(matches!(
        world.execute_string_command(
            &raw_cmd(122, vec![3_000_000, 0x600], vec!["BasicData/Game.dat"]),
            ctx,
            Some(&mut store),
        ),
        Err(WorldError::ProtectedPath(_))
    ));

    // Issue #83: SysS[52] defaults to `"Data/"` in native boot defaults so `\sysS[52]/3DObj/...`
    // expands to `"Data//3DObj/..."` -> normalized `"Data/3DObj/..."` instead of `"/3DObj/..."`.
    // Read-only `<<FILE_EXISTS>>` / `<<DIR_EXISTS>>` also degrade invalid/leading-slash paths
    // cleanly to `"0"` instead of fatally throwing `ProtectedPath`.
    world.apply_native_boot_sys_defaults([320, 240], 16);
    assert_eq!(world.systems.string(52), "Data/");
    store
        .write_named("Data/3DObj/M_MAP_KPR3.png", b"png-bytes")
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_001, 0x500],
                vec![r"\sysS[52]/3DObj/M_MAP_KPR3.png"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "png-bytes");
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_001, 0x500],
                vec!["<<GET_FILE_EXIST>>/3DObj/M_MAP_KPR3.png"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "0");
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_001, 0x500],
                vec!["<<GET_DIRECTORY_EXIST>>/3DObj"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "0");
}

#[test]
fn op256_native_csv_quoting_vfs_fallback_and_in_place_merge() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();
    let mut store = InMemorySaveStore::default();
    let mut host = MockMediaHost {
        files: BTreeMap::new(),
    };

    // 1. Pre-populate string-keyed XY array `"grid"` cell (0, 5) = 999 to verify in-place merge
    world
        .execute_xy_array_255(
            &raw_cmd(255, vec![0, 0, 5, 0x10000, 999], vec!["", "grid"]),
            ctx,
        )
        .unwrap();

    // 2. VFS fallback (strips `Data/` prefix) with RFC4180 quotes, tab delimiter, trailing comma,
    //    escaped `""`, negative int, and no trailing newline on final row.
    host.files.insert(
        "csv/stage.csv".to_owned(),
        b"HeaderIgnored,ColB\r\n\"42\"\t-7,\r\n\"100\",,\"25\"".to_vec(),
    );
    world
        .execute_xy_array_csv_256(
            &raw_cmd(
                256,
                vec![0, 0, 0, 0x10000, 5],
                vec!["Data/csv/stage.csv", "grid"],
            ),
            ctx,
            Some(&mut store),
            Some(&mut host),
        )
        .unwrap();
    assert_eq!(
        world
            .expand_text(
                "\\xyN[grid:0:0],\\xyN[grid:0:1],\\xyN[grid:0:2],\\xyN[grid:0:5],\\xyN[grid:1:0],\\xyN[grid:1:1],\\xyN[grid:1:2]",
                ctx,
            )
            .unwrap(),
        "42,-7,0,999,100,0,25",
        "in-place CSV import must preserve untouched cell (0,5) and avoid phantom trailing columns"
    );

    // 3. Export rectangular grid starting at x=0 with max_rows=10 (clamped to x_len=2, global max_y=6)
    world
        .execute_xy_array_csv_256(
            &raw_cmd(
                256,
                vec![0, 0, 0, 0x11000, 10],
                vec!["Save/grid_out.csv", "grid"],
            ),
            ctx,
            Some(&mut store),
            Some(&mut host),
        )
        .unwrap();
    assert_eq!(
        store.read_named("Save/grid_out.csv").unwrap().as_deref(),
        Some(b"\xEF\xBB\xBFArray Data,\r\n42,-7,0,0,0,999,\r\n100,0,25,0,0,0,\r\n".as_slice())
    );

    // 4. SaveStore takes precedence over VFS when the same path exists in both
    store
        .write_named("Data/csv/stage.csv", b"OverrideHeader,\r\n777,888,\r\n")
        .unwrap();
    world
        .execute_xy_array_csv_256(
            &raw_cmd(
                256,
                vec![0, 0, 0, 0x10000, 1],
                vec!["Data/csv/stage.csv", "grid"],
            ),
            ctx,
            Some(&mut store),
            Some(&mut host),
        )
        .unwrap();
    assert_eq!(
        world
            .expand_text("\\xyN[grid:0:0],\\xyN[grid:0:1]", ctx)
            .unwrap(),
        "777,888"
    );
}

#[test]
fn op256_legacy_encodings_reserved_s_suffix_and_bounds() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();
    let mut store = InMemorySaveStore::default();

    // 1. Legacy CP932, GBK, Big5, and UTF-16LE BOM CSV headers decode cleanly without corruption
    let mut cp932_csv = wolf_data::encode_cp932("配列データ,\r\n");
    cp932_csv.extend_from_slice(b"11,22,\r\n");
    store.write_named("Save/cp932.csv", &cp932_csv).unwrap();
    world
        .execute_xy_array_csv_256(
            &raw_cmd(256, vec![10, 0, 0, 0, 2], vec!["Save/cp932.csv"]),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        world.expand_text("\\xy[10:0:0],\\xy[10:0:1]", ctx).unwrap(),
        "11,22"
    );

    // GBK header bytes (`数组数据` in GBK: CA FD D7 E9 CA FD BE DD) + data row
    let mut gbk_csv = vec![0xCA, 0xFD, 0xD7, 0xE9, 0xCA, 0xFD, 0xBE, 0xDD];
    gbk_csv.extend_from_slice(b",\r\n33,44,\r\n");
    store.write_named("Save/gbk.csv", &gbk_csv).unwrap();
    world.text_encoding = TextEncoding::Gbk;
    world
        .execute_xy_array_csv_256(
            &raw_cmd(256, vec![11, 0, 0, 0, 2], vec!["Save/gbk.csv"]),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        world.expand_text("\\xy[11:0:0],\\xy[11:0:1]", ctx).unwrap(),
        "33,44"
    );

    // Big5 header bytes (`資料` in Big5: B8 EA AE C6) + data row
    let mut big5_csv = vec![0xB8, 0xEA, 0xAE, 0xC6];
    big5_csv.extend_from_slice(b",\r\n55,66,\r\n");
    store.write_named("Save/big5.csv", &big5_csv).unwrap();
    world.text_encoding = TextEncoding::Big5;
    world
        .execute_xy_array_csv_256(
            &raw_cmd(256, vec![12, 0, 0, 0, 2], vec!["Save/big5.csv"]),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        world.expand_text("\\xy[12:0:0],\\xy[12:0:1]", ctx).unwrap(),
        "55,66"
    );

    // UTF-16LE BOM CSV overrides explicit legacy encoding cleanly
    let mut utf16_csv = vec![0xFF, 0xFE];
    for cu in "Array Data,\r\n77,88,\r\n".encode_utf16() {
        utf16_csv.extend_from_slice(&cu.to_le_bytes());
    }
    store.write_named("Save/utf16.csv", &utf16_csv).unwrap();
    world
        .execute_xy_array_csv_256(
            &raw_cmd(256, vec![13, 0, 0, 0, 2], vec!["Save/utf16.csv"]),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        world.expand_text("\\xy[13:0:0],\\xy[13:0:1]", ctx).unwrap(),
        "77,88"
    );
    world.text_encoding = TextEncoding::Auto;

    // 2. Native WOLF rejects reserved `"<S>"` suffix uniformly across op=255, op=256, op=257
    let w255 = world
        .execute_xy_array_255(
            &raw_cmd(255, vec![0, 0, 0, 0x10000, 9], vec!["", "names<S>"]),
            ctx,
        )
        .unwrap();
    assert_eq!(
        w255.warning.as_ref().map(|(c, _)| *c),
        Some("XY_RESERVED_SUFFIX_S")
    );
    let w256 = world
        .execute_xy_array_csv_256(
            &raw_cmd(
                256,
                vec![0, 0, 0, 0x10000, 2],
                vec!["Save/cp932.csv", "names<S>"],
            ),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        w256.warning.as_ref().map(|(c, _)| *c),
        Some("XY_RESERVED_SUFFIX_S")
    );
    let w257 = world
        .execute_xy_array_row_op_257(
            &raw_cmd(257, vec![0, 0, 0, 0x10000, 1], vec!["", "names<S>"]),
            ctx,
        )
        .unwrap();
    assert_eq!(
        w257.warning.as_ref().map(|(c, _)| *c),
        Some("XY_RESERVED_SUFFIX_S")
    );
    assert!(!world.xy_arrays_str.contains_key("names<S>"));

    // 3. Unsupported `op=256` mode > 1 and protected write paths return errors
    let bad_mode = world.execute_xy_array_csv_256(
        &raw_cmd(256, vec![10, 0, 0, 0x2000, 2], vec!["Save/x.csv"]),
        ctx,
        Some(&mut store),
        None,
    );
    assert!(matches!(
        bad_mode,
        Err(WorldError::InvalidCommand { opcode: 256, .. })
    ));

    let protected = world.execute_xy_array_csv_256(
        &raw_cmd(
            256,
            vec![10, 0, 0, 0x1000, 2],
            vec!["Data/BasicData/Game.dat"],
        ),
        ctx,
        Some(&mut store),
        None,
    );
    assert!(matches!(protected, Err(WorldError::ProtectedPath(_))));

    // 4. Export starting past x_len writes only BOM + header line
    world
        .execute_xy_array_csv_256(
            &raw_cmd(
                256,
                vec![10, 50, 0, 0x1000, 5],
                vec!["Save/empty_range.csv"],
            ),
            ctx,
            Some(&mut store),
            None,
        )
        .unwrap();
    assert_eq!(
        store.read_named("Save/empty_range.csv").unwrap().as_deref(),
        Some(b"\xEF\xBB\xBFArray Data,\r\n".as_slice())
    );
}

#[test]
fn op122_trailing_slash_file_read_returns_no_file_and_dir_exist_accepts_trailing_slash() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();
    let mut store = InMemorySaveStore::default();
    let mut host = MockMediaHost {
        files: BTreeMap::from([("Picture/Faces/hero.png".to_owned(), vec![1, 2, 3])]),
    };

    // Safe relative directory path with trailing slash in `op=122 0x500` (e.g. `"\sysS[52]\cself[8]"`
    // expanding to `"Data/"` when `\cself[8]` is empty) returns `"<NoFile>"` cleanly without ProtectedPath.
    world
        .execute_string_command_with_context(
            &raw_cmd(122, vec![3_000_000, 0x500], vec!["Data/"]),
            ctx,
            Some(&mut store),
            Some(&mut host),
            SpecialQueryContext::default(),
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "<NoFile>");

    world
        .execute_string_command_with_context(
            &raw_cmd(122, vec![3_000_000, 0x500], vec!["Data\\"]),
            ctx,
            Some(&mut store),
            Some(&mut host),
            SpecialQueryContext::default(),
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "<NoFile>");

    // Traversal / absolute trailing-slash paths MUST still be rejected with ProtectedPath!
    assert!(matches!(
        world.execute_string_command_with_context(
            &raw_cmd(122, vec![3_000_000, 0x500], vec!["../escape/"]),
            ctx,
            Some(&mut store),
            Some(&mut host),
            SpecialQueryContext::default(),
        ),
        Err(WorldError::ProtectedPath(_))
    ));
    assert!(matches!(
        world.execute_string_command_with_context(
            &raw_cmd(122, vec![3_000_000, 0x500], vec!["/abs/"]),
            ctx,
            Some(&mut store),
            Some(&mut host),
            SpecialQueryContext::default(),
        ),
        Err(WorldError::ProtectedPath(_))
    ));

    // `<<GET_DIRECTORY_EXIST>>` accepts trailing slashes (`Data/`, `Data/Picture/Faces/`, `Save/`)
    // while continuing to reject leading slash / traversal.
    for (query, expected) in [
        ("<<GET_DIRECTORY_EXIST>>Data/", "1"),
        ("<<GET_DIRECTORY_EXIST>>Data/Picture/Faces/", "1"),
        ("<<GET_DIRECTORY_EXIST>>Save/", "1"),
        ("<<GET_DIRECTORY_EXIST>>NoSuchDir/", "0"),
        ("<<GET_DIRECTORY_EXIST>>../Data/", "0"),
        ("<<GET_DIRECTORY_EXIST>>/Picture/", "0"),
    ] {
        world
            .execute_string_command_with_context(
                &raw_cmd(122, vec![3_000_001, 0x500], vec![query]),
                ctx,
                Some(&mut store),
                Some(&mut host),
                SpecialQueryContext::default(),
            )
            .unwrap();
        assert_eq!(
            world.globals.string(1),
            expected,
            "unexpected <<GET_DIRECTORY_EXIST>> result for {query:?}"
        );
    }
}

#[test]
fn transient_sysdb_runtime_writes_op122_op250_op251_succeed_while_op252_stays_cdb_only() {
    let mut world = WorldState::new();
    let ctx = VarContext::default();
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![1000, 2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![10],
                strings: vec![ws("CharaChip/orig.png")],
            }],
        }],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    world.databases.freeze_boot_static_baseline();

    // 1. `Drago Noka`-style `op=122` string write to SysDB[0][0][1] (`1_300_000_001`) succeeds in memory
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_300_000_001, 0x000], vec!["CharaChip/dyn.png"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        "CharaChip/dyn.png"
    );

    // 2. `PEDESTAL Remake`-style `op=251` CSV import into SysDB (`flags = 0x0100`) succeeds in memory
    let mut store = InMemorySaveStore::default();
    store
        .write_named(
            "Save/sys_override.csv",
            b"Id,Path\r\n42,CharaChip/csv.png\r\n",
        )
        .unwrap();
    assert!(
        world
            .execute_database_csv_251(
                &raw_cmd(251, vec![0, 0, 0, 0x0100], vec!["Save/sys_override.csv"]),
                ctx,
                None,
                Some(&mut store),
            )
            .unwrap()
    );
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
        42
    );
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        "CharaChip/csv.png"
    );

    // 3. `op=250` reset (`row = -2`) restores SysDB back to clean initial `.dat` values
    world
        .execute_database_command(&raw_cmd(250, vec![0, -2, 0, 0x0100, 0], vec![]), ctx)
        .unwrap();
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
        10
    );
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row: 0,
                field: 1,
            })
            .unwrap(),
        "CharaChip/orig.png"
    );

    // 4. `op=252` row ops remain strictly Mutable/CDB-only (`GamePro.exe` `0xa38644`)
    assert!(matches!(
        world.execute_database_row_op_252(&raw_cmd(252, vec![0, 0, 0, 0x0100, 1], vec![]), ctx),
        Err(WorldError::ReadOnlyBank(DatabaseKind::System))
    ));
}

#[test]
fn get_directory_exist_recognizes_virtual_dirs_and_save_store_named_prefixes() {
    use crate::host::{InMemorySaveStore, SaveStore};

    let mut world = WorldState::new();
    let mut store = InMemorySaveStore::new();
    let ctx = VarContext::default();

    // Absent directory returns "0".
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_000, 0x500],
                vec!["<<GET_DIRECTORY_EXIST>>Save/shots"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "0");

    // Writing a file into `SaveStore` directly makes its parent directory exist even without mkdir.
    store
        .write_named("Save/photos/album/cap.png", b"png")
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_001, 0x500],
                vec!["<<GET_DIRECTORY_EXIST>>Save/photos"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_002, 0x500],
                vec!["<<GET_DIRECTORY_EXIST>>Save/photos/album/"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "1");
    assert_eq!(world.globals.string(2), "1");

    // Recording a virtual dir (e.g. `op=1000 sub=1`) makes it and its ancestors exist immediately.
    world.record_virtual_dir("Save/shots/run1");
    world
        .execute_string_command(
            &raw_cmd(
                122,
                vec![3_000_003, 0x500],
                vec!["<<GET_DIRECTORY_EXIST>>Save/shots"],
            ),
            ctx,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(world.globals.string(3), "1");
}
