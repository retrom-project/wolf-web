use super::*;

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
        parsed.types[0].extra.as_ref().map(WolfString::as_str),
        Some("マップ設定")
    );
    assert_eq!(parsed.types[0].integer(0, 0), Some(42));
    assert_eq!(
        parsed.types[0].string(0, 1).map(WolfString::as_str),
        Some("FieldA")
    );
    assert_eq!(parsed.types[1].tag, 120_000);
    assert_eq!(
        parsed.types[1].extra.as_ref().map(WolfString::as_str),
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
        parsed.types[0].extra.as_ref().map(WolfString::as_str),
        Some("123456789012345678901234")
    );
    assert_eq!(parsed.types[0].integer(0, 0), Some(42));
    assert_eq!(parsed.types[1].tag, 130_000);
    assert_eq!(
        parsed.types[1].extra.as_ref().map(WolfString::as_str),
        Some("RefType")
    );
    assert_eq!(parsed.types[1].integer(0, 0), Some(99));

    // Boxing `MoveData` & `extension` keeps `RawCommand` compact for 1M+ command games.
    assert!(
        size_of::<RawCommand>() <= 112,
        "RawCommand grew to {} bytes",
        size_of::<RawCommand>()
    );
}

#[test]
fn parse_map_accepts_wolf225_zero_page_end_marker_and_rejects_corrupt_marker() {
    let mut raw = build_map_fixture(
        false,
        100,
        false,
        TextEncoding::Cp932,
        3,
        Some(&[0; 12]),
        2,
        2,
        true,
        &[0, 0, 0],
    );
    // Replace final page-end marker (`0x7A` immediately before `0x70 0x66`) with `0x00`,
    // matching WOLF 2.25 `b24=0x65` maps (`Game.exe` `sub_472F00`).
    let page_end_idx = raw.len() - 3;
    assert_eq!(raw[page_end_idx], 0x7A);
    assert_eq!(raw[page_end_idx + 1], 0x70);
    assert_eq!(raw[page_end_idx + 2], 0x66);
    raw[page_end_idx] = 0x00;

    let parsed = parse_map(&raw, &ParseOptions::with_encoding(TextEncoding::Cp932)).unwrap();
    assert_eq!(parsed.value.events.len(), 1);
    assert_eq!(parsed.value.events[0].pages.len(), 1);

    // Non-`0x7A`/non-`0x00` corruption must still be rejected.
    raw[page_end_idx] = 0x55;
    assert!(parse_map(&raw, &ParseOptions::with_encoding(TextEncoding::Cp932)).is_err());
}

