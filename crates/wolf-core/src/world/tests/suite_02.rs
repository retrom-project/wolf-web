use super::*;

struct Wave8VfsMock {
    files: BTreeMap<String, Vec<u8>>,
}

impl AssetHost for Wave8VfsMock {
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::NotFound(path.into()))
    }
    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        Err(HostError::NotFound(path.into()))
    }
    fn list_paths(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }
}

#[test]
fn wave8_csv_trailing_dataname_and_122_vfs_gbk_read_and_get_file_exist() {
    // 1. 251 CSV import with trailing `<<!--DATANAME--!>>` sentinel (`cols.len() == field_count + 1`)
    //    must NEVER shift columns left (PEDESTAL Remake Language Setting_CHS.csv bug).
    let mut world = sample_world_with_databases();
    let ctx = VarContext::default();
    // `sample_world_with_databases` User[0] has 3 fields: [Integer(0), String(0), Integer(1)]
    // and row_names: ["Potion", "Ether"].
    let mut assets = Wave8VfsMock {
        files: BTreeMap::from([
            (
                "Lang_CHS.csv".into(),
                b"Price,Label,Power,RowName\r\n55,\\udb[0:1:1],99,<<!--DATANAME--!>>\r\n88,Elixir,77,RenamedRow\r\n"
                    .to_vec(),
            ),
            // GBK bytes for "开始\r\n龙歼灭" = BFEAAECA + 0D 0A + C1FABCEFC3F0
            (
                "txt/0001.txt".into(),
                vec![
                    0xBF, 0xAA, 0xCA, 0xBC, b'\r', b'\n', 0xC1, 0xFA, 0xBC, 0xDF, 0xC3, 0xF0,
                ],
            ),
        ]),
    };
    assert!(
        world
            .execute_import_database_251(
                &raw_cmd(251, vec![0, 0, 0, 0x200, 2], vec!["Data/Lang_CHS.csv"]),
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
        DatabaseValue::Number(55)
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
        DatabaseValue::Text(r"\udb[0:1:1]".into())
    );
    assert_eq!(
        world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 2,
            })
            .unwrap(),
        DatabaseValue::Number(99)
    );
    // Sentinel `<<!--DATANAME--!>>` keeps existing row name, while real trailing name updates row_names[1]
    assert_eq!(
        world.databases.row_name(DatabaseKind::User, 0, 0).unwrap(),
        "Potion"
    );
    assert_eq!(
        world.databases.row_name(DatabaseKind::User, 0, 1).unwrap(),
        "RenamedRow"
    );

    // 2. 122 op=0x500 reads VFS GBK `.txt` via `Data/txt/0001.txt`, strips CR, decodes GBK cleanly!
    let mut store = InMemorySaveStore::new();
    world
        .execute_string_command_with_assets(
            &raw_cmd(122, vec![3_000_000, 0x500], vec!["Data/txt/0001.txt"]),
            ctx,
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "开始\n龙歼灭");

    // Missing file in both SaveStore and AssetHost returns "<NoFile>"
    world
        .execute_string_command_with_assets(
            &raw_cmd(122, vec![3_000_001, 0x500], vec!["Data/txt/9999.txt"]),
            ctx,
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "<NoFile>");

    // Missing both SaveStore and AssetHost still returns MissingSaveStore
    assert!(matches!(
        world.execute_string_command_with_assets(
            &raw_cmd(122, vec![3_000_001, 0x500], vec!["Data/txt/0001.txt"]),
            ctx,
            None,
            None,
        ),
        Err(WorldError::MissingSaveStore(_))
    ));

    // 3. `<<GET_FILE_EXIST>>` works on BOTH `0x500` (Drago Noka) and `0x40200` against VFS & SaveStore!
    world
        .execute_string_command_with_assets(
            &raw_cmd(
                122,
                vec![3_000_002, 0x500],
                vec!["<<GET_FILE_EXIST>>Data/txt/0001.txt"],
            ),
            ctx,
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(2), "1");
    world
        .execute_string_command_with_assets(
            &raw_cmd(
                122,
                vec![3_000_003, 0x500],
                vec!["<<GET_FILE_EXIST>>Data/txt/absent.txt"],
            ),
            ctx,
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(3), "0");
    world
        .execute_string_command_with_assets(
            &raw_cmd(
                122,
                vec![2_000_004, 0x40200],
                vec!["<<GET_FILE_EXIST>>Data/txt/0001.txt"],
            ),
            ctx,
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.number(4), 1);
}

