use super::*;
use crate::engine::{EngineConfig, WolfEngine};
use crate::host::{AssetHost, AudioCommand, HostError, InMemorySaveStore, InputState, SaveStore};
use crate::save::{
    SaveError, SaveOrigin, SaveSlotRef, execute_read_save_var_221_with_assets,
    execute_write_save_var_222_with_assets, inspect_slot_header, inspect_slot_header_with_encoding,
    load_snapshot,
};
use crate::vm::{FiberKind, ProgramId};
use crate::world::VarContext;
use std::collections::BTreeMap;
use wolf_data::{RawCommand, TextEncoding};

pub(super) struct TestAssets {
    files: BTreeMap<String, Vec<u8>>,
    dims: BTreeMap<String, [u32; 2]>,
}

impl TestAssets {
    pub(super) fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            dims: BTreeMap::new(),
        }
    }

    pub(super) fn insert_file(&mut self, path: &str, bytes: Vec<u8>) {
        self.files.insert(path.to_owned(), bytes);
    }

    pub(super) fn insert_image(&mut self, path: &str, size: [u32; 2]) {
        self.files.insert(path.to_owned(), vec![1, 2, 3, 4]);
        self.dims.insert(path.to_owned(), size);
    }
}

impl AssetHost for TestAssets {
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        self.dims
            .get(path)
            .copied()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_raw_u16(out: &mut Vec<u8>, raw: &[u8]) {
    let mut b = raw.to_vec();
    b.push(0);
    push_u16(out, b.len() as u16);
    out.extend_from_slice(&b);
}
fn push_raw_u32(out: &mut Vec<u8>, raw: &[u8]) {
    let mut b = raw.to_vec();
    b.push(0);
    push_u32(out, b.len() as u32);
    out.extend_from_slice(&b);
}
fn push_bytes_u32(out: &mut Vec<u8>, b: &[u8]) {
    push_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}
fn push_cstr_u32(out: &mut Vec<u8>, s: &str) {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    push_bytes_u32(out, &b);
}

struct CharaSpec<'a> {
    id: i32,
    half_pos: [i32; 2],
    dir: i16,
    frame: i16,
    opacity: i16,
    graphic: &'a [u8],
}

fn push_sver128_chara(out: &mut Vec<u8>, c: &CharaSpec<'_>) {
    push_i32(out, c.id);
    push_i32(out, c.half_pos[0]);
    push_i32(out, c.half_pos[1]);
    push_i32(out, 0); // height_offset
    out.push(0); // hidden_flag
    push_i32(out, -1); // tile_id
    push_raw_u16(out, c.graphic);
    push_i16(out, c.opacity);
    push_i16(out, 0); // blend
    push_i16(out, c.dir);
    push_i16(out, c.frame);
    out.push(0); // step_anim
    out.push(0); // through
    // 2 empty move routes
    for _ in 0..2 {
        out.extend_from_slice(&[0u8; 6]);
        push_i32(out, 0);
    }
    for v in [0i16, 3, 6, 2, 0, 0] {
        push_i16(out, v);
    }
    out.extend_from_slice(&[0u8; 3]); // dir_fix, _, walk_anim_off
    push_i32(out, 0); // n_move
    push_i16(out, 1); // sver >= 112
    out.extend_from_slice(&[0u8; 16]); // sver >= 115
    push_i32(out, 2); // sver >= 120
}

fn encrypt_mode00(payload: &[u8], is_utf8: bool) -> Vec<u8> {
    let mut raw = vec![0u8; 20];
    raw[0] = 5;
    raw[2] = payload.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    raw[3] = 9;
    raw[6] = if is_utf8 { 0x55 } else { 0x00 };
    raw[8] = 0x00;
    raw[9] = 17;
    raw.extend_from_slice(payload);
    for (seed, step) in [(raw[0], 1usize), (raw[3], 2), (raw[9], 5)] {
        let mut rng = MsvcRng::new(u32::from(seed));
        let mut j = 20;
        while j < raw.len() {
            raw[j] ^= (rng.next_u15() >> 12) as u8;
            j += step;
        }
    }
    raw
}

struct RichSavParams<'a> {
    title_raw: &'a [u8],
    map_id: i32,
    cam: [i32; 2],
    mw: i32,
    mh: i32,
    tiles: Option<&'a [i32]>,
    base_tile_raw: &'a [u8],
    event0: Option<CharaSpec<'a>>,
    zoom_pct: i32,
    bgm_raw: &'a [u8],
    bgm_vol: i32,
    bgm_pitch: i32,
    bgm_loop_ms: i32,
    v27: i32,
    s0_raw: &'a [u8],
    hero: CharaSpec<'a>,
    follower0: Option<CharaSpec<'a>>,
    trail: &'a [i32],
    img_pic_raw: Option<&'a [u8]>,
    text_pic_raw: Option<&'a [u8]>,
    cdb_str_raw: &'a [u8],
}

fn make_raw_cmd(opcode: u32, args: Vec<i32>) -> RawCommand {
    RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        indent: 0,
        args,
        strings: Vec::new(),
        extension: None,
        movement: None,
        terminator: 0,
    }
}

