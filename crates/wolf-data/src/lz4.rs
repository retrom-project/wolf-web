use crate::encoding::TextEncoding;
use crate::error::{DataError, Domain, Result};
use crate::reader::{Limits, Reader};

/// Decode a raw LZ4 block (NOT an LZ4 frame and NOT DXArchive's custom LZ).
///
/// Enforces `expected <= cap`, verifies every literal copy and backreference offset,
/// supports overlapping matches (bytewise copy), and checks that the final output
/// length equals `expected`.
pub fn decode_block(input: &[u8], expected: usize, cap: usize) -> Result<Vec<u8>> {
    if expected > cap {
        return Err(DataError::BudgetExceeded {
            offset: 0,
            domain: Domain::Stored,
            kind: "lz4_output",
            actual: expected,
            limit: cap,
        });
    }
    if expected == 0 {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        return Err(DataError::Lz4 {
            offset: 0,
            domain: Domain::Stored,
            message: "non-empty LZ4 block for zero expected output".into(),
        });
    }

    let limits = Limits {
        max_stored_bytes: input.len(),
        max_decoded_bytes: cap,
        ..Limits::default()
    };
    let mut r = Reader::new(input, 0, Domain::Stored, &limits, TextEncoding::Utf8, true)?;

    let mut out = Vec::new();
    out.try_reserve_exact(expected)
        .map_err(|_| DataError::Lz4 {
            offset: 0,
            domain: Domain::Stored,
            message: "LZ4 output allocation failed".into(),
        })?;

    while r.remaining() != 0 {
        let token_pos = r.pos();
        let token = r.u8()?;

        let literals = read_lz4_length(&mut r, usize::from(token >> 4))?;
        if literals > expected - out.len() {
            return Err(DataError::Lz4 {
                offset: token_pos,
                domain: Domain::Stored,
                message: format!(
                    "LZ4 literal length {literals} exceeds remaining output {}",
                    expected - out.len()
                ),
            });
        }
        out.extend_from_slice(r.take(literals)?);

        // End of block: last LZ4 sequence has literals only and no match.
        if r.remaining() == 0 {
            break;
        }

        let offset_pos = r.pos();
        let offset = usize::from(r.u16()?);
        if offset == 0 || offset > out.len() {
            return Err(DataError::Lz4 {
                offset: offset_pos,
                domain: Domain::Stored,
                message: format!(
                    "LZ4 invalid match offset {offset} at output length {}",
                    out.len()
                ),
            });
        }

        let match_extra = read_lz4_length(&mut r, usize::from(token & 0x0F))?;
        let match_len = match_extra.checked_add(4).ok_or_else(|| DataError::Lz4 {
            offset: offset_pos,
            domain: Domain::Stored,
            message: "LZ4 match length overflow".into(),
        })?;
        if match_len > expected - out.len() {
            return Err(DataError::Lz4 {
                offset: offset_pos,
                domain: Domain::Stored,
                message: format!(
                    "LZ4 match length {match_len} exceeds remaining output {}",
                    expected - out.len()
                ),
            });
        }

        // Bytewise copy handles overlapping matches (offset < match_len, e.g. RLE).
        for _ in 0..match_len {
            let byte = out[out.len() - offset];
            out.push(byte);
        }
    }

    if out.len() != expected {
        return Err(DataError::Lz4 {
            offset: r.pos(),
            domain: Domain::Stored,
            message: format!(
                "LZ4 output length mismatch: decoded {}, expected {expected}",
                out.len()
            ),
        });
    }

    Ok(out)
}

fn read_lz4_length(r: &mut Reader<'_>, initial: usize) -> Result<usize> {
    let mut len = initial;
    if initial == 15 {
        loop {
            let pos = r.pos();
            let extra = r.u8()?;
            len = len
                .checked_add(usize::from(extra))
                .ok_or_else(|| DataError::Lz4 {
                    offset: pos,
                    domain: Domain::Stored,
                    message: "LZ4 extended length overflow".into(),
                })?;
            if extra != 255 {
                break;
            }
        }
    }
    Ok(len)
}

/// Reconstruct a WOLF 3.x LZ4-framed stream while preserving `&input[..prefix]`.
///
/// Framing at `prefix`:
/// - `uncompressed_size: u32` (little-endian)
/// - `compressed_size: u32` (little-endian)
/// - `compressed_block: [u8; compressed_size]` (raw LZ4 block)
pub(crate) fn reconstruct(input: &[u8], prefix: usize, limits: &Limits) -> Result<Vec<u8>> {
    if input.len() > limits.max_stored_bytes {
        return Err(DataError::BudgetExceeded {
            offset: 0,
            domain: Domain::Stored,
            kind: "stored_bytes",
            actual: input.len(),
            limit: limits.max_stored_bytes,
        });
    }

    let mut r = Reader::new(
        input,
        prefix,
        Domain::Stored,
        limits,
        TextEncoding::Utf8,
        true,
    )?;

    let size_pos = r.pos();
    let uncompressed_size = usize::try_from(r.u32()?).map_err(|_| DataError::BudgetExceeded {
        offset: size_pos,
        domain: Domain::Stored,
        kind: "decoded_bytes",
        actual: usize::MAX,
        limit: limits.max_decoded_bytes,
    })?;
    let comp_pos = r.pos();
    let compressed_size = usize::try_from(r.u32()?).map_err(|_| DataError::BudgetExceeded {
        offset: comp_pos,
        domain: Domain::Stored,
        kind: "stored_bytes",
        actual: usize::MAX,
        limit: limits.max_stored_bytes,
    })?;

    let total = prefix
        .checked_add(uncompressed_size)
        .ok_or_else(|| DataError::Lz4 {
            offset: size_pos,
            domain: Domain::Stored,
            message: "reconstructed stream length overflow".into(),
        })?;
    if total > limits.max_decoded_bytes {
        return Err(DataError::BudgetExceeded {
            offset: size_pos,
            domain: Domain::Stored,
            kind: "decoded_bytes",
            actual: total,
            limit: limits.max_decoded_bytes,
        });
    }

    let compressed_start = r.pos();
    let block = r.take(compressed_size)?;
    r.eof()?;

    let payload = decode_block(block, uncompressed_size, limits.max_decoded_bytes)
        .map_err(|err| err.shift_offset(compressed_start))?;

    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|_| DataError::Lz4 {
        offset: size_pos,
        domain: Domain::Stored,
        message: "reconstructed buffer allocation failed".into(),
    })?;
    out.extend_from_slice(&input[..prefix]);
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Encode bytes as a valid raw LZ4 block (literal-only encoding for deterministic test fixtures).
#[cfg(test)]
pub(crate) fn encode_block_literals(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if data.len() < 15 {
        out.push((data.len() as u8) << 4);
    } else {
        out.push(0xF0);
        let mut rem = data.len() - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }
    out.extend_from_slice(data);
    out
}

/// Frame a payload with WOLF's `(uncompressed_size, compressed_size, lz4_block)` header for tests.
#[cfg(test)]
pub(crate) fn pack_wolf_lz4(payload: &[u8]) -> Vec<u8> {
    let block = encode_block_literals(payload);
    let mut out = Vec::with_capacity(8 + block.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&(block.len() as u32).to_le_bytes());
    out.extend_from_slice(&block);
    out
}

#[cfg(test)]
mod tests;