#[test]
fn wave9_opcode_250_oob_read_compat_vs_strict_across_all_banks() {
    let mut world = sample_world_with_databases();
    world.execution_mode = ExecutionMode::Compat;
    let ctx = VarContext::default();

    // Across Mutable (0x000), System (0x100), and User (0x200), OOB field/row/type/negative
    // reads in Compat degrade to `0` (numeric dst) or `""` (string dst) with a warning!
    for bank_bits in [0x000_i32, 0x100, 0x200] {
        world.globals.set_number(20, 777);
        world.globals.set_string(20, "stale".into()).unwrap();

        // OOB field (e.g. field 73 on a 2-field table) into numeric V[20]
        let oob_num = raw_cmd(250, vec![0, 0, 73, 0x1000 | bank_bits, 2_000_020], vec![]);
        let out_num = world
            .execute_database_command_with_outcome(&oob_num, ctx)
            .unwrap();
        assert!(out_num.warning.is_some());
        assert_eq!(world.globals.number(20), 0);

        // OOB field into string S[20] -> "" (NOT "0"!)
        let oob_str = raw_cmd(250, vec![0, 0, 73, 0x1000 | bank_bits, 3_000_020], vec![]);
        let out_str = world
            .execute_database_command_with_outcome(&oob_str, ctx)
            .unwrap();
        assert!(out_str.warning.is_some());
        assert_eq!(world.globals.string(20), "");

        // OOB type & negative type in Compat -> 0 + warning
        world.globals.set_number(21, 555);
        let oob_type = raw_cmd(250, vec![99, 0, 0, 0x1000 | bank_bits, 2_000_021], vec![]);
        let out_type = world
            .execute_database_command_with_outcome(&oob_type, ctx)
            .unwrap();
        assert!(out_type.warning.is_some());
        assert_eq!(world.globals.number(21), 0);

        world.globals.set_number(22, 444);
        let neg_type = raw_cmd(250, vec![-1, 0, 0, 0x1000 | bank_bits, 2_000_022], vec![]);
        let out_neg = world
            .execute_database_command_with_outcome(&neg_type, ctx)
            .unwrap();
        assert!(out_neg.warning.is_some());
        assert_eq!(world.globals.number(22), 0);
    }

    // Strict mode must fail fast on OOB field, OOB type, and negative type!
    world.execution_mode = ExecutionMode::Strict;
    for bank_bits in [0x000_i32, 0x100, 0x200] {
        let oob_field = raw_cmd(250, vec![0, 0, 73, 0x1000 | bank_bits, 2_000_020], vec![]);
        assert!(matches!(
            world.execute_database_command_with_outcome(&oob_field, ctx),
            Err(WorldError::InvalidField { .. })
        ));
        let oob_type = raw_cmd(250, vec![99, 0, 0, 0x1000 | bank_bits, 2_000_020], vec![]);
        assert!(matches!(
            world.execute_database_command_with_outcome(&oob_type, ctx),
            Err(WorldError::MissingType { .. })
        ));
    }

    // Write mode (`0x0000`) OOB: Strict fails fast, Compat degrades Mutable/User/System OOB write
    // to no-op + DB_250_OOB_WRITE warning; `op=252` row-op on System fails with ReadOnlyBank.
    world.execution_mode = ExecutionMode::Strict;
    let oob_write_mut = raw_cmd(250, vec![0, 0, 73, 0x0000, 1], vec![]);
    assert!(matches!(
        world.execute_database_command_with_outcome(&oob_write_mut, ctx),
        Err(WorldError::InvalidField { .. })
    ));
    world.execution_mode = ExecutionMode::Compat;
    let out_write = world
        .execute_database_command_with_outcome(&oob_write_mut, ctx)
        .unwrap();
    assert_eq!(
        out_write.warning.as_ref().map(|(c, _)| *c),
        Some("DB_250_OOB_WRITE")
    );
    let sys_oob_write = raw_cmd(250, vec![0, 0, 73, 0x0100, 1], vec![]);
    let out_sys = world
        .execute_database_command_with_outcome(&sys_oob_write, ctx)
        .unwrap();
    assert_eq!(
        out_sys.warning.as_ref().map(|(c, _)| *c),
        Some("DB_250_OOB_WRITE")
    );
    world.execution_mode = ExecutionMode::Strict;
    assert!(matches!(
        world.execute_database_command_with_outcome(&sys_oob_write, ctx),
        Err(WorldError::InvalidField { .. })
    ));
    assert!(matches!(
        world.execute_database_row_op_252(&raw_cmd(252, vec![0, 0, 0, 0x0100, 1], vec![]), ctx),
        Err(WorldError::ReadOnlyBank(DatabaseKind::System))
    ));
    world.execution_mode = ExecutionMode::Compat;

    // `\udb`/`\cdb`/`\sdb` string expansion OOB: Compat yields "", Strict fails!
    assert_eq!(world.expand_text(r"\udb[0:85:0]", ctx).unwrap(), "");
    assert_eq!(world.expand_text(r"\cdb[0:0:73]", ctx).unwrap(), "");
    world.execution_mode = ExecutionMode::Strict;
    assert!(matches!(
        world.expand_text(r"\udb[0:85:0]", ctx),
        Err(WorldError::MissingCell(_))
    ));
}

