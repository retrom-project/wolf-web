//! End-to-end integration test exercising the complete Retrom browser host pipeline:
//!
//! `SabRandomAccessSource` (bounded 16 MiB 64 KiB block LRU) -> `WolfVfs` ->
//! `WebHostBridge` -> `WolfEngine::boot` / `step_engine_tick` -> `SoftwareRenderer`
//! (non-blank PNG screenshot + rasterized `FontBank` `101` message overlay) ->
//! `SoftwareMixer` (real synthesized BGM PCM) -> `220` save + `175` exit ->
//! Retrom uncompressed `GAME_SAVE` export/acknowledge/restore round-trip!

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use wolf_core::engine::EngineConfig;
use wolf_core::host::{ExecutionMode, SaveStore};
use wolf_core::save::SaveSlotRef;
use wolf_media::{RgbaImage, decode_image, encode_png};
use wolf_vfs::RandomAccessSource;
use wolf_web::{FnRangeReader, SabRandomAccessSource, WebHostBridge};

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

fn push_str(out: &mut Vec<u8>, text: &str) {
    let mut raw = text.as_bytes().to_vec();
    raw.push(0);
    push_bytes(out, &raw);
}

fn push_cmd(out: &mut Vec<u8>, opcode: u32, args: &[i32], indent: u8, strings: &[&str]) {
    out.push((args.len() + 1) as u8);
    push_u32(out, opcode);
    for &arg in args {
        push_i32(out, arg);
    }
    out.push(indent);
    out.push(strings.len() as u8);
    for s in strings {
        push_str(out, s);
    }
    out.push(0);
}

fn build_game_dat(title: &str, width: i16, height: i16) -> Vec<u8> {
    build_game_dat_with_fonts(title, width, height, "WebE2EFont", ["", "", ""])
}

fn build_game_dat_with_fonts(
    title: &str,
    width: i16,
    height: i16,
    primary_font: &str,
    fallback_fonts: [&str; 3],
) -> Vec<u8> {
    let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
    let mut config = vec![0u8; 40];
    config[0] = 32; // tile size
    config[1] = 4; // 4 directions
    config[7] = 3; // 3 patterns
    config[8] = 1; // full-tile step
    config[36] = 2; // collision layer limit
    push_bytes(&mut out, &config);
    push_u32(&mut out, 8);
    push_str(&mut out, title);
    push_str(&mut out, "0000-0000");
    push_bytes(&mut out, b"KEY");
    push_str(&mut out, primary_font);
    push_str(&mut out, fallback_fonts[0]);
    push_str(&mut out, fallback_fonts[1]);
    push_str(&mut out, fallback_fonts[2]);
    push_str(&mut out, "CharaChip/hero.png");

    let size_pos = out.len();
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let word_count = 24usize;
    push_u32(&mut out, word_count as u32);
    let mut words = vec![0i16; word_count];
    words[15] = 350;
    words[16] = width;
    words[17] = height;
    words[22] = 1000;
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let declared = (out.len() - 1) as u32;
    out[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    out
}

fn push_db_type(body: &mut Vec<u8>, fields: &[u32], rows: &[(&[i32], &[&str])]) {
    body.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(body, 0);
    push_u32(body, fields.len() as u32);
    for &f in fields {
        push_u32(body, f);
    }
    push_u32(body, rows.len() as u32);
    for &(ints, strs) in rows {
        for &n in ints {
            push_i32(body, n);
        }
        for &s in strs {
            push_str(body, s);
        }
    }
}

fn build_database(types: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let version: u8 = 0xC3;
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, version,
    ];
    types(&mut out);
    out.push(version);
    out
}

fn build_sys_database() -> Vec<u8> {
    build_database(|body| {
        push_u32(body, 8);
        // Type 0: Map list -> MapData/Map000.mps with BGM row 0
        push_db_type(
            body,
            &[2000, 1000, 1001, 1002, 1003, 2001, 2002],
            &[(&[0, -2, 0, 0], &["MapData/Map000.mps", "", ""])],
        );
        // Type 1: BGM table -> BGM/theme.wav
        push_db_type(
            body,
            &[2000, 1000, 1001, 1002],
            &[(&[90, 100, 0], &["BGM/theme.wav"])],
        );
        // Type 2: BGS
        push_db_type(body, &[2000, 1000, 1001, 1002], &[]);
        // Type 3: SE
        push_db_type(body, &[2000, 1000, 1001, 1002], &[]);
        for _ in 4..=6 {
            push_db_type(body, &[1000], &[(&[0], &[])]);
        }
        // Type 7: Start position (map 0, x=2, y=2)
        push_db_type(body, &[1000, 1001, 1002], &[(&[0, 2, 2], &[])]);
    })
}

fn build_empty_database() -> Vec<u8> {
    build_database(|body| {
        push_u32(body, 1);
        push_db_type(body, &[1000, 2000], &[(&[0], &[""])]);
    })
}

fn build_tileset_data() -> Vec<u8> {
    let version: u8 = 0xD3;
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, version,
    ];
    push_u32(&mut out, 1);
    push_str(&mut out, "WebTileSet");
    push_str(&mut out, "MapChip/base.png");
    for _ in 1..32 {
        push_str(&mut out, "");
    }
    out.push(0xFF);
    let total_slots = 40usize;
    push_u32(&mut out, total_slots as u32);
    out.extend(std::iter::repeat_n(0u8, total_slots));
    out.push(0xFF);
    push_u32(&mut out, total_slots as u32);
    for _ in 0..total_slots {
        push_i32(&mut out, 0);
    }
    out.push(version);
    out
}

fn build_common_events() -> Vec<u8> {
    let version: u8 = 0x92;
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x43, 0x00, version,
    ];
    push_u32(&mut out, 0);
    out.push(version);
    out
}

