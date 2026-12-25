use super::*;

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_str_u16(out: &mut Vec<u8>, s: &str) {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    push_u16(out, b.len() as u16);
    out.extend_from_slice(&b);
}
fn push_str_u32(out: &mut Vec<u8>, s: &str) {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    push_u32(out, b.len() as u32);
    out.extend_from_slice(&b);
}
fn push_minimal_chara(out: &mut Vec<u8>) {
    // sver = 146 minimal chara
    out.extend_from_slice(&[0u8; 4 * 4 + 1 + 4]);
    push_str_u16(out, "");
    out.extend_from_slice(&[0u8; 2 * 4 + 2]);
    // 2 empty move routes
    for _ in 0..2 {
        out.extend_from_slice(&[0u8; 6]);
        push_i32(out, 0);
    }
    out.extend_from_slice(&[0u8; 2 * 6 + 3]);
    push_i32(out, 0); // n_move
    out.extend_from_slice(&[0u8; 2 + 16 + 4 + 12]); // 112..133
    push_u16(out, 0); // 138 n_route
    out.extend_from_slice(&[0u8; 4 + 1 + 4 + 4 + 4 + 4]); // 138..140
}

pub(crate) fn build_synthetic_sver146_payload(v_val: i32, s0: &str, cdb_int: i32) -> Vec<u8> {
    let mut p = Vec::new();
    p.push(SAV_MARKER);
    push_str_u16(&mut p, "UnitTestGame");
    push_u16(&mut p, 146);

    // Sec 2: Map (sver=146 < 147 => 3 layers, -1 sentinel)
    push_i32(&mut p, 5); // map_id
    push_i32(&mut p, 0);
    push_i32(&mut p, 0);
    push_i32(&mut p, 10);
    push_i32(&mut p, 10);
    push_i32(&mut p, -1); // no tiles
    push_str_u32(&mut p, "");
    for _ in 0..31 {
        push_str_u32(&mut p, "");
    }
    push_i32(&mut p, 0); // n_tags
    push_i32(&mut p, 0); // n_ev
    p.extend_from_slice(&[0u8; 4 * 11]);
    push_i32(&mut p, 0); // n_extra

    // Sec 3: System (sver = 146)
    p.extend_from_slice(&[0u8; 2]);
    push_i32(&mut p, 0); // Sys[29]
    p.extend_from_slice(&[0u8; 8 + 4 + 8]); // +2260,+2268, <147 4B, v231/v234
    for _ in 0..9 {
        push_i32(&mut p, -1); // 0,1,2,3,4,17,18,19,7
    }
    p.extend_from_slice(&[0u8; 18 + 2 + 2 + 6 + 2 + 2]);
    push_i32(&mut p, 20); // Sys[8]
    for _ in 0..8 {
        push_i32(&mut p, 0);
    }
    p.push(0); // +2416
    push_u16(&mut p, 0); // 36
    push_i32(&mut p, 16); // 15
    push_i32(&mut p, 5); // 16
    push_u16(&mut p, 0); // 5
    push_u16(&mut p, 0); // 6
    push_u16(&mut p, 0); // 40
    push_u16(&mut p, 0); // 41
    push_i32(&mut p, 100); // 9
    push_i32(&mut p, 0); // 11
    push_i32(&mut p, 1); // 10
    p.push(1); // 14
    p.extend_from_slice(&[0u8; 4 + 4]); // +2456, >=98
    push_i32(&mut p, 1); // Sys[73]
    p.extend_from_slice(&[0u8; 4 + 4 + 1]); // >=100
    push_i32(&mut p, 0); // n_s
    push_i32(&mut p, 0); // n_i
    p.extend_from_slice(&[0u8; 12 + 8]); // 12 + 59,60
    p.extend_from_slice(&[0u8; 24]); // 101
    push_u16(&mut p, 2); // 102 Sys[37]
    push_str_u16(&mut p, "");
    push_str_u16(&mut p, "");
    push_i32(&mut p, 0); // 104 Sys[28]
    push_i32(&mut p, 80); // 106 Sys[100]
    push_i32(&mut p, 80); // Sys[101]
    push_i32(&mut p, 100); // Sys[102]
    push_str_u16(&mut p, ""); // 108
    p.extend_from_slice(&[0u8; 12]);
    push_str_u16(&mut p, "");
    p.extend_from_slice(&[0u8; 12]);
    push_str_u16(&mut p, ""); // 109
    push_str_u16(&mut p, "");
    p.push(1); // Sys[74]
    p.push(0); // 110
    for _ in 0..3 {
        push_str_u16(&mut p, ""); // 119
    }
    for _ in 0..14 {
        push_i32(&mut p, 0); // 121..132 (34,42,49,skip,121,123,125,122,127,129,130,131,132) -> 13 ints!
    }
    p.truncate(p.len() - 4); // exact 13 ints
    p.push(1); // 134
    p.push(1); // 136
    p.extend_from_slice(&[0u8; 4 * 4 + 4 * 12 * 2]); // 137
    push_i32(&mut p, 0); // 138
    push_i32(&mut p, 14); // 26
    push_i32(&mut p, 14); // 27
    push_i32(&mut p, 0);
    push_str_u32(&mut p, "");
    push_i32(&mut p, 0); // n_s2
    p.extend_from_slice(&[0u8; 14 + 256 + 2]); // 141
    push_i32(&mut p, 0); // 142
    push_i32(&mut p, 0); // 146 c1

    // Sec 4: Vars
    push_i32(&mut p, 12345); // rng seed
    push_i32(&mut p, 0); // n_maps
    push_i32(&mut p, 2); // 2 V banks
    push_i32(&mut p, 30); // bank 0 (30 vars)
    for i in 0..30 {
        push_i32(&mut p, if i == 27 { v_val } else { 0 });
    }
    push_i32(&mut p, 2); // bank 1
    push_i32(&mut p, 0);
    push_i32(&mut p, 777);
    push_i32(&mut p, 1); // 1 S var
    push_str_u32(&mut p, s0);
    push_i32(&mut p, 1); // 1 CE int
    p.push(10);
    for i in 0..10 {
        push_i32(&mut p, if i == 3 { 99 } else { 0 });
    }
    push_i32(&mut p, 1); // 1 CE str
    p.push(5);
    for i in 0..5 {
        push_str_u32(&mut p, if i == 0 { "cs5" } else { "" });
    }

    // Sec 5: Hero
    push_minimal_chara(&mut p);
    push_i32(&mut p, 0); // n_fol
    p.extend_from_slice(&[0u8; 2]);
    push_i32(&mut p, 0); // n1
    push_i32(&mut p, 0); // n2 (sver>=138)

    // Sec 6: Pictures
    push_u16(&mut p, 0);

    // Sec 7: CDB (with tag=120_000 and NO extra string!)
    p.push(CDB_MARKER);
    push_i32(&mut p, 1);
    p.extend_from_slice(&CDB_TYPE_SEPARATOR);
    push_u32(&mut p, 120_000);
    push_u32(&mut p, 2); // 2 fields: 1 int + 1 str
    push_u32(&mut p, 1000);
    push_u32(&mut p, 2000);
    push_u32(&mut p, 1); // 1 row
    push_i32(&mut p, cdb_int);
    push_str_u32(&mut p, "saved_cdb_str");

    // Sec 8: Trail
    p.push(0);
    p.push(SAV_MARKER);
    p
}

