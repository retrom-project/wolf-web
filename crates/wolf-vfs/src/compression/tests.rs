use super::*;

/// Helper to encode a simple DXArchive Huffman stream with equal weights (weight = 1 for all 256 symbols).
/// With equal weights and deterministic lowest-index tie breaking, every byte value `b` gets its
/// exact 8-bit representation (MSB = root step, LSB = leaf step), stored LSB-first in payload bytes.
pub(crate) fn encode_equal_weight_huffman(plain: &[u8]) -> Vec<u8> {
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

    let mut stored = Vec::with_capacity(huff_size.max(2500));
    stored.extend_from_slice(&huff_block);
    stored.extend_from_slice(&middle);
    let orig_ptr = stored.as_ptr();

    let reconstructed = decode_segmented_huffman(stored.clone(), huff_size, 2500, 1, 4096).unwrap();

    let mut expected = Vec::with_capacity(2500);
    expected.extend_from_slice(&head);
    expected.extend_from_slice(&middle);
    expected.extend_from_slice(&tail);
    assert_eq!(reconstructed, expected);

    // Pre-reserved buffer shifts middle in place without reallocating (1x peak).
    let in_place = decode_segmented_huffman(stored, huff_size, 2500, 1, 4096).unwrap();
    assert_eq!(in_place.as_ptr(), orig_ptr);
    assert_eq!(in_place, expected);

    // Wrong middle length rejected
    let mut truncated = huff_block;
    truncated.extend_from_slice(&middle[..middle.len() - 1]);
    assert!(decode_segmented_huffman(truncated, huff_size, 2500, 1, 4096).is_err());
}