fn build_map0() -> Vec<u8> {
    build_map0_with_end_opcode(175)
}

fn build_map0_with_end_opcode(end_opcode: u32) -> Vec<u8> {
    // Autorun event (Page 0 when V[1] == 0):
    // 0: V[42] = 777
    // 1: V[1] = 1
    // 2: 101 Message "A"
    // 3: 220 Save slot 1
    // 4: `end_opcode` (175 Exit or 174 ReturnToTitle)
    let mut cmds = Vec::new();
    push_cmd(&mut cmds, 121, &[2_000_042, 777, 0, 0x04 | 0x08], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_001, 1, 0, 0x04 | 0x08], 0, &[]);
    push_cmd(&mut cmds, 101, &[], 0, &["A"]);
    push_cmd(&mut cmds, 220, &[0, 1], 0, &[]);
    push_cmd(&mut cmds, end_opcode, &[], 0, &[]);

    let width = 10u32;
    let height = 8u32;
    let version = 100u32;
    let mut out = vec![0u8; 10];
    out.extend_from_slice(b"WOLFM\0");
    out.push(0x55);
    out.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut out, version);
    out.push(0x66);
    push_str(&mut out, "WebStartMap");
    push_u32(&mut out, 0);
    push_u32(&mut out, width);
    push_u32(&mut out, height);
    push_u32(&mut out, 1); // 1 event

    let cells = (width * height) as usize;
    for _ in 0..cells {
        push_i32(&mut out, 0); // base tile 0
    }
    for _ in 0..(cells * 2) {
        push_i32(&mut out, 100_000); // transparent upper layers
    }

    // Event 0: Autorun (page 0 when V[1]==0, page 1 empty when V[1]==1)
    out.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_u32(&mut out, 0);
    push_str(&mut out, "BootAutorun");
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    push_u32(&mut out, 2); // 2 pages
    out.extend_from_slice(&[0, 0, 0, 0]);

    // Page 0: Autorun (trigger = 1, unconditional)
    out.push(0x79);
    push_i32(&mut out, -1);
    push_str(&mut out, "");
    out.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond0 = [0u8; 37];
    cond0[0] = 1; // autorun
    cond0[1] = 0; // unconditional
    out.extend_from_slice(&cond0);
    out.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut out, 0);
    push_u32(&mut out, 5); // 5 commands
    out.extend_from_slice(&cmds);
    push_u32(&mut out, 4);
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.push(0x7A);

    // Page 1: Idle (trigger = 0) when V[1] >= 1
    out.push(0x79);
    push_i32(&mut out, -1);
    push_str(&mut out, "");
    out.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond1 = [0u8; 37];
    cond1[0] = 0;
    cond1[1] = (1 << 4) | 1; // 1 active condition: >=
    cond1[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
    cond1[21..25].copy_from_slice(&1i32.to_le_bytes());
    out.extend_from_slice(&cond1);
    out.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    push_u32(&mut out, 4);
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.push(0x7A);

    out.push(0x70);
    out.push(0x66);
    out
}

fn build_sine_wav(sample_rate: u32, frames: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (sample_rate as f32);
        let sample = (phase.sin() * 20000.0).round() as i16;
        data.extend_from_slice(&sample.to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

fn build_minimal_ttf(family: &str, mapped_char: char) -> Vec<u8> {
    let Ok(codepoint) = u16::try_from(mapped_char as u32) else {
        panic!("mapped_char {mapped_char:?} outside BMP");
    };
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
    head[40..42].copy_from_slice(&700i16.to_be_bytes());
    head[42..44].copy_from_slice(&800i16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&700u16.to_be_bytes());
    hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&3u16.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    let mut hmtx = Vec::new();
    for &(adv, lsb) in &[(600u16, 0i16), (400u16, 0i16), (700u16, 100i16)] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    let mut g2 = Vec::new();
    g2.extend_from_slice(&1i16.to_be_bytes());
    g2.extend_from_slice(&100i16.to_be_bytes());
    g2.extend_from_slice(&0i16.to_be_bytes());
    g2.extend_from_slice(&600i16.to_be_bytes());
    g2.extend_from_slice(&700i16.to_be_bytes());
    g2.extend_from_slice(&3u16.to_be_bytes());
    g2.extend_from_slice(&0u16.to_be_bytes());
    g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    for dx in [100i16, 0, 500, 0] {
        g2.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 700, 0, -700] {
        g2.extend_from_slice(&dy.to_be_bytes());
    }
    while !g2.len().is_multiple_of(4) {
        g2.push(0);
    }

    let mut loca = Vec::new();
    for off in [0u32, 0, 0, g2.len() as u32] {
        loca.extend_from_slice(&off.to_be_bytes());
    }

    let entries = [(0x0020u16, 1u16), (codepoint, 2u16)];
    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes());
    let len_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&6u16.to_be_bytes());
    f4.extend_from_slice(&4u16.to_be_bytes());
    f4.extend_from_slice(&1u16.to_be_bytes());
    f4.extend_from_slice(&2u16.to_be_bytes());
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    for &(cp, gid) in &entries {
        f4.extend_from_slice(&(gid.wrapping_sub(cp) as i16).to_be_bytes());
    }
    f4.extend_from_slice(&1i16.to_be_bytes());
    for _ in 0..3 {
        f4.extend_from_slice(&0u16.to_be_bytes());
    }
    let f4_len = f4.len() as u16;
    f4[len_pos..len_pos + 2].copy_from_slice(&f4_len.to_be_bytes());

    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&f4);

    let utf16_bytes: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut name = Vec::new();
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&1u16.to_be_bytes());
    name.extend_from_slice(&18u16.to_be_bytes());
    name.extend_from_slice(&3u16.to_be_bytes());
    name.extend_from_slice(&1u16.to_be_bytes());
    name.extend_from_slice(&0x0409u16.to_be_bytes());
    name.extend_from_slice(&1u16.to_be_bytes());
    name.extend_from_slice(&(utf16_bytes.len() as u16).to_be_bytes());
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&utf16_bytes);

    let mut tables = vec![
        (*b"cmap", cmap),
        (*b"glyf", g2),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let mut cursor = 12 + tables.len() * 16;
    let mut records = Vec::new();
    let mut payloads = Vec::new();
    for (tag, data) in &tables {
        while !cursor.is_multiple_of(4) {
            payloads.push(0);
            cursor += 1;
        }
        let mut sum = 0u32;
        for chunk in data.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        records.push((*tag, sum, cursor as u32, data.len() as u32));
        payloads.extend_from_slice(data);
        cursor += data.len();
    }

    let mut out = Vec::with_capacity(cursor);
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&(records.len() as u16).to_be_bytes());
    out.extend_from_slice(&128u16.to_be_bytes());
    out.extend_from_slice(&3u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    for (tag, sum, off, len) in records {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&sum.to_be_bytes());
        out.extend_from_slice(&off.to_be_bytes());
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(&payloads);
    out
}

