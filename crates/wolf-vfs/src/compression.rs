//! Clean-room implementations of DXArchive LZ (LZSS with escape keycode) and
//! DXArchive Huffman (full and segmented edge compression) from the binary
//! bitstream specification, with explicit output caps and bounds checking.

use crate::error::{Result, VfsError};

/// Maximum output size permitted for a single decompression operation when not
/// otherwise constrained.
pub const DEFAULT_DECOMPRESS_CAP: usize = 256 << 20;

fn decomp_err(codec: &'static str, detail: impl Into<String>) -> VfsError {
    VfsError::Decompression {
        codec,
        detail: detail.into(),
    }
}

/// Clean-room DXArchive LZ (LZSS with escape keycode) decompressor.
///
/// Binary layout:
/// - `0..4`: `u32` little-endian uncompressed output size
/// - `4..8`: `u32` little-endian total compressed stream size (must equal `src.len()`)
/// - `8`:    `u8` escape keycode
/// - `9..`:  token stream
///   - byte != keycode -> literal byte
///   - keycode followed by keycode -> literal keycode
///   - keycode followed by `raw`:
///     - `code = if raw > keycode { raw - 1 } else { raw }`
///     - `match_len = (code >> 3)`; if `code & 0x04 != 0`, OR in `next_byte << 5`; then `+= 4`
///     - `dist_bytes = (code & 0x03) + 1` (values 1..=3; value 4 is reserved/invalid)
///     - `distance = little_endian(next dist_bytes) + 1`
///     - copy `match_len` bytes from `out.len() - distance` (supporting overlap/RLE)
pub fn decode_dx_lz(src: &[u8], cap: usize) -> Result<Vec<u8>> {
    if src.len() < 9 {
        return Err(decomp_err(
            "dx-lz",
            format!("input too short for 9-byte header ({} bytes)", src.len()),
        ));
    }

    let decoded_len = u32::from_le_bytes([src[0], src[1], src[2], src[3]]) as usize;
    let stored_len = u32::from_le_bytes([src[4], src[5], src[6], src[7]]) as usize;

    if stored_len != src.len() {
        return Err(decomp_err(
            "dx-lz",
            format!(
                "stored length mismatch: header declares {stored_len}, slice has {}",
                src.len()
            ),
        ));
    }

    if decoded_len > cap {
        return Err(VfsError::BudgetExceeded {
            kind: "dx-lz decoded size",
            actual: decoded_len as u64,
            limit: cap as u64,
        });
    }

    let keycode = src[8];
    let mut out = Vec::with_capacity(decoded_len);
    let mut pos = 9usize;

    while pos < src.len() {
        if out.len() >= decoded_len {
            return Err(decomp_err(
                "dx-lz",
                format!("output overrun at input offset {pos} (cap {decoded_len})"),
            ));
        }

        let token = src[pos];
        pos += 1;

        if token != keycode {
            out.push(token);
            continue;
        }

        let escaped = *src
            .get(pos)
            .ok_or_else(|| decomp_err("dx-lz", "truncated escape byte"))?;
        pos += 1;

        if escaped == keycode {
            out.push(keycode);
            continue;
        }

        let code = if escaped > keycode {
            escaped - 1
        } else {
            escaped
        };

        let mut match_len = usize::from(code >> 3);
        if (code & 0x04) != 0 {
            let ext = *src
                .get(pos)
                .ok_or_else(|| decomp_err("dx-lz", "truncated extended match length"))?;
            pos += 1;
            match_len |= usize::from(ext) << 5;
        }
        match_len += 4;

        let dist_bytes = usize::from(code & 0x03) + 1;
        if dist_bytes == 4 {
            return Err(decomp_err(
                "dx-lz",
                format!("reserved distance width code at offset {pos}"),
            ));
        }

        let dist_end = pos
            .checked_add(dist_bytes)
            .ok_or_else(|| decomp_err("dx-lz", "input offset overflow"))?;
        let dist_slice = src
            .get(pos..dist_end)
            .ok_or_else(|| decomp_err("dx-lz", "truncated back-reference distance"))?;
        pos = dist_end;

        let mut distance = 0usize;
        for (i, &b) in dist_slice.iter().enumerate() {
            distance |= usize::from(b) << (8 * i);
        }
        distance = distance
            .checked_add(1)
            .ok_or_else(|| decomp_err("dx-lz", "distance overflow"))?;

        if distance > out.len() {
            return Err(decomp_err(
                "dx-lz",
                format!(
                    "back-reference distance {distance} exceeds current output length {}",
                    out.len()
                ),
            ));
        }

        if match_len > decoded_len.saturating_sub(out.len()) {
            return Err(decomp_err(
                "dx-lz",
                format!(
                    "match length {match_len} exceeds remaining output capacity {}",
                    decoded_len.saturating_sub(out.len())
                ),
            ));
        }

        for _ in 0..match_len {
            let b = out[out.len() - distance];
            out.push(b);
        }
    }

    if out.len() != decoded_len {
        return Err(decomp_err(
            "dx-lz",
            format!(
                "output size mismatch: decoded {} bytes, header expected {decoded_len}",
                out.len()
            ),
        ));
    }

    Ok(out)
}