pub(crate) fn encrypt_mode_01_or_03(payload: &[u8], mode: u8, s_byte: u8) -> Vec<u8> {
    let mut header = [0u8; 20];
    header[0] = 0x12;
    header[1] = 0x34;
    header[5] = 0x56;
    header[6] = 0x55; // UTF-8
    header[8] = mode;
    header[9] = s_byte;
    header[11] = 7;
    header[14] = 13;
    let xor_all = payload.iter().fold(0u8, |acc, &b| acc ^ b);
    let cksum = compute_sav_checksum(xor_all, s_byte);
    header[4] = (cksum >> 8) as u8;
    header[7] = (cksum & 0xFF) as u8;

    let mut buf = header.to_vec();
    if mode == 0x01 {
        buf.extend_from_slice(payload);
    } else {
        let mut single = Vec::new();
        let n = payload.len();
        if n < 15 {
            single.push((n as u8) << 4);
        } else {
            single.push(0xF0);
            let mut extra = n - 15;
            while extra >= 255 {
                single.push(255);
                extra -= 255;
            }
            single.push(extra as u8);
        }
        single.extend_from_slice(payload);
        push_u32(&mut buf, payload.len() as u32);
        push_u32(&mut buf, single.len() as u32);
        buf.extend_from_slice(&single);
    }

    let x = (u32::from(buf[0]) << 16) | (u32::from(buf[1]) << 8) | u32::from(buf[5]);
    let y = (x << 13) ^ x;
    let z = (y >> 17) ^ y;
    let mut mt = Mt19937::new((z << 5) ^ z);
    let mut key = [0u8; 128];
    for slot in &mut key {
        *slot = (mt.next_u32() & 0xFF) as u8;
    }
    for (i, byte) in buf.iter_mut().enumerate().skip(20) {
        *byte ^= key[i % 128];
    }
    if mode == 0x03 {
        let a = 20usize + usize::from(buf[11] % 30);
        let b = 80usize + usize::from(buf[14] % 40);
        if b + 20 <= buf.len() {
            let (left, right) = buf.split_at_mut(b);
            left[a..a + 20].swap_with_slice(&mut right[..20]);
        }
    }
    buf
}

