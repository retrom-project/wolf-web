//! Clean-room PC native `.sav` (sver=128, WOLF 2.x mode `0x00` MSVC LCG encryption) builder.

use super::binary::{
    encode_gbk, push_i16, push_i32, push_raw_u16, push_raw_u32, push_u16, push_u32,
};

const SYNTH_SAV_S0_TEXT: &str = "混合编码S0验证";
const SYNTH_SAV_CDB_TEXT: &str = "原生CDB数据";
const SYNTH_SAVE01_TITLE: &str = "PC原生存档一号";
const SYNTH_SAVE01_PIC_TEXT: &str = "原生存档图片文字 (富文本已反编译) OK!";
const SYNTH_SYSTEM_SAV_TITLE: &str = "系统设置无地图";

#[cfg(test)]
pub(super) const SYNTH_NATIVE_SAV_STRINGS: [&str; 5] = [
    SYNTH_SAV_S0_TEXT,
    SYNTH_SAV_CDB_TEXT,
    SYNTH_SAVE01_TITLE,
    SYNTH_SAVE01_PIC_TEXT,
    SYNTH_SYSTEM_SAV_TITLE,
];

pub(super) struct NativeSavSpec<'a> {
    pub(super) title_raw: &'a [u8],
    pub(super) map_id: i32,
    pub(super) v27: i32,
    pub(super) hero_xy: [i32; 2],
    pub(super) img_pic: Option<&'a [u8]>,
    pub(super) text_pic: Option<&'a [u8]>,
    pub(super) bgm_raw: &'a [u8],
}

fn msvc_rng_encrypt_sav(payload: &[u8], is_utf8: bool) -> Vec<u8> {
    let mut raw = vec![0u8; 20 + payload.len()];
    raw[0] = 5;
    raw[2] = payload.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    raw[3] = 9;
    raw[6] = if is_utf8 { 0x55 } else { 0x00 };
    raw[8] = 0x00;
    raw[9] = 17;
    raw[20..].copy_from_slice(payload);

    for (seed, step) in [(raw[0], 1usize), (raw[3], 2), (raw[9], 5)] {
        let mut state = u32::from(seed);
        let mut j = 20usize;
        while j < raw.len() {
            state = state.wrapping_mul(214_013).wrapping_add(2_531_011);
            let u15 = (state >> 16) & 0x7FFF;
            raw[j] ^= ((u15 >> 12) & 0xFF) as u8;
            j += step;
        }
    }
    raw
}

fn push_sver128_chara(out: &mut Vec<u8>, cid: i32, half_x: i32, half_y: i32, graphic: &[u8]) {
    push_i32(out, cid);
    push_i32(out, half_x);
    push_i32(out, half_y);
    push_i32(out, 0);
    out.push(0);
    push_i32(out, -1);
    push_raw_u16(out, graphic);
    push_i16(out, 255);
    push_i16(out, 0);
    push_i16(out, 2);
    push_i16(out, 1);
    out.push(0);
    out.push(0);
    for _ in 0..2 {
        out.extend_from_slice(&[0u8; 6]);
        push_i32(out, 0);
    }
    for v in [0i16, 3, 6, 2, 0, 0] {
        push_i16(out, v);
    }
    out.extend_from_slice(&[0u8; 3]);
    push_i32(out, 0);
    push_i16(out, 1);
    out.extend_from_slice(&[0u8; 16]);
    push_i32(out, 2);
}

fn push_sec2_map(p: &mut Vec<u8>, map_id: i32) {
    push_i32(p, map_id);
    push_i32(p, 0);
    push_i32(p, 0);
    push_i32(p, 20);
    push_i32(p, 15);
    push_i32(p, -1); // load tiles from .mps
    push_raw_u32(p, b"MapChip/base.png");
    for _ in 0..15 {
        push_raw_u32(p, b"");
    }
    push_i32(p, 0);
    push_i32(p, 0); // 0 map event overrides
    for val in [320i32, 320, 240, 240, 100, 100, 0, 0, 320, 240, 100] {
        push_i32(p, val);
    }
    push_i32(p, 0);
}

fn push_sec3_system(p: &mut Vec<u8>, bgm_raw: &[u8]) {
    p.extend_from_slice(&[0u8; 2]);
    push_i32(p, 123); // Sys[29] playtime = 123s
    p.extend_from_slice(&[0u8; 20]);
    for _ in 0..9 {
        push_i32(p, -1);
    }
    p.extend_from_slice(&[0u8; 32]);
    push_i32(p, 24); // Sys[8] font size
    for _ in 0..8 {
        push_i32(p, 0);
    }
    p.push(0);
    push_i16(p, 0);
    push_i32(p, 24);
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
    p.extend_from_slice(&[0u8; 9]);
    push_i32(p, 0);
    push_i32(p, 0);
    p.extend_from_slice(&[0u8; 44]);
    push_i16(p, 2);
    push_raw_u16(p, b"");
    push_raw_u16(p, b"");
    push_i32(p, 0);
    push_i32(p, 100);
    push_i32(p, 100);
    push_i32(p, 100);
    push_raw_u16(p, bgm_raw);
    push_i32(p, 90);
    push_i32(p, 100);
    push_i32(p, 0);
    push_raw_u16(p, b"");
    push_i32(p, 0);
    push_i32(p, -858_993_460);
    push_i32(p, -858_993_460);
    push_raw_u16(p, b"");
    push_raw_u16(p, b"");
    p.push(1);
    p.push(0);
    for _ in 0..3 {
        push_raw_u16(p, b"");
    }
    for _ in 0..5 {
        push_i32(p, 0);
    }
}

