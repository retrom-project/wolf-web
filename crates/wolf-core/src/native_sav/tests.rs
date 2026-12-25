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

    // Mode 0x00 (WOLF 2.x 3-seed MSVC LCG + 1-byte additive checksum in `header[2]`)
    let mut raw00 = vec![0u8; 20];
    raw00[0] = 5;
    raw00[2] = payload.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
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

fn populate_wire_order_test_pictures(
    pics: &mut crate::picture::PictureManager,
    world: &WorldState,
    assets: &mut import_tests::TestAssets,
) {
    use crate::picture::{
        NativeImagePicRestore, NativePicCommon, NativePicEffectsRestore, NativeTextPicRestore,
        NativeVideoPicRestore,
    };
    use crate::render_scene::BlendMode;
    use crate::rich_text::TextReveal;

    let base_common = NativePicCommon {
        anchor: 0,
        blend: BlendMode::Normal,
        pos: [10, 20],
        opacity: 255,
        scale: [100, 100],
        rotation: 0,
        color: [100, 100, 100],
        map_relative: false,
        masked: false,
    };
    // Pic 1: paused looping video with distinctive 5-int wire payload `[4321, 0, 1, 70, 150]`.
    pics.restore_native_video_picture(NativeVideoPicRestore {
        id: 1,
        path: "Movie/v.ogv".into(),
        size: [320, 240],
        video: Some(NativeVideoState {
            position_ms: 4321,
            playing: 0,
            looping: 1,
            volume_pct: 70,
            speed_pct: 150,
        }),
        common: NativePicCommon { ..base_common },
    });
    // Pic 2: non-video image with clockwise free-deform `[TL=(11,12), TR=(110,14), BR=(115,92), BL=(8,90)]`.
    pics.restore_native_image_picture(NativeImagePicRestore {
        id: 2,
        path: "Picture/a.png".into(),
        sheet_size: [64, 64],
        crop: None,
        div: [1, 1],
        pattern: 1,
        common: NativePicCommon {
            map_relative: true,
            masked: true,
            ..base_common
        },
    });
    pics.apply_native_picture_effects(
        2,
        NativePicEffectsRestore {
            duration: 20,
            remaining: 8,
            free_deform: Some(NativeFreeDeform {
                active: true,
                to_corners: [[11, 12], [110, 14], [115, 92], [8, 90]],
                from_corners: Some([[1, 2], [100, 3], [104, 85], [4, 80]]),
            }),
            sharp: true,
            ..NativePicEffectsRestore::default()
        },
    );
    // Pic 3: fade-deleting image (`deleting=true, duration=20, remaining=9`).
    pics.restore_native_image_picture(NativeImagePicRestore {
        id: 3,
        path: "Picture/a.png".into(),
        sheet_size: [64, 64],
        crop: None,
        div: [1, 1],
        pattern: 1,
        common: NativePicCommon { ..base_common },
    });
    pics.apply_native_picture_effects(
        3,
        NativePicEffectsRestore {
            duration: 20,
            remaining: 9,
            deleting: true,
            ..NativePicEffectsRestore::default()
        },
    );
    // Pic 4: text picture (`pic_type == 1` defaults to `(-1, -1, 0, 100, 100)`).
    let layout = crate::vm::picture_cmd::layout_picture_text(
        "hi",
        16,
        false,
        pics,
        world,
        Some(assets),
        None,
    )
    .unwrap();
    let mut reveal =
        TextReveal::from_layout_styled_with_shadow(&layout, 0, &world.text_color_palette(), 0, 1);
    reveal.reveal_all();
    pics.restore_native_text_picture(NativeTextPicRestore {
        id: 4,
        source_text: "hi".into(),
        reveal,
        common: base_common,
    });
}