#[test]
fn native_sav_modes_00_01_02_03_checksums_and_full_payload_decode() {
    let payload = build_synthetic_sver146_payload(20, "日本語テスト", 4242);
    let bank = DatabaseBank::default();

    // Mode 0x00 (WOLF 2.x 3-seed MSVC LCG)
    let mut raw00 = vec![0u8; 20];
    raw00[0] = 5;
    raw00[3] = 9;
    raw00[6] = 0x55;
    raw00[8] = 0x00;
    raw00[9] = 17;
    raw00.extend_from_slice(&payload);
    for (seed, step) in [(raw00[0], 1usize), (raw00[3], 2), (raw00[9], 5)] {
        let mut rng = MsvcRng::new(u32::from(seed));
        let mut j = 20;
        while j < raw00.len() {
            raw00[j] ^= (rng.next_u15() >> 12) as u8;
            j += step;
        }
    }

    // Modes 0x01, 0x02, 0x03 covering all three checksum branches `s % 3 in {0, 1, 2}`
    let raw01 = encrypt_mode_01_or_03(&payload, 0x01, 33); // 33 % 3 == 0
    let raw02 = encrypt_mode_01_or_03(&payload, 0x02, 76); // 76 % 3 == 1
    let raw03 = encrypt_mode_01_or_03(&payload, 0x03, 101); // 101 % 3 == 2

    for (label, raw) in [
        ("mode 0x00", raw00),
        ("mode 0x01", raw01),
        ("mode 0x02", raw02),
        ("mode 0x03", raw03),
    ] {
        let decoded = decode_native_sav(&raw, &bank).expect(label);
        assert_eq!(decoded.title, "UnitTestGame", "{label}");
        assert_eq!(decoded.save_version, 146, "{label}");
        assert_eq!(decoded.map_id, 5, "{label}");
        assert_eq!(decoded.world.systems.number(24), 1, "{label}");
        assert_eq!(decoded.world.systems.number(100), 80, "{label}");
        assert_eq!(decoded.world.globals.number(27), 20, "{label}");
        assert_eq!(decoded.world.globals.number(100_001), 777, "{label}");
        assert_eq!(decoded.world.globals.string(0), "日本語テスト", "{label}");
        assert_eq!(decoded.world.commons.number(3), 99, "{label}");
        assert_eq!(decoded.world.commons.string(5), "cs5", "{label}");
        assert_eq!(
            decoded
                .world
                .databases
                .read_number(crate::arithmetic::DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            4242,
            "{label}"
        );
        assert_eq!(
            decoded
                .world
                .databases
                .read_text(crate::arithmetic::DatabaseAddress {
                    kind: DatabaseKind::Mutable,
                    type_id: 0,
                    row: 0,
                    field: 1,
                })
                .unwrap(),
            "saved_cdb_str",
            "{label}"
        );
    }

    // Tampered checksum byte must be rejected!
    let mut bad = encrypt_mode_01_or_03(&payload, 0x03, 101);
    bad[4] ^= 0x01;
    assert!(decode_native_sav(&bad, &bank).is_none());
}

#[test]
fn native_sav_import_preserves_mutable_cdb_project_names_from_boot_static_baseline() {
    use wolf_data::{
        Database, DatabaseProject, DatabaseProjectField, DatabaseProjectType, DatabaseRow,
        DatabaseType, Span, TextEncoding, WolfString,
    };

    let ws = |s: &str| WolfString {
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
        span: Span::new(0, 0),
    };
    let mut_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 120_000,
            extra: None,
            fields: vec![1000, 2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![10],
                strings: vec![ws("boot_str")],
            }],
        }],
        terminator: 0xC4,
    };
    let mut_proj = DatabaseProject {
        types: vec![DatabaseProjectType {
            span: Span::new(0, 0),
            name: ws("基本システム用変数"),
            description: ws(""),
            fields: vec![
                DatabaseProjectField {
                    name: ws("スコア"),
                    field_type: 0,
                    memo: ws(""),
                    string_args: Vec::new(),
                    int_args: Vec::new(),
                    default_value: 77,
                },
                DatabaseProjectField {
                    name: ws("ログ格納"),
                    field_type: 1,
                    memo: ws(""),
                    string_args: Vec::new(),
                    int_args: Vec::new(),
                    default_value: 0,
                },
            ],
            row_names: vec![ws("初期行")],
            raw_field_type_list_size: 2,
        }],
    };

    let mut boot_bank = DatabaseBank::new();
    boot_bank
        .load(DatabaseKind::Mutable, &mut_db, Some(&mut_proj))
        .unwrap();
    boot_bank.freeze_boot_static_baseline();
    // Simulate `WolfEngine::boot_static_databases` (`tables` is empty; only `boot_static` Arc exists).
    let baseline = boot_bank.boot_static_baseline();

    let payload = build_synthetic_sver146_payload(20, "s0", 4242);
    let raw = encrypt_mode_01_or_03(&payload, 0x03, 101);
    let decoded = decode_native_sav(&raw, &baseline).expect("decode against boot baseline");

    assert_eq!(
        decoded
            .world
            .databases
            .resolve_type_name(DatabaseKind::Mutable, "基本システム用変数")
            .unwrap(),
        0
    );
    assert_eq!(
        decoded
            .world
            .databases
            .resolve_field_name(DatabaseKind::Mutable, 0, "ログ格納")
            .unwrap(),
        1
    );
    assert_eq!(
        decoded
            .world
            .databases
            .resolve_row_name(DatabaseKind::Mutable, 0, "初期行")
            .unwrap(),
        0
    );
    assert_eq!(
        decoded
            .world
            .databases
            .read_number(crate::arithmetic::DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        4242
    );
}