#[test]
fn encoding_auto_handles_mixed_img_cp932_gbk_iteration_mark_and_truncated_gbk() {
    // 1. Mixed `\img[<CP932 path>]` + `<GBK visible text>` (including Shift-JIS trail byte
    //    `0x5B` inside `トロフィー.png` and nested `\img[\s[11]]`).
    let trophy = [
        b"\\img[Icon/".as_slice(),
        &[0x83, 0x67, 0x83, 0x8D, 0x83, 0x74, 0x83, 0x42, 0x81, 0x5B], // トロフィー
        b".png]\\mx[2]",
        &[0xBD, 0xB1, 0xB1, 0xAD], // 奖杯 (GBK)
    ]
    .concat();
    let (text, enc, err) = decode_bytes(&trophy, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Gbk);
    assert_eq!(text, "\\img[Icon/トロフィー.png]\\mx[2]奖杯");

    let skill_banner = [
        b"\\img[\\s[11]]\\my[-4]+\\my[4]\\img[Icon/".as_slice(),
        &[0x83, 0x7B, 0x83, 0x5E, 0x83, 0x93, 0x8F, 0x5C, 0x8E, 0x9A], // ボタン十字
        b".png]\\my[-3]\\mx[8]",
        &[0xCA, 0xB9, 0xD3, 0xC3, 0xBC, 0xBC, 0xC4, 0xDC], // 使用技能 (GBK)
    ]
    .concat();
    let (text, enc, err) = decode_bytes(&skill_banner, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Gbk);
    assert_eq!(
        text,
        "\\img[\\s[11]]\\my[-4]+\\my[4]\\img[Icon/ボタン十字.png]\\my[-3]\\mx[8]使用技能"
    );

    // 2. GBK `丼` (`0x81 0x53`) collides with CP932 katakana iteration mark `ヾ` (`U+30FE`);
    //    must not suppress GBK detection.
    let oyakodon = [0xC7, 0xD7, 0xD7, 0xD3, 0x81, 0x53];
    let (text, enc, err) = decode_bytes(&oyakodon, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Gbk);
    assert_eq!(text, "亲子丼");

    // 3. Truncated GBK strings with a dangling lead byte at EOF or before ASCII digit
    //    (matching Windows CP936 instead of falling back to CP932 halfwidth-katakana mojibake).
    let ryouri_trunc = [0xC1, 0xCF, 0xC0, 0xED, 0xBB]; // 料理 + dangling 0xBB
    let (text, enc, err) = decode_bytes(&ryouri_trunc, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Gbk);
    assert_eq!(text, "料理");

    let normal_atk2 = [0xC6, 0xD5, 0xCD, 0xA8, 0xB9, 0xA5, 0xBB, b'2']; // 普通攻 + dangling 0xBB + '2'
    let (text, enc, err) = decode_bytes(&normal_atk2, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Gbk);
    assert_eq!(text, "普通攻2");

    // 4. Genuine JP CP932 strings containing halfwidth katakana stay CP932 untouched.
    let jp_emoticon = [
        0x83, 0x41, 0x83, 0x8A, 0x83, 0x47, 0x83, 0x58, 0xDF, 0x84, 0x74, 0xDF,
    ]; // アリエスﾟдﾟ
    let (text, enc, err) = decode_bytes(&jp_emoticon, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Cp932);
    assert_eq!(text, "アリエス\u{FF9F}д\u{FF9F}");

    let jp_hw_test = [0xC3, 0xBD, 0xC4]; // ﾃｽﾄ
    let (text, enc, err) = decode_bytes(&jp_hw_test, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Cp932);
    assert_eq!(text, "ﾃｽﾄ");

    let jp_hw_sub = [0xBB, 0xCC, 0xDE]; // ｻﾌﾞ
    let (text, enc, err) = decode_bytes(&jp_hw_sub, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Cp932);
    assert_eq!(text, "ｻﾌ\u{FF9E}");
}