#[test]
fn pic_video_wire_order_defaults_free_deform_z_order_and_fade_deleting_roundtrip() {
    use super::import_tests::{TestAssets, setup_two_map_engine};
    use crate::host::AssetHost;
    use crate::picture::PictureManager;
    use crate::vm::VmConfig;
    use wolf_data::TextEncoding;

    let mut assets = TestAssets::new();
    assets.insert_image("Picture/a.png", [64, 64]);
    assets.insert_image("Movie/v.ogv", [320, 240]);
    let (engine, _) = setup_two_map_engine(&mut assets);
    let ts_bytes = assets.read_bytes("BasicData/TileSetData.dat").unwrap();
    let tilesets =
        wolf_data::parse_tilesets(&ts_bytes, &wolf_data::ParseOptions::default()).unwrap();
    let game_dat_bytes = assets.read_bytes("BasicData/Game.dat").unwrap();
    let game_config =
        wolf_data::parse_game(&game_dat_bytes, &wolf_data::ParseOptions::default()).unwrap();

    let mut pics = PictureManager::new(320, 240).unwrap();
    populate_wire_order_test_pictures(&mut pics, &engine.world, &mut assets);

    let mut snap = engine.create_snapshot();
    snap.pictures = pics;
    let opts = NativeSavExportOptions::default();
    let raw = export_snapshot_to_native_sav(&snap, &opts).unwrap();
    let (_, plain) = decrypt_native_sav(&raw).unwrap();

    // Verify exact native wire order of `Pic+0x4f0..+0x500`: `[4321, 0, 1, 70, 150]`.
    let video_needle: Vec<u8> = [4321i32, 0, 1, 70, 150]
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect();
    assert!(
        plain.windows(video_needle.len()).any(|w| w == video_needle),
        "decrypted .sav must serialize video state in exact GamePro.exe [pos, playing, loop, vol, speed] order"
    );
    // Verify exact native Z-order `[TL, TR, BL, BR]` for free_deform `to_x` & `to_y`:
    // clockwise `[11, 110, 115, 8]` -> wire `[11, 110, 8, 115]`, Y `[12, 14, 92, 90]` -> `[12, 14, 90, 92]`.
    let deform_needle: Vec<u8> = [11i32, 110, 8, 115, 12, 14, 90, 92]
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect();
    assert!(
        plain
            .windows(deform_needle.len())
            .any(|w| w == deform_needle),
        "decrypted .sav must serialize free_deform corners in native Z-order [TL, TR, BL, BR]"
    );

    let dec = decode_native_sav(&raw, &DatabaseBank::default()).unwrap();
    assert_eq!(
        dec.pictures[0].video,
        Some(NativeVideoState {
            position_ms: 4321,
            playing: 0,
            looping: 1,
            volume_pct: 70,
            speed_pct: 150,
        })
    );
    assert_eq!(
        dec.pictures[1].video,
        Some(NativeVideoState {
            position_ms: 0,
            playing: 1,
            looping: 0,
            volume_pct: 100,
            speed_pct: 100,
        })
    );
    assert_eq!(
        dec.pictures[1].free_deform.unwrap().to_corners,
        [[11, 12], [110, 14], [115, 92], [8, 90]]
    );
    assert_eq!(
        dec.pictures[1].free_deform.unwrap().from_corners,
        Some([[1, 2], [100, 3], [104, 85], [4, 80]])
    );
    assert!(dec.pictures[1].map_relative && dec.pictures[1].masked && dec.pictures[1].sharp);
    assert!(!dec.pictures[1].deleting);
    assert!(dec.pictures[2].deleting && !dec.pictures[2].deleted && dec.pictures[2].remaining == 9);
    assert_eq!(
        dec.pictures[3].video,
        Some(NativeVideoState {
            position_ms: -1,
            playing: -1,
            looping: 0,
            volume_pct: 100,
            speed_pct: 100,
        })
    );

    // Re-import and verify Pic 3 continues fading out and deletes itself after 9 ticks!
    let ctx = NativeSavImportCtx {
        game_identity: &engine.game_identity,
        parse_opts: &wolf_data::ParseOptions::default(),
        game_config: &game_config,
        tilesets: &tilesets,
        viewport: [320, 240],
        base_screen_scale: 1,
        boot_static_databases: &engine.world.databases,
        vm_config: VmConfig::default(),
        text_encoding: TextEncoding::Utf8,
    };
    let mut reimp = import_decoded_native_sav_to_snapshot(&dec, &ctx, &mut assets).unwrap();
    assert_eq!(reimp.pictures.picture_count(), 4);
    for _ in 0..9 {
        reimp.pictures.tick(1).unwrap();
    }
    assert_eq!(
        reimp.pictures.picture_count(),
        3,
        "restored fade-deleting picture must auto-delete after its remaining 9 ticks"
    );
}