fn wrap_sab_package(
    bridge: &WebHostBridge,
    files: Vec<(String, Vec<u8>)>,
    read_counter: Arc<AtomicU64>,
) -> Vec<(String, Arc<dyn RandomAccessSource>)> {
    let shared_cache = Arc::clone(bridge.sab_cache());
    files
        .into_iter()
        .enumerate()
        .map(|(idx, (path, bytes))| {
            let len = bytes.len() as u64;
            let data: Arc<[u8]> = Arc::from(bytes);
            let counter = Arc::clone(&read_counter);
            let reader = Arc::new(FnRangeReader(move |offset: u64, out: &mut [u8]| {
                counter.fetch_add(1, Ordering::Relaxed);
                let start = offset as usize;
                if start >= data.len() {
                    return Ok(0);
                }
                let n = out.len().min(data.len() - start);
                out[..n].copy_from_slice(&data[start..start + n]);
                Ok(n)
            }));
            let src: Arc<dyn RandomAccessSource> =
                Arc::new(SabRandomAccessSource::with_shared_cache(
                    idx as u32,
                    len,
                    reader,
                    Arc::clone(&shared_cache),
                ));
            (path, src)
        })
        .collect()
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let pixels = rgba.repeat((width as usize) * (height as usize));
    let Ok(img) = RgbaImage::new(width, height, pixels) else {
        panic!("valid synthetic RGBA image dimensions {width}x{height}");
    };
    let Ok(png) = encode_png(&img) else {
        panic!("synthetic PNG encoding must succeed");
    };
    png
}

fn synthetic_game_files() -> Vec<(String, Vec<u8>)> {
    // 256x32 grass-green tileset sheet (8 columns x 1 row of 32x32 tiles)
    let tiles_png = solid_png(256, 32, [34, 150, 72, 255]);
    // 96x128 bright-red hero sprite sheet (3 patterns x 4 directions of 32x32)
    let hero_png = solid_png(96, 128, [220, 48, 48, 255]);
    let bgm_wav = build_sine_wav(22050, 2205);
    let font_ttf = build_minimal_ttf("WebE2EFont", 'A');

    vec![
        (
            "Data/BasicData/Game.dat".into(),
            build_game_dat("WolfWebE2E", 320, 240),
        ),
        (
            "Data/BasicData/SysDatabase.dat".into(),
            build_sys_database(),
        ),
        ("Data/BasicData/DataBase.dat".into(), build_empty_database()),
        (
            "Data/BasicData/CDataBase.dat".into(),
            build_empty_database(),
        ),
        (
            "Data/BasicData/CommonEvent.dat".into(),
            build_common_events(),
        ),
        (
            "Data/BasicData/TileSetData.dat".into(),
            build_tileset_data(),
        ),
        ("Data/MapData/Map000.mps".into(), build_map0()),
        ("Data/MapChip/base.png".into(), tiles_png),
        ("Data/CharaChip/hero.png".into(), hero_png),
        ("Data/BGM/theme.wav".into(), bgm_wav),
        ("Data/Fonts/WebE2EFont.ttf".into(), font_ttf),
    ]
}