#[test]
fn issue73_short_big5_and_harmonize_rescue_and_issue79_cp1252_english() {
    // #73: Short Traditional Chinese Big5 name `艾菲娜` (`a6 e3 b5 e1 ae 52`) decodes as CP932
    // `ｦ羞皸R` (1 halfwidth katakana + 2 kanji + 'R') and must decode cleanly as Big5.
    let efina_big5 = [0xA6, 0xE3, 0xB5, 0xE1, 0xAE, 0x52];
    let (text, enc, err) = decode_bytes(&efina_big5, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Big5);
    assert_eq!(text, "艾菲娜");

    // Harmonizing a Big5-dominant file rescues short kana-less Big5 names while preserving
    // genuine Japanese CP932 strings containing kana.
    let mut big5_doc = WolfString::from_raw(
        vec![0xA7, 0xDA, 0xAD, 0xCC, 0xAA, 0xBA, 0xA6, 0x57, 0xA6, 0x72], // 我們的名字
        Span::new(0, 10),
        TextEncoding::Auto,
        false,
    );
    let mut big5_doc_2 = WolfString::from_raw(
        vec![0xA6, 0x62, 0xB3, 0x6F, 0xB8, 0xCC, 0xA6, 0x73, 0xC0, 0xC9], // 在這裡存檔
        Span::new(10, 20),
        TextEncoding::Auto,
        false,
    );
    let mut short_name = WolfString::from_raw(
        vec![0xA6, 0xE3, 0xB5, 0xE1, 0xAE, 0x52],
        Span::new(20, 26),
        TextEncoding::Cp932,
        false,
    );
    let mut jp_system = WolfString::from_raw(
        vec![0x83, 0x56, 0x83, 0x58, 0x83, 0x65, 0x83, 0x80], // システム
        Span::new(26, 34),
        TextEncoding::Auto,
        false,
    );
    harmonize_legacy_cjk([
        &mut big5_doc,
        &mut big5_doc_2,
        &mut short_name,
        &mut jp_system,
    ]);
    assert_eq!(big5_doc.encoding, TextEncoding::Big5);
    assert_eq!(big5_doc_2.encoding, TextEncoding::Big5);
    assert_eq!(short_name.encoding, TextEncoding::Big5);
    assert_eq!(short_name.as_str(), "艾菲娜");
    assert_eq!(jp_system.encoding, TextEncoding::Cp932);
    assert_eq!(jp_system.as_str(), "システム");

    // #79: English WOLF 2.x strings with Windows-1252 curly quotes / dashes / ellipsis.
    let curly_apostrophe = b"I\x92m fine. Don\x92t worry!";
    let (text, enc, err) = decode_bytes(curly_apostrophe, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Cp1252);
    assert_eq!(text, "I\u{2019}m fine. Don\u{2019}t worry!");

    let curly_quotes = b"\x93Wait\x85\x94 she said\x97softly.";
    let (text, enc, err) = decode_bytes(curly_quotes, TextEncoding::Auto, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Cp1252);
    assert_eq!(text, "\u{201C}Wait\u{2026}\u{201D} she said\u{2014}softly.");

    // Explicit TextEncoding::Cp1252 works directly.
    let (text, enc, err) = decode_bytes(b"Caf\xE9", TextEncoding::Cp1252, false);
    assert!(!err);
    assert_eq!(enc, TextEncoding::Cp1252);
    assert_eq!(text, "Caf\u{00E9}");
}

