use encoding_rs::{BIG5, GBK, SHIFT_JIS};

use crate::lz4::pack_wolf_lz4;
use crate::*;

// ---- Synthetic binary builders for WOLF 2.x & 3.x fixtures ----

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_bytes(out: &mut Vec<u8>, data: &[u8]) {
    push_u32(out, data.len() as u32);
    out.extend_from_slice(data);
}

fn encode_text(text: &str, enc: TextEncoding) -> Vec<u8> {
    match enc {
        TextEncoding::Utf8 | TextEncoding::Auto => text.as_bytes().to_vec(),
        TextEncoding::Cp932 => SHIFT_JIS.encode(text).0.into_owned(),
        TextEncoding::Gbk => GBK.encode(text).0.into_owned(),
        TextEncoding::Big5 => BIG5.encode(text).0.into_owned(),
    }
}

fn push_wolf_str(out: &mut Vec<u8>, text: &str, enc: TextEncoding) {
    let mut raw = encode_text(text, enc);
    raw.push(0);
    push_bytes(out, &raw);
}

fn push_route_cmd(out: &mut Vec<u8>, opcode: u8, args: &[i32]) {
    out.push(opcode);
    out.push(args.len() as u8);
    for &arg in args {
        push_i32(out, arg);
    }
    out.extend_from_slice(&[0x01, 0x00]);
}

type MoveFixture<'a> = ([u8; 5], u8, &'a [(u8, &'a [i32])]);

#[allow(clippy::too_many_arguments)]
fn push_cmd(
    out: &mut Vec<u8>,
    opcode: u32,
    args: &[i32],
    indent: u8,
    strings: &[&str],
    enc: TextEncoding,
    movement: Option<MoveFixture<'_>>,
    extension: Option<&[u8]>,
) {
    out.push((args.len() + 1) as u8);
    push_u32(out, opcode);
    for &arg in args {
        push_i32(out, arg);
    }
    out.push(indent);
    out.push(strings.len() as u8);
    for s in strings {
        push_wolf_str(out, s, enc);
    }
    if let Some((unk, flags, routes)) = movement {
        out.push(1);
        out.extend_from_slice(&unk);
        out.push(flags);
        push_u32(out, routes.len() as u32);
        for &(rop, rargs) in routes {
            push_route_cmd(out, rop, rargs);
        }
    } else {
        out.push(0);
    }
    if let Some(ext) = extension {
        out.push(ext.len() as u8);
        out.extend_from_slice(ext);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_game_dat(
    is_utf8: bool,
    enc: TextEncoding,
    config: &[u8],
    string_count: u32,
    title: &str,
    font: &str,
    width: i16,
    height: i16,
    scale: i16,
    version_word: i16,
    tail: &[u8],
) -> Vec<u8> {
    let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D];
    out.push(if is_utf8 { 0x55 } else { 0x00 });
    push_bytes(&mut out, config);
    push_u32(&mut out, string_count);
    push_wolf_str(&mut out, title, enc);
    push_wolf_str(&mut out, "0000-0000", TextEncoding::Utf8);
    push_bytes(&mut out, b"SECRETKEY");
    push_wolf_str(&mut out, font, enc);

    if string_count >= 8 {
        push_wolf_str(&mut out, "SubFont1", enc);
        push_wolf_str(&mut out, "SubFont2", enc);
        push_wolf_str(&mut out, "SubFont3", enc);
        push_wolf_str(&mut out, "CharaChip/hero.png", enc);
        for idx in 8..string_count {
            push_wolf_str(&mut out, &format!("Extra{idx}"), enc);
        }
    } else if string_count > 4 {
        for idx in 4..(string_count - 1) {
            push_wolf_str(&mut out, &format!("SubFont{idx}"), enc);
        }
        push_wolf_str(&mut out, "CharaChip/old_hero.png", enc);
    }

    let size_pos = out.len();
    push_u32(&mut out, 0); // patched below
    push_u32(&mut out, 7); // unknown_size

    let word_count = 24usize;
    push_u32(&mut out, word_count as u32);
    let mut words = vec![0i16; word_count];
    // Populate realistic non-version value at word[15] (10000 on 2.2x/3.14, 229 on 3.50)
    // so native_version_word() is guaranteed to read word[18].
    words[15] = if version_word >= 330 { 229 } else { 10_000 };
    words[16] = width;
    words[17] = height;
    words[18] = version_word;
    words[22] = scale;
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    push_u32(&mut out, 100);
    push_u32(&mut out, 200);
    out.extend_from_slice(tail);

    let declared = (out.len() - 1) as u32;
    out[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    out
}

fn build_database_fixture(
    is_utf8: bool,
    version: u8,
    enc: TextEncoding,
    include_unused_slot: bool,
) -> Vec<u8> {
    let mut header = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C];
    header.push(if is_utf8 { 0x55 } else { 0x00 });
    header.extend_from_slice(&[0x46, 0x4D, 0x00, version]);

    let mut body = Vec::new();
    push_u32(&mut body, 2); // 2 types

    // Type 0: tag=0 (standard manual type without extra string),
    // interleaved fields [2000 (str 0), 1000 (int 0), 2001 (str 1), 1001 (int 1)]
    body.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut body, 0);
    if include_unused_slot {
        push_u32(&mut body, 5);
        for f in [2000u32, 1000, 0, 2001, 1001] {
            push_u32(&mut body, f);
        }
        push_u32(&mut body, 1); // 1 row
        // 3 integer slots (1000, 0, 1001) then 2 string slots (2000, 2001)
        push_i32(&mut body, 42);
        push_i32(&mut body, -7);
        push_i32(&mut body, 999);
        push_wolf_str(&mut body, "勇者", enc);
        push_wolf_str(&mut body, "剣士", enc);
    } else {
        push_u32(&mut body, 4);
        for f in [2000u32, 1000, 2001, 1001] {
            push_u32(&mut body, f);
        }
        push_u32(&mut body, 2); // 2 rows
        // Row 0
        push_i32(&mut body, 42);
        push_i32(&mut body, -7);
        push_wolf_str(&mut body, "勇者", enc);
        push_wolf_str(&mut body, "剣士", enc);
        // Row 1
        push_i32(&mut body, 100);
        push_i32(&mut body, 200);
        push_wolf_str(&mut body, "魔法使い", enc);
        push_wolf_str(&mut body, "杖", enc);
    }

    // Type 1: tag=120000 with extra string
    body.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut body, 120_000);
    push_u32(&mut body, 1);
    push_wolf_str(&mut body, "ExtraMeta", enc);
    push_u32(&mut body, 2000);
    push_u32(&mut body, 1);
    push_wolf_str(&mut body, "設定", enc);

    body.push(version);

    if version == 0xC4 {
        header.extend_from_slice(&pack_wolf_lz4(&body));
    } else {
        header.extend_from_slice(&body);
    }
    header
}

fn build_tileset_fixture(is_utf8: bool, version: u8, enc: TextEncoding, terminator: u8) -> Vec<u8> {
    let images_per_set: usize = match version {
        0xCF | 0xD0 => 8,
        0xD1 => 16,
        _ => 32,
    };
    let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C];
    out.push(if is_utf8 { 0x55 } else { 0x00 });
    out.extend_from_slice(&[0x46, 0x4D, 0x00, version]);

    push_u32(&mut out, 1); // 1 tileset
    push_wolf_str(&mut out, "森マップ", enc);
    push_wolf_str(&mut out, "MapChip/base.png", enc);
    for i in 1..images_per_set {
        let path = if i == 1 {
            "MapChip/water_FRAME=10.png".to_string()
        } else {
            String::new()
        };
        push_wolf_str(&mut out, &path, enc);
    }
    out.push(0xFF);
    let total_slots = images_per_set + 8;
    push_u32(&mut out, total_slots as u32);
    for i in 0..total_slots {
        out.push((i % 256) as u8);
    }
    out.push(0xFF); // flags_marker
    push_u32(&mut out, total_slots as u32);
    for i in 0..total_slots {
        push_i32(&mut out, (i as i32) * 16);
    }
    out.push(terminator);
    out
}

