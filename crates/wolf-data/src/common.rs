use serde::{Deserialize, Serialize};

use crate::command::{RawCommand, parse_command};
use crate::encoding::WolfString;
use crate::error::{DataError, Domain, Result};
use crate::lz4;
use crate::reader::{
    ParseOptions, Parsed, Reader, Span, check_stored_limit, strip_guidelines_notice,
};

const COMMON_MAGIC_HEAD: &[u8; 6] = &[0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C];
const COMMON_MAGIC_TAIL: &[u8; 3] = &[0x46, 0x43, 0x00];

/// Parsed `BasicData/CommonEvent.dat` across WOLF 2.x (uncompressed) and WOLF 3.x (LZ4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonEvents {
    /// Format version byte (`0x89..=0x92` / `0xC9..=0xCB` uncompressed, `0x93` / `0xCC` LZ4 + v3.5 command extension).
    pub version: u8,
    /// `true` when header byte 6 is `0x55` (`'U'`, WOLF 3.x UTF-8); `false` for `0x00` (WOLF 2.x).
    pub is_utf8: bool,
    /// Whether the body was LZ4-compressed (`version == 0x93 || version == 0xCC`).
    pub compressed: bool,
    /// Whether the optional 62-byte encrypted guidelines notice preceded the header.
    pub had_guidelines_notice: bool,
    pub events: Vec<CommonEvent>,
    pub terminator: u8,
}

/// Decoded 11-byte CommonEvent start condition header (`unknown1: u32` + `unknown2: [u8; 7]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonCondition {
    /// Low nibble = trigger mode (`0` call-only, `1` auto, `2` parallel-if, `3` parallel-always);
    /// high nibble = comparison operator (`0..=6`).
    pub flags: u8,
    pub encoded_lhs: i32,
    pub raw_rhs: i32,
    /// Remaining two header bytes (numeric and string argument counts in editor metadata).
    pub remaining: [u8; 2],
}

impl CommonCondition {
    pub fn decode(unknown1: u32, unknown2: [u8; 7]) -> Self {
        let mut raw = [0u8; 11];
        raw[..4].copy_from_slice(&unknown1.to_le_bytes());
        raw[4..].copy_from_slice(&unknown2);
        Self {
            flags: raw[0],
            encoded_lhs: i32::from_le_bytes([raw[1], raw[2], raw[3], raw[4]]),
            raw_rhs: i32::from_le_bytes([raw[5], raw[6], raw[7], raw[8]]),
            remaining: [raw[9], raw[10]],
        }
    }

    pub fn trigger_mode(self) -> u8 {
        self.flags & 0x0F
    }

    pub fn comparison_op(self) -> u8 {
        self.flags >> 4
    }
}

/// Optional `0x92` return-value tail of a `CommonEvent` (WOLF 2.2x+ and 3.x).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonTail {
    pub label: WolfString,
    pub return_var: i32,
}

/// Editor and runtime metadata stored after a `CommonEvent`'s command list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonMetadata {
    pub unknown11: WolfString,
    pub description: WolfString,
    pub arg_names: Vec<WolfString>,
    pub arg_special_types: Vec<u8>,
    pub arg_choice_strings: Vec<Vec<WolfString>>,
    pub arg_choice_values: Vec<Vec<i32>>,
    pub unknown7: Vec<u8>,
    /// 100 common-self variable names (`cself0..cself99`).
    pub local_names: Vec<WolfString>,
    /// Section marker after `local_names` (`0x8F`/`0x90` on early 2.0x, `0x91` on 2.1x–3.x).
    pub section_tail_marker: u8,
    pub unknown9: Option<WolfString>,
    /// Final event tail marker (`0x8F`, `0x90`, `0x91`, or `0x92`).
    pub tail_marker: u8,
    pub tail: Option<CommonTail>,
}

/// One WOLF common event entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonEvent {
    pub span: Span,
    pub id: u32,
    pub unknown1: u32,
    pub unknown2: [u8; 7],
    pub condition: CommonCondition,
    pub name: WolfString,
    pub commands: Vec<RawCommand>,
    pub metadata: CommonMetadata,
}

