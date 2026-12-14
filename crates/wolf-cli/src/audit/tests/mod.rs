use super::*;
use wolf_data::{MoveData, Span, WolfString};

fn ws(s: &str) -> WolfString {
    WolfString::from_raw(
        s.as_bytes().to_vec(),
        Span::new(0, s.len()),
        TextEncoding::Utf8,
        true,
    )
}

fn cmd(opcode: u32, args: Vec<i32>, strings: Vec<&str>, movement: Option<MoveData>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        indent: 0,
        args,
        strings: strings.into_iter().map(ws).collect(),
        extension: None,
        movement: movement.map(Box::new),
        terminator: 0,
    }
}

fn pic150(variant: i32, text: &str) -> RawCommand {
    cmd(
        150,
        vec![variant << 4, 10, 0, 1, 1, 0, 255, 0, 0, 100, 0],
        vec![text],
        None,
    )
}

mod suite_01;
mod suite_02;
mod suite_03;
