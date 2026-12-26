use super::*;

pub(crate) fn encrypt_synthetic_wolfx(
    payload: &[u8],
    key: &[u8],
    salt: [u8; 5],
    a: [u8; 3],
    b: [u8; 2],
    data_offset: usize,
) -> Vec<u8> {
    let sb = generate_static_blob(key);
    let seed = fnv1_32(&sb) ^ u32::from(salt[3]);
    let seq = generate_base_lcg_blob(seed, &sb);
    let mut blob = [0u8; 256];
    for j in 0..256 {
        blob[j] = seq[j] ^ a[j % 3] ^ b[j & 1];
    }

    let mut out = vec![0u8; data_offset + payload.len()];
    out[..5].copy_from_slice(WOLFX_MAGIC);
    out[5..10].copy_from_slice(&salt);
    out[10] = seq[0] ^ b[0];
    out[11] = seq[1] ^ b[1];
    out[12] = seq[2] ^ a[0] ^ 0x81;
    out[13] = seq[3] ^ a[1] ^ 0x81;
    out[14] = seq[4] ^ a[2] ^ 0xC5;
    // byte 15 plain = 0x00 -> encrypted = blob[5]
    out[15] = blob[5];
    for (i, &p) in payload.iter().enumerate() {
        let off = data_offset + i;
        out[off] = p ^ blob[(off - 10) & 0xFF];
    }
    out
}

#[test]
fn static_blob_and_fnv1_empty_key_match_spec() {
    let sb = generate_static_blob(b"");
    assert_eq!(&sb[..5], &[0xAA; 5]);
    assert_eq!(fnv1_32(&sb), 0xD280_E551);
    let xor_all = sb.iter().fold(0u8, |acc, &x| acc ^ x);
    assert_eq!(xor_all, 0x7A);
}

#[test]
fn wolfx_roundtrip_default_and_custom_key() {
    let payload = b"\x89PNG\r\n\x1a\nsynthetic png payload for wolfx test";
    let enc_default = encrypt_synthetic_wolfx(
        payload,
        b"",
        [0x12, 0x34, 0x56, 0x78, 0x9A],
        [0x0F, 0x31, 0x77],
        [0x42, 0x99],
        DEFAULT_WOLFX_DATA_OFFSET,
    );
    assert!(is_wolfx(&enc_default));
    assert_eq!(decrypt_wolfx(&enc_default, &[]).unwrap(), payload);

    let custom_key = b"CustomWolfXSecretKey";
    let enc_custom = encrypt_synthetic_wolfx(
        payload,
        custom_key,
        [0xAB, 0xCD, 0xEF, 0x01, 0x23],
        [0x0F, 0x55, 0xAA],
        [0x11, 0x22],
        DEFAULT_WOLFX_DATA_OFFSET,
    );
    // Wrong key rejected
    assert!(decrypt_wolfx_with_key(&enc_custom, b"").is_err());
    // Caller-supplied key succeeds
    assert_eq!(
        decrypt_wolfx(&enc_custom, &[b"wrong", custom_key]).unwrap(),
        payload
    );
}

#[test]
fn wolfx_rejects_invalid_and_truncated_inputs() {
    assert!(!is_wolfx(b"NOTWX"));
    assert!(decrypt_wolfx(b"NOTWX00000000000000", &[]).is_err());
    assert!(decrypt_wolfx(b"WOLFX1234", &[]).is_err());
}