#[test]
fn native_sav_sec8_replay_stream_flag1_decodes_inputs_and_rng_seeds() {
    let mut payload = build_synthetic_sver146_payload(5, "replay", 11);
    // Replace trailing `[flag=0, 0x19]` with `flag=1` + 4 replay entries + `0x19`.
    let tail_start = payload.len() - 2;
    assert_eq!(&payload[tail_start..], &[0x00, SAV_MARKER]);
    payload.truncate(tail_start);
    payload.push(0x01); // flag == 1
    push_u32(&mut payload, 4); // 4 entries
    payload.push(0xFA); // SeedLoad
    push_i32(&mut payload, 987_654);
    payload.push(0x01); // Input frame
    payload.push(0x2B);
    payload.push(0x00); // Idle input frame
    payload.push(0x00);
    payload.push(0xFB); // SeedCheck
    push_i32(&mut payload, 987_654);
    payload.push(SAV_MARKER);

    let raw = encrypt_mode_01_or_03(&payload, 0x03, 42);
    let decoded = decode_native_sav(&raw, &DatabaseBank::default()).expect("decode replay sav");
    assert!(decoded.replay.enabled);
    assert_eq!(decoded.replay.initial_seed(), Some(987_654));
    assert_eq!(
        decoded.replay.entries,
        vec![
            NativeReplayEntry::SeedLoad(987_654),
            NativeReplayEntry::Input {
                kind: 0x01,
                buttons: 0x2B,
            },
            NativeReplayEntry::Input {
                kind: 0x00,
                buttons: 0x00,
            },
            NativeReplayEntry::SeedCheck(987_654),
        ]
    );
    assert_eq!(decoded.sec8_trail, vec![0x2B, 0x00]);
}

