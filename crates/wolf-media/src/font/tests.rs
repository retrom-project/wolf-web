use ab_glyph::{FontVec, PxScale};

use super::*;

/// Build a minimal, 100%-original valid TrueType font (`.ttf`) in pure Rust with:
/// - OpenType `name` table containing `family`
/// - Glyph 0 (`.notdef`), Glyph 1 (`' '`), Glyph 2 (`mapped_char`, a solid 500x700 rectangle)
fn build_synthetic_ttf(family: &str, mapped_char: char) -> Vec<u8> {
    let tables = build_ttf_tables(family, mapped_char);
    serialize_sfnt(&tables)
}

/// Wrap multiple synthetic faces into a valid TrueType Collection (`.ttc`, `ttcf` v1.0).
pub(super) fn build_synthetic_ttc(specs: &[(&str, char)]) -> Vec<u8> {
    let face_tables: Vec<Vec<([u8; 4], Vec<u8>)>> = specs
        .iter()
        .map(|&(family, ch)| build_ttf_tables(family, ch))
        .collect();

    let num_fonts = face_tables.len() as u32;
    let ttc_header_len = 12 + face_tables.len() * 4;

    // Compute offset of each sfnt table directory.
    let mut dir_offsets = Vec::with_capacity(face_tables.len());
    let mut cursor = ttc_header_len;
    for tables in &face_tables {
        dir_offsets.push(cursor as u32);
        cursor += 12 + tables.len() * 16;
    }

    // Lay out table payloads sequentially after all directories (4-byte aligned).
    let mut table_records_per_face = Vec::with_capacity(face_tables.len());
    let mut payloads = Vec::new();
    for tables in &face_tables {
        let mut records = Vec::with_capacity(tables.len());
        for (tag, data) in tables {
            while !cursor.is_multiple_of(4) {
                payloads.push(0u8);
                cursor += 1;
            }
            let offset = cursor as u32;
            let length = data.len() as u32;
            let checksum = sfnt_checksum(data);
            payloads.extend_from_slice(data);
            cursor += data.len();
            records.push((*tag, checksum, offset, length));
        }
        table_records_per_face.push(records);
    }

    let mut out = Vec::with_capacity(cursor);
    // TTC Header v1.0
    out.extend_from_slice(b"ttcf");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&num_fonts.to_be_bytes());
    for off in &dir_offsets {
        out.extend_from_slice(&off.to_be_bytes());
    }
    // OffsetTable + TableRecords for each face
    for records in &table_records_per_face {
        write_offset_table(&mut out, records);
    }
    out.extend_from_slice(&payloads);
    out
}

fn build_ttf_tables(family: &str, mapped_char: char) -> Vec<([u8; 4], Vec<u8>)> {
    let codepoint = u16::try_from(mapped_char as u32).expect("BMP test char");

    // 1. `head` (54 bytes)
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major/minor
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magic
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
    head[36..38].copy_from_slice(&0i16.to_be_bytes()); // xMin
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes()); // yMin
    head[40..42].copy_from_slice(&700i16.to_be_bytes()); // xMax
    head[42..44].copy_from_slice(&800i16.to_be_bytes()); // yMax
    head[50..52].copy_from_slice(&1i16.to_be_bytes()); // indexToLocFormat = long (u32)

    // 2. `hhea` (36 bytes)
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascender
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descender
    hhea[8..10].copy_from_slice(&0i16.to_be_bytes()); // lineGap
    hhea[10..12].copy_from_slice(&700u16.to_be_bytes()); // advanceWidthMax
    hhea[34..36].copy_from_slice(&3u16.to_be_bytes()); // numberOfHMetrics = 3

    // 3. `maxp` (32 bytes, v1.0)
    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&3u16.to_be_bytes()); // numGlyphs = 3
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes()); // maxPoints
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes()); // maxContours

    // 4. `hmtx` (3 * 4 bytes)
    let mut hmtx = Vec::new();
    for &(adv, lsb) in &[(600u16, 0i16), (400u16, 0i16), (700u16, 100i16)] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    // 5. `glyf` (glyph 0 empty, glyph 1 empty, glyph 2 = solid 500x700 rectangle)
    let mut g2 = Vec::new();
    g2.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours = 1
    g2.extend_from_slice(&100i16.to_be_bytes()); // xMin
    g2.extend_from_slice(&0i16.to_be_bytes()); // yMin
    g2.extend_from_slice(&600i16.to_be_bytes()); // xMax
    g2.extend_from_slice(&700i16.to_be_bytes()); // yMax
    g2.extend_from_slice(&3u16.to_be_bytes()); // endPtsOfContours[0] = 3
    g2.extend_from_slice(&0u16.to_be_bytes()); // instructionLength = 0
    // 4 on-curve flags (0x01) -> 16-bit signed deltas
    g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    // X deltas: (100, 0), (100, 700), (600, 700), (600, 0) => dx = [100, 0, 500, 0]
    for dx in [100i16, 0, 500, 0] {
        g2.extend_from_slice(&dx.to_be_bytes());
    }
    // Y deltas: dy = [0, 700, 0, -700]
    for dy in [0i16, 700, 0, -700] {
        g2.extend_from_slice(&dy.to_be_bytes());
    }
    while !g2.len().is_multiple_of(4) {
        g2.push(0);
    }

    // 6. `loca` (4 * u32)
    let mut loca = Vec::new();
    for off in [0u32, 0, 0, g2.len() as u32] {
        loca.extend_from_slice(&off.to_be_bytes());
    }

    // 7. `cmap` (Windows BMP format 4 mapping `' '` -> 1 and `codepoint` -> 2)
    let mut entries = vec![(0x0020u16, 1u16), (codepoint, 2u16)];
    entries.sort_by_key(|&(c, _)| c);
    let seg_count = (entries.len() + 1) as u16;
    let seg_count_x2 = seg_count * 2;
    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes()); // format = 4
    let length_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes()); // length placeholder
    f4.extend_from_slice(&0u16.to_be_bytes()); // language
    f4.extend_from_slice(&seg_count_x2.to_be_bytes());
    f4.extend_from_slice(&4u16.to_be_bytes()); // searchRange
    f4.extend_from_slice(&1u16.to_be_bytes()); // entrySelector
    f4.extend_from_slice(&(seg_count_x2.saturating_sub(4)).to_be_bytes()); // rangeShift
    // endCode
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    // startCode
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    // idDelta
    for &(cp, gid) in &entries {
        let delta = gid.wrapping_sub(cp) as i16;
        f4.extend_from_slice(&delta.to_be_bytes());
    }
    f4.extend_from_slice(&1i16.to_be_bytes());
    // idRangeOffset (all 0)
    for _ in 0..seg_count {
        f4.extend_from_slice(&0u16.to_be_bytes());
    }
    let f4_len = f4.len() as u16;
    f4[length_pos..length_pos + 2].copy_from_slice(&f4_len.to_be_bytes());

    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
    cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
    cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
    cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
    cmap.extend_from_slice(&f4);

    // 8. `name` (Windows UTF-16BE FAMILY record)
    let utf16_bytes: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut name = Vec::new();
    name.extend_from_slice(&0u16.to_be_bytes()); // format = 0
    name.extend_from_slice(&1u16.to_be_bytes()); // count = 1
    name.extend_from_slice(&18u16.to_be_bytes()); // stringOffset = 6 + 12
    name.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
    name.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
    name.extend_from_slice(&0x0409u16.to_be_bytes()); // languageID = en-US
    name.extend_from_slice(&1u16.to_be_bytes()); // nameID = FAMILY
    name.extend_from_slice(&(utf16_bytes.len() as u16).to_be_bytes());
    name.extend_from_slice(&0u16.to_be_bytes()); // offset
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
    tables
}