#[test]
fn harmonize_legacy_cjk_with_project_hint_and_database_project_schema() {
    // Single-string map calling a GBK-encoded katakana/kanji common event (`タイトル_ゲーム開始`)
    // that collides with Big5 (`正奶玄伙_必奈丞嶱宎`) must harmonize to GBK when the project hint
    // is GBK, even when the file has only 1 non-ASCII string.
    let raw_title_start = vec![
        0xA5, 0xBF, 0xA5, 0xA4, 0xA5, 0xC8, 0xA5, 0xEB, 0x5F, 0xA5, 0xB2, 0xA9, 0x60, 0xA5, 0xE0,
        0xE9, 0x5F, 0xCA, 0xBC,
    ];
    let mut single =
        WolfString::from_raw(raw_title_start, Span::new(0, 19), TextEncoding::Auto, false);
    assert_eq!(single.encoding, TextEncoding::Big5);
    harmonize_legacy_cjk_with_hint([&mut single], Some(TextEncoding::Gbk));
    assert_eq!(single.encoding, TextEncoding::Gbk);
    assert_eq!(single.as_str(), "タイトル_ゲーム開始");

    // Halfwidth-katakana CP932 mojibake with a single incidental hiragana (`ﾗｰゆ､ﾎ･ｿ･､･ﾗ`)
    // in a GBK project must be rescued cleanly to GBK (`装備のタイプ`), while genuine Japanese
    // fullwidth-kana CP932 strings remain intact.
    let raw_equip_type_gbk = vec![
        0xD7, 0xB0, 0x82, 0xE4, 0xA4, 0xCE, 0xA5, 0xBF, 0xA5, 0xA4, 0xA5, 0xD7,
    ];
    let mut equip_type = WolfString::from_raw(
        raw_equip_type_gbk,
        Span::new(0, 12),
        TextEncoding::Auto,
        false,
    );
    let mut genuine_jp = WolfString::from_raw(
        vec![0x83, 0x56, 0x83, 0x58, 0x83, 0x65, 0x83, 0x80], // CP932 システム
        Span::new(12, 20),
        TextEncoding::Auto,
        false,
    );
    harmonize_legacy_cjk_with_hint([&mut equip_type, &mut genuine_jp], Some(TextEncoding::Gbk));
    assert_eq!(equip_type.encoding, TextEncoding::Gbk);
    assert_eq!(equip_type.as_str(), "装備のタイプ");
    assert_eq!(genuine_jp.encoding, TextEncoding::Cp932);
    assert_eq!(genuine_jp.as_str(), "システム");

    // `detect_dominant_cjk_hint` identifies GBK projects and returns None for pure CP932.
    assert_eq!(detect_dominant_cjk_hint([&genuine_jp]), None);
    assert_eq!(
        detect_dominant_cjk_hint([&single, &genuine_jp]),
        Some(TextEncoding::Gbk)
    );

    // `parse_database_project` harmonizes GBK type/field names (`システム設定`, `用語設定`)
    // instead of leaving them split across Big5 and GBK.
    let mut proj_bytes = Vec::new();
    let push_str = |buf: &mut Vec<u8>, raw: &[u8]| {
        buf.extend_from_slice(&((raw.len() + 1) as u32).to_le_bytes());
        buf.extend_from_slice(raw);
        buf.push(0);
    };
    proj_bytes.extend_from_slice(&2u32.to_le_bytes()); // 2 types
    // Type 0: GBK "技能" (clean GBK anchor)
    push_str(&mut proj_bytes, &[0xBC, 0xBC, 0xC4, 0xDC]);
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // field_names
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // row_names
    push_str(&mut proj_bytes, &[]); // description
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // field_type_list_size
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // memos
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // string_args_list
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // int_args_list
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // defaults
    // Type 1: GBK "システム設定" (collides with Big5 "扑旦氾丞偞隅" without harmonization)
    push_str(
        &mut proj_bytes,
        &[
            0xA5, 0xB7, 0xA5, 0xB9, 0xA5, 0xC6, 0xA5, 0xE0, 0xD4, 0x4F, 0xB6, 0xA8,
        ],
    );
    proj_bytes.extend_from_slice(&0u32.to_le_bytes());
    proj_bytes.extend_from_slice(&0u32.to_le_bytes());
    push_str(&mut proj_bytes, &[]);
    proj_bytes.extend_from_slice(&0u32.to_le_bytes());
    proj_bytes.extend_from_slice(&0u32.to_le_bytes());
    proj_bytes.extend_from_slice(&0u32.to_le_bytes());
    proj_bytes.extend_from_slice(&0u32.to_le_bytes());
    proj_bytes.extend_from_slice(&0u32.to_le_bytes());

    let parsed_hinted = parse_database_project(
        &proj_bytes,
        false,
        &ParseOptions::default().with_cjk_hint(Some(TextEncoding::Gbk)),
    )
    .unwrap();
    assert_eq!(parsed_hinted.types[0].name.as_str(), "技能");
    assert_eq!(parsed_hinted.types[1].name.as_str(), "システム設定");
    assert_eq!(parsed_hinted.types[1].name.encoding, TextEncoding::Gbk);

    // Without an explicit hint, a schema with GBK Chinese text still harmonizes `システム設定` to GBK.
    let mut proj_with_anchor = Vec::new();
    proj_with_anchor.extend_from_slice(&2u32.to_le_bytes());
    // Type 0: GBK "技能" + GBK description "中文系统设置说明文档"
    push_str(&mut proj_with_anchor, &[0xBC, 0xBC, 0xC4, 0xDC]);
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    let (gbk_desc, _, _) = GBK.encode("中文系统设置说明文档，包含技能与属性参数。");
    push_str(&mut proj_with_anchor, &gbk_desc);
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    // Type 1: GBK "システム設定"
    push_str(
        &mut proj_with_anchor,
        &[
            0xA5, 0xB7, 0xA5, 0xB9, 0xA5, 0xC6, 0xA5, 0xE0, 0xD4, 0x4F, 0xB6, 0xA8,
        ],
    );
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    push_str(&mut proj_with_anchor, &[]);
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());
    proj_with_anchor.extend_from_slice(&0u32.to_le_bytes());

    let parsed =
        parse_database_project(&proj_with_anchor, false, &ParseOptions::default()).unwrap();
    assert_eq!(parsed.types[0].name.as_str(), "技能");
    assert_eq!(parsed.types[1].name.as_str(), "システム設定");
    assert_eq!(parsed.types[1].name.encoding, TextEncoding::Gbk);
}

