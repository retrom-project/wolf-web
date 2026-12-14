use super::*;

#[test]
fn classic_dxa_key12_matches_known_versions() {
    assert_eq!(
        derive_classic_dxa_key12(&WOLF_V201_CLASSIC_SOURCE),
        [
            0xf0, 0x35, 0x6b, 0x1c, 0xfb, 0x9b, 0xed, 0x1d, 0x03, 0x70, 0xe3, 0x2d
        ]
    );
    assert_eq!(
        derive_classic_dxa_key12(&WOLF_V210_CLASSIC_SOURCE),
        [
            0xb3, 0x9d, 0xa0, 0x84, 0xd7, 0x37, 0x53, 0x1f, 0xf1, 0x08, 0x18, 0x80
        ]
    );
    assert_eq!(
        derive_classic_dxa_key12(&WOLF_V220_CLASSIC_SOURCE),
        [
            0xc7, 0x05, 0xca, 0x7d, 0x8d, 0xe3, 0xde, 0xf1, 0xd9, 0x0c, 0x85, 0xf4
        ]
    );
}

#[test]
fn dxa8_key7_matches_known_vectors() {
    assert_eq!(
        derive_dxa8_key7(WOLF_V2225_KEY_STRING),
        [0x56, 0xf0, 0x6c, 0xa7, 0x87, 0xcf, 0x0e]
    );
    assert_eq!(
        derive_dxa8_key7(WOLF_V314_KEY_STRING),
        [0x3f, 0x05, 0xf9, 0xee, 0xf7, 0x1e, 0xcc]
    );
}

#[test]
fn wolf_aes_matches_upstream_cpp_region_vectors_and_seek() {
    // Vectors cross-checked against MIT UberWolfLib WolfAes.hpp (17-byte + 31-byte regions).
    let vectors = [
        "4ba4b988c069d71d2152c96cacf047e17470dae2e3b96c038a134fe34415d2630587f8f441ae5f7add03c5d71a7653bc",
        "f68ba0bcd955a2a0439dad17dc7d36d633938cecfd807f8ef04a5d96837cda0d0d1c1090291ebddb87f0765aed6c67a0",
    ];
    for (i, expected) in vectors.iter().enumerate() {
        let p15: [u8; 15] = if i == 0 {
            std::array::from_fn(|j| j as u8)
        } else {
            [0xFF; 15]
        };
        let aes0 = WolfAes::from_archive_header(&p15, None, 0x15E);

        // Sequential two-region crypt (17 bytes, then 31 bytes).
        let mut aes = aes0.clone();
        let mut full = [0u8; 48];
        aes.crypt_region(&mut full[..17]);
        aes.crypt_region(&mut full[17..]);
        let hex: String = full.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, *expected);

        // Streaming seek to region 2 directly via seek_blocks(17.div_ceil(16) == 2).
        let mut aes_seek = aes0.clone();
        aes_seek.seek_blocks(17u64.div_ceil(16));
        let mut region2 = [0u8; 31];
        aes_seek.crypt_region(&mut region2);
        assert_eq!(&region2[..], &full[17..]);

        // Arbitrary mid-block byte seek within region 1 (offsets 5..17).
        let mut sub = [0u8; 12];
        aes0.crypt_at_byte_offset(5, &mut sub);
        assert_eq!(&sub[..], &full[5..17]);
    }
}

