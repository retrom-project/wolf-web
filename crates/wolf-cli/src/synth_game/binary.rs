//! Clean-room WOLF 2.x binary encoders (`Game.dat`, databases, tilesets, common events, maps).

pub(super) fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(super) fn push_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(super) fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(super) fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(super) fn push_bytes_u32(out: &mut Vec<u8>, bytes: &[u8]) {
    push_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

pub(super) fn push_raw_u16(out: &mut Vec<u8>, raw: &[u8]) {
    push_u16(out, (raw.len() + 1) as u16);
    out.extend_from_slice(raw);
    out.push(0);
}

pub(super) fn push_raw_u32(out: &mut Vec<u8>, raw: &[u8]) {
    push_u32(out, (raw.len() + 1) as u32);
    out.extend_from_slice(raw);
    out.push(0);
}

/// Encodes `text` to GBK bytes for WOLF 2.x mixed-encoding fixtures.
pub(super) fn encode_gbk(text: &str) -> Vec<u8> {
    let (cow, _, _) = encoding_rs::GBK.encode(text);
    cow.into_owned()
}

pub(super) fn push_gbk_u32(out: &mut Vec<u8>, text: &str) {
    let encoded = encode_gbk(text);
    push_raw_u32(out, &encoded);
}

pub(super) fn encode_cmd(opcode: u32, args: &[i32], indent: u8, strings: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push((args.len() + 1) as u8);
    push_u32(&mut out, opcode);
    for &a in args {
        push_i32(&mut out, a);
    }
    out.push(indent);
    out.push(strings.len() as u8);
    for s in strings {
        push_raw_u32(&mut out, s);
    }
    out.push(0);
    out
}

/// WOLF 2.x `Game.dat` (`is_utf8 = 0x00`, GBK title) with 640×480 viewport and multi-face TTC slots.
pub(super) fn build_game_dat() -> Vec<u8> {
    let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00];
    let mut cfg = [0u8; 42];
    cfg[0] = 32; // tile_px (legacy)
    cfg[1] = 4; // 4 directions
    cfg[7] = 3; // 3 animation frames
    cfg[8] = 1; // full-tile step
    cfg[15] = 32; // tile_px
    cfg[36] = 2; // collision layer limit
    push_bytes_u32(&mut out, &cfg);
    push_u32(&mut out, 8);
    push_gbk_u32(&mut out, "综合验收测试");
    push_raw_u32(&mut out, b"0000-0000");
    push_bytes_u32(&mut out, b"KEY");
    push_raw_u32(&mut out, b"SynthSans");
    push_raw_u32(&mut out, b"SynthCJK");
    push_raw_u32(&mut out, b"SynthSans Bold");
    push_raw_u32(&mut out, b"SynthMono");
    push_raw_u32(&mut out, b"CharaChip/hero.png");

    let size_pos = out.len();
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let word_count = 24usize;
    push_u32(&mut out, word_count as u32);
    let mut words = [0i16; 24];
    words[15] = 350;
    words[16] = 640;
    words[17] = 480;
    words[22] = 1000;
    for w in words {
        push_i16(&mut out, w);
    }
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let declared = (out.len() - 1) as u32;
    out[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    out
}

pub(super) type DbRow<'a> = (&'a [i32], &'a [&'a [u8]]);
pub(super) type DbTypeSpec<'a> = (&'a [u32], &'a [DbRow<'a>]);

pub(super) fn build_database(types: &[DbTypeSpec<'_>]) -> Vec<u8> {
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00, 0xC3,
    ];
    push_u32(&mut out, types.len() as u32);
    for &(fields, rows) in types {
        out.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut out, 0);
        push_u32(&mut out, fields.len() as u32);
        for &f in fields {
            push_u32(&mut out, f);
        }
        push_u32(&mut out, rows.len() as u32);
        for &(ints, strs) in rows {
            for &n in ints {
                push_i32(&mut out, n);
            }
            for &s in strs {
                push_raw_u32(&mut out, s);
            }
        }
    }
    out.push(0xC3);
    out
}