/// MSB-first bit reader for the DXArchive Huffman header.
struct MsbBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
    total_bits: usize,
}

impl<'a> MsbBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bit_pos: 0,
            total_bits: data.len().saturating_mul(8),
        }
    }

    fn read_bits(&mut self, count: usize) -> Result<u64> {
        if count > 64 {
            return Err(decomp_err("dx-huffman", "bit read width > 64"));
        }
        let end = self
            .bit_pos
            .checked_add(count)
            .ok_or_else(|| decomp_err("dx-huffman", "bit offset overflow"))?;
        if end > self.total_bits {
            return Err(decomp_err("dx-huffman", "truncated Huffman header"));
        }

        let mut value = 0u64;
        for _ in 0..count {
            let byte = self.data[self.bit_pos >> 3];
            let shift = 7 - (self.bit_pos & 7);
            value = (value << 1) | u64::from((byte >> shift) & 1);
            self.bit_pos += 1;
        }
        Ok(value)
    }

    fn byte_offset_ceil(&self) -> usize {
        self.bit_pos.div_ceil(8)
    }
}

/// Clean-room DXArchive Huffman decompressor.
///
/// Binary layout:
/// - Header (MSB-first bit stream):
///   - 6 bits: `orig_len_bits - 1` (1..=64)
///   - `orig_len_bits` bits: `decoded_size`
///   - 6 bits: `comp_len_bits - 1` (1..=64)
///   - `comp_len_bits` bits: `payload_bytes`
///   - 256 delta-encoded `u16` symbol weights (for leaves `0..256`):
///     - 3 bits: `half_width - 1` -> `delta_bits = (half_width + 1) * 2` (2..=16)
///     - 1 bit: `is_negative`
///     - `delta_bits` bits: `delta`
///     - weight `0` = `delta`; weight `i > 0` = `prev.wrapping_sub(delta)` if negative else `prev.wrapping_add(delta)`
/// - Payload (starts at `ceil(header_bits / 8)`, exact length `payload_bytes`, LSB-first bits within each byte):
///   - Static 511-node Huffman tree (`0..256` leaves, `256..511` internal nodes):
///     iteratively pair the two unused nodes with smallest weights (breaking ties by lowest node index).
///   - Walk from root `510` consuming LSB-first bits until reaching a leaf `< 256`.
pub fn decode_dx_huffman(src: &[u8], cap: usize) -> Result<Vec<u8>> {
    let mut bits = MsbBitReader::new(src);

    let orig_width = (bits.read_bits(6)? as usize) + 1;
    let decoded_u64 = bits.read_bits(orig_width)?;
    let decoded_len = usize::try_from(decoded_u64)
        .map_err(|_| decomp_err("dx-huffman", "decoded length exceeds platform usize"))?;

    let comp_width = (bits.read_bits(6)? as usize) + 1;
    let payload_u64 = bits.read_bits(comp_width)?;
    let payload_len = usize::try_from(payload_u64)
        .map_err(|_| decomp_err("dx-huffman", "payload length exceeds platform usize"))?;

    if decoded_len > cap {
        return Err(VfsError::BudgetExceeded {
            kind: "dx-huffman decoded size",
            actual: decoded_len as u64,
            limit: cap as u64,
        });
    }

    let mut weights = [0u64; 511];
    let mut prev = 0u16;
    for (idx, slot) in weights[..256].iter_mut().enumerate() {
        let width = ((bits.read_bits(3)? as usize) + 1) * 2;
        let negative = bits.read_bits(1)? != 0;
        let delta = bits.read_bits(width)? as u16;
        prev = if idx == 0 {
            delta
        } else if negative {
            prev.wrapping_sub(delta)
        } else {
            prev.wrapping_add(delta)
        };
        *slot = u64::from(prev);
    }

    let header_bytes = bits.byte_offset_ceil();
    let remaining = src
        .len()
        .checked_sub(header_bytes)
        .ok_or_else(|| decomp_err("dx-huffman", "header exceeds input length"))?;
    if remaining != payload_len {
        return Err(decomp_err(
            "dx-huffman",
            format!(
                "payload length mismatch: header declares {payload_len}, input has {remaining}"
            ),
        ));
    }
    let payload = &src[header_bytes..];

    // Build deterministic 511-node Huffman tree with lowest-index tie breaking.
    let mut used = [false; 511];
    let mut children = [[0u16; 2]; 511];
    for node in 256..511 {
        let mut first: Option<usize> = None;
        let mut second: Option<usize> = None;
        for candidate in 0..node {
            if used[candidate] {
                continue;
            }
            if first.is_none_or(|best| weights[candidate] < weights[best]) {
                second = first;
                first = Some(candidate);
            } else if second.is_none_or(|best| weights[candidate] < weights[best]) {
                second = Some(candidate);
            }
        }
        let left = first.ok_or_else(|| decomp_err("dx-huffman", "failed to build Huffman tree"))?;
        let right =
            second.ok_or_else(|| decomp_err("dx-huffman", "failed to build Huffman tree"))?;
        used[left] = true;
        used[right] = true;
        children[node] = [left as u16, right as u16];
        weights[node] = weights[left].saturating_add(weights[right]);
    }

    let mut out = Vec::with_capacity(decoded_len);
    let mut bit_cursor = 0usize;
    let payload_bits = payload.len().saturating_mul(8);

    while out.len() < decoded_len {
        let mut node = 510usize;
        while node >= 256 {
            if bit_cursor >= payload_bits {
                return Err(decomp_err("dx-huffman", "truncated Huffman bitstream"));
            }
            let bit = (payload[bit_cursor >> 3] >> (bit_cursor & 7)) & 1;
            bit_cursor += 1;
            node = usize::from(children[node][usize::from(bit)]);
        }
        out.push(node as u8);
    }

    Ok(out)
}