#[test]
fn cp1252_case2_does_not_corrupt_shift_jis_paths_db_keys_or_short_ui_strings() {
    use encoding_rs::SHIFT_JIS;

    // All 12 real-corpus Shift-JIS asset paths, DB lookup keys, and UI labels that previously
    // triggered false-positive CP1252 Case-2 detection (`#51` / `#55`).
    let sjis_cases = [
        "MaincharaChip/友達 (1).png",
        "Picture/砲弾.png",
        "Picture/布団.png",
        "SE/布団.mp3",
        "BattleEffect/風3.png",
        "BGM/UP08風_B9_18299.ogg",
        "CharaChip/[Dot]姫.png",
        "LV1必要AP",
        "LV5必要AP",
        "dotH用男id",
        "A値:",
        "D値:",
        "No Data用",
        "pipo用",
        "敵単",
        "付与",
        "\\cself[1]必要",
        "万能ｳｨﾝﾄﾞｳ一時DB",
    ];
    for expected in sjis_cases {
        let (raw, _, enc_err) = SHIFT_JIS.encode(expected);
        assert!(
            !enc_err,
            "test case {expected:?} must encode cleanly in CP932"
        );
        let (decoded, enc, had_err) = decode_bytes(&raw, TextEncoding::Auto, false);
        assert!(!had_err, "unexpected decode error for {expected:?}");
        assert_eq!(
            enc,
            TextEncoding::Cp932,
            "Shift-JIS string {expected:?} mis-decoded as {enc:?} ({decoded:?})"
        );
        assert_eq!(decoded, expected);
    }

    // Genuine Western CP1252 English prose (Case 1 and Case 2) still decodes as CP1252.
    let english_cases: &[(&[u8], &str)] = &[
        (
            b"I\x92m fine. Don\x92t worry!",
            "I\u{2019}m fine. Don\u{2019}t worry!",
        ),
        (
            b"\x93Wait\x85\x94 she said\x97softly.",
            "\u{201C}Wait\u{2026}\u{201D} she said\u{2014}softly.",
        ),
        (
            b"\x95 Item description here.",
            "\u{2022} Item description here.",
        ),
        (
            b"It\x92ll be alright, friends\x92 party!",
            "It\u{2019}ll be alright, friends\u{2019} party!",
        ),
        (b"DON\x92T TOUCH THAT!", "DON\u{2019}T TOUCH THAT!"),
        (b"Visit the Caf\xE9 today!", "Visit the Caf\u{00E9} today!"),
    ];
    for &(raw, expected) in english_cases {
        let (decoded, enc, had_err) = decode_bytes(raw, TextEncoding::Auto, false);
        assert!(!had_err);
        assert_eq!(
            enc,
            TextEncoding::Cp1252,
            "English CP1252 failed for {expected:?}"
        );
        assert_eq!(decoded, expected);
    }
}

