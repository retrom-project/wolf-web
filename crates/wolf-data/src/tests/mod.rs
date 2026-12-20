#![allow(clippy::cognitive_complexity)]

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
        TextEncoding::Cp1252 => encoding_rs::WINDOWS_1252.encode(text).0.into_owned(),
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

mod suite_01;
mod suite_02;
