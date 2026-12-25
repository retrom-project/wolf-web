use super::*;
use crate::arithmetic::DatabaseKind;
use crate::host::{ExecutionMode, InMemorySaveStore};
use wolf_data::{
    Database, DatabaseProject, DatabaseProjectField, DatabaseProjectType, DatabaseRow,
    DatabaseType, RawCommand, Span, TextEncoding, WolfString,
};

fn raw_cmd(opcode: u32, args: Vec<i32>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    }
}

fn make_snapshot(identity: &str, v5: i32, s2: &str) -> EngineSnapshot {
    let mut world = WorldState::new();
    world.globals.set_number(5, v5);
    world.globals.set_string(2, s2.to_owned()).unwrap();
    world.commons.set_number(100, 777);
    EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: identity.to_owned(),
            origin: SaveOrigin::WolfWeb,
            sav_title: None,
            map_id: 3,
            tick_count: 1200,
            player_tile: [4, 5],
            variable_patch_only: false,
        },
        world,
        vm: Vm::default(),
        scene: None,
        pictures: PictureManager::new(320, 240).unwrap(),
        audio: AudioController::new(),
    }
}

fn make_utf8_wolf_string(s: &str) -> WolfString {
    WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    }
}

fn build_large_test_cdb_and_project() -> (Database, DatabaseProject) {
    let ws = make_utf8_wolf_string;
    // Table 0: 400 rows x 60 ints (trailing 0s) x 16 strings (mostly empty), modified after boot
    let mut t0_fields = Vec::with_capacity(76);
    for i in 0..60 {
        t0_fields.push(1000 + i);
    }
    for i in 0..16 {
        t0_fields.push(2000 + i);
    }
    let mut t0_rows = Vec::with_capacity(400);
    for r in 0..400 {
        let mut ints = vec![0i32; 60];
        ints[6] = -1;
        ints[10] = -1;
        ints[20] = 100;
        ints[21] = 100;
        let mut strs = vec![ws(""); 16];
        if r == 0 {
            strs[0] = ws("card/chain.png");
        }
        t0_rows.push(DatabaseRow {
            span: Span::new(0, 0),
            integers: ints,
            strings: strs,
        });
    }
    let t0 = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: t0_fields,
        rows: t0_rows,
    };

    // Table 1: 100 unmodified rows (rows == initial_rows -> initial_rows omitted on wire)
    let t1_rows: Vec<DatabaseRow> = (0..100)
        .map(|r| DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![r, r * 2, 0, 0, 0, 0],
            strings: vec![ws("item"), ws(""), ws(""), ws("")],
        })
        .collect();
    let t1 = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![1000, 1001, 1002, 1003, 1004, 1005, 2000, 2001, 2002, 2003],
        rows: t1_rows,
    };

    // Table 2: initially empty (`initial_rows == []`), dynamically grown during play
    let t2 = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![1000, 2000],
        rows: vec![],
    };

    // Table 3: no `.project` metadata (`has_project == false`), modified then reset-tested
    let t3 = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![1000, 1001, 2000],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![77, 0],
            strings: vec![ws("BootInit")],
        }],
    };

    let cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![t0, t1, t2, t3],
        terminator: 0xC4,
    };
    let mk_field = |name: &str, default_value: i32| DatabaseProjectField {
        name: ws(name),
        field_type: 0,
        memo: ws(""),
        string_args: vec![],
        int_args: vec![],
        default_value,
    };
    let proj = DatabaseProject {
        types: vec![
            DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("Buttons"),
                description: ws(""),
                fields: (0..76)
                    .map(|i| mk_field(&format!("F{i}"), if i == 6 || i == 10 { -1 } else { 0 }))
                    .collect(),
                row_names: (0..400).map(|i| ws(&format!("Btn{i}"))).collect(),
                raw_field_type_list_size: 76,
            },
            DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("Items"),
                description: ws(""),
                fields: (0..10).map(|i| mk_field(&format!("IF{i}"), 0)).collect(),
                row_names: (0..100).map(|i| ws(&format!("It{i}"))).collect(),
                raw_field_type_list_size: 10,
            },
            DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("DynamicEmpty"),
                description: ws(""),
                fields: vec![mk_field("Val", 0), mk_field("Label", 0)],
                row_names: vec![],
                raw_field_type_list_size: 2,
            },
        ],
    };
    (cdb, proj)
}

fn populate_large_test_world(cdb: &Database, proj: &DatabaseProject) -> WorldState {
    let mut world = WorldState::new();
    world
        .databases
        .load(DatabaseKind::Mutable, cdb, Some(proj))
        .unwrap();
    // Modify Table 0 row 0 & Table 2 row 0 (grown from empty) & Table 3 row 0 (no project)
    for (type_id, field, val) in [(0, 14, 1), (2, 0, 999), (3, 0, 555)] {
        world
            .databases
            .write_mutable(
                DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id,
                    row: 0,
                    field,
                },
                DatabaseValue::Number(val),
            )
            .unwrap();
    }

    // Populate XY/XYN arrays, globals, commons, map_events, non-default & default WorldState fields
    for i in 0..50 {
        world.globals.set_number(i, i * 17);
        world.commons.set_number(100 + i, i * 3);
    }
    world.globals.set_string(1, "Heroine".into()).unwrap();
    world
        .xy_arrays_num
        .entry(0)
        .or_default()
        .entry(3)
        .or_default()
        .insert(5, 42);
    for x in 0..40_u32 {
        world
            .xy_arrays_str
            .entry("picturebook".into())
            .or_default()
            .entry(x)
            .or_default()
            .insert(0, 1);
    }
    let mut ev_slots = crate::world::Slots::new();
    ev_slots.set_number(2, 88);
    world.map_events.insert((4, 12), ev_slots);
    world.active_map_id = Some(4);
    world.default_line_spacing = 6;
    world.spacing_scale = 32;
    world.game_language_id = 1;
    world.is_utf8 = true;
    world.db_250_type_coercion = true;
    world.numpad_diagonal_enabled = false;
    world
}

fn make_large_realistic_snapshot(identity: &str) -> EngineSnapshot {
    let (cdb, proj) = build_large_test_cdb_and_project();
    let world = populate_large_test_world(&cdb, &proj);
    let mut pictures = PictureManager::new(1280, 720).unwrap();
    for id in 1..=50 {
        let show = [0, id, 0, 1, 1, 1, 255, id * 10, id * 5, 100, 0];
        pictures
            .execute(150, &show, &show, "Picture/ui_button.png", |_| {
                Ok([128, 64])
            })
            .unwrap();
    }

    EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: identity.to_owned(),
            origin: SaveOrigin::WolfWeb,
            sav_title: None,
            map_id: 4,
            tick_count: 9876,
            player_tile: [12, 34],
            variable_patch_only: false,
        },
        world,
        vm: Vm::default(),
        scene: None,
        pictures,
        audio: AudioController::new(),
    }
}

mod suite_01;
mod suite_02;