fn serialize_sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut cursor = 12 + tables.len() * 16;
    let mut records = Vec::with_capacity(tables.len());
    let mut payloads = Vec::new();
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
    let mut out = Vec::with_capacity(cursor);
    write_offset_table(&mut out, &records);
    out.extend_from_slice(&payloads);
    out
}

fn write_offset_table(out: &mut Vec<u8>, records: &[([u8; 4], u32, u32, u32)]) {
    let num = records.len() as u16;
    let max_pow2 = num.next_power_of_two() / if num.is_power_of_two() { 1 } else { 2 };
    let search_range = max_pow2 * 16;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let range_shift = num * 16 - search_range;

    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&num.to_be_bytes());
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

fn sfnt_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in data.chunks(4) {
        let mut buf = [0u8; 4];
        buf[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(buf));
    }
    sum
}

#[test]
fn ttf_load_measure_rasterize_and_outline() {
    let mut bank = FontBank::new();
    let ids = bank
        .register_font_bytes(build_synthetic_ttf("WolfTestFont", 'A'))
        .unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(bank.family_names(ids[0]), &["WolfTestFont"]);
    assert_eq!(bank.find_family("wolftestfont"), Some(ids[0]));
    assert_eq!(bank.find_family("NoSuchFont"), None);
    assert_eq!(bank.slot_font(0), None);
    bank.bind_slot(0, ids[0]).unwrap();
    assert_eq!(bank.slot_font(0), Some(ids[0]));
    assert_eq!(bank.slot_font(1), None);

    let metrics = bank
        .measure_text("A A", FontSelector::Family("wolftestfont"), 20, 0.0)
        .unwrap();
    // 'A' advance = 700/1000 * 20 = 14.0, ' ' advance = 400/1000 * 20 = 8.0 => 14 + 8 + 14 = 36.0
    assert!((metrics.advance - 36.0).abs() < 0.01);
    assert_eq!(metrics.line_height, 20);

    // Plain white fill
    let plain = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(20, [255, 200, 100]),
        )
        .unwrap();
    let filled_pixels = plain
        .image
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] > 0)
        .count();
    assert!(
        filled_pixels >= 50,
        "expected solid glyph pixels, got {filled_pixels}"
    );
    // Verify fill RGB matches requested color
    assert!(
        plain
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] == 255)
            .all(|px| px[0] == 255 && px[1] == 200 && px[2] == 100)
    );

    // Circular outline (edge_width = 2) expands inked pixel count & writes outline color
    let outlined = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(20, [255, 255, 255]).with_outline(2, [10, 20, 30]),
        )
        .unwrap();
    assert_eq!(outlined.offset_x, plain.offset_x - 2);
    assert_eq!(outlined.offset_y, plain.offset_y - 2);
    let outlined_pixels = outlined
        .image
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] > 0)
        .count();
    assert!(outlined_pixels > filled_pixels);
    let has_edge_color = outlined
        .image
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[0] == 10 && px[1] == 20 && px[2] == 30 && px[3] > 0);
    assert!(has_edge_color, "expected outline edge pixels");

    // Reject outline width > 9
    assert!(matches!(
        bank.rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(20, [255, 255, 255]).with_outline(10, [0, 0, 0])
        ),
        Err(MediaError::InvalidOutlineWidth(10))
    ));
}

#[test]
fn ttc_collection_multi_face_and_glyph_fallback() {
    let ttc = build_synthetic_ttc(&[("TestLatin", 'A'), ("TestKana", 'あ')]);
    let mut bank = FontBank::new();
    let ids = bank.register_font_bytes(ttc).unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(bank.family_names(ids[0]), &["TestLatin"]);
    assert_eq!(bank.family_names(ids[1]), &["TestKana"]);
    bank.bind_slot(0, ids[0]).unwrap();
    bank.add_fallback(ids[1]).unwrap();

    // Both 'A' (from face 0) and 'あ' (fallback to face 1) should measure & rasterize.
    let m = bank
        .measure_text("Aあ", FontSelector::Slot(0), 20, 0.0)
        .unwrap();
    assert!((m.advance - 28.0).abs() < 0.01);

    let raster = bank
        .rasterize_text(
            "Aあ",
            FontSelector::Family("TestLatin"),
            TextStyle::new(20, [255, 255, 255]),
        )
        .unwrap();
    // Two 10x14 glyphs should produce >= 200 solid pixels
    let solid = raster
        .image
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] == 255)
        .count();
    assert!(solid >= 160, "expected fallback glyph ink, got {solid}");
}

#[test]
fn circular_outline_disk_geometry_matches_native_math() {
    // 7x7 image with a single opaque center pixel at (3, 3)
    let mut img = RgbaImage::blank(7, 7).unwrap();
    img.set_pixel(3, 3, [255, 255, 255, 255]);
    let out = apply_circular_outline(&img, [200, 100, 50], 2, [10, 20, 30]).unwrap();
    // Center preserves fill color
    assert_eq!(out.pixel(3, 3), Some([200, 100, 50, 255]));
    // Distance 2 cardinal (3, 1) is inside disk (0^2 + 2^2 <= 4)
    assert_eq!(out.pixel(3, 1), Some([10, 20, 30, 255]));
    // Distance sqrt(2) diagonal (4, 4) is inside disk (1^2 + 1^2 = 2 <= 4)
    assert_eq!(out.pixel(4, 4), Some([10, 20, 30, 255]));
    // Distance sqrt(8) corner (1, 1) is outside disk (2^2 + 2^2 = 8 > 4)
    assert_eq!(out.pixel(1, 1), Some([0, 0, 0, 0]));
}

#[test]
fn lru_glyph_cache_hits_and_evicts_under_bounds() {
    let mut bank = FontBank::with_cache_config(GlyphCacheConfig {
        max_entries: 2,
        max_bytes: 64 * 1024,
    });
    bank.register_font_bytes(build_synthetic_ttf("CacheFont", 'A'))
        .unwrap();

    let _ = bank
        .rasterize_glyph('A', FontSelector::Default, 16)
        .unwrap();
    let _ = bank
        .rasterize_glyph('A', FontSelector::Default, 16)
        .unwrap();
    let s1 = bank.cache_stats();
    assert_eq!(s1.misses, 1);
    assert_eq!(s1.hits, 1);
    assert_eq!(s1.entries, 1);

    // Insert 2 more distinct sizes to force eviction at max_entries=2
    let _ = bank
        .rasterize_glyph('A', FontSelector::Default, 20)
        .unwrap();
    let _ = bank
        .rasterize_glyph('A', FontSelector::Default, 24)
        .unwrap();
    let s2 = bank.cache_stats();
    assert_eq!(s2.entries, 2);
    assert_eq!(s2.evictions, 1);

    // Re-fetching size 16 should now be a miss (evicted as LRU)
    let _ = bank
        .rasterize_glyph('A', FontSelector::Default, 16)
        .unwrap();
    let s3 = bank.cache_stats();
    assert_eq!(s3.misses, 4);
    assert_eq!(s3.evictions, 2);
}