fn build_wave10_cross_bank_world() -> WorldState {
    let mk_type =
        |tag: u32, extra: Option<&str>, fields: Vec<u32>, rows: Vec<(Vec<i32>, Vec<&str>)>| {
            DatabaseType {
                span: Span::new(0, 0),
                tag,
                extra: extra.map(ws),
                fields,
                rows: rows
                    .into_iter()
                    .map(|(integers, strs)| DatabaseRow {
                        span: Span::new(0, 0),
                        integers,
                        strings: strs.into_iter().map(ws).collect(),
                    })
                    .collect(),
            }
        };
    let mk_proj = |name: &str, row_names: Vec<&str>| DatabaseProjectType {
        span: Span::new(0, 0),
        name: ws(name),
        description: ws(""),
        fields: vec![],
        row_names: row_names.into_iter().map(ws).collect(),
        raw_field_type_list_size: 0,
    };
    let mk_db = |types: Vec<DatabaseType>| Database {
        version: 0xC4,
        is_utf8: true,
        compressed: true,
        had_guidelines_notice: false,
        types,
        terminator: 0xC4,
    };

    // System DB: Type 0 (tag=0 manual project row names)
    let sys_db = mk_db(vec![mk_type(
        0,
        None,
        vec![1000],
        vec![(vec![1], vec![]), (vec![2], vec![])],
    )]);
    let sys_proj = DatabaseProject {
        types: vec![mk_proj("MapList", vec!["Title", "Forest"])],
    };

    // User DB:
    // - Type 0 ("Keys", tag=1 first-string field, with `\v[5]` var expansion in row 1)
    // - Type 1 ("Skills", tag=1 first-string field)
    // - Type 2 ("MapEn", tag=10000 -> System[0])
    // - Type 3 ("CopyOfMapEn", tag=2 -> prev non-2 type = User[2] -> System[0])
    let user_db = mk_db(vec![
        mk_type(
            1,
            None,
            vec![2000, 1000],
            vec![(vec![144], vec!["決定"]), (vec![145], vec!["Key\\v[5]"])],
        ),
        mk_type(
            1,
            None,
            vec![2000],
            vec![(vec![], vec!["Shrink"]), (vec![], vec!["Grow"])],
        ),
        mk_type(
            10_000,
            None,
            vec![2000],
            vec![(vec![], vec!["en0"]), (vec![], vec!["en1"])],
        ),
        mk_type(
            2,
            None,
            vec![1000],
            vec![(vec![10], vec![]), (vec![20], vec![])],
        ),
    ]);
    let user_proj = DatabaseProject {
        types: vec![
            mk_proj("Keys", vec!["", ""]),
            mk_proj("Skills", vec!["", ""]),
            mk_proj("MapEn", vec!["", ""]),
            mk_proj("CopyOfMapEn", vec!["", ""]),
        ],
    };

    // Mutable DB:
    // - Type 0 ("KeyCfg", tag=20000 -> User[0] "Keys"; 3 rows > User[0]'s 2 rows -> row 2 degrades cleanly to "")
    // - Type 1 ("KeyCfgBackup", tag=2 -> prev non-2 = Mutable[0] -> User[0])
    // - Type 2 ("SkillProg", tag=120000 extra="Skills" -> User by-name "Skills")
    // - Type 3 ("SelfLoop", tag=30003 -> self-reference must error cleanly)
    let cdb = mk_db(vec![
        mk_type(
            20_000,
            None,
            vec![1000],
            vec![
                (vec![144], vec![]),
                (vec![145], vec![]),
                (vec![146], vec![]),
            ],
        ),
        mk_type(
            2,
            None,
            vec![1000],
            vec![(vec![144], vec![]), (vec![145], vec![])],
        ),
        mk_type(
            120_000,
            Some("Skills"),
            vec![1000],
            vec![(vec![1], vec![]), (vec![0], vec![])],
        ),
        mk_type(30_003, None, vec![1000], vec![(vec![0], vec![])]),
    ]);
    let cdb_proj = DatabaseProject {
        types: vec![
            mk_proj("KeyCfg", vec!["", "", ""]),
            mk_proj("KeyCfgBackup", vec!["", ""]),
            mk_proj("SkillProg", vec!["", ""]),
            mk_proj("SelfLoop", vec![""]),
        ],
    };

    let mut world = WorldState::new();
    world
        .databases
        .load(DatabaseKind::System, &sys_db, Some(&sys_proj))
        .unwrap();
    world
        .databases
        .load(DatabaseKind::User, &user_db, Some(&user_proj))
        .unwrap();
    world
        .databases
        .load(DatabaseKind::Mutable, &cdb, Some(&cdb_proj))
        .unwrap();
    world.globals.set_number(5, 99);
    world
}

