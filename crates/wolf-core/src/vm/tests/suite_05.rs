use super::*;

#[test]
fn wave10_op121_real_math_mode_bit_0x02_scales_rpg_damage_across_all_paths() {
    use crate::arithmetic::DatabaseKind;
    use wolf_data::{Database, DatabaseRow, DatabaseType, Span};

    // Reproduces `GhostParty` `CE#165` (`#584`): standard WOLF Basic System RPG battle
    // formulas use `flags & 0x02` (`実数計算`) with `bin=Div (3), upd=Mul (3)` (`0x3302` / `0x330a`)
    // so `damage *= 50 / 100` evaluates `damage * 0.5` instead of integer-truncating `50/100` to `0`.
    let mut lib = ProgramLibrary::new();
    lib.register_program(
        ProgramId::Named("real_math_121".into()),
        "real_math_121",
        vec![
            // Direct path: V[0] = 200; V[0] *= 50 / 100 (flags = 0x330a: div + mul + real + lit_rhs) -> 100
            cmd(121, vec![2_000_000, 200, 0, 0x0000], 0, vec![]),
            cmd(121, vec![2_000_000, 50, 100, 0x330a], 0, vec![]),
            // Direct path: V[0] *= 25 / 100 -> 25
            cmd(121, vec![2_000_000, 25, 100, 0x330a], 0, vec![]),
            // Direct path: V[0] /= 50 / 100 (flags = 0x340a) -> 50
            cmd(121, vec![2_000_000, 50, 100, 0x340a], 0, vec![]),
            // Direct path with div-by-zero -> divisor 1 (`V[1] = 80; V[1] *= 1 / 0` -> 80)
            cmd(121, vec![2_000_001, 80, 0, 0x0000], 0, vec![]),
            cmd(121, vec![2_000_001, 1, 0, 0x330a], 0, vec![]),
            // Saturation clamp at ±2_000_000_000 + optional ±999_999 clamp (`0x03`)
            cmd(121, vec![2_000_002, 1_500_000, 0, 0x0004], 0, vec![]),
            cmd(121, vec![2_000_002, 3, 2, 0x330b], 0, vec![]), // 1_500_000 * 1.5 -> clamped to 999_999
            // Indirect destination (`0x10`): V[10] = 2_000_003; V[3] = 100; *V[10] *= 75 / 100 -> 75
            cmd(121, vec![2_000_010, 2_000_003, 0, 0x0004], 0, vec![]),
            cmd(121, vec![2_000_003, 100, 0, 0x0000], 0, vec![]),
            cmd(121, vec![2_000_010, 75, 100, 0x331a], 0, vec![]),
            // 7-arg dynamic Mutable DB destination (`CDB[0][0][0] = 120; *= 50 / 100` -> 60)
            cmd(
                121,
                vec![1_100_000_000, 50, 100, 0x330a, 0, 0, 0],
                0,
                vec![],
            ),
            // Contrast integer path (`real_mode = false`, `0x3308`): V[4] = 200; *= 50/100 -> 0
            cmd(121, vec![2_000_004, 200, 0, 0x0000], 0, vec![]),
            cmd(121, vec![2_000_004, 50, 100, 0x3308], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    let cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: true,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![1000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![120],
                strings: vec![],
            }],
        }],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::Mutable, &cdb, None)
        .unwrap();

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("real_math_121".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();

    assert_eq!(world.globals.number(0), 50);
    assert_eq!(world.globals.number(1), 80);
    assert_eq!(world.globals.number(2), 999_999);
    assert_eq!(world.globals.number(3), 75);
    assert_eq!(world.globals.number(4), 0);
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
        60
    );
}