#[test]
fn wolf_crypt_xor_streaming_offset_matches_full_slice() {
    let p15: [u8; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    for crypt_ver in [0x14Bu16, 0x15Eu16] {
        let key = init_wolf_crypt_key(crypt_ver, &p15, None, true, Some(WOLF_V331_KEY_STRING));
        let mut whole: Vec<u8> = (0..1000).map(|i| (i * 37) as u8).collect();
        let mut part = whole[317..789].to_vec();
        wolf_crypt_xor(&mut whole, &key, 64, crypt_ver);
        wolf_crypt_xor(&mut part, &key, 64 + 317, crypt_ver);
        assert_eq!(part, whole[317..789]);
    }
}

#[test]
fn wolf_chacha20_seek_matches_contiguous() {
    let mut full = vec![0xA5u8; 200];
    let mut slice = vec![0xA5u8; 93];
    wolf_chacha20_xor(&WOLF_CHACHA20_V1_KEY, &WOLF_CHACHA20_V1_NONCE, 0, &mut full);
    wolf_chacha20_xor(
        &WOLF_CHACHA20_V1_KEY,
        &WOLF_CHACHA20_V1_NONCE,
        77,
        &mut slice,
    );
    assert_eq!(slice, full[77..170]);
}

#[test]
fn unprotect_basic_data_handles_notice_plain_and_v2_obfuscation() {
    // Notice-prefixed plain Game.dat
    let mut prefixed = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
    let plain = b"\x00W\x00\x00OL\x00FMU\x23\x00\x00\x00payload";
    prefixed.extend_from_slice(plain);
    assert_eq!(
        unprotect_basic_data(&prefixed, BasicDataKind::GameDat).unwrap(),
        plain
    );

    // Synthetic WOLF v2.0 obfuscated TileSetData.dat
    let mut obf = vec![0x69, 0x42, 0x39, 0x2b, 0x7e, 0x37, 0x00, 0x58, 0x00, 0x34];
    obf.extend_from_slice(&[0xD1, 0x06, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
    let seeds = [obf[0], obf[3], obf[9]];
    decrypt_v2_stride(&mut obf, seeds, 10); // symmetric XOR encrypts it
    let clean = unprotect_basic_data(&obf, BasicDataKind::TileSetData).unwrap();
    assert_eq!(&clean[..10], &BasicDataKind::TileSetData.v2_magic());
    assert_eq!(&clean[10..15], &[0xD1, 0x06, 0x00, 0x00, 0x00]);
}

#[test]
fn unprotect_basic_data_handles_pro_v33_and_v35_roundtrip() {
    // Verify custom WolfSha512 produces 128 valid lowercase hex chars deterministically.
    let h1 = wolf_sha512_hex(b"\x01\x02\x03\x04basicD1");
    assert!(
        h1.iter()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_ne!(h1, wolf_sha512_hex(b"\x01\x02\x03\x05basicD1"));

    // Pro v3.5 synthetic roundtrip (`bytes[1] == 'P'`, `bytes[5] >= 'W'`)
    let payload = b"synthetic-pro-v35-body-content-0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = vec![0u8; 143 + payload.len()];
    buf[0] = 0x11;
    buf[1] = 0x50; // 'P'
    buf[5] = 0x57; // 'W'
    buf[6] = 0x22;
    buf[7] = 0x33;
    buf[8] = 0x44;
    buf[11] = 0x55;
    buf[12] = 0x66;
    buf[13] = 0x77;
    buf[14] = 0x88;
    buf[143..].copy_from_slice(payload);

    // Encrypt in exact reverse order of `unprotect_pro_v35`:
    // Step A: AES-CTR over `[20 .. 20 + aes_size]` using post-xorshift header bytes.
    let mut rng = MsvcRng::new(u32::from(buf[12]));
    let mut aes_size = buf.len() - 20;
    if aes_size >= (usize::from(rng.next_u15()) % 126) + 200 {
        let new_size = (usize::from(rng.next_u15()) % 126) + 200;
        if aes_size > new_size {
            aes_size = new_size;
        }
    }
    let d0 = buf[7];
    let d1 = buf[11];
    let d2 = buf[13];
    let mut dyn_salt = [
        ((u16::from(d0) + 2 * u16::from(d1)) % 0xF6) as u8,
        d2 ^ buf[14],
        d0 ^ buf[12],
        d0.wrapping_add(d2).wrapping_sub(d1),
    ];
    for c in &mut dyn_salt {
        if *c == 0 {
            *c = 1;
        }
    }
    let mut salted = dyn_salt.to_vec();
    salted.extend_from_slice(BasicDataKind::GameDat.v35_static_salt());
    let hh = wolf_sha512_hex(&salted);
    let aes_key: [u8; 16] = hh[12..28].try_into().unwrap();
    let aes_iv: [u8; 16] = hh[73..89].try_into().unwrap();
    let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
    aes.crypt_region(&mut buf[20..20 + aes_size]);

    // Step B: xorshift XOR over `buf[10..]`
    let mut seed =
        (0x0Bu32 << 24) | (u32::from(buf[0]) << 16) | (u32::from(buf[8]) << 8) | u32::from(buf[6]);
    let mut rn = xorshift32(&mut seed) as i32;
    for byte in &mut buf[0x0A..] {
        let shifted = rn.wrapping_shl(15) ^ rn;
        let v1 = (shifted >> 21) ^ shifted;
        rn = v1.wrapping_shl(9) ^ v1;
        *byte ^= (rn % 0xF9) as u8;
    }

    let dec35 = unprotect_basic_data(&buf, BasicDataKind::GameDat).unwrap();
    assert_eq!(&dec35[..10], &BasicDataKind::GameDat.v35_magic());
    assert_eq!(&dec35[10..], payload);

    // Pro v3.3 synthetic roundtrip (`bytes[1] == 'P'`, `bytes[5] == 'U'`)
    let mut buf33 = vec![0u8; 143 + payload.len()];
    buf33[0] = 0x19;
    buf33[1] = 0x50; // 'P'
    buf33[3] = 0x2A;
    buf33[5] = 0x55; // 'U'
    buf33[7] = 0x3B;
    buf33[9] = 0x4C;
    buf33[11] = 0x5D;
    buf33[12] = 0x6E;
    buf33[13] = 0x7F;
    buf33[14] = 0x80;
    buf33[143..].copy_from_slice(payload);

    let kb = [buf33[0x0B], buf33[0x0C], buf33[0x0D], buf33[0x0E]];
    let sb = [
        buf33[7].wrapping_add(3u8.wrapping_mul(kb[0])),
        kb[1] ^ kb[2],
        kb[3] ^ buf33[7],
        kb[2].wrapping_add(buf33[7]).wrapping_sub(kb[0]),
    ];
    let mut rd = WolfProRngData::new();
    let s12 = u32::from(kb[1] ^ kb[2]);
    rd.run_rng_chain(s12, s12);
    let (k33, iv33) = rd.aes_key_gen(sb);
    let aes_len = (buf33.len() - 20).min(326);
    let mut aes33 = WolfAes::from_key_iv(&k33, &iv33);
    aes33.crypt_region(&mut buf33[20..20 + aes_len]);

    let x = (u32::from(buf33[0]) << 16) | (u32::from(buf33[3]) << 8) | u32::from(buf33[9]);
    let y = (x << 13) ^ x;
    let z = (y >> 17) ^ y;
    let mut mt = Mt19937::new(z ^ (z << 5));
    let rnds: [u32; 128] = std::array::from_fn(|_| mt.next_u32());
    for (i, byte) in buf33.iter_mut().enumerate().skip(0x0A) {
        *byte ^= rnds[i % 128] as u8;
    }

    let dec33 = unprotect_basic_data(&buf33, BasicDataKind::DataBase).unwrap();
    assert_eq!(&dec33[..10], &BasicDataKind::DataBase.v35_magic());
    assert_eq!(&dec33[10..], payload);
}

#[test]
fn aes_body_len_for_version_uses_fixed_1024_for_v331_and_dynamic_for_v350() {
    let p15: [u8; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    // WOLF 3.31 (0x014B) and Pro 3.31 (0x03F2) use fixed 1024 bytes clamped to archive_len - 64.
    assert_eq!(aes_body_len_for_version(0x014B, &p15, None, 100_000), 1024);
    assert_eq!(aes_body_len_for_version(0x014B, &p15, None, 300), 236);
    assert_eq!(
        aes_body_len_for_version(0x03F2, &p15, Some(&[1, 2, 3, 4]), 100_000),
        1024
    );
    // WOLF 3.50 (0x015E) uses dynamic xorshift32 body_len; Pro 3.50 (0x03FC) adds pk[0]*pk[1] to seed.
    assert_eq!(
        aes_body_len_for_version(0x015E, &p15, None, 100_000),
        aes_body_len(&p15, 100_000)
    );
    assert_eq!(
        aes_body_len_for_version(0x03FC, &p15, None, 100_000),
        aes_body_len(&p15, 100_000)
    );
    assert_ne!(
        aes_body_len_for_version(0x03FC, &p15, Some(&[0xDC, 0x0E, 0x45, 0x02]), 100_000),
        aes_body_len(&p15, 100_000)
    );
}

#[test]
fn derive_pro_dxarc_key_roundtrips_v2_v1_and_cc2() {
    // 1) Synthetic Pro v2 GameFile.wolf (`bytes[0] == 0xA2`) roundtrip.
    let total_len = 512usize;
    let data_size = (total_len - 31) as u32;
    let mut plain = vec![0x41u8; total_len];
    plain[0] = 0xA2;
    plain[3] = 7;
    plain[4] = 13;
    plain[5] = 29;
    plain[6] = 11;
    plain[7] = 0; // keep base_off = 30 so all modulo indices stay in [30..30+data_size)
    let expected_key = b"PRO-V2-TEST-KEY";
    plain[19] = expected_key.len() as u8;

    // Compute stride k matching `derive_pro_dxarc_key`.
    let mut k = i32::from(plain[4]) + ((i32::from(plain[3]) * i32::from(plain[6])) & 0x3FF);
    loop {
        let (mut a, mut b) = (data_size as i32, k);
        while b != 0 {
            let r = a % b;
            a = b;
            b = r;
        }
        if a <= 1 {
            break;
        }
        k += 1;
    }
    for (i, &byte) in expected_key.iter().enumerate() {
        let idx = ((i * k as usize) % (data_size as usize)) + 30;
        plain[idx] = byte;
    }

    // Encrypt `[30..30+data_size]` with the same WolfProRngData + WolfAes keystream.
    let size_div = data_size / 3;
    let val1 = size_div.wrapping_add(71).wrapping_add(size_div >> 31);
    let val2 = data_size ^ 0x70;
    let val3 = (data_size % 1200).wrapping_add(152);
    let val4 = data_size
        .wrapping_add(2u32.wrapping_mul(data_size))
        .wrapping_add(85);
    let expected_pro_key = [
        (val4 ^ val1) as u8,
        val3.wrapping_add(val2) as u8,
        val2.wrapping_sub(val4) as u8,
        val2.wrapping_mul(val4) as u8,
    ];
    let seed_bytes = [
        val1.wrapping_add(u32::from(plain[3])) as u8,
        val3.wrapping_add(u32::from(plain[7])) as u8,
        val2.wrapping_add(u32::from(plain[5])) as u8,
        val4.wrapping_add(u32::from(plain[6])) as u8,
    ];
    let mut rd = WolfProRngData::new();
    rd.run_rng_chain(val1, val3);
    let (aes_key, aes_iv) = rd.aes_key_gen(seed_bytes);
    let mut enc = plain.clone();
    let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
    aes.crypt_region(&mut enc[30..30 + data_size as usize]);

    assert_eq!(
        derive_pro_dxarc_key(&enc).unwrap(),
        ProDxArcKey::V2WolfCrypt {
            key_string: expected_key.to_vec(),
            pro_key: expected_pro_key,
        }
    );

    // 2) Synthetic Pro v1 GameFile.wolf (`bytes[0] == 0xA0`) roundtrip.
    let mut v1 = vec![0x55u8; 0x5CB8];
    v1[0] = 0xA0;
    v1[4] = 0x37;
    let v1_key = b"V1KEY";
    v1[19] = v1_key.len() as u8;
    let step = 0x58B1usize / v1_key.len();
    for (i, &b) in v1_key.iter().enumerate() {
        v1[30 + i * step] = b;
    }
    let mut rng = MsvcRng::new(u32::from(v1[4]));
    for byte in &mut v1[20..] {
        *byte ^= (rng.next_u15() >> 12) as u8;
    }
    assert_eq!(
        derive_pro_dxarc_key(&v1).unwrap(),
        ProDxArcKey::V1KeyString(v1_key.to_vec())
    );

    // 3) Synthetic Pro ChaCha20 GameFile.wolf (`bytes[0] == 0xF1`) deterministic output.
    let mut cc2 = vec![0u8; 256];
    cc2[0] = 0xF1;
    assert!(matches!(
        derive_pro_dxarc_key(&cc2).unwrap(),
        ProDxArcKey::ChaCha20 { .. }
    ));

    // 4) Synthetic legacy WOLF Pro `GameFile.data` roundtrip.
    let mut gfd = vec![0x42u8; 17_726];
    gfd[..8].copy_from_slice(&[0xE5, 0xED, 0xA1, 0x9C, 0xBA, 0x5F, 0x9A, 0x63]);
    let gfd_key = b"LEGACY-PRO-KEY";
    gfd[9] = gfd_key.len() as u8;
    gfd[10..15].copy_from_slice(b"wolf\0");
    let gfd_step = (17_705usize - 1_000) / gfd_key.len();
    for (i, &b) in gfd_key.iter().enumerate() {
        gfd[20 + i * gfd_step] = b;
    }
    let mut gfd_rng = MsvcRng::new(u32::from(gfd[4]));
    for byte in &mut gfd[10..17_725] {
        *byte ^= (gfd_rng.next_u15() >> 12) as u8;
    }
    gfd[17_725] = 0x91;
    assert_eq!(
        derive_pro_dxarc_key(&gfd).unwrap(),
        ProDxArcKey::V1KeyString(gfd_key.to_vec())
    );
}

#[test]
fn unprotect_database_project_handles_plain_pro_v35_and_pro_v1() {
    // Minimal valid `.project` prefix: type_count=2, name="Map\0" (len=4), field_count=1, f0="ID\0" (len=3).
    let mut plain = Vec::new();
    plain.extend_from_slice(&2u32.to_le_bytes());
    plain.extend_from_slice(&4u32.to_le_bytes());
    plain.extend_from_slice(b"Map\0");
    plain.extend_from_slice(&1u32.to_le_bytes());
    plain.extend_from_slice(&3u32.to_le_bytes());
    plain.extend_from_slice(b"ID\0");

    // Plaintext passes through unchanged.
    assert_eq!(unprotect_database_project(&plain), plain);

    // Pro v3.5 (`seed = 0`) and Pro v1 (`seed = -42i8 as i32 as u32`) roundtrip cleanly.
    for seed_i8 in [0i8, 65i8, -42i8] {
        let mut enc = plain.clone();
        let mut rng = MsvcRng::new(i32::from(seed_i8) as u32);
        for byte in &mut enc {
            *byte ^= rng.next_u15() as u8;
        }
        assert_ne!(enc, plain);
        assert_eq!(unprotect_database_project(&enc), plain);
    }
}

#[test]
fn unprotect_map_data_handles_plain_and_wolf1_stride_obfuscation() {
    // Minimal valid WOLF 1.x v100 `.mps` header with label "なし\0".
    let mut plain = Vec::new();
    plain.extend_from_slice(&[0u8; 10]);
    plain.extend_from_slice(b"WOLFM\0");
    plain.extend_from_slice(&[0u8; 4]);
    plain.extend_from_slice(&100u32.to_le_bytes()); // offset 20: version 100
    plain.push(0x65); // offset 24: WOLF 1.x marker
    plain.extend_from_slice(&5u32.to_le_bytes()); // label len = 5
    plain.extend_from_slice(&[0x82, 0xC8, 0x82, 0xB5, 0x00]); // "なし\0" in CP932
    plain.extend_from_slice(&[0x11, 0x22, 0x33, 0x66]);

    // Plain passthrough (with and without guidelines notice).
    assert_eq!(unprotect_map_data(&plain), plain);
    let mut noticed = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
    noticed.extend_from_slice(&plain);
    assert_eq!(unprotect_map_data(&noticed), plain);

    // WOLF 1.x obfuscated map: random seeds at [0, 3, 9], stride XOR from offset 20.
    let mut obf = plain.clone();
    obf[..20].copy_from_slice(&[
        0x75, 0x14, 0x84, 0x0D, 0x71, 0x69, 0x00, 0x07, 0x00, 0xCB, 0x09, 0x42, 0x13, 0x4B, 0x7C,
        0x07, 0x47, 0x64, 0x38, 0x40,
    ]);
    let seeds = [obf[0], obf[3], obf[9]];
    decrypt_v2_stride(&mut obf, seeds, 20);
    assert_ne!(&obf[20..], &plain[20..]);
    assert_eq!(unprotect_map_data(&obf), plain);
}
