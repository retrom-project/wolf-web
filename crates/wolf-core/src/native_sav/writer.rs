//! Little-endian binary serializer and UTF-8 / legacy MBCS string encoder for writing
//! PC native WOLF RPG Editor 2.x/3.x `.sav` payloads.

use encoding_rs::{BIG5, GBK, SHIFT_JIS, WINDOWS_1252};
use wolf_data::TextEncoding;

use super::reader::NativeSavPath;
use crate::save::SaveError;

fn resolve_legacy_encoding(text: &str, encoding: TextEncoding) -> &'static encoding_rs::Encoding {
    match encoding {
        TextEncoding::Gbk => GBK,
        TextEncoding::Big5 => BIG5,
        TextEncoding::Cp1252 => WINDOWS_1252,
        TextEncoding::Cp932 => SHIFT_JIS,
        TextEncoding::Auto | TextEncoding::Utf8 => {
            for enc in [SHIFT_JIS, GBK, BIG5, WINDOWS_1252] {
                if !enc.encode(text).2 {
                    return enc;
                }
            }
            SHIFT_JIS
        }
    }
}

/// Encodes a UTF-8 string into raw bytes (without trailing NUL) for a PC native `.sav`.
///
/// When `is_utf8` is `true` (header byte 6 `== 0x55`) or `encoding == TextEncoding::Utf8`,
/// preserves exact UTF-8 bytes. When `encoding` is an explicit legacy codepage (`Cp932`, `Gbk`,
/// `Big5`, `Cp1252`), encodes with that codepage. When `encoding == TextEncoding::Auto` and
/// `is_utf8 == false`, tries `Cp932` first and falls back across `Gbk`, `Big5`, and `Cp1252`
/// to avoid lossy `&#...;` replacement on localized CJK/Western strings.
pub(crate) fn encode_text_bytes(text: &str, is_utf8: bool, encoding: TextEncoding) -> Vec<u8> {
    if is_utf8 || matches!(encoding, TextEncoding::Utf8) {
        return text.as_bytes().to_vec();
    }
    resolve_legacy_encoding(text, encoding)
        .encode(text)
        .0
        .into_owned()
}

fn push_u12_2b_tag(out: &mut Vec<u8>, tag_len: u8, op: u8, val: i32, trailing_one: bool) {
    let v = val.clamp(0, 15_423) as u32;
    let hi = ((v / 64) + 0x0E) as u8;
    let lo = ((v % 64) + 0x0E) as u8;
    out.extend_from_slice(&[0x01, tag_len, op, hi, lo]);
    if trailing_one {
        out.push(0x01);
    }
}

fn push_u18_3b_tag(out: &mut Vec<u8>, tag_len: u8, op: u8, val: i32, trailing_one: bool) {
    let v = val.clamp(0, 262_143) as u32;
    let b3 = (((v >> 12) & 0x3F) + 0x0E) as u8;
    let b4 = (((v >> 6) & 0x3F) + 0x0E) as u8;
    let b5 = ((v & 0x3F) + 0x0E) as u8;
    out.extend_from_slice(&[0x01, tag_len, op, b3, b4, b5]);
    if trailing_one {
        out.push(0x01);
    }
}

fn parse_tag_int(raw: &str) -> i32 {
    let s = raw.trim_start_matches([' ', '\t', '\r', '\n']);
    let sign_len = usize::from(s.starts_with(['+', '-']));
    let digits = s[sign_len..].bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return 0;
    }
    s[..sign_len + digits].parse().unwrap_or(0)
}

fn try_compile_simple_richtext_tag(tail: &str, out: &mut Vec<u8>) -> Option<usize> {
    const SIMPLE_TAGS: &[(&str, u8)] = &[
        ("\\\\", 0x01),
        ("\\E", 0x05),
        ("\\N", 0x06),
        ("\\e", 0x06),
        ("\\r[", 0x09),
        ("\\<", 0x0B),
        ("\\.", 0x0E),
        ("\\!", 0x0F),
        ("\\^", 0x10),
        ("<L>", 0x13),
        ("<C>", 0x14),
        ("<R>", 0x15),
        ("\\imgS[", 0x22),
        ("\\img[", 0x17),
        ("\\A+", 0x1A),
        ("\\A-", 0x1B),
        ("\\>", 0x20),
        ("\\sh+", 0x28),
        ("\\sh-", 0x29),
        ("\\se[", 0x2A),
    ];
    for &(pat, op) in SIMPLE_TAGS {
        if tail.starts_with(pat) {
            out.extend_from_slice(&[0x01, 0x02, op]);
            return Some(pat.len());
        }
    }
    None
}