#[test]
fn wave10_db_row_name_947c80_cross_bank_tags_and_250_expand() {
    let mut world = build_wave10_cross_bank_world();
    let ctx = VarContext::default();

    // 1. Cross-bank numeric ref (`tag=20000`: CDB[0] -> UDB[0] `tag=1`) + OOB row 2 -> ""
    assert_eq!(
        world
            .databases
            .row_name(DatabaseKind::Mutable, 0, 0)
            .unwrap(),
        "決定"
    );
    assert_eq!(
        world
            .databases
            .row_name(DatabaseKind::Mutable, 0, 2)
            .unwrap(),
        ""
    );
    // 2. Chained `tag=2` -> `tag=20000` -> `tag=1`
    assert_eq!(
        world
            .databases
            .row_name(DatabaseKind::Mutable, 1, 0)
            .unwrap(),
        "決定"
    );
    // 3. By-name cross-bank ref (`tag=120000`, `extra="Skills"`)
    assert_eq!(
        world
            .databases
            .row_name(DatabaseKind::Mutable, 2, 1)
            .unwrap(),
        "Grow"
    );
    // 4. System cross-bank (`tag=10000`) + `tag=2` chain (`UDB[3] -> UDB[2] -> SDB[0]`)
    assert_eq!(
        world.databases.row_name(DatabaseKind::User, 3, 1).unwrap(),
        "Forest"
    );
    // 5. `resolve_row_name` + `\cdb[KeyCfg:決定:0]` work across cross-bank row names!
    assert_eq!(
        world
            .databases
            .resolve_row_name(DatabaseKind::Mutable, 0, "決定")
            .unwrap(),
        0
    );
    assert_eq!(
        world
            .databases
            .resolve_row_name(DatabaseKind::Mutable, 2, "Grow")
            .unwrap(),
        1
    );
    assert_eq!(
        world.expand_text(r"\cdb[KeyCfg:決定:0]", ctx).unwrap(),
        "144"
    );
    // 6. `op=250 field=-3` read resolves cross-bank row name AND expands `\v[5]` (`A234C3`)!
    let cmd_read = raw_cmd(
        250,
        vec![0, 1, -3, 0x11000, 3_000_000],
        vec!["", "KeyCfg", "", ""],
    );
    world.execute_database_command(&cmd_read, ctx).unwrap();
    assert_eq!(world.globals.string(0), "Key99");
    // 7. Direct self-reference returns `DatabaseLimit` instead of infinite recursion.
    assert!(matches!(
        world.databases.row_name(DatabaseKind::Mutable, 3, 0),
        Err(WorldError::DatabaseLimit(_))
    ));
}