fn push_sver128_sec3(p: &mut Vec<u8>, params: &RichSavParams<'_>) {
    p.extend_from_slice(&[0u8; 2]);
    push_i32(p, 42); // Sys[29] = 42s
    p.extend_from_slice(&[0u8; 8 + 4 + 8]);
    for _ in 0..9 {
        push_i32(p, -1);
    }
    p.extend_from_slice(&[0u8; 18 + 2 + 2 + 6 + 2 + 2]);
    push_i32(p, 16); // Sys[8]
    for _ in 0..8 {
        push_i32(p, 0);
    }
    p.push(0);
    push_i16(p, 0);
    push_i32(p, 16);
    push_i32(p, 5);
    for _ in 0..4 {
        push_i16(p, 0);
    }
    push_i32(p, 100);
    push_i32(p, 0);
    push_i32(p, 1);
    p.push(1);
    p.extend_from_slice(&[0u8; 8]);
    push_i32(p, 1); // Sys[73]
    p.extend_from_slice(&[0u8; 9]); // sver >= 100
    push_i32(p, 0);
    push_i32(p, 0);
    p.extend_from_slice(&[0u8; 12 + 8 + 24]);
    push_i16(p, 2); // 102 Sys[37]
    push_raw_u16(p, b"");
    push_raw_u16(p, b"");
    push_i32(p, 0); // 104 Sys[28]
    push_i32(p, 100);
    push_i32(p, 100);
    push_i32(p, 100);
    push_raw_u16(p, params.bgm_raw);
    push_i32(p, params.bgm_vol);
    push_i32(p, params.bgm_pitch);
    push_i32(p, params.bgm_loop_ms);
    push_raw_u16(p, b"");
    push_i32(p, 0);
    push_i32(p, -858_993_460);
    push_i32(p, -858_993_460);
    push_raw_u16(p, b"");
    push_raw_u16(p, b"");
    p.push(1); // Sys[74]
    p.push(0); // 110
    for _ in 0..3 {
        push_raw_u16(p, b"");
    }
    for _ in 0..5 {
        push_i32(p, 0);
    }
}

fn build_sver128_payload(params: &RichSavParams<'_>) -> Vec<u8> {
    let mut p = Vec::new();
    p.push(SAV_MARKER);
    push_raw_u16(&mut p, params.title_raw);
    push_u16(&mut p, 128);

    // Sec 2: Map (sver = 128 => 3 layers, 15 autotiles)
    push_i32(&mut p, params.map_id);
    push_i32(&mut p, params.cam[0]);
    push_i32(&mut p, params.cam[1]);
    push_i32(&mut p, params.mw);
    push_i32(&mut p, params.mh);
    if let Some(tiles) = params.tiles {
        for &t in tiles {
            push_i32(&mut p, t);
        }
    } else {
        push_i32(&mut p, -1);
    }
    push_raw_u32(&mut p, params.base_tile_raw);
    for _ in 0..15 {
        push_raw_u32(&mut p, b"");
    }
    push_i32(&mut p, 0);
    if let Some(ref ev0) = params.event0 {
        push_i32(&mut p, 1);
        push_sver128_chara(&mut p, ev0);
    } else {
        push_i32(&mut p, 0);
    }
    for val in [
        160,
        160,
        120,
        120,
        params.zoom_pct,
        params.zoom_pct,
        0,
        0,
        160,
        120,
        params.zoom_pct,
    ] {
        push_i32(&mut p, val);
    }
    push_i32(&mut p, 0);

    push_sver128_sec3(&mut p, params);

    // Sec 4: Vars
    push_i32(&mut p, 777);
    push_i32(&mut p, 0);
    push_i32(&mut p, 1);
    push_i32(&mut p, 30);
    for i in 0..30 {
        push_i32(&mut p, if i == 27 { params.v27 } else { 0 });
    }
    push_i32(&mut p, 1);
    push_raw_u32(&mut p, params.s0_raw);
    push_i32(&mut p, 0);
    push_i32(&mut p, 0);

    // Sec 5: Hero
    push_sver128_chara(&mut p, &params.hero);
    if let Some(ref fol) = params.follower0 {
        push_i32(&mut p, 1);
        push_sver128_chara(&mut p, fol);
    } else {
        push_i32(&mut p, 0);
    }
    p.push(1);
    p.push(1);
    push_i32(&mut p, params.trail.len() as i32);
    for &dir in params.trail {
        push_i32(&mut p, dir);
    }

    // Sec 6: Pictures (sver = 128)
    let mut pic_specs: Vec<(i32, u8, &[u8], [i32; 2])> = Vec::new();
    if let Some(img) = params.img_pic_raw {
        pic_specs.push((0, 0, img, [12, 24]));
    }
    if let Some(txt) = params.text_pic_raw {
        pic_specs.push((1, 1, txt, [40, 50]));
    }
    push_i16(&mut p, pic_specs.len() as i16);
    for (pid, ptype, content, pos) in pic_specs {
        push_i32(&mut p, pid);
        p.push(0);
        p.push(0);
        push_u16(&mut p, 0);
        p.push(ptype);
        p.push(0);
        push_raw_u16(&mut p, content);
        push_i32(&mut p, pos[0]);
        push_i32(&mut p, pos[1]);
        for v in [1, 1, 1, 255] {
            push_i32(&mut p, v);
        }
        for v in [0, -1, 1, 100, 100] {
            push_i32(&mut p, v);
        }
        push_i32(&mut p, 0);
        p.extend_from_slice(&[0u8; 6 * 4]);
        push_i32(&mut p, 0x0064_6464);
        p.extend_from_slice(&[0u8; 17 * 4]);
        p.push(0);
        p.extend_from_slice(&[0u8; 2 + 4 * 4 + 4 * 4]);
        p.extend_from_slice(&[0u8; 4 * 4]);
        p.extend_from_slice(&[0u8; 5 * 4]);
        p.extend_from_slice(&[0u8; 12 * 4]);
        p.extend_from_slice(&[0u8; 3 * 4]);
    }

    // Sec 7: CDB
    p.push(CDB_MARKER);
    push_i32(&mut p, 1);
    p.extend_from_slice(&CDB_TYPE_SEPARATOR);
    push_u32(&mut p, 120_000);
    push_u32(&mut p, 2);
    push_u32(&mut p, 1000);
    push_u32(&mut p, 2000);
    push_u32(&mut p, 1);
    push_i32(&mut p, 888);
    push_raw_u32(&mut p, params.cdb_str_raw);

    // Sec 8: Trail + EOF
    p.push(0);
    p.push(SAV_MARKER);
    p
}