#[test]
fn cp932_dominant_project_harmonization_demotes_zero_error_cp1252_and_preserves_case1() {
    use encoding_rs::SHIFT_JIS;

    let (jp_anchor, _, _) = SHIFT_JIS.encode("ハーデリアクエスト");
    let mut pool: Vec<WolfString> = (0..60)
        .map(|i| {
            WolfString::from_raw(
                jp_anchor.to_vec(),
                Span::new(i, i + 1),
                TextEncoding::Auto,
                false,
            )
        })
        .collect();
    // Simulate a stray zero-error Case-2 CP1252 guess in a CP932-dominant project.
    let mut ambiguous_case2 = WolfString::from_raw(
        b"I\x92m fine. Don\x92t worry!".to_vec(),
        Span::new(100, 122),
        TextEncoding::Auto,
        false,
    );
    assert_eq!(ambiguous_case2.encoding, TextEncoding::Cp1252);
    // Simulate a genuine Case-1 CP1252 string where CP932 actually errors (`0xE9 0x20`).
    let mut case1_cp1252 = WolfString::from_raw(
        b"Visit the Caf\xE9 today!".to_vec(),
        Span::new(122, 143),
        TextEncoding::Auto,
        false,
    );
    assert_eq!(case1_cp1252.encoding, TextEncoding::Cp1252);

    let mut refs: Vec<&WolfString> = pool.iter().collect();
    refs.push(&ambiguous_case2);
    refs.push(&case1_cp1252);
    let hint = detect_dominant_cjk_hint(refs);
    assert_eq!(hint, Some(TextEncoding::Cp932));

    let mut mut_refs: Vec<&mut WolfString> = pool.iter_mut().collect();
    mut_refs.push(&mut ambiguous_case2);
    mut_refs.push(&mut case1_cp1252);
    harmonize_legacy_cjk_with_hint(mut_refs, hint);

    assert_eq!(
        ambiguous_case2.encoding,
        TextEncoding::Cp932,
        "CP932-dominant project must demote zero-error Case-2 Cp1252 back to Cp932"
    );
    assert_eq!(
        case1_cp1252.encoding,
        TextEncoding::Cp1252,
        "Case-1 Cp1252 (CP932 decode error) must be preserved"
    );
}