fn build_common_fixture(
    is_utf8: bool,
    version: u8,
    enc: TextEncoding,
    tail_variant: u8,
    file_terminator: u8,
) -> Vec<u8> {
    let compressed = matches!(version, 0x93 | 0xCC);
    let has_ext = compressed;

    let mut header = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C];
    header.push(if is_utf8 { 0x55 } else { 0x00 });
    header.extend_from_slice(&[0x46, 0x43, 0x00, version]);

    let mut body = Vec::new();
    push_u32(&mut body, 1); // 1 common event

    body.push(0x8E);
    push_u32(&mut body, 5); // id

    // Build 11-byte CommonCondition: flags=0x22 (parallel-if, ==), lhs=2_000_010, rhs=1, rem=[2, 1]
    let mut cond = [0u8; 11];
    cond[0] = 0x22;
    cond[1..5].copy_from_slice(&2_000_010i32.to_le_bytes());
    cond[5..9].copy_from_slice(&1i32.to_le_bytes());
    cond[9] = 2;
    cond[10] = 1;
    body.extend_from_slice(&cond);

    push_wolf_str(&mut body, "共通処理", enc);

    // 2 commands: Message(101) + Move(201) with 1 route step
    push_u32(&mut body, 2);
    push_cmd(
        &mut body,
        101,
        &[],
        0,
        &["こんにちは"],
        enc,
        None,
        has_ext.then_some(&[][..]),
    );
    push_cmd(
        &mut body,
        201,
        &[-1],
        1,
        &[],
        enc,
        Some(([0, 1, 2, 3, 4], 0x03, &[(32, &[10])])),
        has_ext.then_some(&[0xAA, 0xBB][..]),
    );

    push_wolf_str(&mut body, "Memo11", enc);
    push_wolf_str(&mut body, "イベント説明", enc);
    body.push(0x8F);

    // arg_names
    push_u32(&mut body, 1);
    push_wolf_str(&mut body, "引数1", enc);
    // arg_special_types
    push_u32(&mut body, 2);
    body.extend_from_slice(&[0, 1]);
    // arg_choice_strings
    push_u32(&mut body, 1);
    push_u32(&mut body, 1);
    push_wolf_str(&mut body, "選択肢A", enc);
    // arg_choice_values
    push_u32(&mut body, 1);
    push_u32(&mut body, 1);
    push_i32(&mut body, 77);
    // unknown7 (29 bytes)
    body.extend_from_slice(&[0x11; 29]);
    // 100 local_names
    for i in 0..100 {
        let label = if i == 0 { "ローカル0" } else { "" };
        push_wolf_str(&mut body, label, enc);
    }

    match tail_variant {
        0x90 => {
            body.push(0x90);
        }
        0x91 => {
            body.push(0x91);
            push_wolf_str(&mut body, "Ret91", enc);
            body.push(0x91);
        }
        0x92 => {
            body.push(0x91);
            push_wolf_str(&mut body, "Ret91", enc);
            body.push(0x92);
            push_wolf_str(&mut body, "戻り値", enc);
            push_i32(&mut body, 1_600_000);
            body.push(0x92);
        }
        _ => panic!("unsupported tail_variant"),
    }

    body.push(file_terminator);

    if compressed {
        header.extend_from_slice(&pack_wolf_lz4(&body));
    } else {
        header.extend_from_slice(&body);
    }
    header
}

#[allow(clippy::too_many_arguments)]
fn build_map_fixture(
    is_utf8: bool,
    version: u32,
    compress_v101_102: bool,
    enc: TextEncoding,
    layers: u32,
    tiles: Option<&[i32]>,
    width: u32,
    height: u32,
    with_events: bool,
    features: &[u8],
) -> Vec<u8> {
    let mut header = vec![0u8; 10];
    header.extend_from_slice(b"WOLFM\0");
    header.push(if is_utf8 { 0x55 } else { 0x00 });
    header.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut header, version);
    header.push(0x66); // unknown_byte_24

    let has_ext = version >= 103;
    let compressed = version >= 103 || (matches!(version, 101 | 102) && compress_v101_102);

    let mut body = Vec::new();
    push_wolf_str(&mut body, "地図名", enc);
    push_u32(&mut body, 2); // tileset
    push_u32(&mut body, width);
    push_u32(&mut body, height);
    push_u32(&mut body, u32::from(with_events));
    if version >= 103 {
        push_u32(&mut body, 99); // unknown4
        push_u32(&mut body, layers);
    }

    match tiles {
        None => push_i32(&mut body, -1),
        Some(words) => {
            for &w in words {
                push_i32(&mut body, w);
            }
        }
    }

    if with_events {
        body.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
        push_u32(&mut body, 7); // event id
        push_wolf_str(&mut body, "村人A", enc);
        push_u32(&mut body, 1); // x
        push_u32(&mut body, 2); // y
        push_u32(&mut body, 1); // page_count
        body.extend_from_slice(&[0, 0, 0, 0]);

        // Page 0
        body.push(0x79);
        push_i32(&mut body, -1); // tile_id
        push_wolf_str(&mut body, "CharaChip/npc.png", enc);
        body.extend_from_slice(&[2, 1, 255, 0]); // graphic fields

        // 37-byte conditions: trigger=3 (player touch), cond0: op=2, var=2_000_001, val=5
        let mut cond = [0u8; 37];
        cond[0] = 3;
        cond[1] = 2;
        cond[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
        cond[21..25].copy_from_slice(&5i32.to_le_bytes());
        body.extend_from_slice(&cond);

        body.extend_from_slice(&[1, 3, 2, 0]); // movement
        body.push(0x05); // flags
        body.push(0x01); // route_flags

        // 1 page route command
        push_u32(&mut body, 1);
        push_route_cmd(&mut body, 16, &[4, 8]);

        // 2 commands: SetVariable(121) + Message(101)
        push_u32(&mut body, 2);
        push_cmd(
            &mut body,
            121,
            &[2_000_001, 10, 0, 0],
            0,
            &[],
            enc,
            None,
            has_ext.then_some(&[][..]),
        );
        push_cmd(
            &mut body,
            101,
            &[],
            0,
            &["ようこそ！"],
            enc,
            None,
            has_ext.then_some(&[0x55][..]),
        );

        push_u32(&mut body, features.len() as u32);
        body.extend_from_slice(features);
        body.push(0x7A); // page end
        body.push(0x70); // event end
    }

    body.push(0x66); // map end

    if compressed {
        header.extend_from_slice(&pack_wolf_lz4(&body));
    } else {
        header.extend_from_slice(&body);
    }
    header
}

// ---- Encoding Tests ----