fn build_test_game_dat(title_gbk: &[u8]) -> Vec<u8> {
    let mut cfg = vec![0u8; 42];
    cfg[1] = 4; // 4 dirs
    cfg[8] = 1; // full-tile step
    cfg[15] = 32; // tile_px
    let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00];
    push_bytes_u32(&mut out, &cfg);
    push_u32(&mut out, 8);
    let mut title = title_gbk.to_vec();
    title.push(0);
    push_bytes_u32(&mut out, &title);
    push_cstr_u32(&mut out, "0000-0000");
    push_bytes_u32(&mut out, b"KEY");
    for _ in 0..4 {
        push_cstr_u32(&mut out, "");
    }
    push_cstr_u32(&mut out, "CharaChip/hero.png");
    let size_pos = out.len();
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let mut words = vec![0i16; 24];
    words[16] = 320;
    words[17] = 240;
    words[18] = 220;
    push_u32(&mut out, words.len() as u32);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let declared = (out.len() - 1) as u32;
    out[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    out
}

fn build_test_sys_db() -> Vec<u8> {
    let mut db = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
    ];
    push_u32(&mut db, 8);
    // Type 0: Map list (2 maps: Map000.mps, Map001.mps)
    db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut db, 0);
    push_u32(&mut db, 1);
    push_u32(&mut db, 2000);
    push_u32(&mut db, 2);
    push_cstr_u32(&mut db, "MapData/Map000.mps");
    push_cstr_u32(&mut db, "MapData/Map001.mps");
    // Types 1..=6 empty
    for _ in 1..=6 {
        db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut db, 0);
        push_u32(&mut db, 1);
        push_u32(&mut db, 1000);
        push_u32(&mut db, 0);
    }
    // Type 7: Start position (map 0, tile (1, 1))
    db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut db, 0);
    push_u32(&mut db, 3);
    push_u32(&mut db, 1000);
    push_u32(&mut db, 1001);
    push_u32(&mut db, 1002);
    push_u32(&mut db, 1);
    push_i32(&mut db, 0);
    push_i32(&mut db, 1);
    push_i32(&mut db, 1);
    db.push(0xC3);
    db
}

fn build_test_tilesets() -> Vec<u8> {
    let mut ts = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
    ];
    push_u32(&mut ts, 1);
    push_cstr_u32(&mut ts, "Default");
    push_cstr_u32(&mut ts, "MapChip/base.png");
    for _ in 1..32 {
        push_cstr_u32(&mut ts, "");
    }
    ts.push(0xFF);
    push_u32(&mut ts, 32);
    ts.extend(std::iter::repeat_n(0u8, 32));
    ts.push(0xFF);
    push_u32(&mut ts, 32);
    for _ in 0..32 {
        push_i32(&mut ts, 0);
    }
    ts.push(0xD3);
    ts
}

fn build_test_mps(w: u32, h: u32, fill_tile: i32, with_event0: bool) -> Vec<u8> {
    let mut m = vec![
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, b'W', b'O', b'L', b'F', b'M',
        0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x65,
    ];
    push_cstr_u32(&mut m, "");
    push_u32(&mut m, 0); // tileset 0
    push_u32(&mut m, w);
    push_u32(&mut m, h);
    push_u32(&mut m, u32::from(with_event0));
    for _ in 0..(3 * w * h) {
        push_i32(&mut m, fill_tile);
    }
    if with_event0 {
        m.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]); // event marker + 0x3039
        push_u32(&mut m, 0); // event id 0
        push_cstr_u32(&mut m, "NPC0");
        push_u32(&mut m, 2); // x tile
        push_u32(&mut m, 2); // y tile
        push_u32(&mut m, 1); // 1 page
        push_u32(&mut m, 0); // shadow
        m.push(0x79); // page marker
        push_i32(&mut m, -1); // tile_id
        push_cstr_u32(&mut m, ""); // charachip
        m.extend_from_slice(&[2, 1, 255, 0]); // dir, frame, opacity, blend
        m.extend_from_slice(&[0u8; 37]); // conditions_raw
        m.extend_from_slice(&[3, 3, 3, 0]); // movement (anim_speed, move_speed, freq, type)
        m.extend_from_slice(&[0, 0]); // flags, route_flags
        push_u32(&mut m, 0); // 0 route cmds
        push_u32(&mut m, 0); // 0 commands
        push_u32(&mut m, 0); // features_count = 0
        m.push(0x7A); // PAGE_END_MARKER
        m.push(0x70); // EVENT_END_MARKER
    }
    m.push(0x66); // map end
    m
}

pub(super) fn setup_two_map_engine(assets: &mut TestAssets) -> (WolfEngine, InMemorySaveStore) {
    // GBK bytes for "魔界国弗雷尔哈迪斯" so project auto-detects GBK!
    let gbk_title = b"\xc4\xa7\xbd\xe7\xb9\xfa\xb8\xa5\xc0\xd7\xb6\xfb\xb9\xfe\xb5\xcf\xcb\xb9";
    assets.insert_file("BasicData/Game.dat", build_test_game_dat(gbk_title));
    assets.insert_file("BasicData/SysDatabase.dat", build_test_sys_db());
    assets.insert_file("BasicData/TileSetData.dat", build_test_tilesets());
    assets.insert_file("MapData/Map000.mps", build_test_mps(10, 8, 1, false));
    assets.insert_file("MapData/Map001.mps", build_test_mps(12, 10, 2, true));
    assets.insert_image("MapChip/base.png", [256, 256]);
    assets.insert_image("MapChip/m_mura.png", [256, 256]);
    assets.insert_image("CharaChip/hero.png", [96, 128]);
    assets.insert_image("CharaChip/クルルス.png", [96, 128]);
    assets.insert_image("Picture/ベースウィンドウ.png", [320, 240]);
    assets.insert_image("Picture/中文菜单.png", [160, 120]);
    assets.insert_file("BGM/明るい9248ms.ogg", vec![0; 16]);

    let mut saves = InMemorySaveStore::new();
    let engine = WolfEngine::boot(assets, &mut saves, EngineConfig::default()).unwrap();
    (engine, saves)
}