#[test]
fn dxlib_baseline_centers_inflated_cjk_win_metrics_without_hhea_bloat() {
    // Build a synthetic CJK font mirroring Noto Serif/Sans CJK:
    // upem=1000, inflated hhea/win=(1151, -286) (+43.7%!), OS/2 typo=(880, -120).
    // DxLib (`AddSize / 2`) yields baseline `(1151 - 286 + 1000) / 2 = 932.5`
    // (`16.785px` at `sz=18`) with compact `typo_desc = -120` (`cell_height = 19` vs raw 26).
    let mut tables = build_ttf_tables("SyntheticNotoCJK", '継');
    for (tag, data) in &mut tables {
        if tag == b"hhea" {
            data[4..6].copy_from_slice(&1151i16.to_be_bytes());
            data[6..8].copy_from_slice(&(-286i16).to_be_bytes());
        }
    }
    // Minimal OpenType `OS/2` table v1 (86 bytes): sTypo=(880,-120), usWin=(1151,286).
    let mut os2 = vec![0u8; 86];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes()); // version = 1
    os2[68..70].copy_from_slice(&880i16.to_be_bytes()); // sTypoAscender
    os2[70..72].copy_from_slice(&(-120i16).to_be_bytes()); // sTypoDescender
    os2[72..74].copy_from_slice(&0i16.to_be_bytes()); // sTypoLineGap
    os2[74..76].copy_from_slice(&1151u16.to_be_bytes()); // usWinAscent
    os2[76..78].copy_from_slice(&286u16.to_be_bytes()); // usWinDescent
    tables.push((*b"OS/2", os2));
    tables.sort_by_key(|(tag, _)| *tag);
    let ttf = serialize_sfnt(&tables);

    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();

    let metrics = bank
        .measure_text("継", FontSelector::Default, 18, 0.0)
        .unwrap();
    assert_eq!(metrics.line_height, 18);
    assert_eq!(
        metrics.cell_height, 20,
        "expected compact DxLib cell_height == 20 (not hhea-inflated 26)"
    );
    assert!((metrics.ascent - 16.785).abs() < 0.05);
    assert!((metrics.descent - (-2.16)).abs() < 0.05);
    // Em-scale advance remains intact (700/1000 * 18 = 12.6).
    assert!((metrics.advance - 12.6).abs() < 0.05);

    let raster = bank
        .rasterize_text(
            "継",
            FontSelector::Default,
            TextStyle::new(18, [255, 255, 255]),
        )
        .unwrap();
    assert_eq!(raster.image.height, 20);
    assert_eq!(raster.offset_y, 0);
    // Glyph y-bounds are [0..700] -> scaled [0..12.6] above baseline_y=17 -> top ink sits at y=4
    // (whereas raw unshifted hhea/win baseline_y=21 would push it down to y=8!).
    let mut min_ink_y = raster.image.height;
    let mut max_ink_y = 0u32;
    for y in 0..raster.image.height {
        for x in 0..raster.image.width {
            if raster.image.pixel(x, y).is_some_and(|px| px[3] > 0) {
                min_ink_y = min_ink_y.min(y);
                max_ink_y = max_ink_y.max(y);
            }
        }
    }
    assert!(
        min_ink_y <= 5,
        "expected DxLib-centered top ink row <= 5, got min_ink_y={min_ink_y}"
    );
    assert!(
        (15..20).contains(&max_ink_y),
        "expected unclipped bottom ink inside 20px cell, got max_ink_y={max_ink_y}"
    );

    let outlined = bank
        .rasterize_text(
            "継",
            FontSelector::Default,
            TextStyle::new(18, [255, 255, 255]).with_outline(1, [0, 0, 0]),
        )
        .unwrap();
    assert_eq!(outlined.image.height, 22);
    assert_eq!(outlined.offset_y, -1);
}

#[test]
fn issue58_natural_coverage_avoids_artificial_small_font_bolding_and_skips_missing_whitespace_tofu()
{
    // 1. Build a synthetic thin-stroke font (only maps 'I', missing U+3000 & U+00A0, with a
    //    visible solid `.notdef` box so any accidental `.notdef` draw produces opaque ink).
    let mut tables = build_ttf_tables("SyntheticThinFont", 'I');
    for (tag, data) in &mut tables {
        if tag == b"glyf" {
            // Glyph 0 (.notdef): visible 500x700 tofu box; Glyph 2 ('I'): 70-unit thin stem.
            let mut g = Vec::new();
            // Glyph 0: .notdef rectangle
            g.extend_from_slice(&1i16.to_be_bytes());
            g.extend_from_slice(&50i16.to_be_bytes());
            g.extend_from_slice(&0i16.to_be_bytes());
            g.extend_from_slice(&550i16.to_be_bytes());
            g.extend_from_slice(&700i16.to_be_bytes());
            g.extend_from_slice(&3u16.to_be_bytes());
            g.extend_from_slice(&0u16.to_be_bytes());
            g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            for dx in [50i16, 0, 500, 0] {
                g.extend_from_slice(&dx.to_be_bytes());
            }
            for dy in [0i16, 700, 0, -700] {
                g.extend_from_slice(&dy.to_be_bytes());
            }
            while !g.len().is_multiple_of(4) {
                g.push(0);
            }
            let g0_end = g.len() as u32;
            // Glyph 2 ('I'): 70-unit thin stem
            g.extend_from_slice(&1i16.to_be_bytes());
            g.extend_from_slice(&200i16.to_be_bytes());
            g.extend_from_slice(&0i16.to_be_bytes());
            g.extend_from_slice(&270i16.to_be_bytes());
            g.extend_from_slice(&700i16.to_be_bytes());
            g.extend_from_slice(&3u16.to_be_bytes());
            g.extend_from_slice(&0u16.to_be_bytes());
            g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            for dx in [200i16, 0, 70, 0] {
                g.extend_from_slice(&dx.to_be_bytes());
            }
            for dy in [0i16, 700, 0, -700] {
                g.extend_from_slice(&dy.to_be_bytes());
            }
            while !g.len().is_multiple_of(4) {
                g.push(0);
            }
            let g2_end = g.len() as u32;
            *data = g;
            // Patch `loca` offsets below via temporary marker.
            let _ = (g0_end, g2_end);
        }
    }
    let glyf_data = tables
        .iter()
        .find(|(t, _)| t == b"glyf")
        .map(|(_, d)| d.clone())
        .unwrap();
    let half = (glyf_data.len() / 2) as u32;
    let full = glyf_data.len() as u32;
    for (tag, data) in &mut tables {
        if tag == b"loca" {
            let mut loca = Vec::new();
            for off in [0u32, half, half, full] {
                loca.extend_from_slice(&off.to_be_bytes());
            }
            *data = loca;
        }
    }
    let ttf = serialize_sfnt(&tables);
    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();

    // Natural linear anti-aliased coverage at 12px should stay proportional (~70/1000 * 12 = 0.84px
    // -> peak alpha <= 220, NOT inflated to fake-bold opaque blobs across neighboring columns).
    let raster_12 = bank
        .rasterize_text("I", FontSelector::Default, TextStyle::new(12, [0, 0, 0]))
        .unwrap();
    let opaque_cols = (0..raster_12.image.width)
        .filter(|&x| {
            (0..raster_12.image.height)
                .any(|y| raster_12.image.pixel(x, y).is_some_and(|p| p[3] >= 220))
        })
        .count();
    assert!(
        opaque_cols <= 1,
        "thin 0.84px stem at 12px must not inflate into >=2 opaque columns (got {opaque_cols})"
    );

    // Missing U+3000 fullwidth space and U+00A0 NBSP must NEVER draw `.notdef` tofu pixels,
    // while still advancing cleanly (U+3000 = 1em = 16px, U+00A0 = 0.5em = 8px).
    let sp_raster = bank
        .rasterize_text(
            "\u{3000}\u{00A0}\u{200B}",
            FontSelector::Default,
            TextStyle::new(16, [255, 255, 255]),
        )
        .unwrap();
    assert!(
        sp_raster
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 0),
        "missing U+3000 / NBSP / ZWSP must draw zero `.notdef` tofu pixels"
    );
    let sp_metrics = bank
        .measure_text("\u{3000}\u{00A0}\u{200B}", FontSelector::Default, 16, 0.0)
        .unwrap();
    let ascii_sp_adv = bank
        .measure_text(" ", FontSelector::Default, 16, 0.0)
        .unwrap()
        .advance;
    let expected_adv = 16.0 + ascii_sp_adv;
    assert!(
        (sp_metrics.advance - expected_adv).abs() < 0.01,
        "expected U+3000 (16px) + NBSP ({ascii_sp_adv}px) + ZWSP (0px) = {expected_adv}px, got {}",
        sp_metrics.advance
    );
    assert!(
        (sp_raster.advance - sp_metrics.advance).abs() < 0.01,
        "rasterize_text advance must match measure_text advance"
    );
}

