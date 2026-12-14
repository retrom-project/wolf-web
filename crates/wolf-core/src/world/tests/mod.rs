use super::*;
use crate::host::InMemorySaveStore;
use wolf_data::{
    DatabaseProjectField, DatabaseProjectType, DatabaseRow, Span, TextEncoding, WolfString,
};

fn ws(s: &str) -> WolfString {
    WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    }
}

fn raw_cmd(opcode: u32, args: Vec<i32>, strings: Vec<&str>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

fn sample_world_with_databases() -> WorldState {
    let mut world = WorldState::new();
    let make_db = |rows: Vec<DatabaseRow>| Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![1000, 2000, 1001],
            rows,
        }],
        terminator: 0xC4,
    };
    let proj = DatabaseProject {
        types: vec![DatabaseProjectType {
            span: Span::new(0, 0),
            name: ws("Items"),
            description: ws(""),
            fields: vec![
                DatabaseProjectField {
                    name: ws("Price"),
                    field_type: 0,
                    memo: ws(""),
                    string_args: vec![],
                    int_args: vec![],
                    default_value: 77,
                },
                DatabaseProjectField {
                    name: ws("Label"),
                    field_type: 1,
                    memo: ws(""),
                    string_args: vec![],
                    int_args: vec![],
                    default_value: 0,
                },
                DatabaseProjectField {
                    name: ws("Power"),
                    field_type: 0,
                    memo: ws(""),
                    string_args: vec![],
                    int_args: vec![],
                    default_value: 5,
                },
            ],
            row_names: vec![ws("Potion"), ws("Ether")],
            raw_field_type_list_size: 3,
        }],
    };

    let user_db = make_db(vec![
        DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![100, 25],
            strings: vec![ws("Red Potion")],
        },
        DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![250, 60],
            strings: vec![ws("Blue Ether")],
        },
    ]);
    let mut_db = make_db(vec![DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![10, 2],
        strings: vec![ws("Start")],
    }]);

    // System DB with 2 types: type 0 (normal), type 1 (has 10 reserved rows per 946C00)
    let mut sys_db = make_db(vec![DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![50, 1],
        strings: vec![ws("SysRow0")],
    }]);
    sys_db.types.push(DatabaseType {
        span: Span::new(0, 0),
        tag: 100_000,
        extra: None,
        fields: vec![1000],
        rows: (0..14)
            .map(|i| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![i],
                strings: vec![],
            })
            .collect(),
    });

    world
        .databases
        .load(DatabaseKind::User, &user_db, Some(&proj))
        .unwrap();
    world
        .databases
        .load(DatabaseKind::Mutable, &mut_db, Some(&proj))
        .unwrap();
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    world
}

mod suite_01;
mod suite_02;
mod suite_03;
mod suite_04;
