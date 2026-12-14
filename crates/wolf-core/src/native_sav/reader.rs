//! Bounds-checked binary cursor for decrypted native WOLF `.sav` payloads.

use wolf_data::{Span, TextEncoding, WolfString, decode_bytes};

const MAX_SAV_COUNT: usize = 2_000_000;

pub(super) struct SavReader<'a> {
    data: &'a [u8],
    pub(super) pos: usize,
    is_utf8: bool,
}

impl<'a> SavReader<'a> {
    pub(super) const fn new(data: &'a [u8], is_utf8: bool) -> Self {
        Self {
            data,
            pos: 0,
            is_utf8,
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

    fn decode_str_bytes(&self, raw: &[u8]) -> String {
        let mut trimmed = raw;
        while let Some((&0, rest)) = trimmed.split_last() {
            trimmed = rest;
        }
        let enc = if self.is_utf8 {
            TextEncoding::Utf8
        } else {
            TextEncoding::Cp932
        };
        decode_bytes(trimmed, enc, self.is_utf8).0
    }

    pub(super) fn str_u32(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        Some(self.decode_str_bytes(b))
    }

    pub(super) fn wolf_str_u32(&mut self) -> Option<WolfString> {
        let start = self.pos;
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        let enc = if self.is_utf8 {
            TextEncoding::Utf8
        } else {
            TextEncoding::Cp932
        };
        Some(WolfString::from_raw(
            b.to_vec(),
            Span::new(start, self.pos),
            enc,
            self.is_utf8,
        ))
    }

    pub(super) fn str_u16(&mut self) -> Option<String> {
        let raw = self.i16()?;
        let n = usize::try_from(raw).ok()?;
        let b = self.take(n)?;
        Some(self.decode_str_bytes(b))
    }

    pub(super) fn str_versioned(&mut self, sver: u16) -> Option<String> {
        if sver < 111 {
            self.str_u16()
        } else {
            self.str_u32()
        }
    }
}