#[test]
fn under_declared_os2_typo_ascender_falls_back_to_win_metrics_and_prevents_top_clipping() {
    // Mirror display/legacy fonts (e.g. BD Cartoon Shout, PixelMplus12, WenQuanYi Micro Hei)
    // whose `OS/2 sTypoAscender` sits below actual uppercase/CJK glyph tops (`yMax = 912 >
    // typo_asc = 728`), while Windows GDI `usWinAscent = 905` (<= 1.05 * upem) matches GDI.
    let mut tables = build_ttf_tables("SyntheticDisplayFont", 'A');
    for (tag, data) in &mut tables {
        if tag == b"head" {
            // yMax = 912
            data[42..44].copy_from_slice(&912i16.to_be_bytes());
        } else if tag == b"hhea" {
            data[4..6].copy_from_slice(&905i16.to_be_bytes());
            data[6..8].copy_from_slice(&(-212i16).to_be_bytes());
        } else if tag == b"glyf" {
            let mut g2 = Vec::new();
            g2.extend_from_slice(&1i16.to_be_bytes());
            g2.extend_from_slice(&100i16.to_be_bytes()); // xMin
            g2.extend_from_slice(&0i16.to_be_bytes()); // yMin
            g2.extend_from_slice(&600i16.to_be_bytes()); // xMax
            g2.extend_from_slice(&912i16.to_be_bytes()); // yMax (exceeds typo_asc=728 & win_asc=905!)
            g2.extend_from_slice(&3u16.to_be_bytes());
            g2.extend_from_slice(&0u16.to_be_bytes());
            g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            for dx in [100i16, 0, 500, 0] {
                g2.extend_from_slice(&dx.to_be_bytes());
            }
            for dy in [0i16, 912, 0, -912] {
                g2.extend_from_slice(&dy.to_be_bytes());
            }
            while !g2.len().is_multiple_of(4) {
                g2.push(0);
            }
            *data = g2;
        }
    }
    let glyf_len = tables
        .iter()
        .find(|(t, _)| t == b"glyf")
        .map(|(_, d)| d.len() as u32)
        .unwrap();
    for (tag, data) in &mut tables {
        if tag == b"loca" {
            let mut loca = Vec::new();
            for off in [0u32, 0, 0, glyf_len] {
                loca.extend_from_slice(&off.to_be_bytes());
            }
            *data = loca;
        }
    }
    let mut os2 = vec![0u8; 86];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes());
    os2[68..70].copy_from_slice(&728i16.to_be_bytes()); // under-declared sTypoAscender
    os2[70..72].copy_from_slice(&(-210i16).to_be_bytes());
    os2[74..76].copy_from_slice(&905u16.to_be_bytes()); // usWinAscent
    os2[76..78].copy_from_slice(&212u16.to_be_bytes()); // usWinDescent
    tables.push((*b"OS/2", os2));
    tables.sort_by_key(|(tag, _)| *tag);
    let ttf = serialize_sfnt(&tables);

    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();

    let metrics = bank
        .measure_text("A", FontSelector::Default, 24, 0.0)
        .unwrap();
    // Expect ascent >= 912/1000 * 24 = 21.89 (sample_ymax clamp encloses yMax=912 above
    // dxlib_asc=846.5) and compact descent -210/1000 * 24 = -5.04.
    assert!(
        metrics.ascent >= 21.8,
        "expected ascent >= 21.8 enclosing yMax=912, got {}",
        metrics.ascent
    );
    assert!(
        (metrics.descent - (-5.04)).abs() < 0.05,
        "expected compact descent ~ -5.04, got {}",
        metrics.descent
    );

    let raster = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(24, [255, 255, 255]),
        )
        .unwrap();
    // Zero negative top overhang: the entire 912-unit tall uppercase glyph fits cleanly >= y=0!
    assert_eq!(
        raster.offset_y, 0,
        "expected zero top overhang (no clipping), got offset_y={}",
        raster.offset_y
    );
}