fn push_sec6_pictures(p: &mut Vec<u8>, img_pic: Option<&[u8]>, text_pic: Option<&[u8]>) {
    let mut pics: Vec<(i32, u8, &[u8], [i32; 2])> = Vec::new();
    if let Some(img) = img_pic {
        pics.push((20, 0, img, [40, 260]));
    }
    if let Some(txt) = text_pic {
        pics.push((21, 1, txt, [40, 140]));
    }
    push_i16(p, pics.len() as i16);
    for (pid, ptype, content, pos) in pics {
        push_i32(p, pid);
        p.push(0);
        p.push(0);
        push_u16(p, 0);
        p.push(ptype);
        p.push(0);
        push_raw_u16(p, content);
        push_i32(p, pos[0]);
        push_i32(p, pos[1]);
        for v in [1i32, 1, 1, 255] {
            push_i32(p, v);
        }
        for v in [0i32, -1, 1, 100, 100] {
            push_i32(p, v);
        }
        push_i32(p, 0);
        p.extend_from_slice(&[0u8; 24]);
        push_i32(p, 0x0064_6464);
        p.extend_from_slice(&[0u8; 68]);
        p.push(0);
        p.extend_from_slice(&[0u8; 34]);
        p.extend_from_slice(&[0u8; 16]);
        p.extend_from_slice(&[0u8; 20]);
        p.extend_from_slice(&[0u8; 48]);
        p.extend_from_slice(&[0u8; 12]);
    }
}

pub(super) fn build_native_sav(spec: &NativeSavSpec<'_>) -> Vec<u8> {
    let mut p = Vec::with_capacity(1024);
    p.push(0x19); // SAV_MARKER
    push_raw_u16(&mut p, spec.title_raw);
    push_u16(&mut p, 128); // sver = 128

    push_sec2_map(&mut p, spec.map_id);
    push_sec3_system(&mut p, spec.bgm_raw);

    // Sec 4: Vars (mixed-encoding GBK S[0] + V[27])
    push_i32(&mut p, 777);
    push_i32(&mut p, 0);
    push_i32(&mut p, 1);
    push_i32(&mut p, 30);
    for i in 0..30 {
        push_i32(&mut p, if i == 27 { spec.v27 } else { 0 });
    }
    push_i32(&mut p, 1);
    let s0_gbk = encode_gbk(SYNTH_SAV_S0_TEXT);
    push_raw_u32(&mut p, &s0_gbk);
    push_i32(&mut p, 0);
    push_i32(&mut p, 0);

    // Sec 5: Hero
    push_sver128_chara(
        &mut p,
        -2,
        spec.hero_xy[0] * 2,
        spec.hero_xy[1] * 2,
        b"CharaChip/hero.png",
    );
    push_i32(&mut p, 0); // 0 followers
    p.push(1);
    p.push(1);
    push_i32(&mut p, 0); // 0 trail

    push_sec6_pictures(&mut p, spec.img_pic, spec.text_pic);

    // Sec 7: CDB (1 minimal type with GBK text)
    p.push(111); // CDB_MARKER
    push_i32(&mut p, 1);
    p.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut p, 120_000);
    push_u32(&mut p, 2);
    push_u32(&mut p, 1000);
    push_u32(&mut p, 2000);
    push_u32(&mut p, 1);
    push_i32(&mut p, 888);
    let cdb_gbk = encode_gbk(SYNTH_SAV_CDB_TEXT);
    push_raw_u32(&mut p, &cdb_gbk);

    // Sec 8: Trail + EOF
    p.push(0);
    p.push(0x19); // SAV_MARKER
    msvc_rng_encrypt_sav(&p, false)
}

/// Builds the pre-bundled PC native `Save/SaveData01.sav` (Map 1, GBK + real `GamePro.exe`
/// compiled `0x01` rich-text packets: `\c[3]`, `\f[18]`, `\E`, `\font[1]`).
pub(super) fn build_synth_save01() -> Vec<u8> {
    let title = encode_gbk(SYNTH_SAVE01_TITLE);
    // Genuine `GamePro.exe` (`0x95e050..0x95f480`) compiled binary rich-text packets:
    // - `01 06 02 0e 0e 11 01` -> `\c[3]`
    // - `01 05 03 0e 20 01`    -> `\f[18]`
    // - `01 02 05`             -> `\E`
    // - `01 04 11 0f 01`       -> `\font[1]`
    let mut tagged_text = vec![
        0x01u8, 0x06, 0x02, 0x0E, 0x0E, 0x11, 0x01, // \c[3]
        0x01, 0x05, 0x03, 0x0E, 0x20, 0x01, // \f[18]
        0x01, 0x02, 0x05, // \E
        0x01, 0x04, 0x11, 0x0F, 0x01, // \font[1]
    ];
    tagged_text.extend_from_slice(&encode_gbk(SYNTH_SAVE01_PIC_TEXT));
    build_native_sav(&NativeSavSpec {
        title_raw: &title,
        map_id: 1,
        v27: 4242,
        hero_xy: [4, 3],
        img_pic: Some(b"Picture/banner.png"),
        text_pic: Some(&tagged_text),
        bgm_raw: b"BGM/stream_theme.wav",
    })
}

/// Builds the pre-bundled mapless `Save/System.sav` (`map_id = -1`).
pub(super) fn build_synth_system_sav() -> Vec<u8> {
    let title = encode_gbk(SYNTH_SYSTEM_SAV_TITLE);
    build_native_sav(&NativeSavSpec {
        title_raw: &title,
        map_id: -1,
        v27: 0,
        hero_xy: [0, 0],
        img_pic: None,
        text_pic: None,
        bgm_raw: b"",
    })
}