#[test]
fn wave11_op122_mode2_returns_error_sentinel_for_int_db_oob_and_non_string_without_expanding() {
    let mut world = WorldState::new();
    let cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![1000, 2000], // field 0 = INT, field 1 = STR
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![3_000_005],
                strings: vec![ws(r"\v[0]Sword")],
            }],
        }],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::Mutable, &cdb, None)
        .unwrap();
    world.globals.set_number(0, 777);
    world.globals.set_string(5, r"Raw\v[0]".to_owned()).unwrap();
    let ctx = VarContext {
        common_event: Some(219),
        ..VarContext::default()
    };

    // 1. CE#219 bubble-sort probe: cself[19] points to INT CDB[0][0][0] -> "<<ERROR>>"
    world.commons.set_number(219 * 100 + 19, 1_100_000_000);
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.commons.string(219 * 100 + 9), "<<ERROR>>");

    // 2. cself[19] points to STR CDB[0][0][1] -> exact unexpanded string "\v[0]Sword"
    world.commons.set_number(219 * 100 + 19, 1_100_000_001);
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.commons.string(219 * 100 + 9), r"\v[0]Sword");

    // 3. OOB DB address, numeric global V[0], and immediate < 1_000_000 -> "<<ERROR>>"
    for bad_ptr in [1_199_999_999, 2_000_000, 42, 0, -5] {
        world.commons.set_number(219 * 100 + 19, bad_ptr);
        world
            .execute_string_command(
                &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
                ctx,
                None,
            )
            .unwrap();
        assert_eq!(
            world.commons.string(219 * 100 + 9),
            "<<ERROR>>",
            "bad_ptr={bad_ptr} must yield <<ERROR>>"
        );
    }

    // 4. cself[19] points to global string S[5] -> unexpanded "Raw\v[0]"
    world.commons.set_number(219 * 100 + 19, 3_000_005);
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_600_009, 2, 1_600_019], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.commons.string(219 * 100 + 9), r"Raw\v[0]");

    // 5. Direct DB INT cell operand storing `3_000_005` dereferences to `S[5]`;
    //    direct string address operand `3_000_005` also reads `S[5]` without expansion.
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_001, 2, 1_100_000_000], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(1), r"Raw\v[0]");
    world
        .execute_string_command(
            &raw_cmd(122, vec![3_000_002, 2, 3_000_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(world.globals.string(2), r"Raw\v[0]");
}

#[test]
fn wave11_part2_op122_mode1_raw_and_expand_text_breaks_self_ref_cycles_without_crashing() {
    let mut world = WorldState::new();
    let ce339_ctx = VarContext {
        common_event: Some(339),
        ..VarContext::default()
    };
    let ce208_ctx = VarContext {
        common_event: Some(208),
        ..VarContext::default()
    };

    // 1. Exact `Drago Noka` `CE#339` ("過去ログ") crash pattern:
    //    `cself[5]` holds raw template `"\cself[5]离我们很近了！\n"` from `UDB[32][1]`.
    world
        .commons
        .set_string(339 * 100 + 5, r"\cself[5]离我们很近了！\n".to_owned())
        .unwrap();
    // `CE#339 [6]`: `op=122 source_mode=1` (`cself[6] += cself[5]`) copies RAW without expanding!
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_600_006, 257, 1_600_005], vec![]),
            ce339_ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.commons.string(339 * 100 + 6),
        r"\cself[5]离我们很近了！\n"
    );
    // `CE#339 [14]`: `op=122 source_mode=0` (`cself[6] = "\cself[5]\n"`) expands ONCE and breaks
    // the self-referential cycle cleanly (zero fatal crash, zero 100x text duplication!).
    world
        .execute_string_command(
            &raw_cmd(122, vec![1_600_006, 0], vec!["\\cself[5]\n"]),
            ce339_ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.commons.string(339 * 100 + 6),
        "\\cself[5]离我们很近了！\\n\n"
    );

    // 2. Non-cyclic 2-hop chain (`Drago Noka` `CE#208 [117]`: `\cself[9] -> "\cself[5]离我们很近了！" -> "火龙离我们很近了！"`)
    world
        .commons
        .set_string(208 * 100 + 5, "火龙".to_owned())
        .unwrap();
    world
        .commons
        .set_string(208 * 100 + 9, r"\cself[5]离我们很近了！".to_owned())
        .unwrap();
    assert_eq!(
        world.expand_text(r"\font[0]\cself[9]", ce208_ctx).unwrap(),
        r"\font[0]火龙离我们很近了！"
    );

    // 3. Acyclic diamond DAGs and styled DB names (containing `\` formatting controls or
    //    nested variables) expand 100% completely across EVERY branch (`#635` verifier repros)!
    world.globals.set_number(1, 100);
    world.globals.set_string(1, r"HP:\v[1]".to_owned()).unwrap();
    world
        .globals
        .set_string(2, r"Status: \s[1]".to_owned())
        .unwrap();
    assert_eq!(
        world
            .expand_text(r"\s[1] | \s[2]", VarContext::default())
            .unwrap(),
        "HP:100 | Status: HP:100"
    );
    let udb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000],
                rows: vec![],
            },
            DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![],
                    strings: vec![ws(r"\c[2]Alice\c[0]")],
                }],
            },
        ],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::User, &udb, None)
        .unwrap();
    world
        .globals
        .set_string(3, r"Hello, \udb[1:0:0]!".to_owned())
        .unwrap();
    assert_eq!(
        world
            .expand_text(r"\udb[1:0:0]: \s[3]", VarContext::default())
            .unwrap(),
        r"\c[2]Alice\c[0]: Hello, \c[2]Alice\c[0]!"
    );

    // 4. Mutual cycle (`S[10] = "\s[11]a"`, `S[11] = "\s[10]b"`) terminates cleanly without error.
    world.globals.set_string(10, r"\s[11]a".to_owned()).unwrap();
    world.globals.set_string(11, r"\s[10]b".to_owned()).unwrap();
    assert_eq!(
        world.expand_text(r"\s[10]", VarContext::default()).unwrap(),
        r"\s[10]ba"
    );
}