fn try_compile_bracket_richtext_tag(tail: &str, out: &mut Vec<u8>) -> Option<usize> {
    const PREFIXES: &[(&str, u8)] = &[
        ("\\-[", 0x07),
        ("\\font[", 0x11),
        ("\\space[", 0x12),
        ("\\f+[", 0x27),
        ("\\fR[", 0x2C),
        ("\\f[", 0x03),
        ("\\m[", 0x04),
        ("\\isize[", 0x25),
        ("\\iS[", 0x1F),
        ("\\i[", 0x16),
        ("\\mx[", 0x18),
        ("\\my[", 0x19),
        ("\\ax[", 0x1D),
        ("\\ay[", 0x1E),
        ("\\cE[", 0x21),
        ("\\wE[", 0x23),
        ("\\cS[", 0x24),
        ("\\bx[", 0x26),
        ("\\cR[", 0x2B),
        ("\\c[", 0x02),
        ("\\sp[", 0x0C),
    ];
    if !tail.starts_with('\\') {
        return None;
    }
    for &(prefix, op) in PREFIXES {
        if let Some(after) = tail.strip_prefix(prefix) {
            let close = after.find(']')?;
            let val = parse_tag_int(&after[..close]);
            match op {
                0x07 => {
                    out.extend_from_slice(&[0x01, 0x03, 0x07, (val.clamp(-100, 100) + 0x78) as u8]);
                }
                0x11 => out.extend_from_slice(&[
                    0x01,
                    0x04,
                    0x11,
                    (val.clamp(0, 63) + 0x0E) as u8,
                    0x01,
                ]),
                0x12 => push_u12_2b_tag(out, 0x04, 0x12, val.clamp(-1000, 1000) + 1000, false),
                0x03 | 0x04 | 0x23 | 0x2C => {
                    push_u12_2b_tag(out, 0x05, op, val.clamp(0, 4095), true);
                }
                0x18 | 0x19 | 0x1D | 0x1E | 0x26 | 0x27 => {
                    push_u12_2b_tag(out, 0x05, op, val.clamp(-5000, 5000) + 5000, true);
                }
                0x16 | 0x1F | 0x25 | 0x2B => {
                    push_u18_3b_tag(out, 0x05, op, val.clamp(0, 262_143), false);
                }
                0x21 | 0x24 => {
                    push_u18_3b_tag(out, 0x05, op, val.clamp(-1, 262_142) + 1, false);
                }
                0x02 | 0x0C => {
                    push_u18_3b_tag(out, 0x06, op, val.clamp(0, 262_143), true);
                }
                _ => return None,
            }
            return Some(prefix.len() + close + 1);
        }
    }
    None
}

/// Compiles WOLF rich-text escape markup (`\c[n]`, `\f[n]`, `\font[n]`, `\E`, `\N`, `\-[n]`,
/// `<C>`, `\ax[n]`, etc.) into native WOLF 2.x/3.x `0x01 <len> <op> ...` binary packets
/// (exact inverse of [`super::reader::NativeSavPath::decode_picture_text`]) so native Windows
/// `Game.exe` / `GamePro.exe` render Section 6 `pic_type == 1` text pictures with full styling.
pub(crate) fn compile_picture_text_bytes(
    source: &str,
    is_utf8: bool,
    encoding: TextEncoding,
) -> Vec<u8> {
    if source.is_empty() {
        return Vec::new();
    }
    let use_utf8 = is_utf8 || matches!(encoding, TextEncoding::Utf8);
    let legacy_enc = (!use_utf8).then(|| resolve_legacy_encoding(source, encoding));
    let flush_lit = |lit: &str, out: &mut Vec<u8>| {
        if lit.is_empty() {
            return;
        }
        if let Some(enc) = legacy_enc {
            out.extend_from_slice(&enc.encode(lit).0);
        } else {
            out.extend_from_slice(lit.as_bytes());
        }
    };

    let mut out = Vec::with_capacity(source.len() + 16);
    let mut pkt = Vec::with_capacity(8);
    let mut cursor = 0usize;
    let mut lit_start = 0usize;
    while cursor < source.len() {
        let tail = &source[cursor..];
        if tail.starts_with('\r') {
            flush_lit(&source[lit_start..cursor], &mut out);
            cursor += 1;
            lit_start = cursor;
            continue;
        }
        pkt.clear();
        let compiled = try_compile_simple_richtext_tag(tail, &mut pkt)
            .or_else(|| try_compile_bracket_richtext_tag(tail, &mut pkt));
        if let Some(consumed) = compiled {
            flush_lit(&source[lit_start..cursor], &mut out);
            out.extend_from_slice(&pkt);
            cursor += consumed;
            lit_start = cursor;
            continue;
        }
        let step = tail.chars().next().map_or(1, char::len_utf8);
        cursor += step;
    }
    flush_lit(&source[lit_start..], &mut out);
    out
}