#[test]
fn native_sav_header_preserves_origin_sav_title_and_hero_tile_not_camera() {
    let gbk_title = b"\xc4\xa7\xbd\xe7\xb9\xfa\xb8\xa5\xc0\xd7\xb6\xfb\xb9\xfe\xb5\xcf\xcb\xb9";
    let payload = build_sver128_payload(&RichSavParams {
        title_raw: gbk_title,
        map_id: 11,
        cam: [160, 240], // camera offset MUST NOT leak into player_tile
        mw: 10,
        mh: 10,
        tiles: None,
        base_tile_raw: b"MapChip/m_mura.png",
        event0: None,
        zoom_pct: 100,
        bgm_raw: b"",
        bgm_vol: 100,
        bgm_pitch: 100,
        bgm_loop_ms: 0,
        v27: 55,
        s0_raw: b"",
        hero: CharaSpec {
            id: -2,
            half_pos: [34, 25], // full tile = [17, 12]
            dir: 6,
            frame: 1,
            opacity: 255,
            graphic: b"",
        },
        follower0: None,
        trail: &[],
        img_pic_raw: None,
        text_pic_raw: None,
        cdb_str_raw: b"",
    });
    let raw = encrypt_mode00(&payload, false);

    let mut store = InMemorySaveStore::new();
    store.write_slot(1, &raw).unwrap();

    // Must NOT spoof expected_identity into game_identity; must decode GBK title and Sec5 hero tile.
    let hdr = inspect_slot_header_with_encoding(
        &store,
        &SaveSlotRef::Numbered(1),
        "SomeExpectedWolfWebGame",
        TextEncoding::Gbk,
    )
    .unwrap()
    .expect("native sav header");
    assert_eq!(hdr.origin, SaveOrigin::NativeSav);
    assert_eq!(hdr.game_identity, "");
    assert_eq!(hdr.sav_title.as_deref(), Some("魔界国弗雷尔哈迪斯"));
    assert_eq!(hdr.map_id, 11);
    assert_eq!(hdr.player_tile, [17, 12]);
    assert!(!hdr.variable_patch_only);

    // Mapless native sav (`map_id == -1`, e.g. System.sav) reports `variable_patch_only: true`.
    let sys_payload = build_sver128_payload(&RichSavParams {
        title_raw: b"SystemOnly",
        map_id: -1,
        cam: [0, 0],
        mw: 10,
        mh: 10,
        tiles: None,
        base_tile_raw: b"",
        event0: None,
        zoom_pct: 100,
        bgm_raw: b"",
        bgm_vol: 0,
        bgm_pitch: 100,
        bgm_loop_ms: 0,
        v27: 1,
        s0_raw: b"",
        hero: CharaSpec {
            id: -2,
            half_pos: [0, 0],
            dir: 2,
            frame: 1,
            opacity: 255,
            graphic: b"",
        },
        follower0: None,
        trail: &[],
        img_pic_raw: None,
        text_pic_raw: None,
        cdb_str_raw: b"",
    });
    let sys_raw = encrypt_mode00(&sys_payload, false);
    store.write_named("Save/System.sav", &sys_raw).unwrap();
    let sys_hdr = inspect_slot_header(
        &store,
        &SaveSlotRef::Named("Save/System.sav".into()),
        "AnyGame",
    )
    .unwrap()
    .expect("system sav header");
    assert_eq!(sys_hdr.origin, SaveOrigin::NativeSav);
    assert!(sys_hdr.variable_patch_only);
    assert_eq!(sys_hdr.sav_title.as_deref(), Some("SystemOnly"));
}