#[test]
fn compact_win_cell_display_font_centers_inside_em_without_upward_scale_bias() {
    // Mirror compact display fonts (e.g. Growl_rounded, Gia-Regular, Visitor TT1 BRK)
    // where `usWinAscent + usWinDescent < upem` (`win=(800, -54)`, `cell=854 < 1000`).
    // The closed-form `(win_asc + win_desc + upem) / 2` centers the ink box inside the em
    // square (`873/1000`) instead of inflating baseline by `upem / win_cell` (`937/1000`).
    let mut tables = build_ttf_tables("SyntheticCompactDisplay", 'A');
    let mut os2 = vec![0u8; 86];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes());
    os2[68..70].copy_from_slice(&800i16.to_be_bytes()); // sTypoAscender
    os2[70..72].copy_from_slice(&(-200i16).to_be_bytes()); // sTypoDescender
    os2[74..76].copy_from_slice(&800u16.to_be_bytes()); // usWinAscent
    os2[76..78].copy_from_slice(&54u16.to_be_bytes()); // usWinDescent
    tables.push((*b"OS/2", os2));
    tables.sort_by_key(|(tag, _)| *tag);
    let ttf = serialize_sfnt(&tables);

    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();

    let metrics = bank
        .measure_text("A", FontSelector::Default, 20, 0.0)
        .unwrap();
    // (800 - 54 + 1000) / 2 = 873 -> 873/1000 * 20 = 17.46 (vs 937/1000 * 20 = 18.74).
    assert!(
        (metrics.ascent - 17.46).abs() < 0.05,
        "got ascent={}",
        metrics.ascent
    );
    // Compact descender picks `typo_desc.max(win_desc)` = -54 -> -1.08.
    assert!(
        (metrics.descent - (-1.08)).abs() < 0.05,
        "got descent={}",
        metrics.descent
    );
}

#[test]
fn variable_weight_floor_promotes_thin_default_wght_axis_to_regular() {
    assert_eq!(target_variable_weight(100.0, 900.0), Some(400.0));
    assert_eq!(target_variable_weight(200.0, 700.0), Some(400.0));
    assert_eq!(target_variable_weight(100.0, 300.0), Some(300.0));
    assert_eq!(target_variable_weight(400.0, 900.0), None);
    assert_eq!(target_variable_weight(500.0, 900.0), None);
    assert_eq!(target_variable_weight(100.0, 100.0), None);

    // Build a synthetic variable TTF (`fvar` + `gvar`) mirroring `NotoSansSC[wght].ttf`:
    // - `wght` axis: min=100, default=100 (Thin), max=900
    // - Glyph 2 ('A') base outline is a thin 100-unit vertical stem (x=200..300)
    // - `gvar` peak=+1.0 (wght=900) widens xMax (+300 units -> x=200..600) so at wght=400
    //   (normalized coord = (400-100)/(900-100) = 0.375) the stem widens to ~212 units!
    let mut tables = build_ttf_tables("SyntheticVarThin", 'A');
    for (tag, data) in &mut tables {
        if tag == b"glyf" {
            let mut g2 = Vec::new();
            g2.extend_from_slice(&1i16.to_be_bytes());
            g2.extend_from_slice(&200i16.to_be_bytes()); // xMin
            g2.extend_from_slice(&0i16.to_be_bytes()); // yMin
            g2.extend_from_slice(&300i16.to_be_bytes()); // xMax (100-unit Thin stem)
            g2.extend_from_slice(&700i16.to_be_bytes()); // yMax
            g2.extend_from_slice(&3u16.to_be_bytes());
            g2.extend_from_slice(&0u16.to_be_bytes());
            g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            for dx in [200i16, 0, 100, 0] {
                g2.extend_from_slice(&dx.to_be_bytes());
            }
            for dy in [0i16, 700, 0, -700] {
                g2.extend_from_slice(&dy.to_be_bytes());
            }
            while !g2.len().is_multiple_of(4) {
                g2.push(0);
            }
            *data = g2;
        }
    }
    let glyf_len = tables
        .iter()
        .find(|(t, _)| t == b"glyf")
        .map(|(_, d)| d.len() as u32)
        .unwrap();
    for (tag, data) in &mut tables {
        if tag == b"loca" {
            let mut loca = Vec::new();
            for off in [0u32, 0, 0, glyf_len] {
                loca.extend_from_slice(&off.to_be_bytes());
            }
            *data = loca;
        }
    }

    // `fvar` v1.0: 1 axis (`wght` min=100, default=100, max=900), 0 named instances.
    let mut fvar = Vec::new();
    fvar.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
    fvar.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
    fvar.extend_from_slice(&16u16.to_be_bytes()); // axesArrayOffset
    fvar.extend_from_slice(&2u16.to_be_bytes()); // reserved
    fvar.extend_from_slice(&1u16.to_be_bytes()); // axisCount
    fvar.extend_from_slice(&20u16.to_be_bytes()); // axisSize
    fvar.extend_from_slice(&0u16.to_be_bytes()); // instanceCount
    fvar.extend_from_slice(&4u16.to_be_bytes()); // instanceSize
    fvar.extend_from_slice(b"wght");
    fvar.extend_from_slice(&(100i32 << 16).to_be_bytes()); // minValue 100.0
    fvar.extend_from_slice(&(100i32 << 16).to_be_bytes()); // defaultValue 100.0
    fvar.extend_from_slice(&(900i32 << 16).to_be_bytes()); // maxValue 900.0
    fvar.extend_from_slice(&0u16.to_be_bytes()); // flags
    fvar.extend_from_slice(&256u16.to_be_bytes()); // axisNameID
    tables.push((*b"fvar", fvar));

    // `gvar` v1.0 for 3 glyphs (0=.notdef, 1=' ', 2='A'): glyph 2 has 4 outline points +
    // 4 phantom points (8 total). Peak tuple at wght=+1.0 (`0x4000`) pins points 0 & 1
    // (left edge) at delta 0 and shifts points 2 & 3 (right edge) by +400 units in X,
    // widening the 100-unit Thin stem to 250 units at wght=400!
    let mut serialized = Vec::new();
    // X deltas for all 8 points: [0, 0, +400, +400, 0, 0, 0, 0]
    serialized.push(0x81); // 2 zeros (pts 0, 1)
    serialized.push(0x41); // 2 i16 words (pts 2, 3)
    serialized.extend_from_slice(&400i16.to_be_bytes());
    serialized.extend_from_slice(&400i16.to_be_bytes());
    serialized.push(0x83); // 4 zeros (4 phantom pts)
    // Y deltas for all 8 points: 8 zeros (`0x87` = DELTAS_ARE_ZERO | run_len=7 -> 8 zeros)
    serialized.push(0x87);

    let mut glyph2_var = Vec::new();
    // GlyphVariationData header: SHARED_POINT_NUMBERS(0x8000) | count=1, dataOffset = 4 + 6 = 10
    glyph2_var.extend_from_slice(&0x8001u16.to_be_bytes());
    glyph2_var.extend_from_slice(&10u16.to_be_bytes());
    // TupleVariationHeader: variationDataSize, tupleIndex=EMBEDDED_PEAK_TUPLE(0x8000), peak=+1.0
    glyph2_var.extend_from_slice(&(serialized.len() as u16).to_be_bytes());
    glyph2_var.extend_from_slice(&0x8000u16.to_be_bytes());
    glyph2_var.extend_from_slice(&0x4000i16.to_be_bytes());
    glyph2_var.push(0x00); // shared point numbers = 0 (all points)
    glyph2_var.extend_from_slice(&serialized);
    if !glyph2_var.len().is_multiple_of(2) {
        glyph2_var.push(0);
    }

    let mut gvar = Vec::new();
    gvar.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
    gvar.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
    gvar.extend_from_slice(&1u16.to_be_bytes()); // axisCount
    gvar.extend_from_slice(&0u16.to_be_bytes()); // sharedTupleCount
    let offsets_len = 4 * 2; // 3 glyphs + 1 sentinel, short offsets (flags=0 -> /2)
    let data_offset = (20 + offsets_len) as u32;
    gvar.extend_from_slice(&data_offset.to_be_bytes()); // sharedTuplesOffset
    gvar.extend_from_slice(&3u16.to_be_bytes()); // glyphCount
    gvar.extend_from_slice(&0u16.to_be_bytes()); // flags (16-bit half-offsets)
    gvar.extend_from_slice(&data_offset.to_be_bytes()); // glyphVariationDataArrayOffset
    // Offsets for glyphs 0, 1, 2, end (divided by 2)
    for off in [0u16, 0, 0, (glyph2_var.len() / 2) as u16] {
        gvar.extend_from_slice(&off.to_be_bytes());
    }
    gvar.extend_from_slice(&glyph2_var);
    tables.push((*b"gvar", gvar));
    tables.sort_by_key(|(tag, _)| *tag);
    let ttf = serialize_sfnt(&tables);

    // Compare raw Thin master (wght=100) vs FontBank's auto-promoted Regular (wght=400).
    let raw_font = FontVec::try_from_vec(ttf.clone()).unwrap();
    let raw_glyph = raw_font
        .glyph_id('A')
        .with_scale_and_position(PxScale::from(40.0), point(0.0, 0.0));
    let raw_width = raw_font
        .outline_glyph(raw_glyph)
        .unwrap()
        .px_bounds()
        .width();

    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();
    let promoted = bank
        .rasterize_glyph('A', FontSelector::Default, 40)
        .unwrap();
    assert!(
        (promoted.width as f32) >= raw_width * 2.0,
        "expected wght=400 promotion to widen 100-unit Thin stem (~4px -> ~10px), raw_width={raw_width}, promoted_width={}",
        promoted.width
    );
}

