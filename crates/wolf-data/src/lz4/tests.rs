use super::*;

#[test]
fn decode_literals_overlap_and_extended_lengths() {
    assert_eq!(decode_block(&[], 0, 16).unwrap(), Vec::<u8>::new());
    assert_eq!(
        decode_block(&[0x30, b'a', b'b', b'c'], 3, 16).unwrap(),
        b"abc"
    );
    // 1 literal 'a', then match offset=1 len=3+4=7 -> 8 'a's (overlapping RLE).
    assert_eq!(
        decode_block(&[0x13, b'a', 1, 0], 8, 16).unwrap(),
        b"aaaaaaaa"
    );
    // 2-byte repeating pattern "xy" repeated via offset=2, len=15+0+4=19 -> 21 bytes.
    let mut block = vec![0x2F, b'x', b'y', 2, 0, 0];
    assert_eq!(
        decode_block(&block, 21, 64).unwrap(),
        b"xyxyxyxyxyxyxyxyxyxyx"
    );
    // Extended literal length (>= 15 + 255).
    let big_lit = vec![0x42u8; 300];
    let encoded = encode_block_literals(&big_lit);
    assert_eq!(decode_block(&encoded, 300, 1024).unwrap(), big_lit);

    // Trailing match with extra literal after match.
    block = vec![0x10, b'z', 1, 0, 0x20, b'1', b'2'];
    assert_eq!(decode_block(&block, 7, 16).unwrap(), b"zzzzz12");
}

#[test]
fn decode_rejects_corruption_and_budget_overflow() {
    for bad in [
        &[0, 0, 0][..],          // zero offset
        &[0xF0][..],             // truncated extended literal length
        &[0x30, b'a'][..],       // truncated literals
        &[0x13, b'a', 2, 0][..], // backreference past start
        &[0x10, b'a', 1][..],    // truncated offset
    ] {
        assert!(decode_block(bad, 8, 16).is_err());
    }
    // Output exceeds cap.
    assert!(matches!(
        decode_block(&[], 11, 10),
        Err(DataError::BudgetExceeded {
            kind: "lz4_output",
            ..
        })
    ));
    // Decoded length != expected.
    assert!(decode_block(&[0x20, b'a', b'b'], 3, 16).is_err());
    // Literal exceeds expected.
    assert!(decode_block(&[0x40, b'a', b'b', b'c', b'd'], 3, 16).is_err());
}