#[test]
fn native_sav_mixed_gbk_narrative_and_cp932_asset_paths_resolve_losslessly() {
    let mut assets = TestAssets::new();
    assets.insert_image("CharaChip/クルルス.png", [96, 128]);
    assets.insert_image("Picture/ベースウィンドウ.png", [320, 240]);
    assets.insert_image("Picture/中文菜单.png", [160, 120]);
    assets.insert_file("BGM/明るい9248ms.ogg", vec![0; 16]);

    // GBK narrative + CP932 asset paths + WOLF 2.x `\x01<len>` binary rich-text control tags!
    let gbk_title = b"\xc4\xa7\xbd\xe7\xb9\xfa\xb8\xa5\xc0\xd7\xb6\xfb\xb9\xfe\xb5\xcf\xcb\xb9";
    let gbk_place = b"\xbf\xa8\xc2\xb6\xd1\xc7\xc9\xbd\xd4\xf4\xcd\xc5\xbb\xf9\xb5\xd8"; // 卡露亚山贼团基地
    let mut rich_pic =
        b"\x01\x03\x07{\x01\x02\x05\x01\x06\x02\x0e\x0e\x12\x01\x01\x05\x03\x0e'\x01".to_vec();
    rich_pic.extend_from_slice(gbk_place);
    let sjis_hero = b"CharaChip/\x83N\x83\x8b\x83\x8b\x83X.png";
    let sjis_bgm = b"BGM/\x96\xbe\x82\xe9\x82\xa29248ms.ogg";
    let sjis_pic = b"Picture/\x83x\x81[\x83X\x83E\x83B\x83\x93\x83h\x83E.png";

    let payload = build_sver128_payload(&RichSavParams {
        title_raw: gbk_title,
        map_id: 1,
        cam: [0, 0],
        mw: 10,
        mh: 10,
        tiles: None,
        base_tile_raw: b"MapChip/m_mura.png",
        event0: None,
        zoom_pct: 100,
        bgm_raw: sjis_bgm,
        bgm_vol: 80,
        bgm_pitch: 100,
        bgm_loop_ms: 9248,
        v27: 123,
        s0_raw: gbk_place,
        hero: CharaSpec {
            id: -2,
            half_pos: [14, 14],
            dir: 4,
            frame: 1,
            opacity: 255,
            graphic: sjis_hero,
        },
        follower0: None,
        trail: &[4, 4],
        img_pic_raw: Some(sjis_pic),
        text_pic_raw: Some(&rich_pic),
        cdb_str_raw: gbk_place,
    });
    let raw = encrypt_mode00(&payload, false);

    let decoded =
        decode_native_sav_with_encoding(&raw, &DatabaseBank::default(), TextEncoding::Gbk)
            .expect("mixed-encoding decode");
    assert_eq!(decoded.title, "魔界国弗雷尔哈迪斯");
    assert_eq!(decoded.world.globals.string(0), "卡露亚山贼团基地");
    assert_eq!(
        decoded
            .hero
            .hero
            .graphic
            .resolve_asset(TextEncoding::Gbk, Some(&assets)),
        "CharaChip/クルルス.png"
    );
    assert_eq!(
        decoded
            .media
            .bgm
            .as_ref()
            .unwrap()
            .path
            .resolve_asset(TextEncoding::Gbk, Some(&assets)),
        "BGM/明るい9248ms.ogg"
    );
    assert_eq!(
        decoded.pictures[0]
            .content
            .resolve_asset(TextEncoding::Gbk, Some(&assets)),
        "Picture/ベースウィンドウ.png"
    );
    let decoded_rich_pic = decoded.pictures[1]
        .content
        .decode_picture_text(TextEncoding::Gbk);
    assert_eq!(decoded_rich_pic, "\\-[3]\\E\\c[4]\\f[25]卡露亚山贼团基地");
    assert_eq!(
        crate::rich_text::extract_visible_text(&decoded_rich_pic, None, 16),
        ("卡露亚山贼团基地".to_owned(), 25)
    );

    // A GBK-encoded asset filename also resolves cleanly against VFS when CP932 misses!
    let gbk_pic = NativeSavPath {
        raw: b"Picture/\xd6\xd0\xce\xc4\xb2\xcb\xb5\xa5.png".to_vec(),
        is_utf8: false,
    };
    assert_eq!(
        gbk_pic.resolve_asset(TextEncoding::Gbk, Some(&assets)),
        "Picture/中文菜单.png"
    );
}

#[test]
fn op222_cow_patches_native_sav_already_in_save_store_and_rejects_foreign_or_corrupt() {
    let payload = tests::build_synthetic_sver146_payload(20, "元の値", 4242);
    let native_raw = tests::encrypt_mode_01_or_03(&payload, 0x02, 76);

    let mut store = InMemorySaveStore::new();
    let target = SaveSlotRef::Numbered(3);
    store.write_slot(3, &native_raw).unwrap();

    let mut world = WorldState::new();
    world.globals.set_number(10, 999);
    let cmd = make_raw_cmd(222, vec![2_000_010, 3, 2_000_001, 0]);
    execute_write_save_var_222_with_assets(
        &cmd,
        &world,
        VarContext::default(),
        Some(&mut store),
        None,
        "MyGame",
        None,
    )
    .expect("op=222 must COW-patch native .sav already stored in SaveStore");

    let upgraded = load_snapshot(&store, &target, "MyGame")
        .unwrap()
        .expect("upgraded snapshot");
    assert_eq!(upgraded.header.origin, SaveOrigin::NativeSav);
    assert_eq!(upgraded.header.sav_title.as_deref(), Some("UnitTestGame"));
    assert!(upgraded.header.variable_patch_only);
    // Both pre-existing native variables AND newly patched variable must be present!
    assert_eq!(upgraded.world.globals.number(27), 20);
    assert_eq!(upgraded.world.globals.string(0), "元の値");
    assert_eq!(upgraded.world.globals.number(1), 999);

    // Corrupt non-native blob in slot 4 must still be rejected non-destructively!
    store.write_slot(4, b"NOT_A_VALID_SAVE_BLOB").unwrap();
    let corrupt_cmd = make_raw_cmd(222, vec![2_000_010, 4, 2_000_001, 0]);
    let err = execute_write_save_var_222_with_assets(
        &corrupt_cmd,
        &world,
        VarContext::default(),
        Some(&mut store),
        None,
        "MyGame",
        None,
    )
    .unwrap_err();
    assert!(matches!(err, SaveError::MissingOrForeignSlot(_)));
    assert_eq!(
        store.read_slot(4).unwrap().as_deref(),
        Some(b"NOT_A_VALID_SAVE_BLOB".as_slice())
    );
}