#[test]
fn chara_hidden_flag_zeroed_active_self_vars_and_leading_neg1_tile_sentinel() {
    use super::import_tests::{TestAssets, setup_two_map_engine};
    use crate::host::AssetHost;
    use crate::vm::VmConfig;
    use wolf_data::TextEncoding;

    let mut assets = TestAssets::new();
    let (mut engine, _) = setup_two_map_engine(&mut assets);
    let ts_bytes = assets.read_bytes("BasicData/TileSetData.dat").unwrap();
    let tilesets =
        wolf_data::parse_tilesets(&ts_bytes, &wolf_data::ParseOptions::default()).unwrap();
    let game_dat_bytes = assets.read_bytes("BasicData/Game.dat").unwrap();
    let game_config =
        wolf_data::parse_game(&game_dat_bytes, &wolf_data::ParseOptions::default()).unwrap();

    // Load Map 1 (which contains Event 0) onto the engine.
    let map1_bytes = assets.read_bytes("MapData/Map001.mps").unwrap();
    let parsed_map1 =
        wolf_data::parse_map(&map1_bytes, &wolf_data::ParseOptions::default()).unwrap();
    let scene1 = crate::scene::MapScene::load(
        1,
        &parsed_map1.value,
        tilesets.tilesets[0].clone(),
        Some(&game_config),
        [5, 4],
        &engine.world,
    )
    .unwrap();
    engine.scene = Some(scene1);
    engine.world.active_map_id = Some(1);

    // 1. Seed stale non-zero self-vars in `world.map_events` on active Map 1, then zero slot 3
    //    in `world.events` (simulating gameplay clearing a previously non-zero active self-var).
    let active_map = engine.scene.as_ref().unwrap().map_id;
    engine
        .world
        .map_events
        .entry((active_map, 0))
        .or_default()
        .set_number(3, 555);
    engine
        .world
        .map_events
        .entry((active_map, 0))
        .or_default()
        .set_number(4, 888);
    engine.world.events.entry(0).or_default().set_number(3, 0);

    // 2. Make Hero and Event 0 active graphicless actors (`erased == false`, no graphic/tile).
    let sc = engine.scene.as_mut().unwrap();
    sc.player.graphic.clear();
    sc.player.tile_id = -1;
    let ev0 = &mut sc.events.get_mut(&0).unwrap().actor;
    ev0.erased = false;
    ev0.graphic.clear();
    ev0.tile_id = -1;

    let opts = NativeSavExportOptions::default();
    let raw_active = export_snapshot_to_native_sav(&engine.create_snapshot(), &opts).unwrap();
    let dec_active = decode_native_sav(&raw_active, &DatabaseBank::default()).unwrap();
    assert_eq!(
        dec_active.hero.hero.hidden_flag, 0,
        "graphicless hero must export hidden_flag=0"
    );
    let dec_ev0 = dec_active.map.events.iter().find(|e| e.id == 0).unwrap();
    assert_eq!(
        dec_ev0.hidden_flag, 0,
        "active graphicless map event must export hidden_flag=0"
    );
    assert_eq!(
        dec_active.world.events[&0].number(3),
        0,
        "zeroed active-map self-var must not resurrect stale value from world.map_events"
    );
    assert_eq!(dec_active.world.events[&0].number(4), 888);

    // Zeroing the last remaining non-zero slot prunes the event/map bank completely.
    engine.world.events.entry(0).or_default().set_number(4, 0);
    let raw_all_zero = export_snapshot_to_native_sav(&engine.create_snapshot(), &opts).unwrap();
    let dec_all_zero = decode_native_sav(&raw_all_zero, &DatabaseBank::default()).unwrap();
    assert!(
        dec_all_zero.world.events.is_empty() && dec_all_zero.world.map_events.is_empty(),
        "zeroing all active-map self-vars must prune empty map/event banks"
    );

    // 3. Now mark Event 0 as `op=173` erased EVEN WHILE it holds a graphic/tile, and verify
    //    export -> decode -> import keeps it erased, invisible, and page-less!
    let sc = engine.scene.as_mut().unwrap();
    let ev0 = &mut sc.events.get_mut(&0).unwrap().actor;
    ev0.erased = true;
    ev0.graphic = "CharaChip/npc.png".into();
    ev0.tile_id = 7;
    let raw_erased = export_snapshot_to_native_sav(&engine.create_snapshot(), &opts).unwrap();
    let dec_erased = decode_native_sav(&raw_erased, &DatabaseBank::default()).unwrap();
    assert_eq!(
        dec_erased
            .map
            .events
            .iter()
            .find(|e| e.id == 0)
            .unwrap()
            .hidden_flag,
        1
    );
    let ctx = NativeSavImportCtx {
        game_identity: &engine.game_identity,
        parse_opts: &wolf_data::ParseOptions::default(),
        game_config: &game_config,
        tilesets: &tilesets,
        viewport: [320, 240],
        base_screen_scale: 1,
        boot_static_databases: &engine.world.databases,
        vm_config: VmConfig::default(),
        text_encoding: TextEncoding::Utf8,
    };
    let reimp_erased =
        import_decoded_native_sav_to_snapshot(&dec_erased, &ctx, &mut assets).unwrap();
    let ev0_r = &reimp_erased.scene.as_ref().unwrap().events[&0].actor;
    assert!(ev0_r.erased, "hidden_flag=1 must restore actor.erased=true");
    assert!(ev0_r.active_page.is_none());
    assert!(ev0_r.graphic.is_empty());
    assert_eq!(ev0_r.tile_id, -1);

    // 4. Leading `-1` tile must safely fall back to the `-1` no-tiles sentinel without stream desync.
    let mut dec_neg1 = dec_active;
    let n_tiles = dec_neg1.map.layers * dec_neg1.map.width * dec_neg1.map.height;
    let mut tiles = vec![5i32; n_tiles];
    tiles[0] = -1;
    dec_neg1.map.tiles = Some(tiles);
    let raw_neg1 = encode_native_sav(&dec_neg1, &opts).unwrap();
    let dec_neg1_back = decode_native_sav(&raw_neg1, &DatabaseBank::default())
        .expect("leading -1 tile must not desync Sec 2 stream");
    assert!(dec_neg1_back.map.tiles.is_none());
}