#[test]
fn wave11_op101_followed_by_op102_attaches_message_without_extra_confirm_and_legacy_serde() {
    let mut lib = ProgramLibrary::new();
    let mut world = WorldState::new();
    world.systems.set_number(9, 120); // 4 units/tick progressive reveal

    // Progressive 101 immediately followed by 102 (`Fire Embrace II` `@20 -> @21` pattern)
    lib.register_program(
        ProgramId::Named("fe2_attach".into()),
        "fe2_attach",
        vec![
            cmd(101, vec![], 0, vec!["Ask?"]), // 4 units -> finishes after 1 reveal tick
            cmd(102, vec![0x02], 0, vec!["Yes", "No"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_001, 10, 0, 0], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_001, 20, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );

    let mut vm = Vm::default();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("fe2_attach".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();

    let empty = InputState::default();
    // Tick 1: enters 101 ("Ask?", 0 revealed) -> Sys[12]=1, Sys[20]=-1
    vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.systems.number(12), 1);
    assert_eq!(world.systems.number(20), -1);
    assert!(vm.active_choice().is_none());

    // Tick 2 (no input): 4 units reveal (acc=4, last_step=4 -> 4-4+1=1 < 4, 1 more tick to finish)
    // Tick 3 (no input): finishes naturally -> attaches to 102 WITHOUT any confirm press!
    vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
        .unwrap();
    vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(
        world.systems.number(12),
        1,
        "attached 101 must keep Sys[12] == 1"
    );
    assert_eq!(
        world.systems.number(20),
        0,
        "102 choice must open automatically on reveal end"
    );
    assert_eq!(vm.active_message().unwrap().expanded_text, "Ask?");
    assert_eq!(vm.active_choice().unwrap().options, vec!["Yes", "No"]);

    // Down selects option 1 ("No") while keeping attached 101 open; Confirm resolves both!
    let mut down = InputState::default();
    down.logical.directions[0] = 2;
    vm.tick(&lib, &mut world, &down, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.systems.number(20), 1);
    assert_eq!(world.systems.number(12), 1);

    let mut confirm = InputState::default();
    confirm.logical.buttons = 1;
    vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 20);
    assert_eq!(world.systems.number(12), 0);
    assert_eq!(world.systems.number(20), -1);
    assert!(vm.active_message().is_none());
    assert!(vm.active_choice().is_none());

    // Non-adjacent 101 -> 121 -> 102 does NOT attach: requires normal confirm dismiss on 101.
    world.systems.set_number(9, 1_000_000); // instant reveal
    lib.register_program(
        ProgramId::Named("non_adjacent".into()),
        "non_adjacent",
        vec![
            cmd(101, vec![], 0, vec!["Plain"]),
            cmd(121, vec![2_000_002, 1, 0, 0], 0, vec![]),
            cmd(102, vec![0x02], 0, vec!["A", "B"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("non_adjacent".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.systems.number(12), 1);
    assert_eq!(world.systems.number(20), -1);
    assert!(vm.active_choice().is_none());

    // #316 checkpoint compat: legacy JSON without `followed_by_choice` / `attached_message`.
    let msg_json = serde_json::to_string(vm.active_message().unwrap()).unwrap();
    let legacy_msg_json = msg_json.replace(",\"followed_by_choice\":false", "");
    let restored_msg: MessageState = serde_json::from_str(&legacy_msg_json).unwrap();
    assert!(!restored_msg.followed_by_choice);
    let fiber_json = serde_json::to_string(&vm.fibers()[0]).unwrap();
    let legacy_fiber_json = fiber_json.replace(",\"attached_message\":null", "");
    let restored_fiber: Fiber = serde_json::from_str(&legacy_fiber_json).unwrap();
    assert!(restored_fiber.attached_message.is_none());
}

#[test]
fn wave12_op112_op250_db_string_address_expansion_and_op210_db_string_args() {
    use crate::arithmetic::DatabaseKind;
    use wolf_data::{Database, DatabaseRow, DatabaseType, Span};

    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![],
            strings: vec![ws("")],
        }],
    };

    // Build UserDB mimicking `PEDESTAL Remake`:
    // - `UserDB[40][164][0]` = `"???"`, `UserDB[40][165][0]` = `"Search the room"`
    // - `UserDB[22][0][0]` = `"\udb[40:165:0]"` (unlocked To-Do slot)
    // - `UserDB[22][1][0]` = `"\udb[40:164:0]"` (locked To-Do slot)
    // - `UserDB[22][10][0]` = `"\udb[40:164:0]"` (`1_022_001_000` locked sentinel)
    let mut user_types: Vec<DatabaseType> = (0..=40).map(|_| empty_type()).collect();
    let mut udb22_rows: Vec<DatabaseRow> = (0..=10)
        .map(|_| DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![],
            strings: vec![ws("")],
        })
        .collect();
    udb22_rows[0].strings[0] = ws(r"\udb[40:165:0]");
    udb22_rows[1].strings[0] = ws(r"\udb[40:164:0]");
    udb22_rows[10].strings[0] = ws(r"\udb[40:164:0]");
    user_types[22] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: udb22_rows,
    };
    let mut udb40_rows: Vec<DatabaseRow> = (0..=165)
        .map(|_| DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![],
            strings: vec![ws("")],
        })
        .collect();
    udb40_rows[164].strings[0] = ws("???");
    udb40_rows[165].strings[0] = ws("Search the room");
    user_types[40] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: udb40_rows,
    };
    let user_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: user_types,
        terminator: 0xC4,
    };

    // Build CDataBase mimicking `Hifuu Fragment Demo`:
    // - `CDataBase[2][4][1]` (`1_102_000_401`) = `"Shrine"`
    let mut cdb_types: Vec<DatabaseType> = (0..=2).map(|_| empty_type()).collect();
    let mut cdb2_rows: Vec<DatabaseRow> = (0..=4)
        .map(|_| DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![0],
            strings: vec![ws("")],
        })
        .collect();
    cdb2_rows[4].strings[0] = ws("Shrine");
    cdb_types[2] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![1000, 2000],
        rows: cdb2_rows,
    };
    let cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: cdb_types,
        terminator: 0xC4,
    };

    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    world
        .databases
        .load(DatabaseKind::User, &user_db, None)
        .unwrap();
    world
        .databases
        .load(DatabaseKind::Mutable, &cdb, None)
        .unwrap();

    let mut lib = ProgramLibrary::new();
    let mut reg_common =
        |id: u32, name: &str, commands: Vec<RawCommand>, return_var: Option<i32>| {
            lib.commons_by_name.insert(name.to_owned(), id);
            lib.commons.insert(
                id,
                CommonProgramMeta {
                    id,
                    name: name.to_owned(),
                    condition: wolf_data::CommonCondition {
                        flags: 0,
                        encoded_lhs: 0,
                        raw_rhs: 0,
                        remaining: [0, 0],
                    },
                    return_var,
                },
            );
            lib.register_program(ProgramId::Common(id), name, commands);
        };
    // CE#35: reads `UserDB[22][V[0]][0]` into `cself[6]` via `op=250`, then runs `op=112`
    // comparing `cself[6]` (`1_600_006`) against `1_022_001_000` (`UserDB[22][10][0]`, rhs_mode=1).
    // Locked slot -> V[1] = 1; unlocked slot -> V[1] = 2.
    let packed_cself6_eq_var = (0x0100_0000u32 | 1_600_006u32) as i32;
    reg_common(
        35,
        "pedestal_todo",
        vec![
            // op=250 Read UserDB (0x1200): type=22, row=V[0] (2_000_000), field=0 -> cself[6] (1_600_006)
            cmd(250, vec![22, 2_000_000, 0, 0x1200, 1_600_006], 0, vec![]),
            // op=112: count=1, packed=(op=0, rhs_mode=1, lhs=cself[6]), rhs_addr=1_022_001_000
            cmd(112, vec![1, packed_cself6_eq_var, 1_022_001_000], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_001, 1, 0, 0], 1, vec![]),
            cmd(420, vec![], 0, vec![]),
            cmd(121, vec![2_000_001, 2, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
        None,
    );

    // CE#20: `Hifuu Fragment Demo` `op=112` comparing `S[0]` against `CDataBase[2][4][1]`
    // (`1_102_000_401`) plus Compat OOB `CDataBase[2][99][1]` (`1_102_009_901`) -> `""`.
    let packed_s0_eq_var = (0x0100_0000u32 | 3_000_000u32) as i32;
    reg_common(
        20,
        "hifuu_cdb_112",
        vec![
            cmd(112, vec![1, packed_s0_eq_var, 1_102_000_401], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_002, 10, 0, 0], 1, vec![]),
            cmd(420, vec![], 0, vec![]),
            cmd(121, vec![2_000_002, 20, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            // OOB CDataBase cell in Compat resolves to `""` without crashing.
            cmd(112, vec![1, packed_s0_eq_var, 1_102_009_901], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_003, 99, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
        None,
    );

    // CE#50: receives non-literal DB string arg in `cself[5]`, copies to `S[5]`, returns `cself[5]`.
    reg_common(
        50,
        "raw_db_arg_callee",
        vec![
            // op=122 mode 1 (raw copy): S[5] = cself[5]
            cmd(122, vec![3_000_005, 0x01, 1_600_005], 0, vec![]),
        ],
        Some(5),
    );
    // Caller invokes CE#50 via `op=210` passing non-literal `1_022_001_000` (`UserDB[22][10][0]`)
    // and writing string return value into mutable `CDataBase[2][4][1]` (`1_102_000_401`)!
    lib.register_program(
        ProgramId::Named("op210_db_caller".into()),
        "op210_db_caller",
        vec![
            // flags: 0 numeric, 1 string (`0x10`), non-literal (`literals=0`), has_output (`0x0100_0000`)
            // `500_050` = Common Event #50 (`500_000 + id`).
            cmd(
                210,
                vec![500_050, 0x0100_0010, 1_022_001_000, 1_102_000_401],
                0,
                vec![],
            ),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    let input = InputState::default();

    // 1. Locked slot (row 1): `op=250` expands `"\udb[40:164:0]"` -> `"???"` in `cself[6]`;
    //    `op=112` expands `1_022_001_000` -> `"???"` -> MATCHES branch 1 (`V[1] == 1`)!
    world.globals.set_number(0, 1);
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(35),
        VarContext {
            common_event: Some(35),
            ..VarContext::default()
        },
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(
        world.globals.number(1),
        1,
        "locked slot must match branch 1"
    );
    assert_eq!(world.commons.string(35 * 100 + 6), "???");

    // 2. Unlocked slot (row 0): `op=250` expands `"\udb[40:165:0]"` -> `"Search the room"`;
    //    `op=112` compares `"Search the room" == "???"` -> DOES NOT MATCH -> branch else (`V[1] == 2`)!
    world.globals.set_number(0, 0);
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(35),
        VarContext {
            common_event: Some(35),
            ..VarContext::default()
        },
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(
        world.globals.number(1),
        2,
        "unlocked slot must fall through to else branch"
    );
    assert_eq!(world.commons.string(35 * 100 + 6), "Search the room");

    // 3. `Hifuu Fragment Demo` `CDataBase[2][4][1]` (`1_102_000_401`) match & mismatch + OOB `""`.
    world.globals.set_string(0, "Shrine".into()).unwrap();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(20),
        VarContext {
            common_event: Some(20),
            ..VarContext::default()
        },
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(2), 10);
    assert_eq!(world.globals.number(3), 0);

    world.globals.set_string(0, String::new()).unwrap();
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(20),
        VarContext {
            common_event: Some(20),
            ..VarContext::default()
        },
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(2), 20);
    assert_eq!(
        world.globals.number(3),
        99,
        "Compat OOB DB cell compares as empty string"
    );

    // 4. `op=210` non-literal `DatabaseAddress` passes RAW without expanding (GamePro `0xa0759d`),
    //    and common-event string return value writes directly into mutable `CDataBase[2][4][1]`.
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("op210_db_caller".into()),
        VarContext::default(),
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.string(5), r"\udb[40:164:0]");
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress::decode(1_102_000_401).unwrap())
            .unwrap(),
        r"\udb[40:164:0]"
    );
}

#[test]
fn wave12_map_event_cself_args_in_op300_op210_op112_degrade_in_compat_and_fail_in_strict() {
    // Exact `Misao - 2024 HD Remaster` `Map#17 Ev#1 p2[83]` Library Girl ("小图书") repro:
    // MapEvent (`common_event == None`) calls `op=300` by name `"選択肢"` with
    // `flags = 24643 (0x6043)` (`numeric_count = 3`, `string_count = 4`, `literals = 0b0110`),
    // passing `[2, 2, 0, 3_000_010, 0, 0, 1_600_005]` and strings `["選択肢", "", "是", "否", ""]`.
    // String arg `i=3` is `1_600_005` (`cself[5]`) from a MapEvent!
    let mut world = WorldState::new();
    world.execution_mode = ExecutionMode::Compat;
    world
        .globals
        .set_string(10, "要改变小图书的名字吗？（需要键盘操作）".to_owned())
        .unwrap();

    let mut lib = ProgramLibrary::new();
    // Callee CE#7 ("選択肢"): copies received cself[0..=2] and cself[5..=8] to globals for inspection.
    lib.commons_by_name.insert("選択肢".to_owned(), 7);
    lib.commons.insert(
        7,
        CommonProgramMeta {
            id: 7,
            name: "選択肢".to_owned(),
            condition: wolf_data::CommonCondition {
                flags: 0,
                encoded_lhs: 0,
                raw_rhs: 0,
                remaining: [0, 0],
            },
            return_var: None,
        },
    );
    lib.register_program(
        ProgramId::Common(7),
        "選択肢",
        vec![
            cmd(121, vec![2_000_010, 1_600_000, 0, 0], 0, vec![]),
            cmd(121, vec![2_000_011, 1_600_001, 0, 0], 0, vec![]),
            cmd(121, vec![2_000_012, 1_600_002, 0, 0], 0, vec![]),
            cmd(122, vec![3_000_020, 0x01, 1_600_005], 0, vec![]),
            cmd(122, vec![3_000_021, 0x01, 1_600_006], 0, vec![]),
            cmd(122, vec![3_000_022, 0x01, 1_600_007], 0, vec![]),
            cmd(122, vec![3_000_023, 0x01, 1_600_008], 0, vec![]),
        ],
    );
    // MapEvent program (executed with `common_event: None`):
    // 1) Exact `op=300` from `Misao HD` `Map#17 Ev#1 p2[83]`
    // 2) `op=210` passing numeric `1_600_000` (`cself[0]`) + string `1_600_005` (`cself[5]`)
    // 3) `op=112` comparing `cself[5]` (`1_600_005`) against `""`
    let packed_cself5_eq_lit = 1_600_005i32;
    let map_prog = ProgramId::MapPage {
        map_id: 17,
        event_id: 1,
        page_index: 2,
    };
    lib.register_program(
        map_prog.clone(),
        "library_girl",
        vec![
            cmd(
                300,
                vec![0, 24643, 2, 2, 0, 3_000_010, 0, 0, 1_600_005],
                0,
                vec!["選択肢", "", "是", "否", ""],
            ),
            cmd(112, vec![1, packed_cself5_eq_lit], 0, vec![""]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_020, 1, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    lib.register_program(
        ProgramId::Named("map_op210_cself_num".into()),
        "map_op210_cself_num",
        vec![cmd(
            210,
            vec![500_007, 0x11, 1_600_000, 1_600_005],
            0,
            vec![],
        )],
    );

    let map_ctx = VarContext {
        map_id: Some(17),
        event_id: Some(1),
        common_event: None,
    };
    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    let input = InputState::default();

    // 1. Compat mode: `Misao HD` `op=300` + `op=112` succeed with zero error/faults!
    vm.spawn(FiberKind::Main, map_prog.clone(), map_ctx, &lib)
        .unwrap();
    let report = vm
        .tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert!(
        report.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        report.diagnostics
    );
    assert_eq!(world.globals.number(10), 2);
    assert_eq!(world.globals.number(11), 2);
    assert_eq!(world.globals.number(12), 0);
    assert_eq!(
        world.globals.string(20),
        "要改变小图书的名字吗？（需要键盘操作）"
    );
    assert_eq!(world.globals.string(21), "是");
    assert_eq!(world.globals.string(22), "否");
    assert_eq!(world.globals.string(23), "");
    assert_eq!(
        world.globals.number(20),
        1,
        "cself[5] outside common event compares as empty string"
    );

    // 2. Compat mode: numeric `1_600_000` + string `1_600_005` in `op=210` degrade to `0` and `""`.
    vm.spawn(
        FiberKind::Main,
        ProgramId::Named("map_op210_cself_num".into()),
        map_ctx,
        &lib,
    )
    .unwrap();
    vm.tick(&lib, &mut world, &input, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(10), 0);
    assert_eq!(world.globals.string(20), "");

    // 3. Strict mode: `MissingCommonContext(1_600_005)` remains a strict fault!
    let mut strict_world = WorldState::new();
    strict_world.execution_mode = ExecutionMode::Strict;
    strict_world
        .globals
        .set_string(10, "prompt".to_owned())
        .unwrap();
    let mut strict_vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Strict,
        ..VmConfig::default()
    });
    strict_vm
        .spawn(FiberKind::Main, map_prog, map_ctx, &lib)
        .unwrap();
    let err = strict_vm.tick(
        &lib,
        &mut strict_world,
        &input,
        &mut VmSubsystems::default(),
    );
    assert!(
        err.is_err(),
        "Strict mode must still reject MissingCommonContext on MapEvent op=300 cself arg"
    );
}

#[test]
fn wave13_syss26_27_message_wrap_sys7_cursor_and_sys17_19_choice_se() {
    use crate::arithmetic::DatabaseKind;
    use crate::host::AudioCommand;
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut world = WorldState::new();
    // SysDB type 3 (SE bank): rows 0=Confirm, 1=Move, 2=Cancel (`[path, vol, pitch, loop_start]`).
    let make_se_row = |path: &str| DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![100, 100, 0],
        strings: vec![ws(path)],
    };
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![],
                rows: vec![],
            },
            DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![],
                rows: vec![],
            },
            DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![],
                rows: vec![],
            },
            DatabaseType {
                span: Span::new(0, 0),
                tag: 0,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![
                    make_se_row("SE/ok.ogg"),
                    make_se_row("SE/cursor.ogg"),
                    make_se_row("SE/cancel.ogg"),
                ],
            },
        ],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    world.globals.set_string(1, "Hero".into()).unwrap();
    world.systems.set_string(26, r"[\s[1]] ".into()).unwrap();
    world.systems.set_string(27, " !".into()).unwrap();
    world.systems.set_number(9, 1_000_000);
    world.systems.set_number(17, 0); // Confirm SE -> row 0
    world.systems.set_number(18, 1); // Move SE -> row 1
    world.systems.set_number(19, 2); // Cancel SE -> row 2
    world.systems.set_number(7, 2); // Initial choice cursor = 2

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("wave13_ui".into());
    lib.register_program(
        prog.clone(),
        "wave13_ui",
        vec![
            // 0: 101 Message with `@4\n` face prefix
            cmd(101, vec![], 0, vec!["@4\nHello"]),
            // 1: 102 Choice (3 options, cancel=option 3 (`0x33`))
            cmd(102, vec![0x33], 0, vec!["A", "B", "C"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_000, 1, 0, 0x04], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_000, 2, 0, 0x04], 1, vec![]),
            cmd(401, vec![3], 0, vec![]),
            cmd(121, vec![2_000_000, 3, 0, 0x04], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            // 9: Second 102 Choice (2 options, cancel=CancelBranch 0x52) to verify Sys[7] reset to 0 & Confirm SE
            cmd(102, vec![0x52], 0, vec!["Yes", "No"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_001, 10, 0, 0x04], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_001, 20, 0, 0x04], 1, vec![]),
            cmd(421, vec![], 0, vec![]),
            cmd(121, vec![2_000_001, 99, 0, 0x04], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );

    let mut vm = Vm::default();
    let mut audio = AudioController::new();
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();
    let idle = InputState::default();

    // Tick 1: `101` wraps with `SysS[26]`/`SysS[27]` after `@4\n` strip and opens immediately
    // attached to `102` (instant reveal + followed_by_choice!).
    let mut subs = VmSubsystems {
        audio: Some(&mut audio),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &idle, &mut subs).unwrap();
    assert_eq!(world.systems.number(0), 4);
    assert_eq!(world.systems.string(25), "[Hero] Hello !");
    assert_eq!(vm.active_message().unwrap().expanded_text, "[Hero] Hello !");
    // Choice 1 opened with Sys[7] == 2, and consumed Sys[7] back to 0!
    assert_eq!(vm.active_choice().unwrap().cursor, 2);
    assert_eq!(world.systems.number(7), 0);

    // Tick 2: Press Up -> cursor moves 2 -> 1, plays Sys[18] ("SE/cursor.ogg").
    let mut up_in = InputState::default();
    up_in.logical.directions[0] = 8;
    let mut subs = VmSubsystems {
        audio: Some(&mut audio),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &up_in, &mut subs).unwrap();
    assert_eq!(vm.active_choice().unwrap().cursor, 1);
    let cmds = audio.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AudioCommand::StartVoice { path, .. } if path == "SE/cursor.ogg")),
        "expected Sys[18] move SE, got {cmds:?}"
    );

    // Tick 3: Press Cancel on `ChoiceCancelMode::SelectOption(2)` -> selects option 3 AND
    // plays Sys[19] Cancel SE ("SE/cancel.ogg"), NOT Confirm SE!
    let mut cancel_in = InputState::default();
    cancel_in.logical.buttons = 0x02;
    let mut subs = VmSubsystems {
        audio: Some(&mut audio),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &cancel_in, &mut subs).unwrap();
    assert_eq!(world.globals.number(0), 3);
    let cmds = audio.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AudioCommand::StartVoice { path, .. } if path == "SE/cancel.ogg")),
        "expected Sys[19] cancel SE on SelectOption cancel, got {cmds:?}"
    );
    // Second choice opened with cursor == 0 (since Sys[7] was reset).
    assert_eq!(vm.active_choice().unwrap().cursor, 0);

    // Tick 4: Press Confirm -> selects option 0 ("Yes") and plays Sys[17] ("SE/ok.ogg").
    let mut ok_in = InputState::default();
    ok_in.logical.buttons = 0x01;
    let mut subs = VmSubsystems {
        audio: Some(&mut audio),
        ..VmSubsystems::default()
    };
    vm.tick(&lib, &mut world, &ok_in, &mut subs).unwrap();
    assert_eq!(world.globals.number(1), 10);
    let cmds = audio.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AudioCommand::StartVoice { path, .. } if path == "SE/ok.ogg")),
        "expected Sys[17] confirm SE, got {cmds:?}"
    );
}