#[test]
fn parse_options_preserves_cp932_hint_and_halfwidth_kana_jis_l1_stays_symmetric() {
    use encoding_rs::{GBK, SHIFT_JIS};

    // 1. `ParseOptions::with_cjk_hint` retains Cp932, Gbk, and Big5 so `CommonEvent.dat` and
    //    `DataBase.project` never receive asymmetric hints.
    assert_eq!(
        ParseOptions::default()
            .with_cjk_hint(Some(TextEncoding::Cp932))
            .cjk_hint,
        Some(TextEncoding::Cp932)
    );
    assert_eq!(
        ParseOptions::default()
            .with_cjk_hint(Some(TextEncoding::Gbk))
            .cjk_hint,
        Some(TextEncoding::Gbk)
    );
    assert_eq!(
        ParseOptions::default()
            .with_cjk_hint(Some(TextEncoding::Big5))
            .cjk_hint,
        Some(TextEncoding::Big5)
    );
    assert_eq!(
        ParseOptions::default()
            .with_cjk_hint(Some(TextEncoding::Cp1252))
            .cjk_hint,
        None
    );

    // 2. Exact `1bitHeart` DB lookup key (`ﾒｯｾｰｼﾞｳｨﾝﾄﾞｳ ﾍﾞｰｽ画像`, 16 halfwidth katakana with
    //    5 valid dakuten/prolonged markers incl. `ﾍﾞｰｽ` + 2 JIS-L1 kanji `画像`) decodes cleanly
    //    as `Cp932` per-string AND stays identical across `None`, `Some(Gbk)`, `Some(Big5)`, and
    //    `Some(Cp932)` harmonization passes.
    let raw_msg_base: &[u8] = &[
        0xd2, 0xaf, 0xbe, 0xb0, 0xbc, 0xde, 0xb3, 0xa8, 0xdd, 0xc4, 0xde, 0xb3, 0x20, 0xcd, 0xde,
        0xb0, 0xbd, 0x89, 0xe6, 0x91, 0x9c,
    ];
    let (decoded, enc, had_err) = decode_bytes(raw_msg_base, TextEncoding::Auto, false);
    assert!(!had_err);
    assert_eq!(enc, TextEncoding::Cp932);
    assert_eq!(decoded, "ﾒｯｾｰｼﾞｳｨﾝﾄﾞｳ ﾍﾞｰｽ画像");

    for hint in [
        None,
        Some(TextEncoding::Gbk),
        Some(TextEncoding::Big5),
        Some(TextEncoding::Cp932),
    ] {
        let mut ws = WolfString::from_raw(
            raw_msg_base.to_vec(),
            Span::new(0, raw_msg_base.len()),
            TextEncoding::Auto,
            false,
        );
        harmonize_legacy_cjk_with_hint([&mut ws], hint);
        assert_eq!(
            ws.encoding,
            TextEncoding::Cp932,
            "hint {hint:?} must preserve CP932 halfwidth-katakana + JIS-L1 kanji"
        );
        assert_eq!(ws.as_str(), "ﾒｯｾｰｼﾞｳｨﾝﾄﾞｳ ﾍﾞｰｽ画像");
    }

    // 3. `parse_database_project` with `Some(TextEncoding::Cp932)` harmonizes symmetrically with
    //    `CommonEvent.dat` (demoting zero-error Case-2 Cp1252 while keeping valid CP932 strings).
    let mut proj_bytes = Vec::new();
    let push_str = |buf: &mut Vec<u8>, raw: &[u8]| {
        buf.extend_from_slice(&((raw.len() + 1) as u32).to_le_bytes());
        buf.extend_from_slice(raw);
        buf.push(0);
    };
    proj_bytes.extend_from_slice(&1u32.to_le_bytes()); // 1 type
    push_str(&mut proj_bytes, raw_msg_base);
    proj_bytes.extend_from_slice(&1u32.to_le_bytes()); // 1 field_name
    push_str(&mut proj_bytes, b"I\x92m fine. Don\x92t worry!");
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // row_names
    push_str(&mut proj_bytes, &[]); // description
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // field_type_list_size
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // memos
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // string_args_list
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // int_args_list
    proj_bytes.extend_from_slice(&0u32.to_le_bytes()); // defaults

    let parsed = parse_database_project(
        &proj_bytes,
        false,
        &ParseOptions::default().with_cjk_hint(Some(TextEncoding::Cp932)),
    )
    .unwrap();
    assert_eq!(parsed.types[0].name.encoding, TextEncoding::Cp932);
    assert_eq!(parsed.types[0].name.as_str(), "ﾒｯｾｰｼﾞｳｨﾝﾄﾞｳ ﾍﾞｰｽ画像");
    assert_eq!(parsed.types[0].fields[0].name.encoding, TextEncoding::Cp932);

    // 4. Pure GB2312 words that look like halfwidth katakana with dakuten/prolonged marks in CP932
    //    still decode cleanly as GBK (0 JIS-L1 kanji pairs).
    for zh in ["吉野", "无法", "数据之心 (汉化：对世界没爱)"] {
        let (gbk_raw, _, _) = GBK.encode(zh);
        let (zh_text, zh_enc, zh_err) = decode_bytes(&gbk_raw, TextEncoding::Auto, false);
        assert!(!zh_err);
        assert_eq!(
            zh_enc,
            TextEncoding::Gbk,
            "GBK {zh:?} mis-decoded as {zh_enc:?}"
        );
        assert_eq!(zh_text, zh);
    }

    // 5. An English-majority file (e.g. translated map in a project with untranslated JP common
    //    events) must NOT have its CP1252 dialogue overwritten by a `Some(Cp932)` project hint.
    let mut en_lines: Vec<WolfString> = [
        b"I\x92m fine. Don\x92t worry!".as_slice(),
        b"It\x92ll be alright, friends\x92 party!",
        b"DON\x92T TOUCH THAT!",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, raw)| {
        WolfString::from_raw(raw.to_vec(), Span::new(i, i + 1), TextEncoding::Auto, false)
    })
    .collect();
    let (jp_one, _, _) = SHIFT_JIS.encode("システム");
    en_lines.push(WolfString::from_raw(
        jp_one.to_vec(),
        Span::new(10, 18),
        TextEncoding::Auto,
        false,
    ));
    harmonize_legacy_cjk_with_hint(en_lines.iter_mut(), Some(TextEncoding::Cp932));
    assert_eq!(en_lines[0].encoding, TextEncoding::Cp1252);
    assert_eq!(en_lines[1].encoding, TextEncoding::Cp1252);
    assert_eq!(en_lines[2].encoding, TextEncoding::Cp1252);
    assert_eq!(en_lines[3].encoding, TextEncoding::Cp932);
}