#[test]
fn native_sav_decode_picture_text_restores_compiled_binary_richtext_tags() {
    use wolf_data::TextEncoding;

    // Exact compiled binary packets verified from GamePro.exe `0x95e050..0x95f480` and real
    // `魔界国` / `光の精霊が死んだ` saves:
    //   01 02 14               -> <C>
    //   01 04 11 0f 01         -> \font[1]
    //   01 05 03 0e 1f 01      -> \f[17]
    //   01 06 02 0e 0e 11 01   -> \c[3]
    //   01 02 05               -> \E
    //   01 03 07 7b            -> \-[3]
    //   GBK "HP 509"
    //   01 02 06               -> \N
    //   01 02 28               -> \sh+
    let mut raw = Vec::new();
    raw.extend_from_slice(&[0x01, 0x02, 0x14]);
    raw.extend_from_slice(&[0x01, 0x04, 0x11, 0x0f, 0x01]);
    raw.extend_from_slice(&[0x01, 0x05, 0x03, 0x0e, 0x1f, 0x01]);
    raw.extend_from_slice(&[0x01, 0x06, 0x02, 0x0e, 0x0e, 0x11, 0x01]);
    raw.extend_from_slice(&[0x01, 0x02, 0x05]);
    raw.extend_from_slice(&[0x01, 0x03, 0x07, 0x7b]);
    raw.extend_from_slice(b"HP 509 ");
    // GBK bytes for "生命" = 0xC9 0xFA 0xC3 0xFC
    raw.extend_from_slice(&[0xC9, 0xFA, 0xC3, 0xFC]);
    raw.extend_from_slice(&[0x01, 0x02, 0x06]);
    raw.extend_from_slice(&[0x01, 0x02, 0x28]);
    // Also verify signed offset tags (`\space[-5]`: -5+1000=995 = 15*64+35 -> 0x1d, 0x31)
    raw.extend_from_slice(&[0x01, 0x04, 0x12, 0x1d, 0x31]);
    // `\mx[-10]`: -10+5000=4990 = 77*64+62 -> 0x5b, 0x4c
    raw.extend_from_slice(&[0x01, 0x05, 0x18, 0x5b, 0x4c, 0x01]);

    let path = NativeSavPath {
        raw,
        is_utf8: false,
    };
    let decoded = path.decode_picture_text(TextEncoding::Gbk);
    assert_eq!(
        decoded,
        "<C>\\font[1]\\f[17]\\c[3]\\E\\-[3]HP 509 生命\\N\\sh+\\space[-5]\\mx[-10]"
    );

    // Must parse cleanly through `wolf_core::rich_text::parse_rich_text_lenient`!
    let tokens = crate::rich_text::parse_rich_text_lenient(&decoded).expect("valid rich text");
    assert!(tokens.contains(&crate::rich_text::RichTextToken::Align(
        crate::rich_text::TextAlign::Center
    )));
    assert!(tokens.contains(&crate::rich_text::RichTextToken::FontFace(1)));
    assert!(tokens.contains(&crate::rich_text::RichTextToken::FontSize(17)));
    assert!(tokens.contains(&crate::rich_text::RichTextToken::Color(3)));
    assert!(tokens.contains(&crate::rich_text::RichTextToken::Edge(true)));
    assert!(tokens.contains(&crate::rich_text::RichTextToken::CharacterCompression(3)));
}