/// Decodes either a full or edge-segmented (`huffman_kb`) DXArchive v8 Huffman member.
///
/// When `huffman_kb == 255` or `expected_len <= 2 * huffman_kb * 1024`, the entire
/// intermediate stream is stored in the Huffman block (`raw[..huffman_size]`).
/// Otherwise, the first `edge = huffman_kb * 1024` bytes and last `edge` bytes are
/// concatenated and Huffman-compressed into `raw[..huffman_size]`, while the middle
/// `expected_len - 2 * edge` bytes are stored raw in `raw[huffman_size..]`.
pub fn decode_segmented_huffman(
    raw: &[u8],
    huffman_size: usize,
    expected_len: usize,
    huffman_kb: u8,
    cap: usize,
) -> Result<Vec<u8>> {
    if expected_len > cap {
        return Err(VfsError::BudgetExceeded {
            kind: "dx-huffman segmented size",
            actual: expected_len as u64,
            limit: cap as u64,
        });
    }
    if huffman_size > raw.len() {
        return Err(decomp_err(
            "dx-huffman",
            format!(
                "huffman_size ({huffman_size}) exceeds stored buffer ({})",
                raw.len()
            ),
        ));
    }

    let edge = usize::from(huffman_kb).saturating_mul(1024);
    let segmented = huffman_kb != 255 && expected_len > edge.saturating_mul(2);
    let huffman_expected = if segmented {
        edge.saturating_mul(2)
    } else {
        expected_len
    };

    let expanded = decode_dx_huffman(&raw[..huffman_size], huffman_expected)?;
    if expanded.len() != huffman_expected {
        return Err(decomp_err(
            "dx-huffman",
            format!(
                "decoded edge length {} != expected {huffman_expected}",
                expanded.len()
            ),
        ));
    }

    if !segmented {
        if raw.len() != huffman_size {
            return Err(decomp_err(
                "dx-huffman",
                format!(
                    "unexpected trailing bytes after full Huffman block ({} != {huffman_size})",
                    raw.len()
                ),
            ));
        }
        return Ok(expanded);
    }

    let middle = &raw[huffman_size..];
    let expected_middle = expected_len - edge * 2;
    if middle.len() != expected_middle {
        return Err(decomp_err(
            "dx-huffman",
            format!(
                "middle segment length {} != expected {expected_middle}",
                middle.len()
            ),
        ));
    }

    let mut out = Vec::with_capacity(expected_len);
    out.extend_from_slice(&expanded[..edge]);
    out.extend_from_slice(middle);
    out.extend_from_slice(&expanded[edge..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to encode a simple DXArchive Huffman stream with equal weights (weight = 1 for all 256 symbols).
    /// With equal weights and deterministic lowest-index tie breaking, every byte value `b` gets its
    /// exact 8-bit representation (MSB = root step, LSB = leaf step), stored LSB-first in payload bytes.
    fn encode_equal_weight_huffman(plain: &[u8]) -> Vec<u8> {
        let mut header_bits = Vec::new();
        let mut push_bits = |width: usize, val: u64| {
            for shift in (0..width).rev() {
                header_bits.push(((val >> shift) & 1) as u8);
            }
        };

        let orig_bits = if plain.is_empty() {
            1usize
        } else {
            (usize::BITS - plain.len().leading_zeros()) as usize
        };
        let payload_len = plain.len() + 1; // +1 sentinel byte as encoders commonly emit
        let comp_bits = (usize::BITS - payload_len.leading_zeros()) as usize;

        push_bits(6, (orig_bits - 1) as u64);
        push_bits(orig_bits, plain.len() as u64);
        push_bits(6, (comp_bits - 1) as u64);
        push_bits(comp_bits, payload_len as u64);

        for i in 0..256 {
            push_bits(3, 0); // 2-bit delta
            push_bits(1, 0); // positive
            push_bits(2, u64::from(i == 0)); // weight[0]=1, subsequent deltas=0 -> all weights=1
        }

        let mut out = vec![0u8; header_bits.len().div_ceil(8)];
        for (i, bit) in header_bits.into_iter().enumerate() {
            out[i >> 3] |= bit << (7 - (i & 7));
        }

        // Payload: root walks bit 7..0 of leaf value, stored LSB-first per payload byte -> reverse_bits.
        for &b in plain {
            out.push(b.reverse_bits());
        }
        out.push(0); // trailing padding byte
        out
    }

    #[test]
    fn dx_lz_decodes_literals_escapes_and_overlapping_matches() {
        // Output: b"a" + 4x overlap of 'a' + escaped 0xFF + b"Z" = 7 bytes: "aaaaa\xffZ"
        let stream = vec![
            7, 0, 0, 0, // decoded_len = 7
            16, 0, 0, 0,    // stored_len = 16
            0xFF, // keycode
            b'a', // literal 'a'
            0xFF, 0x00, 0x00, // code=0 -> len=4, dist_bytes=1, dist=0+1=1 -> "aaaa"
            0xFF, 0xFF, // literal keycode 0xFF
            b'Z', // literal 'Z'
        ];
        let decoded = decode_dx_lz(&stream, 16).unwrap();
        assert_eq!(decoded, b"aaaaa\xffZ");

        // Cap enforcement
        assert!(matches!(
            decode_dx_lz(&stream, 6),
            Err(VfsError::BudgetExceeded { .. })
        ));
        // Truncation at every prefix
        for len in 0..stream.len() {
            assert!(decode_dx_lz(&stream[..len], 16).is_err());
        }
    }

    #[test]
    fn dx_lz_decodes_extended_length_and_keycode_adjustment() {
        // keycode = 0x01; to encode code = 0x04 (ext length bit set, dist_bytes=1, base len=0):
        // raw byte must be code + 1 = 0x05 (> keycode).
        // ext = 1 -> match_len = (0 | (1 << 5)) + 4 = 36.
        // Total output: 1 literal 'X' + 36 copies = 37 bytes of 'X'.
        let stream = vec![
            37, 0, 0, 0, // decoded_len = 37
            14, 0, 0, 0,    // stored_len = 14
            0x01, // keycode
            b'X', // literal 'X'
            0x01, 0x05, 0x01, 0x00, // keycode, raw=5 -> code=4, ext=1, dist=0+1=1
        ];
        let decoded = decode_dx_lz(&stream, 64).unwrap();
        assert_eq!(decoded, vec![b'X'; 37]);
    }

    #[test]
    fn dx_lz_rejects_bad_distance_reserved_mode_and_overrun() {
        // Out-of-bounds back-reference distance
        let bad_dist = [5, 0, 0, 0, 13, 0, 0, 0, 0xFF, b'a', 0xFF, 0x00, 0x05];
        assert!(decode_dx_lz(&bad_dist, 16).is_err());

        // Reserved dist_bytes == 4 (code & 3 == 3)
        let reserved = [5, 0, 0, 0, 16, 0, 0, 0, 0xFF, b'a', 0xFF, 0x03, 0, 0, 0, 0];
        assert!(decode_dx_lz(&reserved, 16).is_err());

        // Excess literal beyond decoded_len
        let overrun = [1, 0, 0, 0, 11, 0, 0, 0, 0xFF, b'a', b'b'];
        assert!(decode_dx_lz(&overrun, 16).is_err());
    }

    #[test]
    fn dx_huffman_roundtrip_bounds_and_truncation() {
        let msg = b"Hello, WOLF RPG Editor DXArchive Huffman!";
        let encoded = encode_equal_weight_huffman(msg);
        assert_eq!(decode_dx_huffman(&encoded, 128).unwrap(), msg);

        assert!(matches!(
            decode_dx_huffman(&encoded, msg.len() - 1),
            Err(VfsError::BudgetExceeded { .. })
        ));

        for len in 0..encoded.len() {
            assert!(decode_dx_huffman(&encoded[..len], 128).is_err());
        }

        let mut with_extra = encoded.clone();
        with_extra.push(0);
        assert!(decode_dx_huffman(&with_extra, 128).is_err());
    }

    #[test]
    fn segmented_huffman_reconstructs_head_middle_tail() {
        // huffman_kb = 1 -> edge = 1024 bytes, total expected = 2500 bytes (middle = 452 bytes).
        let head: Vec<u8> = (0..1024).map(|i| (i & 0xFF) as u8).collect();
        let middle: Vec<u8> = (0..452).map(|i| ((i * 3) & 0xFF) as u8).collect();
        let tail: Vec<u8> = (0..1024).map(|i| ((i ^ 0x5A) & 0xFF) as u8).collect();

        let mut edges = Vec::with_capacity(2048);
        edges.extend_from_slice(&head);
        edges.extend_from_slice(&tail);

        let huff_block = encode_equal_weight_huffman(&edges);
        let huff_size = huff_block.len();

        let mut stored = huff_block;
        stored.extend_from_slice(&middle);

        let reconstructed = decode_segmented_huffman(&stored, huff_size, 2500, 1, 4096).unwrap();

        let mut expected = Vec::with_capacity(2500);
        expected.extend_from_slice(&head);
        expected.extend_from_slice(&middle);
        expected.extend_from_slice(&tail);
        assert_eq!(reconstructed, expected);

        // Wrong middle length rejected
        assert!(
            decode_segmented_huffman(&stored[..stored.len() - 1], huff_size, 2500, 1, 4096)
                .is_err()
        );
    }
}