#[test]
fn descender_floor_encloses_lowercase_descenders_below_os2_typo_descender() {
    // Mirror NotoSansSC (`upem=1000`, `typo=(880,-120)`, `win=(1160,-288)`) where lowercase
    // `'g'` descends to `yMin = -254` (well below `sTypoDescender = -120`).
    let mut tables = build_ttf_tables("SyntheticDescenderFont", 'g');
    for (tag, data) in &mut tables {
        if tag == b"head" {
            data[38..40].copy_from_slice(&(-254i16).to_be_bytes());
        } else if tag == b"glyf" {
            let mut g2 = Vec::new();
            g2.extend_from_slice(&1i16.to_be_bytes());
            g2.extend_from_slice(&100i16.to_be_bytes()); // xMin
            g2.extend_from_slice(&(-254i16).to_be_bytes()); // yMin
            g2.extend_from_slice(&600i16.to_be_bytes()); // xMax
            g2.extend_from_slice(&550i16.to_be_bytes()); // yMax
            g2.extend_from_slice(&3u16.to_be_bytes());
            g2.extend_from_slice(&0u16.to_be_bytes());
            g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            for dx in [100i16, 0, 500, 0] {
                g2.extend_from_slice(&dx.to_be_bytes());
            }
            for dy in [-254i16, 804, 0, -804] {
                g2.extend_from_slice(&dy.to_be_bytes());
            }
            while !g2.len().is_multiple_of(4) {
                g2.push(0);
            }
            *data = g2;
        }
    }
    let glyf_len = tables
        .iter()
        .find(|(t, _)| t == b"glyf")
        .map(|(_, d)| d.len() as u32)
        .unwrap();
    for (tag, data) in &mut tables {
        if tag == b"loca" {
            let mut loca = Vec::new();
            for off in [0u32, 0, 0, glyf_len] {
                loca.extend_from_slice(&off.to_be_bytes());
            }
            *data = loca;
        }
    }
    let mut os2 = vec![0u8; 86];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes());
    os2[68..70].copy_from_slice(&880i16.to_be_bytes());
    os2[70..72].copy_from_slice(&(-120i16).to_be_bytes());
    os2[74..76].copy_from_slice(&1160u16.to_be_bytes());
    os2[76..78].copy_from_slice(&288u16.to_be_bytes());
    tables.push((*b"OS/2", os2));
    tables.sort_by_key(|(tag, _)| *tag);
    let ttf = serialize_sfnt(&tables);

    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();

    let m = bank
        .measure_text("g", FontSelector::Default, 36, 0.0)
        .unwrap();
    assert!(
        m.descent <= -9.1,
        "expected descent <= -9.14 enclosing yMin=-254 at 36px, got {}",
        m.descent
    );
    let r = bank
        .rasterize_text(
            "g",
            FontSelector::Default,
            TextStyle::new(36, [255, 255, 255]),
        )
        .unwrap();
    assert!(
        r.image.height <= m.cell_height,
        "rasterized 'g' height {} must fit inside measured cell_height {} without bottom clipping",
        r.image.height,
        m.cell_height
    );

    // Issue #25: `\A-` (`antialias = false`) thresholds glyph alpha to crisp 1-bit (0 or 255).
    let aliased = bank
        .rasterize_text(
            "g",
            FontSelector::Default,
            TextStyle::new(36, [255, 255, 255]).with_antialias(false),
        )
        .unwrap();
    assert!(
        aliased
            .image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] == 255)
    );
    assert!(
        aliased
            .image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 0 || px[3] == 255),
        "non-antialiased rasterization must produce binary alpha (0 or 255)"
    );
}

#[test]
fn sys125_font_weight_boldens_monotonically_above_5_and_keeps_default_exact() {
    let mut bank = FontBank::new();
    let ttf = build_synthetic_ttf("WeightTest", 'A');
    bank.register_font_bytes(ttf).unwrap();

    let alpha_sum = |img: &RgbaImage| -> u64 {
        img.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| u64::from(px[3]))
            .sum()
    };

    let default_r = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(24, [255, 255, 255]),
        )
        .unwrap();
    let w5 = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(24, [255, 255, 255]).with_font_weight(5),
        )
        .unwrap();
    let w6 = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(24, [255, 255, 255]).with_font_weight(6),
        )
        .unwrap();
    let w7 = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(24, [255, 255, 255]).with_font_weight(7),
        )
        .unwrap();
    let w10 = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(24, [255, 255, 255]).with_font_weight(10),
        )
        .unwrap();

    assert_eq!(
        default_r.image, w5.image,
        "font_weight == 5 must match exact default rendering"
    );
    let s5 = alpha_sum(&w5.image);
    let s6 = alpha_sum(&w6.image);
    let s7 = alpha_sum(&w7.image);
    let s10 = alpha_sum(&w10.image);
    assert!(
        s5 < s6 && s6 < s7 && s7 < s10,
        "expected monotonic boldening for weight 5 < 6 < 7 < 10, got {s5} < {s6} < {s7} < {s10}"
    );

    // Non-antialiased bold keeps crisp binary alpha (0 or 255).
    let bold_aliased = bank
        .rasterize_text(
            "A",
            FontSelector::Default,
            TextStyle::new(24, [255, 255, 255])
                .with_antialias(false)
                .with_font_weight(8),
        )
        .unwrap();
    assert!(
        bold_aliased
            .image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 0 || px[3] == 255),
        "bold non-antialiased rasterization must preserve binary alpha"
    );
}