#[test]
fn wave13_sys59_60_confirm_cancel_key_repeat_and_sys15_16_timing() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("wait_key_loop".into());
    lib.register_program(
        prog.clone(),
        "wait_key_loop",
        vec![
            // Infinite loop: `123` Wait-for-Key (`0x80 | 0x30` = wait for Confirm/Cancel) -> V[0], V[1] += 1
            cmd(170, vec![], 0, vec![]),
            cmd(123, vec![2_000_000, 0xB0], 1, vec![]),
            cmd(121, vec![2_000_001, 1, 0, 0x104], 1, vec![]),
            cmd(498, vec![], 0, vec![]),
        ],
    );

    let mut world = WorldState::new();
    world.systems.set_number(15, 4); // initial delay = 4 ticks
    world.systems.set_number(16, 2); // repeat interval = 2 ticks
    world.systems.set_number(59, 0); // Confirm repeat DISABLED
    world.systems.set_number(60, 0); // Cancel repeat DISABLED

    let mut vm = Vm::default();
    vm.spawn(FiberKind::Main, prog.clone(), VarContext::default(), &lib)
        .unwrap();
    // Enter the first `123` wait on tick 1 with no keys pressed.
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();

    // Hold Confirm with host falsely advertising `repeat_enabled = 0x03, button_repeat = 0x01`:
    // Because `Sys[59] == 0`, VM MUST fire ONLY ONCE (on rising edge) across 10 held ticks!
    let mut confirm_held = InputState::default();
    confirm_held.logical.buttons = 0x01;
    confirm_held.logical.repeat_enabled = 0x03;
    confirm_held.logical.button_repeat = 0x01;
    for _ in 0..10 {
        vm.tick(
            &lib,
            &mut world,
            &confirm_held,
            &mut VmSubsystems::default(),
        )
        .unwrap();
    }
    assert_eq!(world.globals.number(0), 10);
    assert_eq!(
        world.globals.number(1),
        1,
        "Sys[59]==0 must suppress Confirm repeat even when host sets button_repeat"
    );

    // Release for 1 tick, then enable `Sys[59] = 1` (Confirm repeat) and hold for 9 ticks:
    // Tick 1 (held=1): rising edge -> count=2
    // Ticks 2..=4 (held=2,3,4): delay
    // Tick 5 (held=5, delay=4): repeat 1 -> count=3
    // Tick 6 (held=6): interval gap
    // Tick 7 (held=7): repeat 2 -> count=4
    // Tick 8 (held=8): interval gap
    // Tick 9 (held=9): repeat 3 -> count=5
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    world.systems.set_number(59, 1);
    for _ in 0..9 {
        vm.tick(
            &lib,
            &mut world,
            &confirm_held,
            &mut VmSubsystems::default(),
        )
        .unwrap();
    }
    assert_eq!(world.globals.number(1), 5);

    // Now test `Sys[60] = 1` (Cancel repeat) with Cancel held for 7 ticks:
    // Tick 1 (held=1) -> +1, Tick 5 (held=5) -> +1, Tick 7 (held=7) -> +1 => +3 total (8).
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    world.systems.set_number(60, 1);
    let mut cancel_held = InputState::default();
    cancel_held.logical.buttons = 0x02;
    for _ in 0..7 {
        vm.tick(&lib, &mut world, &cancel_held, &mut VmSubsystems::default())
            .unwrap();
    }
    assert_eq!(world.globals.number(0), 11);
    assert_eq!(world.globals.number(1), 8);

    // #316 Serde round-trip & legacy JSON missing `button_hold_ticks`.
    let json = serde_json::to_string(&vm).unwrap();
    let legacy = json.replace(",\"button_hold_ticks\":[0,7]", "");
    let restored: Vm = serde_json::from_str(&legacy).unwrap();
    assert_eq!(restored.button_hold_ticks, [0, 0]);
}
