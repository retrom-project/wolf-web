//! Clean-room pure-Rust multi-face TrueType Collection (`.ttc`, `ttcf` v1.0) generator.
//!
//! Synthesizes 4 distinct SFNT faces sharing a single `.ttc` binary (zero third-party font bytes),
//! with balanced OpenType vertical metrics (`ascender=800`, `descender=-200`, `unitsPerEm=1000`)
//! that pass `wolf-cli`'s Rule 1 font metrics audit and rasterize visible glyphs for ASCII and CJK.

use std::collections::BTreeMap;

/// Faces bundled inside `Data/Font/SynthQuad.ttc`.
pub(super) const SYNTH_TTC_FAMILIES: [&str; 4] =
    ["SynthSans", "SynthCJK", "SynthSans Bold", "SynthMono"];

/// Extra BMP characters mapped in addition to printable ASCII (`0x20..=0x7E`): covers all
/// `wolf-cli` Rule 1 font audit probes and all CJK strings used in the synthetic acceptance game.
const EXTRA_MAPPED_CHARS: &str = "あア漢字開始永遊戲！\
综合验收测试读取原生存档进入保存到跨重载拒绝加载无地图已安全拦截完整恢复混合编码验证数据系统设置一号标签剥离图片文字触发故障卡死房间锁定富本反译";

/// Builds a deterministic 4-face OpenType Collection (`ttcf` v1.0).
pub(super) fn build_synth_multi_face_ttc() -> Vec<u8> {
    let face_tables: Vec<Vec<([u8; 4], Vec<u8>)>> = SYNTH_TTC_FAMILIES
        .iter()
        .enumerate()
        .map(|(idx, &family)| build_face_tables(family, idx as i16))
        .collect();

    let num_fonts = face_tables.len() as u32;
    let ttc_header_len = 12 + face_tables.len() * 4;

    let mut dir_offsets = Vec::with_capacity(face_tables.len());
    let mut cursor = ttc_header_len;
    for tables in &face_tables {
        dir_offsets.push(cursor as u32);
        cursor += 12 + tables.len() * 16;
    }

    let mut records_per_face = Vec::with_capacity(face_tables.len());
    let mut payloads = Vec::new();
    for tables in &face_tables {
        let mut records = Vec::with_capacity(tables.len());
        for (tag, data) in tables {
            while !cursor.is_multiple_of(4) {
                payloads.push(0);
                cursor += 1;
            }
            let offset = cursor as u32;
            let length = data.len() as u32;
            let checksum = sfnt_checksum(data);
            payloads.extend_from_slice(data);
            cursor += data.len();
            records.push((*tag, checksum, offset, length));
        }
        records_per_face.push(records);
    }

    let mut out = Vec::with_capacity(cursor);
    out.extend_from_slice(b"ttcf");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&num_fonts.to_be_bytes());
    for off in &dir_offsets {
        out.extend_from_slice(&off.to_be_bytes());
    }
    for records in &records_per_face {
        write_offset_table(&mut out, records);
    }
    out.extend_from_slice(&payloads);
    out
}

fn build_rect_glyph(x0: i16, y0: i16, x1: i16, y1: i16) -> Vec<u8> {
    let mut g = Vec::with_capacity(32);
    g.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours = 1
    g.extend_from_slice(&x0.to_be_bytes());
    g.extend_from_slice(&y0.to_be_bytes());
    g.extend_from_slice(&x1.to_be_bytes());
    g.extend_from_slice(&y1.to_be_bytes());
    g.extend_from_slice(&3u16.to_be_bytes()); // endPtsOfContours[0] = 3
    g.extend_from_slice(&0u16.to_be_bytes()); // instructionLength = 0
    g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]); // 4 on-curve 16-bit delta points
    let w = x1 - x0;
    let h = y1 - y0;
    for dx in [x0, 0, w, 0] {
        g.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [y0, h, 0, -h] {
        g.extend_from_slice(&dy.to_be_bytes());
    }
    while !g.len().is_multiple_of(4) {
        g.push(0);
    }
    g
}

