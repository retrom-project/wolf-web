//! Little-endian binary serializer and UTF-8 / legacy MBCS string encoder for writing
//! PC native WOLF RPG Editor 2.x/3.x `.sav` payloads.

use encoding_rs::{BIG5, GBK, SHIFT_JIS, WINDOWS_1252};
use wolf_data::TextEncoding;

use super::reader::NativeSavPath;
use crate::save::SaveError;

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
    if matches!(encoding, TextEncoding::Auto) {
        let mut fallback: Option<Vec<u8>> = None;
        for enc in [SHIFT_JIS, GBK, BIG5, WINDOWS_1252] {
            let (cow, _, had_unmappable) = enc.encode(text);
            if !had_unmappable {
                return cow.into_owned();
            }
            if fallback.is_none() {
                fallback = Some(cow.into_owned());
            }
        }
        return fallback.unwrap_or_default();
    }
    let encoder = match encoding {
        TextEncoding::Gbk => GBK,
        TextEncoding::Big5 => BIG5,
        TextEncoding::Cp1252 => WINDOWS_1252,
        TextEncoding::Cp932 | TextEncoding::Auto | TextEncoding::Utf8 => SHIFT_JIS,
    };
    encoder.encode(text).0.into_owned()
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
        } else {
            let decoded = if pic_type == 1 {
                content.decode_picture_text(self.text_encoding)
            } else {
                content.resolve_asset(self.text_encoding, None)
            };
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