#[test]
fn op220_rejects_variable_patch_only_shell_and_mapless_native_sav_without_wiping_scene() {
    let mut assets = TestAssets::new();
    let (mut engine, mut saves) = setup_two_map_engine(&mut assets);
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);

    // 1. Create a `variable_patch_only: true` shell in slot 5 via op=222
    let patch_cmd = RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode: 222,
        indent: 0,
        args: vec![77, 5, 2_000_001, 0],
        strings: Vec::new(),
        extension: None,
        movement: None,
        terminator: 0,
    };
    execute_write_save_var_222_with_assets(
        &patch_cmd,
        &engine.world,
        VarContext::default(),
        Some(&mut saves),
        Some(&mut assets),
        &engine.game_identity,
        None,
    )
    .unwrap();

    // Queue `op=220 Load slot 5` via a one-shot program
    let load_prog = ProgramId::Named("load_patch_shell".into());
    engine.library.register_program(
        load_prog.clone(),
        "load_patch_shell",
        vec![RawCommand {
            span: wolf_data::Span::new(0, 0),
            opcode: 220,
            indent: 0,
            args: vec![1, 5],
            strings: Vec::new(),
            extension: None,
            movement: None,
            terminator: 0,
        }],
    );
    engine
        .vm
        .spawn(
            FiberKind::Main,
            load_prog,
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    let out = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        engine.scene.is_some(),
        "loading a variable_patch_only shell MUST NOT wipe self.scene!"
    );
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "SAVE_SLOT_PATCH_ONLY"),
        "expected SAVE_SLOT_PATCH_ONLY diagnostic, got {:?}",
        out.diagnostics
    );

    // 2. Mapless native sav (`map_id == -1`) in slot 6 is also rejected cleanly!
    let sys_payload = build_sver128_payload(&RichSavParams {
        title_raw: b"SysOnly",
        map_id: -1,
        cam: [0, 0],
        mw: 10,
        mh: 10,
        tiles: None,
        base_tile_raw: b"",
        event0: None,
        zoom_pct: 100,
        bgm_raw: b"",
        bgm_vol: 0,
        bgm_pitch: 100,
        bgm_loop_ms: 0,
        v27: 1,
        s0_raw: b"",
        hero: CharaSpec {
            id: -2,
            half_pos: [0, 0],
            dir: 2,
            frame: 1,
            opacity: 255,
            graphic: b"",
        },
        follower0: None,
        trail: &[],
        img_pic_raw: None,
        text_pic_raw: None,
        cdb_str_raw: b"",
    });
    saves
        .write_slot(6, &encrypt_mode00(&sys_payload, false))
        .unwrap();
    let load_sys = ProgramId::Named("load_sys_native".into());
    engine.library.register_program(
        load_sys.clone(),
        "load_sys_native",
        vec![RawCommand {
            span: wolf_data::Span::new(0, 0),
            opcode: 220,
            indent: 0,
            args: vec![1, 6],
            strings: Vec::new(),
            extension: None,
            movement: None,
            terminator: 0,
        }],
    );
    engine
        .vm
        .spawn(
            FiberKind::Main,
            load_sys,
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    let out2 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(engine.scene.is_some());
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);
    assert!(
        out2.diagnostics
            .iter()
            .any(|d| d.code == "SAVE_SLOT_PATCH_ONLY")
    );
}

