use super::*;

fn build_minimal_game_dat(enc_marker: u8, magic_str: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(GAME_DAT_MAGIC_PREFIX);
    buf.push(enc_marker);
    // configuration byte array (42 bytes)
    let cfg = vec![16u8; 42];
    buf.extend_from_slice(&(cfg.len() as u32).to_le_bytes());
    buf.extend_from_slice(&cfg);
    // string_count = 4 (Title, Magic, Key, Primary font)
    buf.extend_from_slice(&4u32.to_le_bytes());
    let push_str = |out: &mut Vec<u8>, s: &str| {
        let mut raw = s.as_bytes().to_vec();
        raw.push(0);
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&raw);
    };
    push_str(&mut buf, "Wolfarl's Sample Game");
    push_str(&mut buf, magic_str);
    // Entry 2: protection key metadata byte array (empty)
    buf.extend_from_slice(&0u32.to_le_bytes());
    push_str(&mut buf, "Segoe UI");
    // declared_size, unknown_size, word_count = 0, internal_offsets = [0, 0]
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf
}

#[test]
fn accepts_english_editor_empty_magic_string_and_rejects_unknown_magic() {
    // Issue #2: English WOLF 3.x editors write an empty String 1 `""` instead of `"0000-0000"`.
    let en_dat = build_minimal_game_dat(0x55, "");
    let parsed = parse_game(&en_dat, &ParseOptions::default()).expect("parse English Game.dat");
    assert!(parsed.is_utf8);
    assert_eq!(parsed.title.as_str(), "Wolfarl's Sample Game");
    assert_eq!(parsed.font.as_str(), "Segoe UI");

    let jp_dat = build_minimal_game_dat(0x00, "0000-0000");
    let parsed_jp = parse_game(&jp_dat, &ParseOptions::default()).expect("parse JP Game.dat");
    assert!(!parsed_jp.is_utf8);

    let bad_dat = build_minimal_game_dat(0x55, "NOT-WOLF-MAGIC");
    let err = parse_game(&bad_dat, &ParseOptions::default()).unwrap_err();
    assert!(err.to_string().contains("invalid Game.dat magic string"));
}

#[test]
fn behavior_version_word_prefers_word15_pin_over_word18_build() {
    let parsed = parse_game(
        &build_minimal_game_dat(0x00, "0000-0000"),
        &ParseOptions::default(),
    )
    .expect("parse");
    let set_word = |buf: &mut Vec<u8>, idx: usize, val: i16| {
        let start = idx * 2;
        buf[start..start + 2].copy_from_slice(&val.to_le_bytes());
    };
    let mut pinned = parsed.clone();
    pinned.unknown_words = vec![0u8; 40];
    set_word(&mut pinned.unknown_words, 15, 202);
    set_word(&mut pinned.unknown_words, 18, 222);
    assert_eq!(pinned.behavior_version_word(), Some(202));

    let mut latest = parsed;
    latest.unknown_words = vec![0u8; 40];
    set_word(&mut latest.unknown_words, 15, 10_000);
    set_word(&mut latest.unknown_words, 18, 350);
    assert_eq!(latest.behavior_version_word(), Some(350));
}