pub(super) struct SavWriter {
    buf: Vec<u8>,
    is_utf8: bool,
    text_encoding: TextEncoding,
}

impl SavWriter {
    pub(super) fn new(is_utf8: bool, text_encoding: TextEncoding) -> Self {
        Self {
            buf: Vec::with_capacity(4096),
            is_utf8,
            text_encoding,
        }
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub(super) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub(super) fn i8(&mut self, v: i8) {
        self.buf.push(v as u8);
    }

    pub(super) fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(super) fn i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(super) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(super) fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(super) fn bytes(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub(super) fn zeros(&mut self, count: usize) {
        self.buf.resize(self.buf.len() + count, 0);
    }

    pub(super) fn encode_str(&self, text: &str) -> Vec<u8> {
        encode_text_bytes(text, self.is_utf8, self.text_encoding)
    }

    fn write_raw_cstr_u16(&mut self, raw: &[u8]) -> Result<(), SaveError> {
        let total = raw.len().checked_add(1).ok_or_else(|| {
            SaveError::CorruptSnapshot("native sav u16 string length overflow".into())
        })?;
        let len_i16 = i16::try_from(total).map_err(|_| {
            SaveError::CorruptSnapshot(format!(
                "native sav u16 string exceeds 32767 bytes ({total} bytes)"
            ))
        })?;
        self.i16(len_i16);
        self.bytes(raw);
        self.u8(0);
        Ok(())
    }

    fn write_raw_cstr_u32(&mut self, raw: &[u8]) -> Result<(), SaveError> {
        let total = raw.len().checked_add(1).ok_or_else(|| {
            SaveError::CorruptSnapshot("native sav u32 string length overflow".into())
        })?;
        let len_u32 = u32::try_from(total).map_err(|_| {
            SaveError::CorruptSnapshot(format!("native sav u32 string exceeds u32::MAX ({total})"))
        })?;
        self.u32(len_u32);
        self.bytes(raw);
        self.u8(0);
        Ok(())
    }

    pub(super) fn str_u16(&mut self, text: &str) -> Result<(), SaveError> {
        let encoded = self.encode_str(text);
        self.write_raw_cstr_u16(&encoded)
    }

    pub(super) fn str_u32(&mut self, text: &str) -> Result<(), SaveError> {
        let encoded = self.encode_str(text);
        self.write_raw_cstr_u32(&encoded)
    }

    pub(super) fn str_versioned(&mut self, sver: u16, text: &str) -> Result<(), SaveError> {
        if sver < 111 {
            self.str_u16(text)
        } else {
            self.str_u32(text)
        }
    }

    pub(super) fn path_u16(&mut self, path: &NativeSavPath) -> Result<(), SaveError> {
        if path.is_utf8 == self.is_utf8 {
            self.write_raw_cstr_u16(path.raw_bytes())
        } else {
            let decoded = path.resolve_asset(self.text_encoding, None);
            self.str_u16(&decoded)
        }
    }

    pub(super) fn path_u32(&mut self, path: &NativeSavPath) -> Result<(), SaveError> {
        if path.is_utf8 == self.is_utf8 {
            self.write_raw_cstr_u32(path.raw_bytes())
        } else {
            let decoded = path.resolve_asset(self.text_encoding, None);
            self.str_u32(&decoded)
        }
    }

    pub(super) fn pic_content(
        &mut self,
        sver: u16,
        pic_type: u8,
        content: &NativeSavPath,
    ) -> Result<(), SaveError> {
        let raw_buf;
        let bytes = if content.is_utf8 == self.is_utf8 {
            content.raw_bytes()
        } else if pic_type == 1 {
            let decoded = content.decode_picture_text(self.text_encoding);
            raw_buf = compile_picture_text_bytes(&decoded, self.is_utf8, self.text_encoding);
            &raw_buf
        } else {
            let decoded = content.resolve_asset(self.text_encoding, None);
            raw_buf = self.encode_str(&decoded);
            &raw_buf
        };
        if sver >= 160 {
            self.write_raw_cstr_u32(bytes)
        } else {
            self.write_raw_cstr_u16(bytes)
        }
    }
}