#[test]
fn encoding_cp932_gbk_big5_and_utf8_roundtrip() {
    let jp = "ようこそ！勇者の冒険";
    let gbk_str = "没有SE&BGM 只有SE 开启";
    let big5_str = "詩穗梨逃亡 繁體中文測試";

    let jp_raw = SHIFT_JIS.encode(jp).0.into_owned();
    let gbk_raw = GBK.encode(gbk_str).0.into_owned();
    let big5_raw = BIG5.encode(big5_str).0.into_owned();

    // Explicit decoding.
    let s_jp = WolfString::from_raw(
        [jp_raw.as_slice(), &[0]].concat(),
        Span::new(0, jp_raw.len() + 5),
        TextEncoding::Cp932,
        false,
    );
    assert_eq!(s_jp.as_str(), jp);
    assert_eq!(s_jp.encoding, TextEncoding::Cp932);
    assert!(s_jp.utf8_strict().is_err());

    let s_gbk = WolfString::from_raw(
        [gbk_raw.as_slice(), &[0]].concat(),
        Span::new(0, gbk_raw.len() + 5),
        TextEncoding::Gbk,
        false,
    );
    assert_eq!(s_gbk.as_str(), gbk_str);
    assert_eq!(s_gbk.encoding, TextEncoding::Gbk);

    let s_big5 = WolfString::from_raw(
        [big5_raw.as_slice(), &[0]].concat(),
        Span::new(0, big5_raw.len() + 5),
        TextEncoding::Big5,
        false,
    );
    assert_eq!(s_big5.as_str(), big5_str);
    assert_eq!(s_big5.encoding, TextEncoding::Big5);

    // Auto mode on 2.x must NOT misdecode 2-byte GBK 0xC3 0xBB ("没") as UTF-8 "û"!
    let mei_gbk = vec![0xC3, 0xBB, 0x00];
    let s_mei_gbk =
        WolfString::from_raw(mei_gbk.clone(), Span::new(0, 7), TextEncoding::Gbk, false);
    assert_eq!(s_mei_gbk.as_str(), "没");
    let (redecoded, err) =
        WolfString::from_raw(mei_gbk, Span::new(0, 7), TextEncoding::Auto, false)
            .decode_with(TextEncoding::Gbk);
    assert!(!err);
    assert_eq!(redecoded, "没");

    // Legacy detection across CP932, GBK, and Big5 (including Big5 Level 1 trail bytes < 0x80).
    assert_eq!(detect_legacy_encoding(&[&jp_raw]), TextEncoding::Cp932);
    assert_eq!(detect_legacy_encoding(&[&gbk_raw]), TextEncoding::Gbk);
    assert_eq!(detect_legacy_encoding(&[&big5_raw]), TextEncoding::Big5);
    let big5_short = BIG5.encode("詩穗梨逃亡").0.into_owned();
    assert_eq!(detect_legacy_encoding(&[&big5_short]), TextEncoding::Big5);

    // UTF-8 file with stray CP932 bytes falls back gracefully in Auto mode.
    let migrated = WolfString::from_raw(
        [jp_raw.as_slice(), &[0]].concat(),
        Span::new(0, jp_raw.len() + 5),
        TextEncoding::Auto,
        true,
    );
    assert_eq!(migrated.as_str(), jp);
    assert_eq!(migrated.encoding, TextEncoding::Cp932);
}

#[test]
fn encoding_gbk_short_dialogue_kana_assets_big5_and_harmonization() {
    // Regression for short GBK dialogue lines containing ellipsis/punctuation (previously
    // mis-decoded as Big5 `＃＃陞ˋ`, `苤＃＃紱＃＃ˋ`, `苤紱＃＃`, etc.) and GBK-encoded
    // Japanese kana asset paths (`Picture/[アイテム]バット.png`).
    let gbk_cases: &[(&[u8], &str)] = &[
        (&[0xa1, 0xad, 0xa1, 0xad, 0xb0, 0xa5, 0xa3, 0xbf], "……哎？"),
        (
            &[
                0xd0, 0xa1, 0xa1, 0xad, 0xa1, 0xad, 0xb2, 0xd9, 0xa1, 0xad, 0xa1, 0xad, 0xa3, 0xbf,
            ],
            "小……操……？",
        ),
        (&[0xd0, 0xa1, 0xb2, 0xd9, 0xa1, 0xad, 0xa1, 0xad], "小操……"),
        (
            &[
                0x40, 0x31, 0x0a, 0xba, 0xc3, 0xc4, 0xd1, 0xce, 0xc5, 0xb0, 0xa1, 0xa1, 0xad, 0xa1,
                0xad,
            ],
            "@1\n好难闻啊……",
        ),
        (
            &[0xb1, 0xd5, 0xd7, 0xec, 0xa1, 0xaa, 0xa1, 0xaa, 0xa3, 0xa1],
            "闭嘴——！",
        ),
        (
            &[0xc9, 0xed, 0xcc, 0xe5, 0xb2, 0xe2, 0xc1, 0xbf],
            "身体测量",
        ),
        (
            &[
                0x50, 0x69, 0x63, 0x74, 0x75, 0x72, 0x65, 0x2f, 0x5b, 0xa5, 0xa2, 0xa5, 0xa4, 0xa5,
                0xc6, 0xa5, 0xe0, 0x5d, 0xa5, 0xd0, 0xa5, 0xc3, 0xa5, 0xc8, 0x2e, 0x70, 0x6e, 0x67,
            ],
            "Picture/[アイテム]バット.png",
        ),
    ];
    for &(raw, expected) in gbk_cases {
        let mut with_nul = raw.to_vec();
        with_nul.push(0);
        let ws = WolfString::from_raw(
            with_nul,
            Span::new(0, raw.len() + 5),
            TextEncoding::Auto,
            false,
        );
        assert_eq!(ws.as_str(), expected, "raw={raw:02x?}");
        assert_eq!(ws.encoding, TextEncoding::Gbk, "raw={raw:02x?}");
    }

    // Genuine Traditional Chinese Big5 strings must remain cleanly Big5.
    for big5_text in [
        "沒有存檔",
        "系統設定",
        "記憶按鍵位置",
        "ＯＦＦ",
        "垃圾桶。\n裡面塞滿了面紙團。",
        "…一張小筆記。",
        "我…",
    ] {
        let raw = BIG5.encode(big5_text).0.into_owned();
        let ws = WolfString::from_raw(
            [raw.as_slice(), &[0]].concat(),
            Span::new(0, raw.len() + 5),
            TextEncoding::Auto,
            false,
        );
        assert_eq!(ws.as_str(), big5_text);
        assert_eq!(ws.encoding, TextEncoding::Big5);
    }

    // File-level harmonization resolves a tentative minority Big5 string inside a hybrid
    // CP932+GBK file to GBK while preserving original CP932 system/event names untouched.
    let cp932_name = SHIFT_JIS.encode("ショートカット").0.into_owned();
    let gbk_body = GBK.encode("都是我不好。这全都是我的责任。").0.into_owned();
    let gbk_short = GBK.encode("小操").0.into_owned();

    let mut ws_cp = WolfString::from_raw(
        [cp932_name.as_slice(), &[0]].concat(),
        Span::new(0, 1),
        TextEncoding::Auto,
        false,
    );
    let mut ws_gbk = WolfString::from_raw(
        [gbk_body.as_slice(), &[0]].concat(),
        Span::new(0, 1),
        TextEncoding::Auto,
        false,
    );
    // Simulate a short GBK string that tentatively decoded as Big5.
    let mut ws_ambig = WolfString::from_raw(
        [gbk_short.as_slice(), &[0]].concat(),
        Span::new(0, 1),
        TextEncoding::Big5,
        false,
    );
    assert_eq!(ws_ambig.encoding, TextEncoding::Big5);

    harmonize_legacy_cjk([&mut ws_cp, &mut ws_gbk, &mut ws_ambig]);
    assert_eq!(ws_cp.encoding, TextEncoding::Cp932);
    assert_eq!(ws_cp.as_str(), "ショートカット");
    assert_eq!(ws_gbk.encoding, TextEncoding::Gbk);
    assert_eq!(ws_ambig.encoding, TextEncoding::Gbk);
    assert_eq!(ws_ambig.as_str(), "小操");
}

// ---- Game.dat Tests ----

