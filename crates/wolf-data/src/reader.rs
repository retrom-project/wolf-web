use serde::{Deserialize, Serialize};

use crate::encoding::{TextEncoding, WolfString};
use crate::error::{DataError, Domain, Result};

/// 62-byte protection notice prepended by encrypted WOLF archives to selected BasicData members.
pub const ENCRYPTED_GUIDELINES_NOTICE: &[u8] =
    b"Extracting data from encrypted files violates the guidelines.\0";

/// Strip the optional 62-byte encrypted archive guidelines notice prefix if present.
/// Returns `(stripped_slice, had_notice)`.
pub fn strip_guidelines_notice(input: &[u8]) -> (&[u8], bool) {
    match input.strip_prefix(ENCRYPTED_GUIDELINES_NOTICE) {
        Some(rest) => (rest, true),
        None => (input, false),
    }
}

/// Byte span `[start, end)` within a file's reconstructed (or stored) byte stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(&self) -> bool {
        self.start >= self.end
    }
}

/// Resource budgets enforced during binary parsing to protect WASM and native hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub max_stored_bytes: usize,
    pub max_decoded_bytes: usize,
    pub max_ast_bytes: usize,
    pub max_string_bytes: usize,
    pub max_records: usize,
    pub max_tile_words: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_stored_bytes: 128 << 20,
            max_decoded_bytes: 128 << 20,
            max_ast_bytes: 256 << 20,
            max_string_bytes: 4 << 20,
            max_records: 1_000_000,
            max_tile_words: 16_000_000,
        }
    }
}

/// Combined parser options: resource limits plus text encoding policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ParseOptions {
    pub limits: Limits,
    pub encoding: TextEncoding,
    /// Optional project-wide dominant legacy CJK codepage (`Cp932`, `Gbk`, or `Big5`) used by
    /// `harmonize_legacy_cjk_with_hint` under `TextEncoding::Auto` so single-string maps and
    /// schema files stay byte-consistent with the rest of the project.
    #[serde(default)]
    pub cjk_hint: Option<TextEncoding>,
}

impl ParseOptions {
    pub fn with_encoding(encoding: TextEncoding) -> Self {
        Self {
            limits: Limits::default(),
            encoding,
            cjk_hint: None,
        }
    }

    pub fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            encoding: TextEncoding::Auto,
            cjk_hint: None,
        }
    }

    pub fn with_cjk_hint(mut self, cjk_hint: Option<TextEncoding>) -> Self {
        self.cjk_hint = match cjk_hint {
            Some(enc @ (TextEncoding::Cp932 | TextEncoding::Gbk | TextEncoding::Big5)) => Some(enc),
            _ => None,
        };
        self
    }
}

/// Parsed AST value paired with its prefix-preserving reconstructed byte stream.
#[derive(Debug, Clone)]
pub struct Parsed<T> {
    pub value: T,
    pub reconstructed: Vec<u8>,
}

/// Bounded cursor over a byte slice with explicit memory, record, and string budgets.
pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    domain: Domain,
    limits: &'a Limits,
    encoding: TextEncoding,
    file_is_utf8: bool,
    owned_bytes: usize,
}