#[test]
fn native_pc_export_compiled_richtext_matches_real_game_exe_packets_and_roundtrips() {
    use super::writer::compile_picture_text_bytes;
    use wolf_data::TextEncoding;

    // 1. Exact byte-for-byte match against real `魔界国 SaveData03.sav` (`Game.exe`) HUD packets!
    assert_eq!(
        compile_picture_text_bytes("\\font[1]\\f[26]509", false, TextEncoding::Gbk),
        vec![
            0x01, 0x04, 0x11, 0x0f, 0x01, 0x01, 0x05, 0x03, 0x0e, 0x28, 0x01, b'5', b'0', b'9'
        ]
    );
    assert_eq!(
        compile_picture_text_bytes("\\c[3]\\font[1]\\f[16]10", false, TextEncoding::Gbk),
        vec![
            0x01, 0x06, 0x02, 0x0e, 0x0e, 0x11, 0x01, 0x01, 0x04, 0x11, 0x0f, 0x01, 0x01, 0x05,
            0x03, 0x0e, 0x1e, 0x01, b'1', b'0'
        ]
    );
    assert_eq!(
        compile_picture_text_bytes(
            " \\ax[140]\n<R>\\ay[0]\\f[20]1317\\f[16] G",
            false,
            TextEncoding::Gbk
        ),
        vec![
            0x20, 0x01, 0x05, 0x1d, 0x5e, 0x22, 0x01, 0x0a, 0x01, 0x02, 0x15, 0x01, 0x05, 0x1e,
            0x5c, 0x16, 0x01, 0x01, 0x05, 0x03, 0x0e, 0x22, 0x01, b'1', b'3', b'1', b'7', 0x01,
            0x05, 0x03, 0x0e, 0x1e, 0x01, b' ', b'G'
        ]
    );

    // 2. Full tag coverage compile -> decode roundtrip with GBK (`Auto`) & UTF-8 text.
    let full = concat!(
        "<C>\\font[1]\\f[17]\\c[3]\\E\\-[3]HP 509 古代遗迹\\N\\sh+\\sh-\\A+\\A-",
        "\\space[-5]\\mx[-10]\\my[12]\\ax[140]\\ay[-20]\\bx[5]\\f+[-2]",
        "\\cE[2]\\wE[3]\\cS[1]\\cR[4]\\fR[8]\\i[7]\\iS[9]\\isize[120]\\sp[80]\\m[24]",
        "<L><R>\\r[漢,かん]\\img[Picture/a.png]\\imgS[Picture/b.png]\\\\\\<\\>\\.\\!\\^"
    );
    for (is_utf8, enc) in [(true, TextEncoding::Utf8), (false, TextEncoding::Auto)] {
        let compiled = compile_picture_text_bytes(full, is_utf8, enc);
        assert!(
            !compiled.windows(3).any(|w| w == b"\\c[" || w == b"\\f["),
            "compiled bytes must not leak literal \\c[/\\f[ escapes"
        );
        let decoded = NativeSavPath {
            raw: compiled,
            is_utf8,
        }
        .decode_picture_text(if is_utf8 {
            TextEncoding::Utf8
        } else {
            TextEncoding::Gbk
        });
        assert_eq!(decoded, full, "roundtrip mismatch is_utf8={is_utf8}");
    }
}