#[test]
fn parse_game_2x_and_3x_layouts_and_notice() {
    // WOLF 2.2x Shift-JIS Game.dat with shorter configuration (24 bytes) and 9 strings.
    let g2 = build_game_dat(
        false,
        TextEncoding::Cp932,
        &[
            16, 4, 0, 0, 0, 0, 0, 3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
        9,
        "古いゲーム",
        "ＭＳ ゴシック",
        640,
        480,
        1000,
        220,
        &[0xDE, 0xAD, 0xBE, 0xEF],
    );
    let parsed2 = parse_game(&g2, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
    assert!(!parsed2.is_utf8);
    assert!(!parsed2.had_guidelines_notice);
    assert_eq!(parsed2.title.as_str(), "古いゲーム");
    assert_eq!(parsed2.font.as_str(), "ＭＳ ゴシック");
    assert_eq!(parsed2.fallback_fonts.len(), 3);
    assert_eq!(parsed2.title_plus().unwrap().as_str(), "Extra8");
    assert_eq!(parsed2.logical_resolution(), Some((640, 480)));
    assert_eq!(parsed2.native_version_word(), Some(220));
    assert_eq!(parsed2.tile_size(), Some(16));
    assert_eq!(parsed2.direction_count(), Some(4));
    assert_eq!(parsed2.pattern_count(), Some(3));
    assert!(parsed2.declared_size_matches());
    assert_eq!(parsed2.opaque_tail, [0xDE, 0xAD, 0xBE, 0xEF]);

    // Older 2.0x–2.1x Game.dat with <18 words derives logical resolution from tile_size * (20, 15),
    // NOT configuration[17] (which can be 1 even on 16px 320x240 games).
    for (tile_px, cfg17, expected_res) in [
        (16u8, 1u8, (320u32, 240u32)),
        (32u8, 1u8, (640u32, 480u32)),
        (40u8, 0u8, (800u32, 600u32)),
    ] {
        let mut cfg_preset = vec![0u8; 20];
        cfg_preset[0] = tile_px;
        cfg_preset[17] = cfg17;
        let mut g2_preset = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00];
        push_bytes(&mut g2_preset, &cfg_preset);
        push_u32(&mut g2_preset, 5);
        push_wolf_str(&mut g2_preset, "歪曲之人", TextEncoding::Gbk);
        push_wolf_str(&mut g2_preset, "0000-0000", TextEncoding::Utf8);
        push_bytes(&mut g2_preset, b"KEY");
        push_wolf_str(&mut g2_preset, "宋体", TextEncoding::Gbk);
        push_wolf_str(&mut g2_preset, "CharaChip/old_hero.png", TextEncoding::Gbk);
        push_u32(&mut g2_preset, 0);
        push_u32(&mut g2_preset, 0);
        push_u32(&mut g2_preset, 16); // < 19 words (2.10 layout): no word[16..=18]
        for idx in 0..16 {
            let val: i16 = if idx == 15 { 10_000 } else { 0 };
            g2_preset.extend_from_slice(&val.to_le_bytes());
        }
        push_u32(&mut g2_preset, 0);
        push_u32(&mut g2_preset, 0);
        let parsed2_old =
            parse_game(&g2_preset, &ParseOptions::with_encoding(TextEncoding::Gbk)).unwrap();
        assert_eq!(parsed2_old.title.as_str(), "歪曲之人");
        assert!(parsed2_old.fallback_fonts.is_empty());
        assert_eq!(parsed2_old.logical_resolution(), Some(expected_res));
        assert_eq!(parsed2_old.native_version_word(), None);
        assert_eq!(
            parsed2_old.default_character_graphic.as_str(),
            "CharaChip/old_hero.png"
        );
    }

    // WOLF 2.2x / 3.14 / 3.50 native_version_word() reads word[18], NOT word[15] (10000 or 229).
    for (utf8, str_cnt, cfg_len, ver) in [
        (false, 9u32, 22usize, 220i16),
        (false, 9, 22, 222),
        (false, 9, 22, 228),
        (false, 9, 22, 229),
        (true, 13, 35, 317),
        (true, 14, 41, 369),
    ] {
        let enc = if utf8 {
            TextEncoding::Utf8
        } else {
            TextEncoding::Cp932
        };
        let cfg = vec![16u8; cfg_len];
        let raw = build_game_dat(
            utf8,
            enc,
            &cfg,
            str_cnt,
            "VerTest",
            "Font",
            640,
            360,
            1000,
            ver,
            &[],
        );
        let parsed = parse_game(&raw, &ParseOptions::with_encoding(enc)).unwrap();
        assert_eq!(parsed.native_version_word(), Some(ver));
        assert_eq!(parsed.word(15), Some(if ver >= 330 { 229 } else { 10_000 }));
    }

    // WOLF 3.5x UTF-8 Game.dat with 14 strings, 43-byte config, and 62-byte guidelines notice.
    let g3 = build_game_dat(
        true,
        TextEncoding::Utf8,
        &[32; 43],
        14,
        "リメイク作品",
        "Noto Sans JP",
        1280,
        720,
        1500,
        369,
        &[0x11, 0x22, 0x33],
    );
    let mut with_notice = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
    with_notice.extend_from_slice(&g3);

    let parsed3 = parse_game(&g3, &ParseOptions::default()).unwrap();
    let parsed3_notice = parse_game(&with_notice, &ParseOptions::default()).unwrap();
    assert!(parsed3_notice.is_utf8);
    assert!(parsed3_notice.had_guidelines_notice);
    assert_eq!(parsed3_notice.title.as_str(), "リメイク作品");
    assert_eq!(parsed3_notice.extra_strings.len(), 6);
    assert_eq!(parsed3_notice.logical_resolution(), Some((1280, 720)));
    assert_eq!(parsed3_notice.native_version_word(), Some(369));
    assert_eq!(parsed3_notice.default_window_scale_permille(), Some(1500));
    assert_eq!(parsed3_notice.opaque_tail_span, parsed3.opaque_tail_span);

    // Truncation everywhere before opaque_tail must fail cleanly.
    for cut in 0..parsed3.opaque_tail_span.start {
        assert!(parse_game(&g3[..cut], &ParseOptions::default()).is_err());
    }
}

// ---- Game.ini Tests ----

#[test]
fn parse_game_ini_multilingual_comments_and_native_rules() {
    // Empty INI uses native defaults.
    let empty = parse_game_ini(&[], &ParseOptions::default()).unwrap();
    assert_eq!(empty.window_mode_flag, 1);
    assert_eq!(empty.se_and_bgm, 3);
    assert_eq!(empty.frame_skip, 0);
    assert_eq!(empty.display_number, 0);
    assert_eq!(empty.monitor_index(), None);

    // GBK comment INI (matching real WOLF 2.01 localized Game.ini structure).
    let gbk_ini = b"Start=0\r\nSoftModeFlag=0\r\nWindowModeFlag=0\r\n\
        SEandBGM=2  # 0:\xc3\xbb\xd3\xd0SE&BGM 1:\xd6\xbb\xd3\xd0SE 2:\xd6\xbb\xd3\xd0BGM\r\n\
        FrameSkip=9\r\nDisplay_Number=2\r\nStart_Window_Scale[x0.1]=1500\r\n";
    let parsed_gbk = parse_game_ini(gbk_ini, &ParseOptions::default()).unwrap();
    assert_eq!(parsed_gbk.encoding, TextEncoding::Gbk);
    assert_eq!(parsed_gbk.window_mode_flag, 0);
    assert_eq!(parsed_gbk.se_and_bgm, 2);
    assert_eq!(parsed_gbk.frame_skip, 2); // clamped 0..=2
    assert_eq!(parsed_gbk.display_number, 2);
    assert_eq!(parsed_gbk.monitor_index(), Some(1));
    assert_eq!(parsed_gbk.start_window_scale, Some(1500));

    // CP932 comment INI.
    let mut cp932_ini = b"WindowModeFlag=1\r\nSEandBGM=3 # ".to_vec();
    cp932_ini.extend_from_slice(&SHIFT_JIS.encode("サウンド設定です").0);
    cp932_ini.extend_from_slice(b"\r\n");
    let parsed_cp932 = parse_game_ini(&cp932_ini, &ParseOptions::default()).unwrap();
    assert_eq!(parsed_cp932.encoding, TextEncoding::Cp932);
    assert_eq!(parsed_cp932.se_and_bgm, 3);

    // Native NUL truncation, first-key wins, and fixed token widths.
    let quirks = parse_game_ini(
        b"WindowModeFlag=1\nWindowModeFlag=0\nDisplay_Number=12\n\0Start_Window_Scale[x0.1]=2000",
        &ParseOptions::default(),
    )
    .unwrap();
    assert_eq!(quirks.window_mode_flag, 1);
    assert_eq!(quirks.display_number, 1); // 1 byte of "12" -> 1
    assert_eq!(quirks.monitor_index(), Some(0));
    assert_eq!(quirks.start_window_scale, None); // after NUL

    // Scale resolution combines Game.ini and Game.dat word[22].
    let g = build_game_dat(
        true,
        TextEncoding::Utf8,
        &[32; 43],
        9,
        "Test",
        "Font",
        1280,
        720,
        1250,
        350,
        &[],
    );
    let game = parse_game(&g, &ParseOptions::default()).unwrap();
    assert!((quirks.resolve_initial_scale(&game) - 1.25).abs() < 1e-6);
    assert!((parsed_gbk.resolve_initial_scale(&game) - 1.5).abs() < 1e-6);
}

// ---- Database Tests ----

#[test]
fn parse_database_2x_uncompressed_and_3x_lz4() {
    // WOLF 2.x uncompressed (0xC1, 0xC2, 0xC3) including unused field slot 0.
    for ver in [0xC1u8, 0xC2, 0xC3] {
        let raw = build_database_fixture(false, ver, TextEncoding::Cp932, true);
        let parsed =
            parse_database(&raw, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
        assert_eq!(parsed.value.version, ver);
        assert!(!parsed.value.is_utf8);
        assert!(!parsed.value.compressed);
        assert_eq!(parsed.value.types.len(), 2);

        let t0 = &parsed.value.types[0];
        assert_eq!(t0.string(0, 0).unwrap().as_str(), "勇者");
        assert_eq!(t0.integer(0, 1), Some(42));
        assert_eq!(t0.integer(0, 2), None); // unused slot 0
        assert_eq!(t0.string(0, 2), None);
        assert_eq!(t0.string(0, 3).unwrap().as_str(), "剣士");
        assert_eq!(t0.integer(0, 4), Some(-7));
        assert_eq!(t0.integer(0, 0), None); // wrong kind
        assert_eq!(t0.string(0, 1), None); // wrong kind

        let t1 = &parsed.value.types[1];
        assert_eq!(t1.tag, 120_000);
        assert_eq!(t1.extra.as_ref().unwrap().as_str(), "ExtraMeta");
        assert_eq!(t1.string(0, 0).unwrap().as_str(), "設定");
    }

    // WOLF 3.x LZ4-compressed (0xC4) with 62-byte guidelines notice.
    let raw_c4 = build_database_fixture(true, 0xC4, TextEncoding::Utf8, false);
    let mut with_notice = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
    with_notice.extend_from_slice(&raw_c4);
    let parsed_c4 = parse_database(&with_notice, &ParseOptions::default()).unwrap();
    assert_eq!(parsed_c4.value.version, 0xC4);
    assert!(parsed_c4.value.is_utf8);
    assert!(parsed_c4.value.compressed);
    assert!(parsed_c4.value.had_guidelines_notice);
    assert_eq!(parsed_c4.value.types[0].rows.len(), 2);
    assert_eq!(
        parsed_c4.value.types[0].string(1, 0).unwrap().as_str(),
        "魔法使い"
    );
    assert_eq!(parsed_c4.value.types[0].integer(1, 3), Some(200));

    // Truncation and trailing bytes must fail.
    for cut in 0..raw_c4.len() {
        assert!(parse_database(&raw_c4[..cut], &ParseOptions::default()).is_err());
    }
    let mut trailing = raw_c4;
    trailing.push(0);
    assert!(matches!(
        parse_database(&trailing, &ParseOptions::default()),
        Err(DataError::TrailingBytes { .. })
    ));
}

#[test]
fn parse_database_project_schema() {
    let mut proj = Vec::new();
    push_u32(&mut proj, 1); // 1 type
    push_wolf_str(&mut proj, "主人公", TextEncoding::Utf8);
    push_u32(&mut proj, 2); // 2 fields
    push_wolf_str(&mut proj, "名前", TextEncoding::Utf8);
    push_wolf_str(&mut proj, "HP", TextEncoding::Utf8);
    push_u32(&mut proj, 1); // 1 row name
    push_wolf_str(&mut proj, "アレックス", TextEncoding::Utf8);
    push_wolf_str(&mut proj, "説明文", TextEncoding::Utf8);
    push_u32(&mut proj, 4); // field_type_list_size (larger than field count, padded)
    proj.extend_from_slice(&[1, 0, 0, 0]);
    push_u32(&mut proj, 2); // memos
    push_wolf_str(&mut proj, "memo0", TextEncoding::Utf8);
    push_wolf_str(&mut proj, "memo1", TextEncoding::Utf8);
    push_u32(&mut proj, 2); // string args per field
    push_u32(&mut proj, 0);
    push_u32(&mut proj, 1);
    push_wolf_str(&mut proj, "pt", TextEncoding::Utf8);
    push_u32(&mut proj, 2); // int args per field
    push_u32(&mut proj, 0);
    push_u32(&mut proj, 1);
    push_i32(&mut proj, 999);
    push_u32(&mut proj, 2); // defaults
    push_i32(&mut proj, 0);
    push_i32(&mut proj, 100);

    let parsed = parse_database_project(&proj, true, &ParseOptions::default()).unwrap();
    assert_eq!(parsed.types.len(), 1);
    assert_eq!(parsed.types[0].name.as_str(), "主人公");
    assert_eq!(parsed.types[0].fields.len(), 2);
    assert_eq!(parsed.types[0].fields[1].default_value, 100);
    assert_eq!(parsed.types[0].fields[1].string_args[0].as_str(), "pt");
}

// ---- TileSetData.dat Tests ----

#[test]
fn parse_tilesets_2x_16_and_3x_32_images() {
    // WOLF 1.x (0xCF / 0xD0): 8 images (1 base + 7 autotiles); WOLF 2.x (0xD1): 16 images.
    for (ver, expected_slots) in [(0xCFu8, 8usize), (0xD0, 8), (0xD1, 16)] {
        let raw = build_tileset_fixture(false, ver, TextEncoding::Cp932, 0xCF);
        let data = parse_tilesets(&raw, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
        assert_eq!(data.version, ver);
        assert!(!data.is_utf8);
        assert_eq!(data.images_per_set, expected_slots);
        assert_eq!(data.tilesets.len(), 1);
        let ts = &data.tilesets[0];
        assert_eq!(ts.name.as_str(), "森マップ");
        assert_eq!(ts.slot_count(), expected_slots);
        assert_eq!(ts.base_image().unwrap().as_str(), "MapChip/base.png");
        assert_eq!(ts.autotile_images().len(), expected_slots - 1);
        // Base tile 0 maps to slot `expected_slots`; autotile group 2 maps to slot 1.
        assert_eq!(ts.tile_slot_index(0), Some(expected_slots));
        assert_eq!(ts.tile_flag(0), Some((expected_slots as i32) * 16));
        assert_eq!(ts.tile_slot_index(200_000), Some(1));
        assert_eq!(ts.tile_tag(200_000), Some(1));
    }

    // WOLF 3.1x (0xD2) and WOLF 3.5x (0xD3): 32 images, 0xCF terminator, notice prefix.
    for ver in [0xD2u8, 0xD3] {
        let raw_3x = build_tileset_fixture(true, ver, TextEncoding::Utf8, 0xCF);
        let mut with_notice = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
        with_notice.extend_from_slice(&raw_3x);
        let data_3x = parse_tilesets(&with_notice, &ParseOptions::default()).unwrap();
        assert_eq!(data_3x.version, ver);
        assert!(data_3x.is_utf8);
        assert!(data_3x.had_guidelines_notice);
        assert_eq!(data_3x.images_per_set, 32);
        assert_eq!(data_3x.tilesets[0].tile_slot_index(0), Some(32));
        assert_eq!(data_3x.tilesets[0].tile_flag(0), Some(32 * 16));
    }

    let raw_d3 = build_tileset_fixture(true, 0xD3, TextEncoding::Utf8, 0xCF);

    // Truncation and record limits.
    for cut in [0, 10, 15, raw_d3.len() - 1] {
        assert!(parse_tilesets(&raw_d3[..cut], &ParseOptions::default()).is_err());
    }
    let tight = ParseOptions::with_limits(Limits {
        max_records: 0,
        ..Limits::default()
    });
    assert!(matches!(
        parse_tilesets(&raw_d3, &tight),
        Err(DataError::BudgetExceeded {
            kind: "record_count",
            ..
        })
    ));
}

// ---- CommonEvent.dat Tests ----

#[test]
fn parse_common_events_2x_uncompressed_and_3x_lz4() {
    // Early WOLF 2.0x uncompressed (0x90 tail, no command extension).
    let c20 = build_common_fixture(false, 0x8F, TextEncoding::Cp932, 0x90, 0x8F);
    let p20 = parse_common_events(&c20, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
    assert!(!p20.value.is_utf8);
    assert!(!p20.value.compressed);
    assert_eq!(p20.value.events.len(), 1);
    let ev20 = &p20.value.events[0];
    assert_eq!(ev20.id, 5);
    assert_eq!(ev20.name.as_str(), "共通処理");
    assert_eq!(ev20.condition.trigger_mode(), 2);
    assert_eq!(ev20.condition.comparison_op(), 2);
    assert_eq!(ev20.condition.encoded_lhs, 2_000_010);
    assert_eq!(ev20.condition.raw_rhs, 1);
    assert_eq!(ev20.commands.len(), 2);
    assert_eq!(ev20.commands[0].strings[0].as_str(), "こんにちは");
    assert_eq!(ev20.commands[0].extension, None);
    assert_eq!(
        ev20.commands[1].movement.as_ref().unwrap().routes[0].opcode,
        32
    );
    assert_eq!(ev20.metadata.local_names.len(), 100);
    assert_eq!(ev20.metadata.local_names[0].as_str(), "ローカル0");
    assert_eq!(ev20.metadata.tail_marker, 0x90);
    assert!(ev20.metadata.tail.is_none());

    // WOLF 2.1x/2.2x uncompressed (0x91 -> 0x91 tail).
    let c21 = build_common_fixture(false, 0x91, TextEncoding::Cp932, 0x91, 0x91);
    let p21 = parse_common_events(&c21, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
    assert_eq!(
        p21.value.events[0]
            .metadata
            .unknown9
            .as_ref()
            .unwrap()
            .as_str(),
        "Ret91"
    );
    assert_eq!(p21.value.events[0].metadata.tail_marker, 0x91);
    assert!(p21.value.events[0].metadata.tail.is_none());

    // WOLF 2.2x+ uncompressed (0x91 -> 0x92 return-value tail).
    let c22 = build_common_fixture(false, 0x92, TextEncoding::Cp932, 0x92, 0x92);
    let p22 = parse_common_events(&c22, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
    let tail22 = p22.value.events[0].metadata.tail.as_ref().unwrap();
    assert_eq!(tail22.label.as_str(), "戻り値");
    assert_eq!(tail22.return_var, 1_600_000);

    // WOLF 3.1x UTF-8 uncompressed (0xC9, no command extensions, 0x90 file terminator).
    let c31 = build_common_fixture(true, 0xC9, TextEncoding::Utf8, 0x92, 0x90);
    let p31 = parse_common_events(&c31, &ParseOptions::default()).unwrap();
    assert_eq!(p31.value.version, 0xC9);
    assert!(p31.value.is_utf8);
    assert!(!p31.value.compressed);
    assert_eq!(p31.value.terminator, 0x90);
    assert_eq!(p31.value.events[0].commands[0].extension, None);

    // WOLF 3.5x LZ4-compressed (both 0x93 and 0xCC) with command extensions and guidelines notice.
    for ver in [0x93u8, 0xCC] {
        let c35 = build_common_fixture(true, ver, TextEncoding::Utf8, 0x92, 0x92);
        let mut with_notice = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
        with_notice.extend_from_slice(&c35);
        let p35 = parse_common_events(&with_notice, &ParseOptions::default()).unwrap();
        assert_eq!(p35.value.version, ver);
        assert!(p35.value.is_utf8);
        assert!(p35.value.compressed);
        assert!(p35.value.had_guidelines_notice);
        assert_eq!(
            p35.value.events[0].commands[0].extension.as_deref(),
            Some(&[][..])
        );
        assert_eq!(
            p35.value.events[0].commands[1].extension.as_deref(),
            Some(&[0xAA, 0xBB][..])
        );
    }

    // Truncation at any byte offset fails.
    for cut in 0..c22.len() {
        assert!(parse_common_events(&c22[..cut], &ParseOptions::default()).is_err());
    }
}

// ---- Map (.mps) Tests ----

#[test]
fn parse_map_v100_with_events_and_negative_first_tile() {
    // 2x3x3 = 18 tile words; deliberately put -1 in slot 0 to prove WOLF 2.x does NOT
    // misinterpret -1 as the UTF-8 sentinel no-tiles marker!
    let mut tiles: Vec<i32> = (0..18).collect();
    tiles[0] = -1;
    let raw = build_map_fixture(
        false,
        100,
        false,
        TextEncoding::Cp932,
        3,
        Some(&tiles),
        2,
        3,
        true,
        &[1, 2, 3], // 3 feature bytes (WOLF 2.x without page_transfer)
    );
    let parsed = parse_map(&raw, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
    let m = &parsed.value;
    assert_eq!(m.version, 100);
    assert!(!m.is_utf8);
    assert!(!m.compressed);
    assert_eq!(m.label.as_str(), "地図名");
    assert_eq!(m.layers, 3);
    assert_eq!(m.unknown, None);
    assert_eq!(m.tile(0, 0, 0), Some(-1));
    // Native column-major layer layout: (layer * width + x) * height + y
    assert_eq!(m.tile(0, 1, 2), Some(5));
    assert_eq!(m.tile(2, 1, 2), Some(17));
    assert_eq!(m.tile(3, 0, 0), None);
    assert_eq!(m.events.len(), 1);
    let ev = &m.events[0];
    assert_eq!(ev.id, 7);
    assert_eq!(ev.name.as_str(), "村人A");
    assert_eq!(ev.pages.len(), 1);
    let page = &ev.pages[0];
    assert_eq!(page.graphic.name.as_str(), "CharaChip/npc.png");
    assert_eq!(page.conditions.trigger, 3);
    assert_eq!(page.conditions.conditions[0].op, 2);
    assert_eq!(page.conditions.conditions[0].var, 2_000_001);
    assert_eq!(page.conditions.conditions[0].value, 5);
    assert_eq!(page.routes.len(), 1);
    assert_eq!(page.routes[0].opcode, 16);
    assert_eq!(page.commands.len(), 2);
    assert_eq!(page.commands[0].opcode, 121);
    assert_eq!(page.commands[0].extension, None);
    assert_eq!(page.commands[1].strings[0].as_str(), "ようこそ！");
    assert_eq!(page.shadow_graphic, 1);
    assert_eq!(page.collision_width, 2);
    assert_eq!(page.collision_height, 3);
    assert_eq!(page.page_transfer, None);

    // Every truncation point fails.
    for cut in 0..raw.len() {
        assert!(parse_map(&raw[..cut], &ParseOptions::default()).is_err());
    }
}

#[test]
fn parse_map_empty_dimensions_and_wolf2_no_tiles_sentinel() {
    // 1. WOLF 2.x v100 map with non-zero dimensions, -1 no-tiles sentinel, and real events.
    let m2_sentinel = build_map_fixture(
        false,
        100,
        false,
        TextEncoding::Cp932,
        3,
        None, // emits -1 sentinel before event header
        20,
        15,
        true,
        &[0, 0, 0],
    );
    let p2s = parse_map(
        &m2_sentinel,
        &ParseOptions::with_encoding(TextEncoding::Cp932),
    )
    .unwrap();
    assert!(!p2s.value.is_utf8);
    assert_eq!(p2s.value.width, 20);
    assert_eq!(p2s.value.height, 15);
    assert!(p2s.value.tiles.is_none());
    assert_eq!(p2s.value.events.len(), 1);
    assert_eq!(p2s.value.events[0].name.as_str(), "村人A");

    // 2. WOLF 2.x v100 placeholder map with width=0, height=0 and no tile words.
    let m2_empty = build_map_fixture(
        false,
        100,
        false,
        TextEncoding::Cp932,
        3,
        Some(&[]),
        0,
        0,
        false,
        &[],
    );
    let p2e = parse_map(&m2_empty, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
    assert_eq!((p2e.value.width, p2e.value.height), (0, 0));
    assert!(p2e.value.tiles.is_none());
    assert!(p2e.value.events.is_empty());

    // 3. WOLF 3.x v100 placeholder map with width=0, height=0 and -1 sentinel before 0x66.
    let m3_empty = build_map_fixture(
        true,
        100,
        false,
        TextEncoding::Utf8,
        3,
        None,
        0,
        0,
        false,
        &[],
    );
    let p3e = parse_map(&m3_empty, &ParseOptions::default()).unwrap();
    assert!(p3e.value.is_utf8);
    assert_eq!((p3e.value.width, p3e.value.height), (0, 0));
    assert!(p3e.value.tiles.is_none());
}

#[test]
fn parse_map_v101_v102_and_v103_lz4_plus_sentinel_tiles() {
    let tiles = vec![0i32; 2 * 2 * 3];

    // v101 LZ4-compressed AND uncompressed variants.
    for compress in [true, false] {
        let m101 = build_map_fixture(
            false,
            101,
            compress,
            TextEncoding::Cp932,
            3,
            Some(&tiles),
            2,
            2,
            true,
            &[0, 0, 0, 1],
        );
        let p = parse_map(&m101, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
        assert_eq!(p.value.version, 101);
        assert_eq!(p.value.compressed, compress);
        assert_eq!(p.value.events[0].pages[0].page_transfer, Some(1));
        assert_eq!(p.value.events[0].pages[0].commands[0].extension, None);
    }

    // v102 LZ4-compressed UTF-8 with 0 feature bytes.
    let m102 = build_map_fixture(
        true,
        102,
        true,
        TextEncoding::Utf8,
        3,
        Some(&tiles),
        2,
        2,
        true,
        &[],
    );
    let p102 = parse_map(&m102, &ParseOptions::default()).unwrap();
    assert_eq!(p102.value.version, 102);
    assert!(p102.value.compressed);
    assert_eq!(p102.value.events[0].pages[0].features_count, 0);

    // v103 LZ4-compressed UTF-8 with 4 layers, command extensions, and sentinel (-1) empty tiles.
    let m103 = build_map_fixture(
        true,
        103,
        true,
        TextEncoding::Utf8,
        4,
        None,
        10,
        8,
        true,
        &[2, 1, 1, 1, 0x99],
    );
    let p103 = parse_map(&m103, &ParseOptions::default()).unwrap();
    assert_eq!(p103.value.version, 103);
    assert!(p103.value.is_utf8);
    assert!(p103.value.compressed);
    assert_eq!(p103.value.unknown, Some(99));
    assert_eq!(p103.value.layers, 4);
    assert!(p103.value.tiles.is_none());
    let page = &p103.value.events[0].pages[0];
    assert_eq!(page.commands[1].extension.as_deref(), Some(&[0x55][..]));
    assert_eq!(page.page_transfer, Some(1));
    assert_eq!(page.extra_features, vec![0x99]);

    // Tile word budget exceeded fails before allocation.
    let tight = ParseOptions::with_limits(Limits {
        max_tile_words: 10,
        ..Limits::default()
    });
    assert!(matches!(
        parse_map(&m103, &tight),
        Err(DataError::BudgetExceeded {
            kind: "tile_words",
            ..
        })
    ));

    // Trailing byte fails.
    let mut trailing = m103;
    trailing.push(0x00);
    assert!(matches!(
        parse_map(&trailing, &ParseOptions::default()),
        Err(DataError::TrailingBytes { .. })
    ));
}

// ---- Budget & CorpusStats Tests ----

#[test]
fn reader_budgets_block_oversized_strings_and_ast_memory() {
    let opts = ParseOptions::with_limits(Limits {
        max_ast_bytes: 2,
        ..Limits::default()
    });
    let mut r = Reader::new(
        &[3, 0, 0, 0, b'a', b'b', 0],
        0,
        Domain::Reconstructed,
        &opts.limits,
        opts.encoding,
        true,
    )
    .unwrap();
    assert!(matches!(
        r.string(),
        Err(DataError::BudgetExceeded {
            kind: "ast_bytes",
            ..
        })
    ));

    let mut r2 = Reader::new(
        &[0xFF, 0xFF, 0xFF, 0xFF],
        0,
        Domain::Reconstructed,
        &opts.limits,
        opts.encoding,
        true,
    )
    .unwrap();
    assert!(matches!(
        r2.string(),
        Err(DataError::BudgetExceeded {
            kind: "string_bytes",
            ..
        })
    ));
}

#[test]
fn corpus_stats_aggregates_and_merges_across_2x_and_3x_games() {
    let mut s2 = CorpusStats::new();
    let g2 = parse_game(
        &build_game_dat(
            false,
            TextEncoding::Cp932,
            &[16; 24],
            9,
            "Game2",
            "Font",
            640,
            480,
            1000,
            220,
            &[],
        ),
        &ParseOptions::with_encoding(TextEncoding::Cp932),
    )
    .unwrap();
    let db2 = parse_database(
        &build_database_fixture(false, 0xC1, TextEncoding::Cp932, false),
        &ParseOptions::with_encoding(TextEncoding::Cp932),
    )
    .unwrap()
    .value;
    let ts2 = parse_tilesets(
        &build_tileset_fixture(false, 0xCF, TextEncoding::Cp932, 0xCF),
        &ParseOptions::with_encoding(TextEncoding::Cp932),
    )
    .unwrap();
    let ce2 = parse_common_events(
        &build_common_fixture(false, 0x91, TextEncoding::Cp932, 0x91, 0x91),
        &ParseOptions::with_encoding(TextEncoding::Cp932),
    )
    .unwrap()
    .value;
    let map2 = parse_map(
        &build_map_fixture(
            false,
            100,
            false,
            TextEncoding::Cp932,
            3,
            Some(&[0i32; 12]),
            2,
            2,
            true,
            &[0, 0, 0],
        ),
        &ParseOptions::with_encoding(TextEncoding::Cp932),
    )
    .unwrap()
    .value;

    s2.record_game(&g2);
    s2.record_database(&db2);
    s2.record_tilesets(&ts2);
    s2.record_common_events(&ce2);
    s2.record_map(&map2);

    let mut s3 = CorpusStats::new();
    let ce3 = parse_common_events(
        &build_common_fixture(true, 0xCC, TextEncoding::Utf8, 0x92, 0x92),
        &ParseOptions::default(),
    )
    .unwrap()
    .value;
    let map3 = parse_map(
        &build_map_fixture(
            true,
            103,
            true,
            TextEncoding::Utf8,
            3,
            None,
            4,
            4,
            true,
            &[0, 0, 0, 1],
        ),
        &ParseOptions::default(),
    )
    .unwrap()
    .value;
    s3.record_common_events(&ce3);
    s3.record_map(&map3);

    let mut total = CorpusStats::new();
    total.merge(&s2);
    total.merge(&s3);

    assert_eq!(total.games_counted, 1);
    assert_eq!(total.database_count, 1);
    assert_eq!(total.database_types, 2);
    assert_eq!(total.database_rows, 3);
    assert_eq!(total.tileset_count, 1);
    assert_eq!(total.common_event_count, 2);
    assert_eq!(total.map_count, 2);
    assert_eq!(total.map_event_count, 2);
    assert_eq!(total.map_page_count, 2);
    assert_eq!(total.total_command_count, 8);
    assert_eq!(total.route_command_count, 4);
    assert_eq!(total.opcode_counts.get(&101), Some(&4));
    assert_eq!(total.opcode_counts.get(&121), Some(&2));
    assert_eq!(total.opcode_counts.get(&201), Some(&2));
    assert_eq!(total.unique_opcode_count(), 3);
    let top = total.top_opcodes(2);
    assert_eq!(top[0].opcode, 101);
    assert_eq!(top[0].name.as_deref(), Some("Message"));
    assert_eq!(top[0].count, 4);
    assert_eq!(top[1].opcode, 121);
    assert_eq!(top[1].count, 2);
    assert_eq!(total.legacy_files, 5);
    assert_eq!(total.utf8_files, 2);
    assert_eq!(total.compressed_files, 2);
    assert_eq!(total.uncompressed_files, 5);
}

#[test]
fn database_tag_110000_and_120000_both_parse_extra_string() {
    let mut header = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC4,
    ];
    let mut body = Vec::new();
    push_u32(&mut body, 2); // 2 types

    // Type 0: tag = 110_000 (WOLF 3.5x map/external-linked type) with extra string "マップ設定".
    body.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut body, 110_000);
    push_u32(&mut body, 2); // 2 fields: 1 int + 1 str
    push_wolf_str(&mut body, "マップ設定", TextEncoding::Utf8);
    push_u32(&mut body, 1000);
    push_u32(&mut body, 2000);
    push_u32(&mut body, 1); // 1 row
    push_i32(&mut body, 42);
    push_wolf_str(&mut body, "FieldA", TextEncoding::Utf8);

    // Type 1: tag = 120_000 with extra string "クリーチャー".
    body.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut body, 120_000);
    push_u32(&mut body, 1);
    push_wolf_str(&mut body, "クリーチャー", TextEncoding::Utf8);
    push_u32(&mut body, 1000);
    push_u32(&mut body, 1);
    push_i32(&mut body, 7);

    body.push(0xC4); // terminator
    header.extend_from_slice(&pack_wolf_lz4(&body));

    let parsed = parse_database(&header, &ParseOptions::default())
        .unwrap()
        .value;
    assert_eq!(parsed.types.len(), 2);
    assert_eq!(parsed.types[0].tag, 110_000);
    assert_eq!(
        parsed.types[0].extra.as_ref().map(|s| s.as_str()),
        Some("マップ設定")
    );
    assert_eq!(parsed.types[0].integer(0, 0), Some(42));
    assert_eq!(
        parsed.types[0].string(0, 1).map(|s| s.as_str()),
        Some("FieldA")
    );
    assert_eq!(parsed.types[1].tag, 120_000);
    assert_eq!(
        parsed.types[1].extra.as_ref().map(|s| s.as_str()),
        Some("クリーチャー")
    );
    assert_eq!(parsed.types[1].integer(0, 0), Some(7));
}

#[test]
fn game_dat_accepts_translation_tool_magic_suffix_and_rejects_bad_prefix() {
    let build_with_magic = |magic: &str| -> Vec<u8> {
        let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
        push_bytes(&mut out, &[0u8; 24]);
        push_u32(&mut out, 4);
        push_wolf_str(&mut out, "Translated Game", TextEncoding::Utf8);
        push_wolf_str(&mut out, magic, TextEncoding::Utf8);
        push_bytes(&mut out, b"KEY");
        push_wolf_str(&mut out, "Font", TextEncoding::Utf8);
        let size_pos = out.len();
        push_u32(&mut out, 0);
        push_u32(&mut out, 0);
        push_u32(&mut out, 24);
        for _ in 0..24 {
            out.extend_from_slice(&0i16.to_le_bytes());
        }
        push_u32(&mut out, 0);
        push_u32(&mut out, 0);
        let declared = (out.len() - 1) as u32;
        out[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
        out
    };

    let ok_bytes = build_with_magic("0000-0000 + Translation Tool [for Free Game Edition]");
    let cfg = parse_game(&ok_bytes, &ParseOptions::default()).unwrap();
    assert_eq!(cfg.title.as_str(), "Translated Game");

    let bad_bytes = build_with_magic("9999-9999 + bogus");
    assert!(parse_game(&bad_bytes, &ParseOptions::default()).is_err());
}

#[test]
fn database_extra_string_spans_full_100000_to_199999_tag_range_and_raw_command_is_compact() {
    // Regression for WOLF 3.72 (`隣の席の神原君ex`): any `.dat` type with `tag in 100_000..200_000`
    // carries an `extra` metadata string (`Game.exe` 3.72 `0x6aeea8` / `woditor.wasm:f10224`).
    let mut raw = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
    ];
    push_u32(&mut raw, 2);
    for (tag, extra, val) in [
        (100_000u32, "123456789012345678901234", 42i32),
        (130_000, "RefType", 99),
    ] {
        raw.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut raw, tag);
        push_u32(&mut raw, 1);
        push_wolf_str(&mut raw, extra, TextEncoding::Utf8);
        push_u32(&mut raw, 1000);
        push_u32(&mut raw, 1);
        push_i32(&mut raw, val);
    }
    raw.push(0xC3);
    let parsed = parse_database(&raw, &ParseOptions::default())
        .unwrap()
        .value;
    assert_eq!(parsed.types.len(), 2);
    assert_eq!(parsed.types[0].tag, 100_000);
    assert_eq!(
        parsed.types[0].extra.as_ref().map(|s| s.as_str()),
        Some("123456789012345678901234")
    );
    assert_eq!(parsed.types[0].integer(0, 0), Some(42));
    assert_eq!(parsed.types[1].tag, 130_000);
    assert_eq!(
        parsed.types[1].extra.as_ref().map(|s| s.as_str()),
        Some("RefType")
    );
    assert_eq!(parsed.types[1].integer(0, 0), Some(99));

    // Boxing `MoveData` & `extension` keeps `RawCommand` compact for 1M+ command games.
    assert!(
        std::mem::size_of::<RawCommand>() <= 112,
        "RawCommand grew to {} bytes",
        std::mem::size_of::<RawCommand>()
    );
}