#[test]
fn sab_vfs_to_wolf_engine_render_audio_and_game_save_roundtrip() {
    let sab_reads = Arc::new(AtomicU64::new(0));
    let mut bridge = WebHostBridge::new("retrom:wolf-e2e", 22050).unwrap();
    let sab_sources = wrap_sab_package(&bridge, synthetic_game_files(), Arc::clone(&sab_reads));

    let mount = bridge.mount_sources(sab_sources, &[]).unwrap();
    assert_eq!(mount.mounted_files, 11);
    assert!(bridge.has_game_dat());

    let boot = bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();
    assert_eq!(boot.title, "WolfWebE2E");
    assert_eq!(boot.viewport, [320, 240]);
    assert_eq!(boot.active_map_id, Some(0));
    assert_eq!(boot.loaded_font_faces, 1);
    assert!(sab_reads.load(Ordering::Relaxed) > 0);
    assert!(bridge.sab_cache().stats().blocks > 0);

    // Tick 1: autorun sets V[42]=777, opens built-in 101 message "A", and starts map BGM.
    let step1 = bridge.step_engine_tick().unwrap();
    assert_eq!(step1.frames, 1);
    assert!(!step1.exit_requested);
    assert!(
        step1.quad_count > 0,
        "expected rendered tile/actor/UI quads"
    );
    assert_eq!(
        step1.text_overlay_count, 1,
        "expected built-in 101 text overlay"
    );
    assert!(
        step1.audio_command_count > 0,
        "expected initial map BGM AudioCommand"
    );

    // Capture non-blank PNG screenshot directly from SoftwareRenderer.
    // 320x240 logical games render internally at 2x HiDPI (640x480 backing) while keeping
    // logical viewport coordinates at [320, 240].
    assert_eq!(bridge.viewport(), [320, 240]);
    assert_eq!(bridge.render_scale(), 2);
    assert_eq!(bridge.backing_viewport(), [640, 480]);
    let png_bytes = bridge.screenshot_png().unwrap();
    let shot = decode_image(&png_bytes).unwrap();
    assert_eq!(shot.dimensions(), (640, 480));
    let has_green_tile = shot
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[0] == 34 && px[1] == 150 && px[2] == 72);
    assert!(
        has_green_tile,
        "expected green map tile pixels in rendered frame"
    );

    // Verify AudioWorklet PCM callback receives real synthesized BGM waveform.
    let mut pcm = vec![0.0f32; 512 * 2];
    bridge.render_audio_f32(&mut pcm);
    let peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    assert!(
        peak > 0.1,
        "expected non-silent BGM PCM from SoftwareMixer, got peak {peak}"
    );

    // Press Confirm (Z = 0x2C) to dismiss message 101 -> triggers 220 save slot 1 + 175 exit.
    bridge.set_key(0x2C, true);
    let mut exited = false;
    for _ in 0..10 {
        let step = bridge.step_engine_tick().unwrap();
        bridge.set_key(0x2C, false);
        if step.exit_requested {
            exited = true;
            break;
        }
    }
    assert!(
        exited,
        "expected opcode 175 exit_requested after dismissing message"
    );
    assert!(bridge.exit_requested());

    // Verify GAME_SAVE status & uncompressed snapshot export/acknowledge.
    let status = bridge.save_status();
    assert!(
        status.progress,
        "slot 1 save should enable GAME_SAVE progress"
    );
    assert!(status.changed);
    let exported = bridge.export_save().unwrap();
    assert_eq!(exported.snapshot.files[0].path, "save/savedata01.sav");
    bridge.acknowledge_save(&exported.revision);
    assert!(!bridge.save_status().changed);

    // Boot a brand-new WebHostBridge restored from the exported uncompressed JSON snapshot!
    let snapshot_json = serde_json::to_string(&exported.snapshot).unwrap();
    let mut restored =
        WebHostBridge::with_restored_snapshot_json("retrom:wolf-e2e", 22050, Some(&snapshot_json))
            .unwrap();
    let sab_sources2 = wrap_sab_package(
        &restored,
        synthetic_game_files(),
        Arc::new(AtomicU64::new(0)),
    );
    restored.mount_sources(sab_sources2, &[]).unwrap();
    restored
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    // Load slot 1 from restored WebSaveStore and verify V[42] == 777!
    {
        let saves = restored.save_store().clone();
        restored
            .engine_mut()
            .unwrap()
            .load_from_save_slot(&saves, &SaveSlotRef::Numbered(1))
            .unwrap();
    }
    let v42 = restored
        .engine()
        .unwrap()
        .world
        .read_number(
            wolf_core::arithmetic::VarAddress::Global(42),
            wolf_core::world::VarContext::default(),
        )
        .unwrap();
    assert_eq!(
        v42, 777,
        "restored GAME_SAVE slot 1 must preserve V[42]=777"
    );
}

#[test]
fn game_dat_exact_font_lookup_and_overlay_font_precedence() {
    use wolf_media::FontSelector;

    let build_files = || {
        let mut files = synthetic_game_files();
        files[0] = (
            "Data/BasicData/Game.dat".into(),
            build_game_dat_with_fonts(
                "WolfFontPrecedence",
                320,
                240,
                "WebE2EFont",
                ["MissingFont", "FallbackTwo", ""],
            ),
        );
        files.push((
            "Data/Fonts/FallbackTwo.ttf".into(),
            build_minimal_ttf("FallbackTwo", 'B'),
        ));
        files
    };

    // Case 1: Generic host fallback (unpinned) -> Game.dat primary wins slot 0,
    // unmatched fallback "MissingFont" leaves slot 1 unbound, matched "FallbackTwo" binds slot 2.
    let mut bridge = WebHostBridge::new("retrom:font-case1", 22050).unwrap();
    bridge
        .register_font_bytes(build_minimal_ttf("GenericHostFont", 'C'), None)
        .unwrap();
    let sources = wrap_sab_package(&bridge, build_files(), Arc::new(AtomicU64::new(0)));
    bridge.mount_sources(sources, &[]).unwrap();
    bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    let web_font_id = bridge.font_bank().find_family("WebE2EFont").unwrap();
    let fallback2_id = bridge.font_bank().find_family("FallbackTwo").unwrap();
    assert_eq!(bridge.font_bank().find_family("MissingFont"), None);
    assert_eq!(bridge.font_bank().slot_font(0), Some(web_font_id));
    assert_eq!(bridge.font_bank().slot_font(1), None);
    assert_eq!(bridge.font_bank().slot_font(2), Some(fallback2_id));
    assert_eq!(
        bridge.font_bank().resolve_font(FontSelector::Default),
        Some(web_font_id)
    );

    // Case 2: Explicit overlayFont pinned to slot 0 wins over Game.dat primary font.
    let mut overlay_bridge = WebHostBridge::new("retrom:font-case2", 22050).unwrap();
    overlay_bridge
        .register_font_bytes(build_minimal_ttf("GenericHostFont", 'C'), None)
        .unwrap();
    let sources2 = wrap_sab_package(&overlay_bridge, build_files(), Arc::new(AtomicU64::new(0)));
    overlay_bridge.mount_sources(sources2, &[]).unwrap();
    let overlay_ids = overlay_bridge
        .register_font_bytes(build_minimal_ttf("OverlayZhFont", 'D'), Some(0))
        .unwrap();
    overlay_bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    let fallback2_id2 = overlay_bridge
        .font_bank()
        .find_family("FallbackTwo")
        .unwrap();
    assert_eq!(
        overlay_bridge.font_bank().slot_font(0),
        Some(overlay_ids[0])
    );
    assert_eq!(
        overlay_bridge
            .font_bank()
            .resolve_font(FontSelector::Default),
        Some(overlay_ids[0])
    );
    assert_eq!(overlay_bridge.font_bank().slot_font(1), None);
    assert_eq!(overlay_bridge.font_bank().slot_font(2), Some(fallback2_id2));
}

