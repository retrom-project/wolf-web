//! Bounds-checked binary cursor and mixed-encoding string/path decoder for decrypted
//! native WOLF `.sav` payloads.

use crate::host::AssetHost;
use wolf_data::{Span, TextEncoding, WolfString, decode_bytes};

const MAX_SAV_COUNT: usize = 2_000_000;

/// Lossless raw byte string from a native WOLF `.sav` asset path or picture text field.
///
/// Localized WOLF 2.x `.sav` files commonly mix encodings inside a single save: narrative
/// strings and titles use the localized game's `effective_encoding` (e.g. GBK / Big5), while
/// asset filenames (`CharaChip/...`, `BGM/...`, `Picture/...`) remain Shift_JIS/CP932 bytes.
/// Preserving raw bytes avoids lossy `U+FFFD` replacement before VFS candidate lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeSavPath {
    pub raw: Vec<u8>,
    pub is_utf8: bool,
}

impl NativeSavPath {
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw
    }

    /// Decodes a native picture text payload with `text_encoding`, translating WOLF 2.x/3.x
    /// compiled `\x01<len><op>...` binary rich-text packets (`GamePro.exe` `0x95e050..0x95f480`)
    /// back into standard WOLF rich-text escapes (`\c[n]`, `\f[n]`, `\E`, `\-[n]`, `\font[n]`,
    /// `<C>`, etc.) before decoding the surrounding MBCS/UTF-8 text.
    pub fn decode_picture_text(&self, text_encoding: TextEncoding) -> String {
        if self.raw.is_empty() {
            return String::new();
        }
        let mut cleaned = Vec::with_capacity(self.raw.len() + 16);
        let mut i = 0usize;
        while i < self.raw.len() {
            let b = self.raw[i];
            if b == 0x01 && i + 1 < self.raw.len() {
                let tag_len = usize::from(self.raw[i + 1]);
                if tag_len >= 2 && i + 1 + tag_len <= self.raw.len() {
                    let packet = &self.raw[i + 2..i + 1 + tag_len];
                    if let Some(advance) =
                        decode_compiled_richtext_packet(tag_len, packet, &mut cleaned)
                    {
                        i += advance;
                        continue;
                    }
                    i += 1 + tag_len;
                    continue;
                }
            }
            if b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t') {
                i += 1;
                continue;
            }
            cleaned.push(b);
            i += 1;
        }
        let enc = if self.is_utf8 {
            TextEncoding::Utf8
        } else if matches!(text_encoding, TextEncoding::Utf8) {
            TextEncoding::Auto
        } else {
            text_encoding
        };
        decode_bytes(&cleaned, enc, self.is_utf8).0
    }

    /// Resolves this raw asset path against `assets` (if provided) using lossless encoding
    /// candidates so Shift_JIS asset names inside GBK/Big5 `.sav` files (and vice versa)
    /// resolve without mojibake or `U+FFFD` loss.
    pub fn resolve_asset(
        &self,
        text_encoding: TextEncoding,
        assets: Option<&dyn AssetHost>,
    ) -> String {
        if self.raw.is_empty() {
            return String::new();
        }
        if self.is_utf8 {
            let (decoded, _, _) = decode_bytes(&self.raw, TextEncoding::Auto, true);
            return normalize_sav_asset_slashes(&decoded);
        }
        let mut order: Vec<TextEncoding> = Vec::with_capacity(5);
        order.push(TextEncoding::Cp932);
        if !matches!(text_encoding, TextEncoding::Auto | TextEncoding::Cp932) {
            order.push(text_encoding);
        }
        for fallback in [TextEncoding::Gbk, TextEncoding::Big5, TextEncoding::Utf8] {
            if !order.contains(&fallback) {
                order.push(fallback);
            }
        }

        let mut candidates: Vec<String> = Vec::with_capacity(order.len());
        for enc in order {
            let (decoded, _, had_errors) = decode_bytes(&self.raw, enc, enc == TextEncoding::Utf8);
            if !had_errors {
                let norm = normalize_sav_asset_slashes(&decoded);
                if !norm.is_empty() && !candidates.contains(&norm) {
                    candidates.push(norm);
                }
            }
        }

        if let Some(host) = assets {
            for cand in &candidates {
                if host.exists(cand) {
                    return cand.clone();
                }
            }
        }
        if let Some(first) = candidates.into_iter().next() {
            return first;
        }
        let (fallback, _, _) = decode_bytes(&self.raw, text_encoding, false);
        normalize_sav_asset_slashes(&fallback)
    }
}

fn normalize_sav_asset_slashes(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let trimmed = trimmed.trim_start_matches("./");
    trimmed.to_owned()
}

fn push_bracket_tag(out: &mut Vec<u8>, prefix: &str, value: i32) {
    use std::io::Write;
    let _ = write!(out, "{prefix}[{value}]");
}