fn build_face_tables(family: &str, style_shift: i16) -> Vec<([u8; 4], Vec<u8>)> {
    // 5 glyphs: 0=.notdef (empty), 1=space (empty), 2=Latin upper/digit, 3=Latin lower, 4=CJK.
    let g2 = build_rect_glyph(80 + style_shift * 10, 0, 520 - style_shift * 10, 680);
    let g3 = build_rect_glyph(70 + style_shift * 10, 0, 470 - style_shift * 10, 520);
    let g4 = build_rect_glyph(70 + style_shift * 10, -40, 830 - style_shift * 10, 700);

    let mut glyf = Vec::with_capacity(g2.len() + g3.len() + g4.len());
    let off2 = 0u32;
    glyf.extend_from_slice(&g2);
    let off3 = glyf.len() as u32;
    glyf.extend_from_slice(&g3);
    let off4 = glyf.len() as u32;
    glyf.extend_from_slice(&g4);
    let off_end = glyf.len() as u32;

    let mut loca = Vec::with_capacity(6 * 4);
    for off in [0u32, 0, off2, off3, off4, off_end] {
        loca.extend_from_slice(&off.to_be_bytes());
    }

    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
    head[36..38].copy_from_slice(&0i16.to_be_bytes()); // xMin
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes()); // yMin
    head[40..42].copy_from_slice(&900i16.to_be_bytes()); // xMax
    head[42..44].copy_from_slice(&800i16.to_be_bytes()); // yMax
    head[50..52].copy_from_slice(&1i16.to_be_bytes()); // indexToLocFormat = long

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascender
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descender
    hhea[8..10].copy_from_slice(&0i16.to_be_bytes()); // lineGap
    hhea[10..12].copy_from_slice(&900u16.to_be_bytes()); // advanceWidthMax
    hhea[34..36].copy_from_slice(&5u16.to_be_bytes()); // numberOfHMetrics = 5

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&5u16.to_be_bytes()); // numGlyphs
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes()); // maxPoints
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes()); // maxContours

    let mut hmtx = Vec::with_capacity(5 * 4);
    for &(adv, lsb) in &[
        (500u16, 0i16),
        (400u16, 0i16),
        (600u16, 80i16),
        (540u16, 70i16),
        (900u16, 70i16),
    ] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    let cmap = build_cmap_table();
    let name = build_name_table(family);

    let mut tables = vec![
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
    ];
    tables.sort_by_key(|(tag, _)| *tag);
    tables
}

fn build_cmap_table() -> Vec<u8> {
    let mut map: BTreeMap<u16, u16> = BTreeMap::new();
    map.insert(0x0020, 1); // space
    for cp in 0x0021u16..=0x007Eu16 {
        let gid = if (b'a' as u16..=b'z' as u16).contains(&cp) {
            3
        } else {
            2
        };
        map.insert(cp, gid);
    }
    for ch in EXTRA_MAPPED_CHARS.chars() {
        if let Ok(cp) = u16::try_from(ch as u32)
            && cp != 0xFFFF
        {
            map.entry(cp).or_insert(4);
        }
    }

    let entries: Vec<(u16, u16)> = map.into_iter().collect();
    let seg_count = (entries.len() + 1) as u16;
    let seg_count_x2 = seg_count * 2;
    let max_pow2 = 1u16 << (15 - seg_count.leading_zeros());
    let search_range = max_pow2 * 2;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let range_shift = seg_count_x2 - search_range;

    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes()); // format = 4
    let length_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes()); // length placeholder
    f4.extend_from_slice(&0u16.to_be_bytes()); // language
    f4.extend_from_slice(&seg_count_x2.to_be_bytes());
    f4.extend_from_slice(&search_range.to_be_bytes());
    f4.extend_from_slice(&entry_selector.to_be_bytes());
    f4.extend_from_slice(&range_shift.to_be_bytes());

    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad

    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());

    for &(cp, gid) in &entries {
        let delta = gid.wrapping_sub(cp) as i16;
        f4.extend_from_slice(&delta.to_be_bytes());
    }
    f4.extend_from_slice(&1i16.to_be_bytes());

    for _ in 0..seg_count {
        f4.extend_from_slice(&0u16.to_be_bytes());
    }

    let f4_len = f4.len() as u16;
    f4[length_pos..length_pos + 2].copy_from_slice(&f4_len.to_be_bytes());

    let mut cmap = Vec::with_capacity(12 + f4.len());
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
    cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
    cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
    cmap.extend_from_slice(&12u32.to_be_bytes()); // subtable offset
    cmap.extend_from_slice(&f4);
    cmap
}