fn build_subframe_input_map() -> Vec<u8> {
    // Build a map whose parallel event polls `124 [V[50], 0x3000, 7]` (mouse left button state:
    // 0=up, 1=held, 2=newly pressed) and simulates Confirm (`125 [1]`) when newly pressed,
    // plus an autorun event showing two `101` messages then setting V[52] = 99.
    let mut parallel_cmds = Vec::new();
    push_cmd(&mut parallel_cmds, 124, &[2_000_050, 0x3000, 7], 0, &[]);
    // If V[50] == 2 -> V[51] += 1 and 125 [1] (Confirm)
    push_cmd(&mut parallel_cmds, 111, &[1, 2_000_050, 2, 2], 0, &[]);
    push_cmd(&mut parallel_cmds, 401, &[1], 0, &[]);
    push_cmd(
        &mut parallel_cmds,
        121,
        &[2_000_051, 1, 0, 0x01 | 0x04],
        1,
        &[],
    );
    push_cmd(&mut parallel_cmds, 125, &[1], 1, &[]);
    push_cmd(&mut parallel_cmds, 499, &[], 0, &[]);

    let mut auto_cmds = Vec::new();
    push_cmd(&mut auto_cmds, 121, &[2_000_001, 1, 0, 0x04 | 0x08], 0, &[]);
    push_cmd(&mut auto_cmds, 101, &[], 0, &["A"]);
    push_cmd(&mut auto_cmds, 101, &[], 0, &["A"]);
    push_cmd(
        &mut auto_cmds,
        121,
        &[2_000_052, 99, 0, 0x04 | 0x08],
        0,
        &[],
    );

    let width = 10u32;
    let height = 8u32;
    let mut map = vec![0u8; 10];
    map.extend_from_slice(b"WOLFM\0");
    map.push(0x55);
    map.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut map, 100);
    map.push(0x66);
    push_str(&mut map, "SubframeInputMap");
    push_u32(&mut map, 0);
    push_u32(&mut map, width);
    push_u32(&mut map, height);
    push_u32(&mut map, 2); // 2 events
    let cells = (width * height) as usize;
    for _ in 0..cells {
        push_i32(&mut map, 0);
    }
    for _ in 0..(cells * 2) {
        push_i32(&mut map, 100_000);
    }

    // Event 0: Autorun (shows two `101` messages, then sets V[52] = 99)
    map.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_u32(&mut map, 0);
    push_str(&mut map, "AutoMsg");
    push_u32(&mut map, 0);
    push_u32(&mut map, 0);
    push_u32(&mut map, 2);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x79);
    push_i32(&mut map, -1);
    push_str(&mut map, "");
    map.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond0 = [0u8; 37];
    cond0[0] = 1; // autorun
    map.extend_from_slice(&cond0);
    map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut map, 0);
    push_u32(&mut map, 4);
    map.extend_from_slice(&auto_cmds);
    push_u32(&mut map, 4);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x7A);
    map.push(0x79);
    push_i32(&mut map, -1);
    push_str(&mut map, "");
    map.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond1 = [0u8; 37];
    cond1[1] = (1 << 4) | 1;
    cond1[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
    cond1[21..25].copy_from_slice(&1i32.to_le_bytes());
    map.extend_from_slice(&cond1);
    map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut map, 0);
    push_u32(&mut map, 0);
    push_u32(&mut map, 4);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x7A);
    map.push(0x70);

    // Event 1: Parallel mouse click listener (`trigger = 2`)
    map.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_u32(&mut map, 1);
    push_str(&mut map, "MousePoll");
    push_u32(&mut map, 1);
    push_u32(&mut map, 0);
    push_u32(&mut map, 1);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x79);
    push_i32(&mut map, -1);
    push_str(&mut map, "");
    map.extend_from_slice(&[2, 1, 255, 0]);
    let mut pcond = [0u8; 37];
    pcond[0] = 2; // parallel
    map.extend_from_slice(&pcond);
    map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut map, 0);
    push_u32(&mut map, 6);
    map.extend_from_slice(&parallel_cmds);
    push_u32(&mut map, 4);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x7A);
    map.push(0x70);
    map.push(0x66);
    map
}