#[test]
fn wave13_sys110_rng_seed_sync_and_deterministic_sequence() {
    let mut world_a = WorldState::new();
    let mut world_b = WorldState::new();
    world_a.write_system_number(110, 42_424).unwrap();
    world_b.write_system_number(110, 42_424).unwrap();

    assert_eq!(
        world_a
            .read_number(VarAddress::System(110), VarContext::default())
            .unwrap(),
        42_424
    );
    assert_eq!(
        world_a
            .expand_text(r"seed=\sys[110]", VarContext::default())
            .unwrap(),
        "seed=42424"
    );

    let a1 = world_a.rng.random_inclusive(0, 999).unwrap();
    let b1 = world_b.rng.random_inclusive(0, 999).unwrap();
    assert_eq!(a1, b1);
    // Live Sys[110] read reflects the stepped RNG state.
    let stepped = world_a
        .read_number(VarAddress::System(110), VarContext::default())
        .unwrap();
    assert_ne!(stepped, 42_424);
    assert_eq!(stepped, world_a.rng.state() as i32);

    // Zero seed normalizes safely to 1 (Park–Miller forbids 0).
    world_a.write_system_number(110, 0).unwrap();
    assert_eq!(
        world_a
            .read_number(VarAddress::System(110), VarContext::default())
            .unwrap(),
        1
    );
}