#[test]
fn has_glyph_and_has_missing_glyphs_ignore_whitespace_and_zero_width_chars() {
    let mut bank = FontBank::new();
    assert!(!bank.has_glyph('A'));
    assert!(bank.has_missing_glyphs("A"));
    assert!(!bank.has_missing_glyphs(" \t\r\n\u{3000}\u{200B}\u{FEFF}"));

    let ttf = build_synthetic_ttf("GlyphCheck", 'A');
    bank.register_font_bytes(ttf).unwrap();

    assert!(bank.has_glyph('A'));
    assert!(!bank.has_glyph('漢'));
    assert!(!bank.has_missing_glyphs("A \n\t\u{200B}\u{FE0F}\u{FEFF}"));
    assert!(bank.has_missing_glyphs("A 漢"));
}

#[test]
fn accented_diacritic_y_max_does_not_push_dxlib_baseline_downward() {
    // Model `Mgen+ 1pp regular` (upem=1024, usWinAscent=1075, usWinDescent=302):
    // - Glyph 2 ('A') has normal cap height y=0..720.
    // - Glyph 3 ('Å', U+00C5) has a tall ring diacritic rising to y=1037 (> upem).
    // Native DxLib baseline = (1075 - 302 + 1024) / 2 = 898.5 -> 10.53px at 12px.
    // Clamping to 'Å' would push the baseline to 1037/1024*12 = 12.15px (+1.62px too low!).
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1024u16.to_be_bytes()); // unitsPerEm
    head[36..38].copy_from_slice(&0i16.to_be_bytes());
    head[38..40].copy_from_slice(&(-302i16).to_be_bytes());
    head[40..42].copy_from_slice(&700i16.to_be_bytes());
    head[42..44].copy_from_slice(&1037i16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&1075i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-302i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&700u16.to_be_bytes());
    hhea[34..36].copy_from_slice(&4u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&4u16.to_be_bytes()); // 4 glyphs
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    let mut hmtx = Vec::new();
    for &(adv, lsb) in &[
        (600u16, 0i16),
        (400u16, 0i16),
        (700u16, 100i16),
        (700u16, 100i16),
    ] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    let make_rect_glyph = |y_max: i16| -> Vec<u8> {
        let mut g = Vec::new();
        g.extend_from_slice(&1i16.to_be_bytes());
        g.extend_from_slice(&100i16.to_be_bytes());
        g.extend_from_slice(&0i16.to_be_bytes());
        g.extend_from_slice(&600i16.to_be_bytes());
        g.extend_from_slice(&y_max.to_be_bytes());
        g.extend_from_slice(&3u16.to_be_bytes());
        g.extend_from_slice(&0u16.to_be_bytes());
        g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        for dx in [100i16, 0, 500, 0] {
            g.extend_from_slice(&dx.to_be_bytes());
        }
        for dy in [0i16, y_max, 0, -y_max] {
            g.extend_from_slice(&dy.to_be_bytes());
        }
        while !g.len().is_multiple_of(4) {
            g.push(0);
        }
        g
    };
    let g_a = make_rect_glyph(720);
    let g_aring = make_rect_glyph(1037);
    let mut glyf = Vec::new();
    let off2 = 0u32;
    glyf.extend_from_slice(&g_a);
    let off3 = glyf.len() as u32;
    glyf.extend_from_slice(&g_aring);
    let off_end = glyf.len() as u32;

    let mut loca = Vec::new();
    for off in [0u32, 0, off2, off3, off_end] {
        loca.extend_from_slice(&off.to_be_bytes());
    }

    // `cmap` format 4 mapping `' '` -> 1, `'A'` (0x0041) -> 2, `'Å'` (0x00C5) -> 3.
    let entries = [(0x0020u16, 1u16), (0x0041u16, 2u16), (0x00C5u16, 3u16)];
    let seg_count = (entries.len() + 1) as u16;
    let seg_count_x2 = seg_count * 2;
    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes());
    let len_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&seg_count_x2.to_be_bytes());
    f4.extend_from_slice(&8u16.to_be_bytes());
    f4.extend_from_slice(&2u16.to_be_bytes());
    f4.extend_from_slice(&(seg_count_x2.saturating_sub(8)).to_be_bytes());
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
    for _ in 0..seg_count {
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

    let mut os2 = vec![0u8; 86];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes());
    os2[68..70].copy_from_slice(&880i16.to_be_bytes());
    os2[70..72].copy_from_slice(&(-120i16).to_be_bytes());
    os2[74..76].copy_from_slice(&1075u16.to_be_bytes());
    os2[76..78].copy_from_slice(&302u16.to_be_bytes());

    let mut tables = vec![
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
    ];
    tables.sort_by_key(|(tag, _)| *tag);
    let ttf = serialize_sfnt(&tables);

    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();

    let metrics = bank
        .measure_text("A", FontSelector::Default, 12, 0.0)
        .unwrap();
    // Exact DxLib ascent: (1075 - 302 + 1024) / 2 = 898.5 -> 898.5 / 1024 * 12 = 10.529px.
    assert!(
        (metrics.ascent - 10.53).abs() < 0.1,
        "tall 'Å' diacritic must not push DxLib baseline downward; got ascent={}",
        metrics.ascent
    );

    // Rasterizing 'Å' itself still preserves its full top overhang via negative `offset_y`.
    let aring_raster = bank
        .rasterize_text(
            "Å",
            FontSelector::Default,
            TextStyle::new(12, [255, 255, 255]),
        )
        .unwrap();
    assert!(
        aring_raster.offset_y < 0,
        "tall 'Å' glyph must extend upward via negative offset_y rather than clipping (got {})",
        aring_raster.offset_y
    );
}