pub(super) fn build_sys_database() -> Vec<u8> {
    let map_fields = [2000u32, 1000, 1001, 1002, 1003, 2001, 2002];
    let map_rows: [DbRow<'_>; 3] = [
        (&[0, -2, 0, 0], &[b"MapData/Map000.mps", b"", b""]),
        (&[0, -2, 0, 0], &[b"MapData/Map001.mps", b"", b""]),
        (&[0, -2, 0, 0], &[b"MapData/Map002.mps", b"", b""]),
    ];
    let sound_fields = [2000u32, 1000, 1001, 1002];
    let bgm_rows: [DbRow<'_>; 1] = [(&[80, 100, 0], &[b"BGM/stream_theme.wav"])];
    let empty_rows: [DbRow<'_>; 0] = [];
    let start_fields = [1000u32, 1001, 1002];
    let start_rows: [DbRow<'_>; 1] = [(&[0, 2, 2], &[])];
    let mask_fields = [2000u32];
    let mask_rows: [DbRow<'_>; 1] = [(&[], &[b"Picture/wipe_mask.png"])];
    let dummy_fields = [1000u32];
    let dummy_rows: [DbRow<'_>; 1] = [(&[0], &[])];

    let specs: [DbTypeSpec<'_>; 12] = [
        (&map_fields, &map_rows),     // 0: Map list
        (&sound_fields, &bgm_rows),   // 1: BGM table
        (&sound_fields, &empty_rows), // 2: BGS table
        (&sound_fields, &empty_rows), // 3: SE table
        (&dummy_fields, &dummy_rows), // 4
        (&dummy_fields, &dummy_rows), // 5
        (&dummy_fields, &dummy_rows), // 6
        (&start_fields, &start_rows), // 7: Start position
        (&dummy_fields, &dummy_rows), // 8
        (&dummy_fields, &dummy_rows), // 9
        (&dummy_fields, &dummy_rows), // 10
        (&mask_fields, &mask_rows),   // 11: Transition masks
    ];
    build_database(&specs)
}

pub(super) fn build_tileset_data() -> Vec<u8> {
    let version = 0xD3u8;
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00, version,
    ];
    push_u32(&mut out, 1);
    push_raw_u32(&mut out, b"SynthTiles");
    push_raw_u32(&mut out, b"MapChip/base.png");
    for _ in 1..32 {
        push_raw_u32(&mut out, b"");
    }
    out.push(0xFF);
    let total_slots = 40u32;
    push_u32(&mut out, total_slots);
    out.extend(std::iter::repeat_n(0u8, total_slots as usize));
    out.push(0xFF);
    push_u32(&mut out, total_slots);
    for _ in 0..total_slots {
        push_i32(&mut out, 0);
    }
    out.push(version);
    out
}

pub(super) fn build_common_events() -> Vec<u8> {
    let version = 0x92u8;
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x43, 0x00, version,
    ];
    push_u32(&mut out, 0);
    out.push(version);
    out
}

pub(super) struct MapEventSpec<'a> {
    pub(super) id: u32,
    pub(super) name: &'a [u8],
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) trigger: u8,
    pub(super) commands: &'a [Vec<u8>],
}

pub(super) fn build_map(name: &[u8], fill_tile: i32, events: &[MapEventSpec<'_>]) -> Vec<u8> {
    let (width, height) = (20u32, 15u32);
    let mut out = vec![0u8; 10];
    out.extend_from_slice(b"WOLFM\0");
    out.push(0x00); // WOLF 2.x MBCS
    out.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut out, 100);
    out.push(0x66);
    push_raw_u32(&mut out, name);
    push_u32(&mut out, 0);
    push_u32(&mut out, width);
    push_u32(&mut out, height);
    push_u32(&mut out, events.len() as u32);
    let cells = (width * height) as usize;
    for _ in 0..cells {
        push_i32(&mut out, fill_tile);
    }
    for _ in 0..(cells * 2) {
        push_i32(&mut out, 100_000);
    }
    for ev in events {
        out.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
        push_u32(&mut out, ev.id);
        push_raw_u32(&mut out, ev.name);
        push_u32(&mut out, ev.x);
        push_u32(&mut out, ev.y);
        push_u32(&mut out, 1);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.push(0x79);
        push_i32(&mut out, -1);
        push_raw_u32(&mut out, b"");
        out.extend_from_slice(&[2, 1, 255, 0]);
        let mut cond = [0u8; 37];
        cond[0] = ev.trigger; // 1 = autorun, 2 = parallel
        cond[1] = (2 << 4) | 1; // V[1] == 0
        cond[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
        out.extend_from_slice(&cond);
        out.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
        push_u32(&mut out, 0);
        push_u32(&mut out, ev.commands.len() as u32);
        for c in ev.commands {
            out.extend_from_slice(c);
        }
        push_u32(&mut out, 4);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.push(0x7A);
        out.push(0x70);
    }
    out.push(0x66);
    out
}