impl<'a> Reader<'a> {
    pub fn new(
        bytes: &'a [u8],
        pos: usize,
        domain: Domain,
        limits: &'a Limits,
        encoding: TextEncoding,
        file_is_utf8: bool,
    ) -> Result<Self> {
        if pos > bytes.len() {
            return Err(DataError::Truncated {
                offset: bytes.len(),
                domain,
                needed: pos - bytes.len(),
                remaining: 0,
            });
        }
        Ok(Self {
            bytes,
            pos,
            domain,
            limits,
            encoding,
            file_is_utf8,
            owned_bytes: 0,
        })
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn domain(&self) -> Domain {
        self.domain
    }

    pub fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub fn span(&self, start: usize) -> Span {
        Span {
            start,
            end: self.pos,
        }
    }

    pub fn file_is_utf8(&self) -> bool {
        self.file_is_utf8
    }

    pub fn set_file_is_utf8(&mut self, is_utf8: bool) {
        self.file_is_utf8 = is_utf8;
    }

    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    pub fn error(&self, message: impl Into<String>) -> DataError {
        DataError::parse(self.pos, self.domain, message)
    }

    pub fn peek(&self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        self.bytes.get(self.pos..end)
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let remaining = self.remaining();
        if n > remaining {
            return Err(DataError::Truncated {
                offset: self.pos,
                domain: self.domain,
                needed: n,
                remaining,
            });
        }
        let end = self.pos + n;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn expect(&mut self, expected: &[u8]) -> Result<()> {
        let start = self.pos;
        let actual = self.take(expected.len())?;
        if actual != expected {
            return Err(DataError::parse(
                start,
                self.domain,
                format!("expected marker {expected:02x?}, got {actual:02x?}"),
            ));
        }
        Ok(())
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn i16(&mut self) -> Result<i16> {
        let b = self.take(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn i32(&mut self) -> Result<i32> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn count(&mut self) -> Result<usize> {
        let pos = self.pos;
        let raw = self.u32()?;
        let n = usize::try_from(raw).map_err(|_| DataError::BudgetExceeded {
            offset: pos,
            domain: self.domain,
            kind: "record_count",
            actual: usize::MAX,
            limit: self.limits.max_records,
        })?;
        if n > self.limits.max_records {
            return Err(DataError::BudgetExceeded {
                offset: pos,
                domain: self.domain,
                kind: "record_count",
                actual: n,
                limit: self.limits.max_records,
            });
        }
        Ok(n)
    }

    pub fn charge(&mut self, n: usize) -> Result<()> {
        let next = self
            .owned_bytes
            .checked_add(n)
            .ok_or(DataError::BudgetExceeded {
                offset: self.pos,
                domain: self.domain,
                kind: "ast_bytes",
                actual: usize::MAX,
                limit: self.limits.max_ast_bytes,
            })?;
        if next > self.limits.max_ast_bytes {
            return Err(DataError::BudgetExceeded {
                offset: self.pos,
                domain: self.domain,
                kind: "ast_bytes",
                actual: next,
                limit: self.limits.max_ast_bytes,
            });
        }
        self.owned_bytes = next;
        Ok(())
    }

    pub fn vec_capacity<T>(&mut self, n: usize, min_stored_per_item: usize) -> Result<Vec<T>> {
        let min_bytes = n
            .checked_mul(min_stored_per_item)
            .ok_or_else(|| DataError::Truncated {
                offset: self.pos,
                domain: self.domain,
                needed: usize::MAX,
                remaining: self.remaining(),
            })?;
        if min_bytes > self.remaining() {
            return Err(DataError::Truncated {
                offset: self.pos,
                domain: self.domain,
                needed: min_bytes,
                remaining: self.remaining(),
            });
        }
        let alloc_bytes = n
            .checked_mul(size_of::<T>())
            .ok_or(DataError::BudgetExceeded {
                offset: self.pos,
                domain: self.domain,
                kind: "ast_bytes",
                actual: usize::MAX,
                limit: self.limits.max_ast_bytes,
            })?;
        self.charge(alloc_bytes)?;

        let mut out = Vec::new();
        out.try_reserve_exact(n)
            .map_err(|_| DataError::parse(self.pos, self.domain, "vector allocation failed"))?;
        Ok(out)
    }

    pub fn vector<T>(
        &mut self,
        min_stored_per_item: usize,
        mut parse: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let n = self.count()?;
        let mut out = self.vec_capacity(n, min_stored_per_item)?;
        for _ in 0..n {
            out.push(parse(self)?);
        }
        Ok(out)
    }

    pub fn blob(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut out = self.vec_capacity(n, 1)?;
        out.extend_from_slice(self.take(n)?);
        Ok(out)
    }

    /// Read a length-prefixed raw byte array (`u32` length followed by `length` bytes).
    pub fn byte_array(&mut self) -> Result<Vec<u8>> {
        let pos = self.pos;
        let n = usize::try_from(self.u32()?).map_err(|_| DataError::BudgetExceeded {
            offset: pos,
            domain: self.domain,
            kind: "string_bytes",
            actual: usize::MAX,
            limit: self.limits.max_string_bytes,
        })?;
        if n > self.limits.max_string_bytes {
            return Err(DataError::BudgetExceeded {
                offset: pos,
                domain: self.domain,
                kind: "string_bytes",
                actual: n,
                limit: self.limits.max_string_bytes,
            });
        }
        self.blob(n)
    }

    /// Read a length-prefixed WOLF string (`u32` byte length + NUL-terminated bytes).
    ///
    /// Decodes according to `self.encoding` and `self.file_is_utf8` without requiring
    /// strict UTF-8 for WOLF 2.x files.
    pub fn string(&mut self) -> Result<WolfString> {
        let start = self.pos;
        let n = usize::try_from(self.u32()?).map_err(|_| DataError::BudgetExceeded {
            offset: start,
            domain: self.domain,
            kind: "string_bytes",
            actual: usize::MAX,
            limit: self.limits.max_string_bytes,
        })?;
        if n > self.limits.max_string_bytes {
            return Err(DataError::BudgetExceeded {
                offset: start,
                domain: self.domain,
                kind: "string_bytes",
                actual: n,
                limit: self.limits.max_string_bytes,
            });
        }
        if n == 0 {
            let resolved = if self.encoding == TextEncoding::Auto {
                if self.file_is_utf8 {
                    TextEncoding::Utf8
                } else {
                    TextEncoding::Cp932
                }
            } else {
                self.encoding
            };
            return Ok(WolfString::empty(self.span(start), resolved));
        }
        let raw = self.blob(n)?;
        if raw.last() != Some(&0) {
            return Err(DataError::parse(
                start,
                self.domain,
                "string missing NUL terminator",
            ));
        }
        let s = WolfString::from_raw(raw, self.span(start), self.encoding, self.file_is_utf8);
        self.charge(s.text.len())?;
        Ok(s)
    }

    pub fn eof(&self) -> Result<()> {
        let remaining = self.remaining();
        if remaining != 0 {
            return Err(DataError::TrailingBytes {
                offset: self.pos,
                domain: self.domain,
                remaining,
            });
        }
        Ok(())
    }
}

/// Validate that stored input fits within `limits.max_stored_bytes` before stripping notice.
pub(crate) fn check_stored_limit(input: &[u8], limits: &Limits) -> Result<()> {
    if input.len() > limits.max_stored_bytes {
        return Err(DataError::BudgetExceeded {
            offset: 0,
            domain: Domain::Stored,
            kind: "stored_bytes",
            actual: input.len(),
            limit: limits.max_stored_bytes,
        });
    }
    Ok(())
}