#[test]
fn subframe_key_tap_and_mouse_click_drive_wolf_engine_end_to_end() {
    let map = build_subframe_input_map();

    let mut files = synthetic_game_files();
    for (path, data) in &mut files {
        if path == "Data/MapData/Map000.mps" {
            *data = map.clone();
        }
    }

    let mut bridge = WebHostBridge::new("retrom:subframe-e2e", 22050).unwrap();
    let sources = wrap_sab_package(&bridge, files, Arc::new(AtomicU64::new(0)));
    bridge.mount_sources(sources, &[]).unwrap();
    bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    let read_v = |b: &WebHostBridge, idx: i32| -> i32 {
        b.engine()
            .unwrap()
            .world
            .read_number(
                wolf_core::arithmetic::VarAddress::Global(idx),
                wolf_core::world::VarContext::default(),
            )
            .unwrap()
    };

    // Let first `101` message open and finish revealing.
    for _ in 0..4 {
        bridge.step_engine_tick().unwrap();
    }
    assert_eq!(read_v(&bridge, 51), 0);
    assert_eq!(read_v(&bridge, 52), 0);

    // Sub-frame mouse click (`pointerdown` + `pointerup` before next tick!) MUST be seen as
    // `124 [0x3000, 7] == 2` by the parallel event, firing `125 [1]` to dismiss message #1!
    bridge.set_pointer(160.0, 120.0, 1, 0, true);
    bridge.set_pointer(160.0, 120.0, 0, 0, true);
    bridge.step_engine_tick().unwrap();
    assert_eq!(
        read_v(&bridge, 50),
        2,
        "parallel event must observe newly-pressed mouse state 2 on sub-frame click"
    );
    assert_eq!(read_v(&bridge, 51), 1);

    // Next ticks release mouse back to 0 and consume latched `125 [1]` -> message #2 opens.
    for _ in 0..4 {
        bridge.step_engine_tick().unwrap();
    }
    assert_eq!(read_v(&bridge, 50), 0);
    assert_eq!(read_v(&bridge, 51), 1);
    assert_eq!(read_v(&bridge, 52), 0);

    // Sub-frame keyboard tap (`keydown` + `keyup` before next tick!) MUST dismiss message #2
    // and execute V[52] = 99!
    bridge.set_key(0x2C, true);
    bridge.set_key(0x2C, false);
    for _ in 0..4 {
        bridge.step_engine_tick().unwrap();
    }
    assert_eq!(
        read_v(&bridge, 52),
        99,
        "sub-frame key tap must dismiss second 101 message cleanly"
    );
}

#[test]
fn return_to_title_op174_reboots_engine_clears_audio_preserves_saves_and_resumes_ticks() {
    let mut files = synthetic_game_files();
    for (path, data) in &mut files {
        if path == "Data/MapData/Map000.mps" {
            *data = build_map0_with_end_opcode(174);
        }
    }

    let mut bridge = WebHostBridge::new("retrom:op174-e2e", 22050).unwrap();
    let sources = wrap_sab_package(&bridge, files, Arc::new(AtomicU64::new(0)));
    bridge.mount_sources(sources, &[]).unwrap();
    bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    let read_v = |b: &WebHostBridge, idx: i32| -> i32 {
        b.engine()
            .unwrap()
            .world
            .read_number(
                wolf_core::arithmetic::VarAddress::Global(idx),
                wolf_core::world::VarContext::default(),
            )
            .unwrap()
    };

    // Advance until `101` message is displayed and BGM is playing.
    for _ in 0..4 {
        let step = bridge.step_engine_tick().unwrap();
        assert!(!step.exit_requested);
    }
    assert_eq!(read_v(&bridge, 42), 777);
    assert!(bridge.mixer().active_voice_count() > 0);
    let fonts_before = bridge.font_bank().face_count();
    assert!(fonts_before > 0);

    // Dismiss `101` -> executes `220` save slot 1 and `174` ReturnToTitle!
    let mut rebooted = false;
    bridge.set_key(0x2C, true);
    bridge.set_key(0x2C, false);
    for _ in 0..6 {
        let step = bridge.step_engine_tick().unwrap();
        assert!(
            !step.exit_requested,
            "op=174 ReturnToTitle must reboot cleanly, not set exit_requested"
        );
        if bridge.engine().unwrap().tick_count == 0 {
            rebooted = true;
            break;
        }
    }
    assert!(rebooted, "expected op=174 to reboot engine back to tick 0");
    assert_eq!(
        read_v(&bridge, 42),
        0,
        "world variables must reset on ReturnToTitle"
    );
    assert_eq!(
        bridge.mixer().active_voice_count(),
        0,
        "all mixer voices must stop on ReturnToTitle"
    );
    assert_eq!(
        bridge.font_bank().face_count(),
        fonts_before,
        "loaded fonts must be preserved across ReturnToTitle"
    );
    assert!(
        bridge.save_store().list_slots().unwrap().contains(&1),
        "save_store slot 1 written before op=174 must persist across ReturnToTitle"
    );

    // Subsequent ticks must step cleanly without stalling and re-run the Title autorun.
    let mut saw_text_overlay = false;
    for _ in 0..4 {
        let step = bridge.step_engine_tick().unwrap();
        assert!(!step.exit_requested);
        if step.text_overlay_count > 0 {
            saw_text_overlay = true;
        }
    }
    assert_eq!(bridge.engine().unwrap().tick_count, 4);
    assert_eq!(
        read_v(&bridge, 42),
        777,
        "rebooted title autorun must execute again after ReturnToTitle"
    );
    assert!(
        bridge.mixer().active_voice_count() > 0,
        "rebooted title must restart BGM cleanly"
    );
    assert!(
        saw_text_overlay,
        "rebooted title must emit fresh 101 dynamic text overlay"
    );
    let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert!(
        shot.as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] > 0 || p[1] > 0 || p[2] > 0),
        "rebooted title screenshot must be non-black"
    );
}