fn build_name_table(family: &str) -> Vec<u8> {
    let utf16: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let len = utf16.len() as u16;
    let mut name = Vec::with_capacity(6 + 24 + utf16.len());
    name.extend_from_slice(&0u16.to_be_bytes()); // format = 0
    name.extend_from_slice(&2u16.to_be_bytes()); // count = 2 (FAMILY + FULL)
    name.extend_from_slice(&(6u16 + 24).to_be_bytes()); // stringOffset
    for name_id in [1u16, 4u16] {
        name.extend_from_slice(&3u16.to_be_bytes()); // Windows
        name.extend_from_slice(&1u16.to_be_bytes()); // Unicode BMP
        name.extend_from_slice(&0x0409u16.to_be_bytes()); // en-US
        name.extend_from_slice(&name_id.to_be_bytes());
        name.extend_from_slice(&len.to_be_bytes());
        name.extend_from_slice(&0u16.to_be_bytes()); // offset
    }
    name.extend_from_slice(&utf16);
    name
}

fn sfnt_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in data.chunks(4) {
        let mut buf = [0u8; 4];
        buf[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(buf));
    }
    sum
}

fn write_offset_table(out: &mut Vec<u8>, records: &[([u8; 4], u32, u32, u32)]) {
    let num_tables = records.len() as u16;
    let max_pow2 = 1u16 << (15 - num_tables.leading_zeros());
    let search_range = max_pow2 * 16;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let range_shift = num_tables * 16 - search_range;

    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());
    for &(tag, checksum, offset, length) in records {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&checksum.to_be_bytes());
        out.extend_from_slice(&offset.to_be_bytes());
        out.extend_from_slice(&length.to_be_bytes());
    }
}

#[cfg(test)]
pub(super) fn lookup_ttc_glyph_id(ttc: &[u8], face_idx: usize, ch: char) -> Option<u16> {
    let cp = u16::try_from(ch as u32).ok()?;
    if ttc.get(0..4) != Some(b"ttcf") {
        return None;
    }
    let num_fonts = u32::from_be_bytes(ttc.get(8..12)?.try_into().ok()?) as usize;
    if face_idx >= num_fonts {
        return None;
    }
    let dir_off_pos = 12 + face_idx * 4;
    let dir_off =
        u32::from_be_bytes(ttc.get(dir_off_pos..dir_off_pos + 4)?.try_into().ok()?) as usize;
    let num_tables =
        u16::from_be_bytes(ttc.get(dir_off + 4..dir_off + 6)?.try_into().ok()?) as usize;
    let mut cmap_off = None;
    for i in 0..num_tables {
        let rec = dir_off + 12 + i * 16;
        if ttc.get(rec..rec + 4) == Some(b"cmap") {
            cmap_off =
                Some(u32::from_be_bytes(ttc.get(rec + 8..rec + 12)?.try_into().ok()?) as usize);
            break;
        }
    }
    let cmap = cmap_off?;
    let sub_rel = u32::from_be_bytes(ttc.get(cmap + 8..cmap + 12)?.try_into().ok()?) as usize;
    let f4 = cmap + sub_rel;
    let seg_count = u16::from_be_bytes(ttc.get(f4 + 6..f4 + 8)?.try_into().ok()?) as usize / 2;
    let end_base = f4 + 14;
    let start_base = end_base + seg_count * 2 + 2;
    let delta_base = start_base + seg_count * 2;
    for s in 0..seg_count {
        let end_cp = u16::from_be_bytes(
            ttc.get(end_base + s * 2..end_base + s * 2 + 2)?
                .try_into()
                .ok()?,
        );
        let start_cp = u16::from_be_bytes(
            ttc.get(start_base + s * 2..start_base + s * 2 + 2)?
                .try_into()
                .ok()?,
        );
        if cp >= start_cp && cp <= end_cp {
            let delta = i16::from_be_bytes(
                ttc.get(delta_base + s * 2..delta_base + s * 2 + 2)?
                    .try_into()
                    .ok()?,
            );
            return Some(cp.wrapping_add_signed(delta));
        }
    }
    Some(0)
}