/// Parse `BasicData/CommonEvent.dat` across WOLF 2.x (uncompressed) and WOLF 3.x (LZ4).
pub fn parse_common_events(input: &[u8], options: &ParseOptions) -> Result<Parsed<CommonEvents>> {
    check_stored_limit(input, &options.limits)?;
    let (stripped, had_guidelines_notice) = strip_guidelines_notice(input);

    let mut header = Reader::new(
        stripped,
        0,
        Domain::Stored,
        &options.limits,
        options.encoding,
        false,
    )?;

    header.expect(COMMON_MAGIC_HEAD)?;
    let enc_pos = header.pos();
    let enc_byte = header.u8()?;
    let is_utf8 = match enc_byte {
        0x00 => false,
        0x55 => true,
        other => {
            return Err(DataError::parse(
                enc_pos,
                Domain::Stored,
                format!(
                    "invalid CommonEvent.dat encoding flag 0x{other:02x} (expected 0x00 or 0x55)"
                ),
            ));
        }
    };
    header.expect(COMMON_MAGIC_TAIL)?;

    let ver_pos = header.pos();
    let version = header.u8()?;
    let (compressed, has_command_extension) = match version {
        0x89..=0x92 | 0xC9..=0xCB => (false, false),
        0x93 | 0xCC => (true, true),
        other => {
            return Err(DataError::parse(
                ver_pos,
                Domain::Stored,
                format!(
                    "unsupported CommonEvent.dat version 0x{other:02x} (expected 0x89..=0x93 or 0xC9..=0xCC)"
                ),
            ));
        }
    };

    let reconstructed = if compressed {
        lz4::reconstruct(stripped, 11, &options.limits)?
    } else {
        if stripped.len() > options.limits.max_decoded_bytes {
            return Err(DataError::BudgetExceeded {
                offset: 0,
                domain: Domain::Stored,
                kind: "decoded_bytes",
                actual: stripped.len(),
                limit: options.limits.max_decoded_bytes,
            });
        }
        stripped.to_vec()
    };

    let mut r = Reader::new(
        &reconstructed,
        11,
        Domain::Reconstructed,
        &options.limits,
        options.encoding,
        is_utf8,
    )?;

    let events = r.vector(64, |r| parse_common_event(r, has_command_extension))?;

    let term_pos = r.pos();
    let terminator = r.u8()?;
    if terminator < 0x89 {
        return Err(DataError::parse(
            term_pos,
            Domain::Reconstructed,
            format!("CommonEvent.dat terminator 0x{terminator:02x} is smaller than 0x89"),
        ));
    }
    r.eof()?;

    let mut ce_data = CommonEvents {
        version,
        is_utf8,
        compressed,
        had_guidelines_notice,
        events,
        terminator,
    };
    if !is_utf8 && options.encoding == crate::encoding::TextEncoding::Auto {
        let mut all_strings = Vec::new();
        for ev in &mut ce_data.events {
            all_strings.push(&mut ev.name);
            for cmd in &mut ev.commands {
                all_strings.extend(cmd.strings.iter_mut());
            }
            all_strings.push(&mut ev.metadata.unknown11);
            all_strings.push(&mut ev.metadata.description);
            all_strings.extend(ev.metadata.arg_names.iter_mut());
            for list in &mut ev.metadata.arg_choice_strings {
                all_strings.extend(list.iter_mut());
            }
            all_strings.extend(ev.metadata.local_names.iter_mut());
            if let Some(ref mut u9) = ev.metadata.unknown9 {
                all_strings.push(u9);
            }
            if let Some(ref mut tail) = ev.metadata.tail {
                all_strings.push(&mut tail.label);
            }
        }
        crate::encoding::harmonize_legacy_cjk_with_hint(all_strings, options.cjk_hint);
    }

    Ok(Parsed {
        value: ce_data,
        reconstructed,
    })
}