#[test]
fn native_pc_export_tile_flags_screen_tone_key_assigns_and_mode00_checksum() {
    use super::import_tests::{TestAssets, setup_two_map_engine};
    use crate::host::AssetHost;
    use crate::picture::{NativePicCommon, NativeTextPicRestore, PictureManager, ScreenToneFlash};
    use crate::render_scene::BlendMode;
    use crate::rich_text::TextReveal;
    use crate::vm::VmConfig;
    use wolf_data::TextEncoding;

    let mut assets = TestAssets::new();
    let (mut engine, _) = setup_two_map_engine(&mut assets);
    let ts_bytes = assets.read_bytes("BasicData/TileSetData.dat").unwrap();
    let tilesets =
        wolf_data::parse_tilesets(&ts_bytes, &wolf_data::ParseOptions::default()).unwrap();
    let game_dat_bytes = assets.read_bytes("BasicData/Game.dat").unwrap();
    let game_config =
        wolf_data::parse_game(&game_dat_bytes, &wolf_data::ParseOptions::default()).unwrap();

    // Give active Map 0 distinctive passability/priority flags (`0x0F`, `0x10`, `0x100`, `0x200`).
    let sc = engine.scene.as_mut().unwrap();
    sc.tileset.flags = vec![0, 0x0F, 0x10, 0x100, 0x200, 0x0F, 0, 0x10];

    // Add a styled HUD text picture to verify exported `.sav` uses compiled `0x01` packets.
    let mut pics = PictureManager::new(320, 240).unwrap();
    let hud_text = "\\-[3]\\E\\c[4]\\f[25]古代遗迹";
    let layout = crate::vm::picture_cmd::layout_picture_text(
        hud_text,
        16,
        false,
        &pics,
        &engine.world,
        Some(&mut assets),
        None,
    )
    .unwrap();
    let mut reveal = TextReveal::from_layout_styled_with_shadow(
        &layout,
        0,
        &engine.world.text_color_palette(),
        0,
        1,
    );
    reveal.reveal_all();
    pics.restore_native_text_picture(NativeTextPicRestore {
        id: 5,
        source_text: hud_text.into(),
        reveal,
        common: NativePicCommon {
            anchor: 0,
            blend: BlendMode::Normal,
            pos: [16, 16],
            opacity: 255,
            scale: [100, 100],
            rotation: 0,
            color: [100, 100, 100],
            map_relative: false,
            masked: false,
        },
    });
    // Start with default idle screen tone (`tone_remaining == -1`).
    let mut snap = engine.create_snapshot();
    snap.pictures = pics;

    // 1. Export as WOLF 2.x `sver=128, mode=0x00, is_utf8=false, Auto` (exact `魔界国` target!).
    let opts = NativeSavExportOptions {
        save_version: 128,
        encryption_mode: 0x00,
        is_utf8: false,
        text_encoding: TextEncoding::Auto,
        ..NativeSavExportOptions::default()
    };
    let raw = export_snapshot_to_native_sav(&snap, &opts).unwrap();
    let (is_utf8, plain) = decrypt_native_sav(&raw).expect("mode=0x00 checksum must verify");
    assert!(!is_utf8);
    assert_eq!(
        raw[2],
        plain.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)),
        "header[2] must hold 1-byte additive payload checksum for Game.exe"
    );
    let mut bad_hdr2 = raw.clone();
    bad_hdr2[2] ^= 0x01;
    assert!(
        decrypt_native_sav(&bad_hdr2).is_none(),
        "corrupted mode=0x00 header[2] checksum must be rejected"
    );

    // Wire check: idle 32-byte tone block contains `-1i16, -1i16` at +18..+22 & +28..+32, and
    // default key-assigns `[144, 16, 145, 32, 146, 64]` appear intact!
    let idle_tone_needle = [
        0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0,
        0, 0, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    assert!(
        plain
            .windows(idle_tone_needle.len())
            .any(|w| w == idle_tone_needle),
        "Sec 3 idle 32B screen tone block must write -1 sentinels (never 0/0 idiv crash)"
    );
    let keys_needle: Vec<u8> = DEFAULT_NATIVE_KEY_ASSIGNS
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect();
    assert!(
        plain.windows(keys_needle.len()).any(|w| w == keys_needle),
        "Sec 3 sver>=101 key-assign block must write default [144,16,145,32,146,64]"
    );

    let dec = decode_native_sav_with_encoding(&raw, &engine.world.databases, TextEncoding::Gbk)
        .expect("decode exported sver=128 sav");
    assert_eq!(
        dec.map.tile_flags,
        vec![0, 0x0F, 0x10, 0x100, 0x200, 0x0F, 0, 0x10]
    );
    assert_eq!(dec.media.key_assigns, DEFAULT_NATIVE_KEY_ASSIGNS);
    assert_eq!(dec.media.screen_tone.tone_remaining, -1);
    assert_eq!(dec.pictures.len(), 1);
    assert!(
        dec.pictures[0]
            .content
            .raw_bytes()
            .starts_with(&[0x01, 0x03, 0x07, 0x7b]),
        "exported DynamicText must be compiled into native 0x01 binary rich-text packets"
    );
    assert_eq!(
        dec.pictures[0]
            .content
            .decode_picture_text(TextEncoding::Gbk),
        hud_text
    );

    // 2. Active screen tone fade + flash + custom key assigns roundtrip cleanly!
    let mut dec_custom = dec;
    dec_custom.media.screen_tone = ScreenToneFlash {
        current_tone: [-40, -20, 10],
        target_tone: [-100, -50, 0],
        start_tone: [0, 0, 20],
        tone_remaining: 12,
        tone_duration: 24,
        flash_rgb: [255, 200, 128],
        flash_remaining: 5,
        flash_duration: 10,
    };
    dec_custom.media.key_assigns = [144, 32, 145, 16, 146, 64];
    let raw_custom = encode_native_sav(&dec_custom, &opts).unwrap();
    let dec_back =
        decode_native_sav_with_encoding(&raw_custom, &engine.world.databases, TextEncoding::Gbk)
            .unwrap();
    assert_eq!(dec_back.media.screen_tone, dec_custom.media.screen_tone);
    assert_eq!(dec_back.media.key_assigns, [144, 32, 145, 16, 146, 64]);

    let ctx = NativeSavImportCtx {
        game_identity: &engine.game_identity,
        parse_opts: &wolf_data::ParseOptions::default(),
        game_config: &game_config,
        tilesets: &tilesets,
        viewport: [320, 240],
        base_screen_scale: 1,
        boot_static_databases: &engine.world.databases,
        vm_config: VmConfig::default(),
        text_encoding: TextEncoding::Gbk,
    };
    let reimp = import_decoded_native_sav_to_snapshot(&dec_back, &ctx, &mut assets).unwrap();
    assert_eq!(
        reimp.pictures.export_native_screen_tone(),
        dec_custom.media.screen_tone
    );
}
