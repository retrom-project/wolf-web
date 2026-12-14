use super::*;
use crate::picture::PictureManager;
use wolf_data::{CommonMetadata, CommonTail, Span, TextEncoding, WolfString};

fn ws(s: &str) -> WolfString {
    WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    }
}

fn cmd(opcode: u32, args: Vec<i32>, indent: u8, strings: Vec<&str>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

fn common_event(
    id: u32,
    name: &str,
    cond_flags: u8,
    lhs: i32,
    rhs: i32,
    commands: Vec<RawCommand>,
    return_var: Option<i32>,
) -> CommonEvent {
    CommonEvent {
        span: Span::new(0, 0),
        id,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: cond_flags,
            encoded_lhs: lhs,
            raw_rhs: rhs,
            remaining: [0, 0],
        },
        name: ws(name),
        commands,
        metadata: CommonMetadata {
            unknown11: ws(""),
            description: ws(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: return_var.map(|rv| CommonTail {
                label: ws("ret"),
                return_var: rv,
            }),
        },
    }
}

mod suite_01;
mod suite_02;
mod suite_03;
mod suite_04;
mod suite_05;
mod suite_06;
mod suite_07;
mod suite_08;