#[test]
fn video_picture_op150_emits_open_uploads_frames_and_closes_end_to_end() {
    use wolf_core::host::VideoCommand;

    // Minimal valid MP4 header (`ftyp` + `moov/trak/tkhd` declaring 160x90).
    fn box_wrap(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(payload);
        out
    }
    let mut tkhd = vec![0u8; 84];
    tkhd[76..80].copy_from_slice(&(160u32 << 16).to_be_bytes());
    tkhd[80..84].copy_from_slice(&(90u32 << 16).to_be_bytes());
    let mut mp4 = box_wrap(*b"ftyp", b"isom\x00\x00\x02\x00isom");
    mp4.extend_from_slice(&box_wrap(
        *b"moov",
        &box_wrap(*b"trak", &box_wrap(*b"tkhd", &tkhd)),
    ));

    // Autorun map event: show `Movie/intro_loop.mp4` on picture 1 at (10, 10), wait for Confirm (`101`),
    // then erase picture 1 (`op=150 op=2`).
    let mut auto_cmds = Vec::new();
    push_cmd(
        &mut auto_cmds,
        150,
        &[0, 1, 0, 1, 1, 1, 255, 10, 10, 100, 0],
        0,
        &["Movie/intro_loop.mp4"],
    );
    push_cmd(&mut auto_cmds, 101, &[], 0, &["A"]);
    push_cmd(&mut auto_cmds, 150, &[2, 1, 0], 0, &[]);
    push_cmd(&mut auto_cmds, 121, &[2_000_001, 1, 0, 0x04], 0, &[]);

    let width = 10u32;
    let height = 8u32;
    let mut map = vec![0u8; 10];
    map.extend_from_slice(b"WOLFM\0");
    map.push(0x55);
    map.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut map, 100);
    map.push(0x66);
    push_str(&mut map, "VideoMap");
    push_u32(&mut map, 0);
    push_u32(&mut map, width);
    push_u32(&mut map, height);
    push_u32(&mut map, 1);
    let cells = (width * height) as usize;
    for _ in 0..cells {
        push_i32(&mut map, 0);
    }
    for _ in 0..(cells * 2) {
        push_i32(&mut map, 100_000);
    }
    map.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_u32(&mut map, 0);
    push_str(&mut map, "AutoVideo");
    push_u32(&mut map, 0);
    push_u32(&mut map, 0);
    push_u32(&mut map, 1);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x79);
    push_i32(&mut map, -1);
    push_str(&mut map, "");
    map.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond0 = [0u8; 37];
    cond0[0] = 1; // autorun while V[1] == 0 so closing the video completes the event cleanly
    cond0[1] = (2 << 4) | 1;
    cond0[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
    map.extend_from_slice(&cond0);
    map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut map, 0);
    push_u32(&mut map, 4);
    map.extend_from_slice(&auto_cmds);
    push_u32(&mut map, 4);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x7A);
    map.push(0x70);
    map.push(0x66);

    let mut files = synthetic_game_files();
    for (path, data) in &mut files {
        if path == "Data/MapData/Map000.mps" {
            *data = map.clone();
        }
    }
    files.push(("Data/Movie/intro_loop.mp4".into(), mp4.clone()));

    let mut bridge = WebHostBridge::new("retrom:video-e2e", 22050).unwrap();
    let sources = wrap_sab_package(&bridge, files, Arc::new(AtomicU64::new(0)));
    bridge.mount_sources(sources, &[]).unwrap();
    bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    // Tick 1 executes op=150 on `Movie/intro_loop.mp4` and emits `VideoCommand::Open`.
    bridge.step_engine_tick().unwrap();
    assert_eq!(
        bridge.drain_video_commands(),
        vec![VideoCommand::Open {
            picture_id: 1,
            path: "Movie/intro_loop.mp4".into(),
            looping: true,
        }]
    );
    assert_eq!(bridge.read_vfs_bytes("Movie/intro_loop.mp4").unwrap(), mp4);

    // Upload green video frame (160x90) -> verify framebuffer renders green at (20, 20).
    let green: Vec<u8> = [20u8, 230, 40, 255].repeat(160 * 90);
    assert!(bridge.upload_video_frame(1, 160, 90, &green).unwrap());
    bridge.step_engine_tick().unwrap();
    let shot1 = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot1.pixel(20, 20), Some([20, 230, 40, 255]));

    // Upload blue frame -> replaces in-place cleanly.
    let blue: Vec<u8> = [10u8, 80, 240, 255].repeat(160 * 90);
    assert!(bridge.upload_video_frame(1, 160, 90, &blue).unwrap());
    bridge.step_engine_tick().unwrap();
    let shot2 = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot2.pixel(20, 20), Some([10, 80, 240, 255]));

    // Dismiss `101` message -> executes `op=150 op=2` erase -> emits `VideoCommand::Close`.
    bridge.set_key(0x2C, true);
    bridge.set_key(0x2C, false);
    let mut closed = false;
    for _ in 0..6 {
        bridge.step_engine_tick().unwrap();
        if bridge
            .drain_video_commands()
            .contains(&VideoCommand::Close { picture_id: 1 })
        {
            closed = true;
            break;
        }
    }
    assert!(
        closed,
        "erasing video picture must emit VideoCommand::Close"
    );
    // Late frame after close is safely ignored.
    assert!(!bridge.upload_video_frame(1, 160, 90, &green).unwrap());
}

