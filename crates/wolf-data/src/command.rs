use serde::{Deserialize, Serialize};

use crate::encoding::WolfString;
use crate::error::Result;
use crate::reader::{Reader, Span};

/// One step inside a WOLF event or command movement route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCommand {
    pub span: Span,
    pub opcode: u8,
    pub args: Vec<i32>,
}

/// Movement route payload attached to Move commands (`opcode == 201` or `terminator == 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveData {
    pub unknown: [u8; 5],
    pub flags: u8,
    pub routes: Vec<RouteCommand>,
}

/// Normalized WOLF 2.x / 3.x event command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCommand {
    pub span: Span,
    pub opcode: u32,
    pub args: Vec<i32>,
    pub indent: u8,
    pub strings: Vec<WolfString>,
    pub terminator: u8,
    pub movement: Option<Box<MoveData>>,
    /// WOLF 3.5x trailing extension bytes (`Map` v103+ and `CommonEvent` 0x93 / 0xCC).
    /// `None` on WOLF 2.x and pre-3.5x formats.
    pub extension: Option<Box<[u8]>>,
}

/// Parse a single WOLF movement route command.
pub(crate) fn parse_route_command(r: &mut Reader<'_>) -> Result<RouteCommand> {
    let start = r.pos();
    let opcode = r.u8()?;
    let count = usize::from(r.u8()?);
    let mut args = r.vec_capacity(count, 4)?;
    for _ in 0..count {
        args.push(r.i32()?);
    }
    r.expect(&[0x01, 0x00])?;
    Ok(RouteCommand {
        span: r.span(start),
        opcode,
        args,
    })
}

/// Parse a single WOLF event command.
///
/// `has_extension` must be `true` for WOLF 3.5x (`Map` version >= 103, `CommonEvent`
/// version `0x93` / `0xCC`) and `false` for WOLF 2.x and pre-3.5x formats.
pub(crate) fn parse_command(r: &mut Reader<'_>, has_extension: bool) -> Result<RawCommand> {
    let start = r.pos();
    let words = usize::from(r.u8()?);
    if words == 0 {
        return Err(r.error("zero command word count"));
    }
    let opcode = r.u32()?;
    let mut args = r.vec_capacity(words - 1, 4)?;
    for _ in 1..words {
        args.push(r.i32()?);
    }
    let indent = r.u8()?;
    let string_count = usize::from(r.u8()?);
    let mut strings = r.vec_capacity(string_count, 4)?;
    for _ in 0..string_count {
        strings.push(r.string()?);
    }
    let terminator = r.u8()?;
    let movement = if terminator == 1 || (terminator == 0 && opcode == 201) {
        let raw_unknown = r.take(5)?;
        let unknown = [
            raw_unknown[0],
            raw_unknown[1],
            raw_unknown[2],
            raw_unknown[3],
            raw_unknown[4],
        ];
        let flags = r.u8()?;
        let routes = r.vector(4, parse_route_command)?;
        Some(Box::new(MoveData {
            unknown,
            flags,
            routes,
        }))
    } else if terminator == 0 {
        None
    } else {
        return Err(r.error(format!("unexpected command terminator 0x{terminator:02x}")));
    };

    let extension = if has_extension {
        let ext_len = usize::from(r.u8()?);
        Some(r.blob(ext_len)?.into_boxed_slice())
    } else {
        None
    };

    Ok(RawCommand {
        span: r.span(start),
        opcode,
        args,
        indent,
        strings,
        terminator,
        movement,
        extension,
    })
}

/// Return a human-readable WOLF command name for known opcodes (useful for corpus reports).
pub fn opcode_name(opcode: u32) -> Option<&'static str> {
    match opcode {
        0 => Some("Blank"),
        99 => Some("Checkpoint"),
        101 => Some("Message"),
        102 => Some("Choices"),
        103 => Some("Comment"),
        104 => Some("ForceStopChoice"),
        105 => Some("ForceStopMessage"),
        106 => Some("DebugMessage"),
        107 => Some("ClearDebugText"),
        111 => Some("VariableCondition"),
        112 => Some("StringCondition"),
        121 => Some("SetVariable"),
        122 => Some("SetString"),
        123 => Some("InputKey"),
        124 => Some("SetVariableEx"),
        125 => Some("AutoInput"),
        126 => Some("BanInput"),
        130 => Some("Teleport"),
        140 => Some("Sound"),
        150 => Some("Picture"),
        151 => Some("ChangeColor"),
        160 => Some("SetTransition"),
        161 => Some("PrepareTransition"),
        162 => Some("ExecuteTransition"),
        170 => Some("StartLoop"),
        171 => Some("BreakLoop"),
        172 => Some("BreakEvent"),
        173 => Some("EraseEvent"),
        174 => Some("ReturnToTitle"),
        175 => Some("EndGame"),
        176 => Some("StartLoop2"),
        177 => Some("StopNonPic"),
        178 => Some("ResumeNonPic"),
        179 => Some("LoopTimes"),
        180 => Some("Wait"),
        201 => Some("Move"),
        202 => Some("WaitForMove"),
        210 => Some("CommonEvent"),
        211 => Some("CommonEventReserve"),
        212 => Some("SetLabel"),
        213 => Some("JumpLabel"),
        220 => Some("SaveLoad"),
        221 => Some("LoadGame"),
        222 => Some("SaveGame"),
        230 => Some("MoveDuringEventOn"),
        231 => Some("MoveDuringEventOff"),
        240 => Some("Chip"),
        241 => Some("ChipSet"),
        242 => Some("ChipOverwrite"),
        250 => Some("Database"),
        251 => Some("ImportDatabase"),
        252 => Some("DatabaseRowOp"),
        255 => Some("XyArray"),
        256 => Some("XyArrayCsv"),
        257 => Some("XyArrayRowOp"),
        260 => Some("HttpDownload"),
        270 => Some("Party"),
        280 => Some("MapEffect"),
        281 => Some("ScrollScreen"),
        290 => Some("Effect"),
        300 => Some("CommonEventByName"),
        401 => Some("ChoiceCase"),
        402 => Some("SpecialChoiceCase"),
        420 => Some("ElseCase"),
        421 => Some("CancelCase"),
        498 => Some("LoopEnd"),
        499 => Some("BranchEnd"),
        1000 => Some("ProFeature"),
        _ => None,
    }
}