#[test]
fn find_family_and_alias_if_absent_resolve_filenames_without_clobbering_embedded_names() {
    let mut bank = FontBank::new();
    let id_display = bank
        .register_font_bytes(build_synthetic_ttf("Electronic Highway Sign", 'A'))
        .unwrap()[0];
    let id_mgen = bank
        .register_font_bytes(build_synthetic_ttf("Mgen+ 1pp regular", 'A'))
        .unwrap()[0];

    // Filename & path lookups match embedded OpenType family names automatically.
    assert_eq!(bank.find_family("Mgen+ 1pp regular.ttf"), Some(id_mgen));
    assert_eq!(
        bank.find_family("Data/Font/Mgen+ 1pp regular.ttf.wolfx"),
        Some(id_mgen)
    );
    assert_eq!(bank.find_family("MGEN+ 1PP REGULAR.OTF"), Some(id_mgen));
    assert_eq!(
        bank.find_family("Font\\Electronic Highway Sign.ttc"),
        Some(id_display)
    );

    // File-name alias registration supports files whose filename differs from their OpenType name,
    // while never overwriting an already-registered embedded family name.
    assert!(
        bank.register_family_alias_if_absent("custom_mgen.ttf", id_mgen)
            .unwrap()
    );
    assert!(
        bank.register_family_alias_if_absent("custom_mgen", id_mgen)
            .unwrap()
    );
    assert_eq!(bank.find_family("custom_mgen.ttf"), Some(id_mgen));
    assert_eq!(
        bank.find_family("Font/custom_mgen.ttf.wolfx"),
        Some(id_mgen)
    );
    assert!(
        !bank
            .register_family_alias_if_absent("Electronic Highway Sign", id_mgen)
            .unwrap()
    );
    assert_eq!(
        bank.find_family("Electronic Highway Sign"),
        Some(id_display)
    );
}

#[test]
fn dxlib_external_leading_enlarges_em_scale_matching_native_gdi() {
    // Mirror M PLUS 1p Medium (`upem=1000`, `hhea=(1075, -320, 90)`, `win=(1075, 320)`):
    // DxLib `CreateFontToHandle_PF` (`0x8abecd..0x8abf1c`) compensates for BOTH
    // `tmInternalLeading` (395) and `tmExternalLeading` (90), scaling effective em by
    // `1000 / (1000 - 90) = 1.0989x` (`36 * 1.0989 = 39.56px` vs unscaled `36.0px`).
    let mut tables = build_ttf_tables("SyntheticMPlus", 'ア');
    for (tag, data) in &mut tables {
        if tag == b"hhea" {
            data[4..6].copy_from_slice(&1075i16.to_be_bytes());
            data[6..8].copy_from_slice(&(-320i16).to_be_bytes());
            data[8..10].copy_from_slice(&90i16.to_be_bytes()); // hhea.lineGap -> tmExternalLeading
        }
    }
    let mut os2 = vec![0u8; 86];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes());
    os2[68..70].copy_from_slice(&860i16.to_be_bytes()); // sTypoAscender
    os2[70..72].copy_from_slice(&(-140i16).to_be_bytes()); // sTypoDescender
    os2[74..76].copy_from_slice(&1075u16.to_be_bytes()); // usWinAscent
    os2[76..78].copy_from_slice(&320u16.to_be_bytes()); // usWinDescent
    tables.push((*b"OS/2", os2));
    tables.sort_by_key(|(tag, _)| *tag);
    let ttf = serialize_sfnt(&tables);

    let mut bank = FontBank::new();
    bank.register_font_bytes(ttf).unwrap();
    let m = bank
        .measure_text("ア", FontSelector::Family("SyntheticMPlus"), 36, 0.0)
        .unwrap();
    // Synthetic 'ア' has advance 700/1000 -> `700/1000 * 36 * (1000/910) = 27.69px` (vs 25.20px).
    let expected_adv = 0.7 * 36.0 * (1000.0 / 910.0);
    assert!(
        (m.advance - expected_adv).abs() < 0.05,
        "expected DxLib external-leading scaled advance ~{expected_adv:.2}, got {:.2}",
        m.advance
    );
    assert_eq!(m.line_height, 36);
}

#[test]
fn placeholder_notdef_font_detection_catches_named_and_structural_notdef_fonts() {
    let normal = build_synthetic_ttf("RegularGameFont", 'A');
    assert!(!is_placeholder_notdef_font(&normal));

    // Name-based detection catches Adobe NotDef / Blank fonts regardless of glyph table size.
    let named_notdef = build_synthetic_ttf("Adobe NotDef", 'A');
    assert!(is_placeholder_notdef_font(&named_notdef));
    let named_blank = build_synthetic_ttf("Adobe Blank", 'A');
    assert!(is_placeholder_notdef_font(&named_blank));

    // Structural detection catches unnamed placeholder fonts mapping distinct ASCII characters
    // ('A', 'B', 'C', 'a', '0', '1') to the exact same glyph ID / outline.
    let mut tables = build_ttf_tables("MysteryToolFont", 'A');
    // Rewrite cmap format 4 to map U+0030..=U+007A ('0'..'z') all to glyph ID 1.
    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes());
    let len_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&4u16.to_be_bytes()); // segCountX2 = 4 (2 segments)
    f4.extend_from_slice(&4u16.to_be_bytes());
    f4.extend_from_slice(&1u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0x007Au16.to_be_bytes()); // endCode[0] = 'z'
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    f4.extend_from_slice(&0x0030u16.to_be_bytes()); // startCode[0] = '0'
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    // Use idRangeOffset with a glyphIdArray filled with glyph ID 1 so every char maps to GID 1.
    f4.extend_from_slice(&0i16.to_be_bytes());
    f4.extend_from_slice(&1i16.to_be_bytes());
    f4.extend_from_slice(&4u16.to_be_bytes()); // idRangeOffset[0] points right after idRangeOffset[1]
    f4.extend_from_slice(&0u16.to_be_bytes());
    for _ in 0x0030u16..=0x007Au16 {
        f4.extend_from_slice(&1u16.to_be_bytes());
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

    for (tag, data) in &mut tables {
        if tag == b"cmap" {
            *data = cmap.clone();
        }
    }
    let structural_notdef = serialize_sfnt(&tables);
    assert!(is_placeholder_notdef_font(&structural_notdef));
}

#[test]
fn empty_outline_glyph_in_primary_cmap_triggers_fallback_font() {
    // Build a primary font whose cmap maps `'離'` to GID 1 with an empty glyf entry (0 bytes),
    // mirroring regional CJK template fonts (e.g. `Itim-Japanese.ttf` for `'您'`/`'离'`).
    let mut tables = build_ttf_tables("EmptyKanji", '離');
    for (tag, data) in &mut tables {
        if tag == b"glyf" {
            *data = vec![0u8; 4];
        } else if tag == b"loca" {
            // 3 entries (numGlyphs=2): GID 0 = 0..0, GID 1 = 0..0 (empty outline).
            *data = vec![0u8; 6];
        }
    }
    let primary_ttf = serialize_sfnt(&tables);
    let fallback_ttf = build_synthetic_ttf("FallbackKanji", '離');

    let mut bank = FontBank::new();
    let p_id = bank.register_font_bytes(primary_ttf).unwrap()[0];
    bank.bind_slot(0, p_id).unwrap();
    assert!(!bank.has_glyph('離'));
    assert!(bank.has_missing_glyphs("離"));

    let fb_id = bank.register_font_bytes(fallback_ttf).unwrap()[0];
    bank.add_fallback(fb_id).unwrap();
    assert!(bank.has_glyph('離'));
    assert!(!bank.has_missing_glyphs("離"));

    let raster = bank
        .rasterize_text(
            "離",
            FontSelector::Slot(0),
            TextStyle::new(24, [255, 255, 255]),
        )
        .unwrap();
    assert!(
        raster
            .image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] > 0),
        "visible character with empty primary outline must rasterize from fallback font"
    );
}