fn decode_u12_2b(b3: u8, b4: u8) -> Option<i32> {
    if b3 < 0x0E || b4 < 0x0E {
        return None;
    }
    Some(((i32::from(b3) - 0x0E) << 6) + (i32::from(b4) - 0x0E))
}

fn decode_u18_3b(b3: u8, b4: u8, b5: u8) -> Option<i32> {
    if b3 < 0x0E || b4 < 0x0E || b5 < 0x0E {
        return None;
    }
    Some(((i32::from(b3) - 0x0E) << 12) + ((i32::from(b4) - 0x0E) << 6) + (i32::from(b5) - 0x0E))
}

/// Translates a WOLF compiled binary rich-text packet (`0x01 <tag_len> <packet...>`) back into
/// ASCII WOLF escape markup, matching `GamePro.exe` `0x95e050..0x95f480`.
///
/// Returns `Some(bytes_consumed)` including the leading `[0x01, tag_len]` bytes, or `None`
/// to fall back to stripping the full `1 + tag_len` packet.
fn decode_compiled_richtext_packet(
    tag_len: usize,
    packet: &[u8],
    out: &mut Vec<u8>,
) -> Option<usize> {
    let op = *packet.first()?;
    match tag_len {
        2 => {
            if op == 0x00 {
                // `GamePro.exe` `0x95e0ed`: strip the 2-byte `[0x01, 0x02]` prefix only.
                return Some(2);
            }
            let text = match op {
                0x01 => "\\\\",
                0x05 => "\\E",
                0x06 => "\\N",
                0x09 => "\\r[",
                0x0B => "\\<",
                0x0E => "\\.",
                0x0F => "\\!",
                0x10 => "\\^",
                0x13 => "<L>",
                0x14 => "<C>",
                0x15 => "<R>",
                0x17 => "\\img[",
                0x1A => "\\A+",
                0x1B => "\\A-",
                0x20 => "\\>",
                0x22 => "\\imgS[",
                0x28 => "\\sh+",
                0x29 => "\\sh-",
                0x2A => "\\se[",
                _ => return None,
            };
            out.extend_from_slice(text.as_bytes());
            Some(3)
        }
        3 => {
            if op == 0x07 {
                let arg = *packet.get(1)?;
                push_bracket_tag(out, "\\-", i32::from(arg) - 0x78);
                return Some(4);
            }
            None
        }
        4 => {
            let b3 = *packet.get(1)?;
            let b4 = *packet.get(2)?;
            match op {
                0x03 if b3 >= 0x0E => {
                    // Legacy 1-digit `\f[n]` packet (`01 04 03 <b3> 01`).
                    push_bracket_tag(out, "\\f", i32::from(b3) - 0x0E);
                    Some(5)
                }
                0x11 if b3 >= 0x0E => {
                    push_bracket_tag(out, "\\font", i32::from(b3) - 0x0E);
                    Some(5)
                }
                0x12 => {
                    let val = decode_u12_2b(b3, b4)? - 1000;
                    push_bracket_tag(out, "\\space", val);
                    Some(5)
                }
                _ => None,
            }
        }
        5 => {
            let b3 = *packet.get(1)?;
            let b4 = *packet.get(2)?;
            let b5 = *packet.get(3)?;
            match op {
                0x03 => push_bracket_tag(out, "\\f", decode_u12_2b(b3, b4)?),
                0x04 => push_bracket_tag(out, "\\m", decode_u12_2b(b3, b4)?),
                0x16 => push_bracket_tag(out, "\\i", decode_u18_3b(b3, b4, b5)?),
                0x18 => push_bracket_tag(out, "\\mx", decode_u12_2b(b3, b4)? - 5000),
                0x19 => push_bracket_tag(out, "\\my", decode_u12_2b(b3, b4)? - 5000),
                0x1D => push_bracket_tag(out, "\\ax", decode_u12_2b(b3, b4)? - 5000),
                0x1E => push_bracket_tag(out, "\\ay", decode_u12_2b(b3, b4)? - 5000),
                0x1F => push_bracket_tag(out, "\\iS", decode_u18_3b(b3, b4, b5)?),
                0x21 => push_bracket_tag(out, "\\cE", decode_u18_3b(b3, b4, b5)? - 1),
                0x23 => push_bracket_tag(out, "\\wE", decode_u12_2b(b3, b4)?),
                0x24 => push_bracket_tag(out, "\\cS", decode_u18_3b(b3, b4, b5)? - 1),
                0x25 => push_bracket_tag(out, "\\isize", decode_u18_3b(b3, b4, b5)?),
                0x26 => push_bracket_tag(out, "\\bx", decode_u12_2b(b3, b4)? - 5000),
                0x27 => push_bracket_tag(out, "\\f+", decode_u12_2b(b3, b4)? - 5000),
                0x2B => push_bracket_tag(out, "\\cR", decode_u18_3b(b3, b4, b5)?),
                0x2C => push_bracket_tag(out, "\\fR", decode_u12_2b(b3, b4)?),
                _ => return None,
            }
            Some(6)
        }
        6 => {
            let b3 = *packet.get(1)?;
            let b4 = *packet.get(2)?;
            let b5 = *packet.get(3)?;
            let val = decode_u18_3b(b3, b4, b5)?;
            match op {
                0x02 => push_bracket_tag(out, "\\c", val),
                0x0C => push_bracket_tag(out, "\\sp", val),
                _ => return None,
            }
            Some(7)
        }
        _ => None,
    }
}

