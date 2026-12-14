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