fn run_one_shot_cmd(
    engine: &mut WolfEngine,
    assets: &mut TestAssets,
    saves: &mut InMemorySaveStore,
    name: &str,
    cmd: RawCommand,
) -> crate::engine::TickOutput {
    let prog = ProgramId::Named(name.to_owned());
    engine
        .library
        .register_program(prog.clone(), name, vec![cmd]);
    engine
        .vm
        .spawn(
            FiberKind::Main,
            prog,
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap()
}

#[test]
fn op220_full_one_way_import_of_native_sav_restores_map_hero_events_pictures_audio_and_vars() {
    let mut assets = TestAssets::new();
    let (mut engine, mut saves) = setup_two_map_engine(&mut assets);
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);

    let mut override_tiles = vec![2i32; 3 * 12 * 10];
    override_tiles[0] = 9;
    let gbk_title = b"\xc4\xa7\xbd\xe7\xb9\xfa\xb8\xa5\xc0\xd7\xb6\xfb\xb9\xfe\xb5\xcf\xcb\xb9";
    let gbk_place = b"\xbf\xa8\xc2\xb6\xd1\xc7\xc9\xbd\xd4\xf4\xcd\xc5\xbb\xf9\xb5\xd8";
    let mut rich_pic = b"\x01\x05\x03\x0e'\x01".to_vec();
    rich_pic.extend_from_slice(gbk_place);

    let payload = build_sver128_payload(&RichSavParams {
        title_raw: gbk_title,
        map_id: 1,
        cam: [32, 16],
        mw: 12,
        mh: 10,
        tiles: Some(&override_tiles),
        base_tile_raw: b"MapChip/m_mura.png",
        event0: Some(CharaSpec {
            id: 0,
            half_pos: [6, 4],
            dir: 8,
            frame: 2,
            opacity: 200,
            graphic: b"CharaChip/\x83N\x83\x8b\x83\x8b\x83X.png",
        }),
        zoom_pct: 130,
        bgm_raw: b"BGM/\x96\xbe\x82\xe9\x82\xa29248ms.ogg",
        bgm_vol: 80,
        bgm_pitch: 110,
        bgm_loop_ms: 9248,
        v27: 999,
        s0_raw: gbk_place,
        hero: CharaSpec {
            id: -2,
            half_pos: [10, 8],
            dir: 6,
            frame: 1,
            opacity: 255,
            graphic: b"CharaChip/\x83N\x83\x8b\x83\x8b\x83X.png",
        },
        follower0: Some(CharaSpec {
            id: -3,
            half_pos: [8, 8],
            dir: 6,
            frame: 1,
            opacity: 255,
            graphic: b"CharaChip/hero.png",
        }),
        trail: &[6, 6],
        img_pic_raw: Some(b"Picture/\x83x\x81[\x83X\x83E\x83B\x83\x93\x83h\x83E.png"),
        text_pic_raw: Some(&rich_pic),
        cdb_str_raw: gbk_place,
    });
    assets.insert_file("Save/SaveData01.sav", encrypt_mode00(&payload, false));

    // 1. op=221 reads S[0] == "卡露亚山贼团基地"
    let read_s0 = make_raw_cmd(221, vec![3_000_000, 1, 3_000_000, 0]);
    execute_read_save_var_221_with_assets(
        &read_s0,
        &mut engine.world,
        VarContext::default(),
        Some(&saves),
        Some(&mut assets),
        &engine.game_identity,
        None,
    )
    .unwrap();
    assert_eq!(engine.world.globals.string(0), "卡露亚山贼团基地");

    // 2. op=220 Load slot 1 -> full one-way import into live Map 1 gameplay state!
    let out = run_one_shot_cmd(
        &mut engine,
        &mut assets,
        &mut saves,
        "load_native_slot1",
        make_raw_cmd(220, vec![1, 1]),
    );
    let sc = engine
        .scene
        .as_ref()
        .expect("scene restored from native sav");
    assert_eq!(sc.map_id, 1);
    assert_eq!(sc.tiles.as_ref().unwrap()[0], 9);
    assert_eq!(
        sc.tileset.base_image().unwrap().as_str(),
        "MapChip/m_mura.png"
    );
    assert_eq!(sc.player.position, [10, 8]);
    assert_eq!(sc.player.direction, 6);
    assert_eq!(sc.player.graphic, "CharaChip/クルルス.png");
    assert_eq!(sc.party_followers[&-3].position, [8, 8]);
    assert_eq!(sc.party_followers[&-3].graphic, "CharaChip/hero.png");
    assert_eq!(sc.player_trail.len(), 2);
    assert_eq!(sc.events[&0].actor.position, [6, 4]);
    assert_eq!(sc.events[&0].actor.direction, 8);
    assert_eq!(sc.events[&0].actor.opacity, 200);
    assert_eq!(sc.events[&0].actor.graphic, "CharaChip/クルルス.png");
    assert_eq!(engine.world.globals.number(27), 999);
    assert_eq!(engine.world.globals.string(0), "卡露亚山贼团基地");
    assert_eq!(engine.pictures.picture_count(), 2);
    assert!(
        out.render_scene.quads.iter().any(|q| matches!(
            (&q.texture, q.geometry),
            (
                crate::render_scene::TextureRef::ImagePath(p),
                crate::render_scene::QuadGeometry::Rect { width, height, .. }
            ) if p == "Picture/ベースウィンドウ.png" && width > 0.0 && height > 0.0 && q.rgb_tint == [0, 0, 0]
        )),
        "restored native image picture must emit a positive-sized quad with neutral rgb_tint"
    );
    assert!(
        out.render_scene
            .text_overlays
            .iter()
            .any(|ov| ov.picture_id == 1 && ov.text.contains("卡露亚山贼团基地")),
        "restored native text picture must emit a visible DynamicTextOverlay with stripped GBK text"
    );
    assert_eq!(
        engine.pictures.current_scene_zoom().unwrap().scale_percent,
        130.0
    );
    assert!(out.audio_commands.iter().any(|cmd| matches!(
        cmd,
        AudioCommand::StartVoice {
            path,
            loop_start_ms: 9248,
            pitch: 110,
            ..
        } if path == "BGM/明るい9248ms.ogg"
    )));

    // 3. Subsequent `op=220` Save into slot 2 -> `WLFWEB01` snapshot round-trips cleanly!
    run_one_shot_cmd(
        &mut engine,
        &mut assets,
        &mut saves,
        "save_slot2",
        make_raw_cmd(220, vec![0, 2]),
    );
    let saved_hdr = inspect_slot_header(&saves, &SaveSlotRef::Numbered(2), &engine.game_identity)
        .unwrap()
        .expect("saved WLFWEB01 header");
    assert_eq!(saved_hdr.origin, SaveOrigin::WolfWeb);
    assert_eq!(saved_hdr.map_id, 1);
    assert_eq!(saved_hdr.player_tile, [5, 4]);
}

#[test]
fn op222_cow_on_playable_native_sav_preserves_full_snapshot_for_op220_load() {
    let mut assets = TestAssets::new();
    let (mut engine, mut saves) = setup_two_map_engine(&mut assets);
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);

    // Pre-bundle a playable PC native `.sav` (Map 1, hero at [5, 4], V[27] = 999) in SaveStore.
    let tiles = vec![7i32; 3 * 12 * 10];
    let payload = build_sver128_payload(&RichSavParams {
        title_raw: b"OriginTitle",
        map_id: 1,
        cam: [0, 0],
        mw: 12,
        mh: 10,
        tiles: Some(&tiles),
        base_tile_raw: b"MapChip/m_mura.png",
        event0: None,
        zoom_pct: 100,
        bgm_raw: b"BGM/theme.ogg",
        bgm_vol: 90,
        bgm_pitch: 100,
        bgm_loop_ms: 1000,
        v27: 999,
        s0_raw: b"OriginTitle",
        hero: CharaSpec {
            id: -2,
            half_pos: [10, 8],
            dir: 2,
            frame: 1,
            opacity: 255,
            graphic: b"CharaChip/hero.png",
        },
        follower0: None,
        trail: &[],
        img_pic_raw: Some(b"Picture/\x83x\x81[\x83X\x83E\x83B\x83\x93\x83h\x83E.png"),
        text_pic_raw: None,
        cdb_str_raw: b"cdb",
    });
    saves
        .write_slot(1, &encrypt_mode00(&payload, false))
        .unwrap();

    // 1. Live engine runs `op=222` to patch V[27] = 5555 on Slot 1 (which holds the PC native `.sav`).
    engine.world.globals.set_number(28, 5555);
    run_one_shot_cmd(
        &mut engine,
        &mut assets,
        &mut saves,
        "patch_native_slot1",
        make_raw_cmd(222, vec![2_000_028, 1, 2_000_027, 0]),
    );

    let patched_hdr = inspect_slot_header(&saves, &SaveSlotRef::Numbered(1), &engine.game_identity)
        .unwrap()
        .expect("COW-upgraded header");
    assert!(
        !patched_hdr.variable_patch_only,
        "op=222 COW on a playable PC native .sav must produce a full loadable snapshot"
    );
    assert_eq!(patched_hdr.map_id, 1);

    // 2. Now `op=220 Load 1` must SUCCEED with Map 1, hero, picture, BGM, AND patched V[27] = 5555!
    let out = run_one_shot_cmd(
        &mut engine,
        &mut assets,
        &mut saves,
        "load_patched_slot1",
        make_raw_cmd(220, vec![1, 1]),
    );
    assert!(
        !out.diagnostics
            .iter()
            .any(|d| d.code == "SAVE_SLOT_PATCH_ONLY"),
        "playable COW-upgraded native .sav must not be rejected as patch-only"
    );
    let sc = engine.scene.as_ref().expect("Map 1 loaded");
    assert_eq!(sc.map_id, 1);
    assert_eq!(sc.player.position, [10, 8]);
    assert_eq!(engine.world.globals.number(27), 5555);
    assert_eq!(engine.world.globals.string(0), "OriginTitle");
    assert_eq!(engine.pictures.picture_count(), 1);
}