pub(super) struct SavReader<'a> {
    data: &'a [u8],
    pub(super) pos: usize,
    is_utf8: bool,
    text_encoding: TextEncoding,
}

impl<'a> SavReader<'a> {
    pub(super) const fn new(data: &'a [u8], is_utf8: bool, text_encoding: TextEncoding) -> Self {
        Self {
            data,
            pos: 0,
            is_utf8,
            text_encoding,
        }
    }

    pub(super) const fn is_utf8(&self) -> bool {
        self.is_utf8
    }

    fn effective_text_encoding(&self) -> TextEncoding {
        if self.is_utf8 {
            TextEncoding::Utf8
        } else if matches!(self.text_encoding, TextEncoding::Utf8) {
            // A UTF-8 WOLF 3.x title reading a legacy non-UTF-8 `.sav` (e.g. migrated
            // `SaveData99.sav`) must never force UTF-8 decoding onto MBCS bytes.
            TextEncoding::Auto
        } else {
            self.text_encoding
        }
    }

    pub(super) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    pub(super) fn skip(&mut self, n: usize) -> Option<()> {
        let _ = self.take(n)?;
        Some(())
    }

    pub(super) fn skip_if(&mut self, cond: bool, n: usize) -> Option<()> {
        if cond {
            self.skip(n)?;
        }
        Some(())
    }

    pub(super) fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub(super) fn i8(&mut self) -> Option<i8> {
        Some(self.u8()? as i8)
    }

    pub(super) fn u16(&mut self) -> Option<u16> {
        let b = self.take(2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }

    pub(super) fn i16(&mut self) -> Option<i16> {
        Some(self.u16()? as i16)
    }

    pub(super) fn u32(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(super) fn i32(&mut self) -> Option<i32> {
        Some(self.u32()? as i32)
    }

    pub(super) fn peek_i32(&self) -> Option<i32> {
        let end = self.pos.checked_add(4)?;
        let b = self.data.get(self.pos..end)?;
        Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(super) fn count_i32(&mut self) -> Option<usize> {
        let raw = self.i32()?;
        let n = usize::try_from(raw).ok()?;
        (n <= MAX_SAV_COUNT).then_some(n)
    }

    pub(super) fn count_u32(&mut self) -> Option<usize> {
        let n = self.u32()? as usize;
        (n <= MAX_SAV_COUNT).then_some(n)
    }

    fn trim_nuls(mut raw: &[u8]) -> &[u8] {
        while let Some((&0, rest)) = raw.split_last() {
            raw = rest;
        }
        raw
    }

    fn decode_str_bytes(&self, raw: &[u8]) -> String {
        let trimmed = Self::trim_nuls(raw);
        decode_bytes(trimmed, self.effective_text_encoding(), self.is_utf8).0
    }

    pub(super) fn str_u32(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        Some(self.decode_str_bytes(b))
    }

    pub(super) fn path_u32(&mut self) -> Option<NativeSavPath> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        Some(NativeSavPath {
            raw: Self::trim_nuls(b).to_vec(),
            is_utf8: self.is_utf8,
        })
    }

    pub(super) fn wolf_str_u32(&mut self) -> Option<WolfString> {
        let start = self.pos;
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        Some(WolfString::from_raw(
            b.to_vec(),
            Span::new(start, self.pos),
            self.effective_text_encoding(),
            self.is_utf8,
        ))
    }

    pub(super) fn str_u16(&mut self) -> Option<String> {
        let raw = self.i16()?;
        let n = usize::try_from(raw).ok()?;
        let b = self.take(n)?;
        Some(self.decode_str_bytes(b))
    }

    pub(super) fn path_u16(&mut self) -> Option<NativeSavPath> {
        let raw = self.i16()?;
        let n = usize::try_from(raw).ok()?;
        let b = self.take(n)?;
        Some(NativeSavPath {
            raw: Self::trim_nuls(b).to_vec(),
            is_utf8: self.is_utf8,
        })
    }

    pub(super) fn str_versioned(&mut self, sver: u16) -> Option<String> {
        if sver < 111 {
            self.str_u16()
        } else {
            self.str_u32()
        }
    }
}