fn parse_common_event(r: &mut Reader<'_>, has_command_extension: bool) -> Result<CommonEvent> {
    let start = r.pos();
    r.expect(&[0x8E])?;
    let id = r.u32()?;
    let unknown1 = r.u32()?;
    let u2 = r.take(7)?;
    let unknown2 = [u2[0], u2[1], u2[2], u2[3], u2[4], u2[5], u2[6]];
    let condition = CommonCondition::decode(unknown1, unknown2);

    let name = r.string()?;
    let min_cmd_bytes = if has_command_extension { 9 } else { 8 };
    let commands = r.vector(min_cmd_bytes, |r| parse_command(r, has_command_extension))?;

    let unknown11 = r.string()?;
    let description = r.string()?;
    r.expect(&[0x8F])?;

    let arg_names = r.vector(4, Reader::string)?;
    let arg_special_count = r.count()?;
    let arg_special_types = r.blob(arg_special_count)?;
    let arg_choice_strings = r.vector(4, |r| r.vector(4, Reader::string))?;
    let arg_choice_values = r.vector(4, |r| r.vector(4, Reader::i32))?;
    // WOLF 1.x (`0x8F`, #26): 24-byte `arg_init_values` (`u32 count=5` + 5 `i32`s) is followed
    // immediately by `0x8F` with no 100 `local_names` table; WOLF 2.x+ follows those 24 bytes with
    // a 5-byte section header (`0x90` + `u32` count, total 0x1D = 29 bytes) + 100 `local_names`.
    let init_blob = r.blob(0x18)?;
    let post_init_pos = r.pos();
    let post_init_byte = r.u8()?;
    let (unknown7, local_names, section_tail_marker, unknown9, tail_marker, tail) =
        if post_init_byte == 0x8F {
            (init_blob, Vec::new(), 0x8F, None, 0x8F, None)
        } else {
            let extra = r.blob(4)?;
            let mut u7 = Vec::with_capacity(0x1D);
            u7.extend_from_slice(&init_blob);
            u7.push(post_init_byte);
            u7.extend_from_slice(&extra);
            let mut local_names = r.vec_capacity(100, 4)?;
            for _ in 0..100 {
                local_names.push(r.string()?);
            }
            let sec_pos = r.pos();
            let section_tail_marker = r.u8()?;
            let (unknown9, tail_marker, tail) = match section_tail_marker {
                0x8F | 0x90 => (None, section_tail_marker, None),
                0x91 => {
                    let u9 = r.string()?;
                    let tail_pos = r.pos();
                    let marker = r.u8()?;
                    match marker {
                        0x91 => (Some(u9), 0x91, None),
                        0x92 => {
                            let label = r.string()?;
                            let return_var = r.i32()?;
                            r.expect(&[0x92])?;
                            (Some(u9), 0x92, Some(CommonTail { label, return_var }))
                        }
                        other => {
                            return Err(DataError::parse(
                                tail_pos,
                                r.domain(),
                                format!(
                                    "unexpected CommonEvent tail marker 0x{other:02x} (expected 0x91 or 0x92)"
                                ),
                            ));
                        }
                    }
                }
                other => {
                    return Err(DataError::parse(
                        sec_pos,
                        r.domain(),
                        format!(
                            "unexpected CommonEvent section marker 0x{other:02x} (expected 0x8F, 0x90, or 0x91) after post-init 0x{post_init_byte:02x} @ 0x{post_init_pos:x}"
                        ),
                    ));
                }
            };
            (
                u7,
                local_names,
                section_tail_marker,
                unknown9,
                tail_marker,
                tail,
            )
        };

    Ok(CommonEvent {
        span: r.span(start),
        id,
        unknown1,
        unknown2,
        condition,
        name,
        commands,
        metadata: CommonMetadata {
            unknown11,
            description,
            arg_names,
            arg_special_types,
            arg_choice_strings,
            arg_choice_values,
            unknown7,
            local_names,
            section_tail_marker,
            unknown9,
            tail_marker,
            tail,
        },
    })
}