struct Wave13MockAssets(Vec<String>);

impl AssetHost for Wave13MockAssets {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        Err(HostError::NotFound(path.to_owned()))
    }
    fn exists(&self, path: &str) -> bool {
        self.0.iter().any(|p| p.eq_ignore_ascii_case(path))
    }
    fn image_dimensions(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
        Ok([32, 32])
    }
    fn list_paths(&self) -> Vec<String> {
        self.0.clone()
    }
}

#[test]
fn wave13_op122_special_queries_split_cut_and_regex_ops() {
    let mut world = WorldState::new();
    let mut assets = Wave13MockAssets(vec![
        "CharaChip/Hero.png".into(),
        "Picture/Faces/Alice-happy.png".into(),
    ]);
    let mut store = InMemorySaveStore::new();
    world.actor_graphics.insert(-2, "CharaChip/Hero.png".into());
    world.actor_graphics.insert(7, "CharaChip/Npc07.png".into());

    // 1. `0x40200` and `0x500` `<<GET_MAPEV_FILENAME>>` & `<<GET_DIRECTORY_EXIST>>`
    let cmd_player = raw_cmd(
        122,
        vec![3_000_000, 0x40200],
        vec!["<<GET_MAPEV_FILENAME>>-2"],
    );
    world
        .execute_string_command_with_assets(
            &cmd_player,
            VarContext::default(),
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(0), "CharaChip/Hero.png");

    let cmd_ev7 = raw_cmd(122, vec![3_000_001, 0x500], vec!["<<GET_MAPEV_FILENAME>>7"]);
    world
        .execute_string_command_with_assets(
            &cmd_ev7,
            VarContext::default(),
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(1), "CharaChip/Npc07.png");

    let cmd_missing = raw_cmd(
        122,
        vec![3_000_002, 0x40200],
        vec!["<<GET_MAPEV_FILENAME>>999"],
    );
    world
        .execute_string_command_with_assets(
            &cmd_missing,
            VarContext::default(),
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(2), "<<NotFound>>");

    let cmd_dir_ok = raw_cmd(
        122,
        vec![3_000_003, 0x40200],
        vec!["<<GET_DIRECTORY_EXIST>>Data/Picture/Faces"],
    );
    world
        .execute_string_command_with_assets(
            &cmd_dir_ok,
            VarContext::default(),
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(3), "1");

    let cmd_dir_no = raw_cmd(
        122,
        vec![3_000_004, 0x500],
        vec!["<<GET_DIRECTORY_EXIST>>NoSuchFolder"],
    );
    world
        .execute_string_command_with_assets(
            &cmd_dir_no,
            VarContext::default(),
            Some(&mut store),
            Some(&mut assets),
        )
        .unwrap();
    assert_eq!(world.globals.string(4), "0");

    // 2. `0x40301` custom-delimiter split-cut (`S[10]` -> head to `S[11]`, tail back to `S[10]`)
    world
        .globals
        .set_string(10, "alpha::beta::gamma".into())
        .unwrap();
    let cmd_cut = raw_cmd(122, vec![3_000_011, 0x40301, 3_000_010], vec!["", "::"]);
    world
        .execute_string_command(&cmd_cut, VarContext::default(), None)
        .unwrap();
    assert_eq!(world.globals.string(11), "alpha");
    assert_eq!(world.globals.string(10), "beta::gamma");

    // Missing delimiter writes `"<<NotFound>>"` to dst and leaves source untouched
    // (IDA `kalwud_exe/Game.exe` `sub_9F6850` `0x9fab75..0x9fabe5`, board `#740`).
    let cmd_cut_miss = raw_cmd(122, vec![3_000_011, 0x40301, 3_000_010], vec!["", "###"]);
    world
        .execute_string_command(&cmd_cut_miss, VarContext::default(), None)
        .unwrap();
    assert_eq!(world.globals.string(11), "<<NotFound>>");
    assert_eq!(world.globals.string(10), "beta::gamma");

    // Empty delimiter also writes `"<<NotFound>>"` and leaves source untouched.
    let cmd_cut_empty = raw_cmd(122, vec![3_000_011, 0x40301, 3_000_010], vec!["", ""]);
    world
        .execute_string_command(&cmd_cut_empty, VarContext::default(), None)
        .unwrap();
    assert_eq!(world.globals.string(11), "<<NotFound>>");
    assert_eq!(world.globals.string(10), "beta::gamma");

    // 3. `0x40400` Regex replace — exact `Don't Return to Wonderland Demo CE#25[110]` pattern!
    world
        .globals
        .set_string(20, "Picture/Chara/Alice-happy.png".into())
        .unwrap();
    let cmd_rx_rep = raw_cmd(122, vec![3_000_020, 0x40400], vec!["^.*/([^-]+)-.*$", "$1"]);
    world
        .execute_string_command(&cmd_rx_rep, VarContext::default(), None)
        .unwrap();
    assert_eq!(world.globals.string(20), "Alice");

    // 4. `0x40500` Regex extract all capture groups `1..N` joined by `"\n"` (IDA `sub_9F6850`
    //    `0x9fa036..0x9fa25d`, must NOT hit `0x500` file read!).
    world
        .globals
        .set_string(21, "HP:120 MP:45 ATK:99".into())
        .unwrap();
    let cmd_rx_all = raw_cmd(122, vec![3_000_021, 0x40500], vec![r"(\d+)"]);
    world
        .execute_string_command(&cmd_rx_all, VarContext::default(), None)
        .unwrap();
    assert_eq!(world.globals.string(21), "120\n45\n99");

    // ECMAScript `[^]` matches any character including newlines (#49 Aya no Homepage `CE#4[58]`).
    world
        .globals
        .set_string(23, "<img=Picture/aya_title.png position=center".into())
        .unwrap();
    let cmd_rx_aya = raw_cmd(122, vec![3_000_023, 0x40500], vec![r"img=([^].*) "]);
    world
        .execute_string_command(&cmd_rx_aya, VarContext::default(), None)
        .unwrap();
    assert_eq!(world.globals.string(23), "Picture/aya_title.png");

    // Empty class `[]` never matches; `[^]` matches `\n`.
    assert!(wolf_regex_search("abc", "[]").is_none());
    let m_nl = wolf_regex_search("a\nb", "a([^])b").unwrap();
    assert_eq!(m_nl.group("a\nb", 1), Some("\n"));

    // 5. `0x40600` Regex search capture group 1 (must NOT hit `0x600` file write!)
    world
        .globals
        .set_string(22, "Item[星之剑]:500".into())
        .unwrap();
    let cmd_rx_cap = raw_cmd(122, vec![3_000_022, 0x40600], vec![r"Item\[([^\]]+)\]"]);
    world
        .execute_string_command(&cmd_rx_cap, VarContext::default(), None)
        .unwrap();
    assert_eq!(world.globals.string(22), "星之剑");

    // Adversarial ReDoS pattern terminates cleanly within MAX_REGEX_STEPS without hanging.
    let redos_input = format!("{}!", "a".repeat(28));
    assert!(wolf_regex_search(&redos_input, r"(a+)+$").is_none());
}