#[test]
fn pro_op1000_sub0_screenshot_and_sub1_mkdir_write_virtual_save_store() {
    let mut auto_cmds = Vec::new();
    // 1. Virtual mkdir (`sub=1`) on Save/shots (valid) + traversal path (rejected with warning),
    //    verified via `op=122 <<GET_DIRECTORY_EXIST>>Save/shots` -> S[0] == "1".
    push_cmd(&mut auto_cmds, 1000, &[1], 0, &["Save/shots"]);
    push_cmd(&mut auto_cmds, 1000, &[1], 0, &["../escape_dir"]);
    push_cmd(
        &mut auto_cmds,
        122,
        &[3_000_000, 0x500],
        0,
        &["<<GET_DIRECTORY_EXIST>>Save/shots"],
    );
    // 2. Virtual screenshots: `sub=4` PNG (`Save/shots/cap.png`), `sub=0` JPEG q=85
    //    (`Save/shots/cap.jpg` AND default empty path -> `Save/ScreenShot.jpg`), plus rejected
    //    traversal & protected paths.
    push_cmd(&mut auto_cmds, 1000, &[4], 0, &["Save/shots/cap.png"]);
    push_cmd(&mut auto_cmds, 1000, &[0], 0, &["Save/shots/cap.jpg"]);
    push_cmd(&mut auto_cmds, 1000, &[0], 0, &[""]);
    push_cmd(&mut auto_cmds, 1000, &[4], 0, &["../escape.png"]);
    push_cmd(&mut auto_cmds, 1000, &[0], 0, &["BasicData/Game.dat"]);
    // 3. Gamepad vibration (`sub=9`): rumble (600, 350ms) and stop (0, 0ms).
    push_cmd(&mut auto_cmds, 1000, &[9, 600, 350], 0, &[]);
    push_cmd(&mut auto_cmds, 1000, &[9, 0, 0], 0, &[]);
    // Set V[1] = 1 so autorun finishes cleanly after 1 pass.
    push_cmd(&mut auto_cmds, 121, &[2_000_001, 1, 0, 0], 0, &[]);

    let width = 10u32;
    let height = 8u32;
    let mut map = vec![0u8; 10];
    map.extend_from_slice(b"WOLFM\0");
    map.push(0x55);
    map.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut map, 100);
    map.push(0x66);
    push_str(&mut map, "Pro1000Map");
    push_u32(&mut map, 0);
    push_u32(&mut map, width);
    push_u32(&mut map, height);
    push_u32(&mut map, 1);
    let cells = (width * height) as usize;
    for _ in 0..cells {
        push_i32(&mut map, 0);
    }
    for _ in 0..(cells * 2) {
        push_i32(&mut map, 100_000);
    }
    map.push(0x6F);
    map.extend_from_slice(&[0x39, 0x30, 0x00, 0x00]);
    push_u32(&mut map, 0);
    push_str(&mut map, "AutoPro1000");
    push_u32(&mut map, 0);
    push_u32(&mut map, 0);
    push_u32(&mut map, 1);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x79);
    push_i32(&mut map, -1);
    push_str(&mut map, "");
    map.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond0 = [0u8; 37];
    cond0[0] = 1;
    cond0[1] = (2 << 4) | 1;
    cond0[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
    map.extend_from_slice(&cond0);
    map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut map, 0);
    push_u32(&mut map, 11);
    map.extend_from_slice(&auto_cmds);
    push_u32(&mut map, 4);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x7A);
    map.push(0x70);
    map.push(0x66);

    let mut files = synthetic_game_files();
    for (path, data) in &mut files {
        if path == "Data/MapData/Map000.mps" {
            *data = map.clone();
        }
    }

    let mut bridge = WebHostBridge::new("retrom:pro1000-e2e", 22050).unwrap();
    let sources = wrap_sab_package(&bridge, files, Arc::new(AtomicU64::new(0)));
    bridge.mount_sources(sources, &[]).unwrap();
    bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    bridge.step_engine_tick().unwrap();

    // `op=1000 sub=1` mkdir makes `<<GET_DIRECTORY_EXIST>>Save/shots` return "1".
    assert_eq!(bridge.engine().unwrap().world.globals.string(0), "1");

    // `sub=4` PNG screenshot must exist in virtual SaveStore and match rendered dimensions.
    let png_bytes = bridge
        .save_store()
        .read_file("Save/shots/cap.png")
        .unwrap()
        .expect("op=1000 sub=4 must write PNG into SaveStore");
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let decoded = decode_image(png_bytes).unwrap();
    let expected = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(decoded.dimensions(), expected.dimensions());

    // `sub=0` JPEG screenshot (explicit path and default empty path) must exist with SOI header.
    let jpg_bytes = bridge
        .save_store()
        .read_file("Save/shots/cap.jpg")
        .unwrap()
        .expect("op=1000 sub=0 must write JPEG");
    assert!(jpg_bytes.starts_with(&[0xFF, 0xD8]));
    let default_jpg_bytes = bridge
        .save_store()
        .read_file("Save/ScreenShot.jpg")
        .unwrap()
        .expect("op=1000 sub=0 with empty path must default to Save/ScreenShot.jpg");
    assert!(default_jpg_bytes.starts_with(&[0xFF, 0xD8]));

    // `sub=9` gamepad haptic commands must be drained with exact native parameters.
    assert_eq!(
        bridge.drain_haptic_commands(),
        vec![
            wolf_core::host::HapticCommand::Rumble {
                power: 600,
                duration_ms: 350,
            },
            wolf_core::host::HapticCommand::Stop,
        ]
    );

    // Screenshots must NOT falsely flip gameplay progress status.
    assert!(!bridge.save_store().status().progress);

    // Rejected traversal/protected paths must not exist in SaveStore and must emit warnings.
    let saved_names = bridge.save_store().list_named().unwrap();
    assert_eq!(
        saved_names,
        vec![
            "save/screenshot.jpg".to_owned(),
            "save/shots/cap.jpg".to_owned(),
            "save/shots/cap.png".to_owned()
        ]
    );
    let diags = bridge.drain_diagnostics();
    assert!(diags.iter().any(|d| d.code == "PRO_1000_INVALID_PATH"));
    assert!(
        diags
            .iter()
            .any(|d| d.code == "PRO_1000_SCREENSHOT_PROTECTED")
    );
}