#[test]
fn native_sav_picture_restore_handles_nine_slice_procedural_shape_cut_hidden_pat0_and_neg_scale() {
    use crate::picture::{
        NativeGeneratedPicRestore, NativeImagePicRestore, NativePicCommon, PictureManager,
        PictureSource, clamp_cut_rect, parse_cut_prefix, parse_generated_window_spec,
    };
    use crate::render_scene::{BlendMode, NineSliceSpec, QuadGeometry, TextureRef};

    let mut pics = PictureManager::new(800, 600).unwrap();
    let base_common = |pos: [i32; 2], scale: [i32; 2]| NativePicCommon {
        anchor: 0,
        blend: BlendMode::Normal,
        pos,
        opacity: 255,
        scale,
        rotation: 0,
        color: [100, 100, 100],
        map_relative: false,
        masked: false,
    };

    // 1. Nine-Slice window (`special_flag == 1`, `div = (700, 500)` like real `sver=158` save).
    let nine_slice = NineSliceSpec::new("SystemGraphic/sysWin_01.png", [48, 48], 700, 500).unwrap();
    pics.restore_native_generated_picture(NativeGeneratedPicRestore {
        id: 10,
        path: "SystemGraphic/sysWin_01.png".into(),
        source: PictureSource::NineSlice(nine_slice),
        common: base_common([50, 50], [100, 100]),
    });

    // 2. Procedural `<SQUARE>` window (`special_flag == 1`, `div = (120, 40)`).
    let shape_src = parse_generated_window_spec("<SQUARE>", 120, 40).unwrap();
    pics.restore_native_generated_picture(NativeGeneratedPicRestore {
        id: 11,
        path: "<SQUARE>".into(),
        source: shape_src,
        common: base_common([10, 10], [100, 100]),
    });

    // 3. Divided sprite with `pattern == 0` must stay hidden (not clamped to frame 1).
    pics.restore_native_image_picture(NativeImagePicRestore {
        id: 12,
        path: "Picture/sonar.png".into(),
        sheet_size: [120, 40],
        crop: None,
        div: [6, 2],
        pattern: 0,
        common: base_common([20, 20], [100, 100]),
    });

    // 4. `<CUT/X10-42/Y5-25>` cropped image with horizontal mirror flip (`scale = [-100, 100]`).
    let (cut_rect, rest) = parse_cut_prefix("<CUT/X10-42/Y5-25>Picture/sheet.png");
    assert_eq!(rest, "Picture/sheet.png");
    let crop = cut_rect.map(|c| clamp_cut_rect(c, [100, 100]));
    pics.restore_native_image_picture(NativeImagePicRestore {
        id: 13,
        path: rest.into(),
        sheet_size: [100, 100],
        crop,
        div: [1, 1],
        pattern: 1,
        common: base_common([200, 100], [-100, 100]),
    });

    let scene = pics.emit_render_scene(Vec::new()).unwrap();
    let nine_slice_quads = scene
        .quads
        .iter()
        .filter(|q| {
            matches!(&q.texture, TextureRef::ImagePath(p) if p == "SystemGraphic/sysWin_01.png")
        })
        .count();
    assert_eq!(
        nine_slice_quads, 9,
        "NineSlice window must emit all 9 slices"
    );
    assert!(
        scene.quads.iter().any(|q| matches!(
            (&q.texture, q.geometry),
            (
                TextureRef::SolidWhite,
                QuadGeometry::Rect {
                    width,
                    height,
                    ..
                }
            ) if (width - 120.0).abs() < 0.01 && (height - 40.0).abs() < 0.01
        )),
        "procedural <SQUARE> must emit a 120x40 SolidWhite quad"
    );
    assert!(
        !scene
            .quads
            .iter()
            .any(|q| matches!(&q.texture, TextureRef::ImagePath(p) if p == "Picture/sonar.png")),
        "divided sprite with pattern=0 must remain hidden"
    );
    let flipped_quad = scene
        .quads
        .iter()
        .find(|q| matches!(&q.texture, TextureRef::ImagePath(p) if p == "Picture/sheet.png"))
        .expect("negatively scaled <CUT> picture must remain visible");
    assert!((flipped_quad.uv.u_min - 0.10).abs() < 1e-4);
    assert!((flipped_quad.uv.u_max - 0.42).abs() < 1e-4);
    assert!((flipped_quad.uv.v_min - 0.05).abs() < 1e-4);
    assert!((flipped_quad.uv.v_max - 0.25).abs() < 1e-4);
}
