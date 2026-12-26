use super::*;

/// Build a synthetic valid TrueType font with:
/// - `name` table containing `family`
/// - optional `OS/2` table with `ulCodePageRange1` bits (`os2_cp1`)
/// - `cmap` BMP format 4 covering `' '` plus all BMP chars in `chars`
/// - optional `cmap` format 12 covering all chars (including SMP codepoints like `𠮷` U+20BB7)
/// - solid rectangular outlines (width `glyph_adv`) for every mapped character
fn build_sc_test_ttf(
    family: &str,
    chars: &[char],
    glyph_adv: u16,
    os2_cp1: Option<u32>,
) -> Vec<u8> {
    let mut unique: Vec<char> = chars.iter().copied().filter(|&c| c != ' ').collect();
    unique.sort_unstable();
    unique.dedup();

    // Glyph 0: .notdef, Glyph 1: ' ', Glyphs 2..2+N: mapped chars
    let num_glyphs = (2 + unique.len()) as u16;

    // 1. `head` (54 bytes)
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[36..38].copy_from_slice(&0i16.to_be_bytes());
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
    head[40..42].copy_from_slice(&(glyph_adv as i16).to_be_bytes());
    head[42..44].copy_from_slice(&800i16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes()); // long loca (u32)

    // 2. `hhea` (36 bytes)
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&glyph_adv.to_be_bytes());
    hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());

    // 3. `maxp` (32 bytes)
    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    // 4. `hmtx`
    let mut hmtx = Vec::with_capacity(usize::from(num_glyphs) * 4);
    hmtx.extend_from_slice(&600u16.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    hmtx.extend_from_slice(&400u16.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    for _ in 0..unique.len() {
        hmtx.extend_from_slice(&glyph_adv.to_be_bytes());
        hmtx.extend_from_slice(&50i16.to_be_bytes());
    }

    // 5. `glyf` + `loca` (single shared box outline shape repeated per glyph)
    let mut single_glyph = Vec::new();
    let box_w = (glyph_adv as i16).saturating_sub(100).max(200);
    single_glyph.extend_from_slice(&1i16.to_be_bytes());
    single_glyph.extend_from_slice(&50i16.to_be_bytes());
    single_glyph.extend_from_slice(&0i16.to_be_bytes());
    single_glyph.extend_from_slice(&(50 + box_w).to_be_bytes());
    single_glyph.extend_from_slice(&700i16.to_be_bytes());
    single_glyph.extend_from_slice(&3u16.to_be_bytes());
    single_glyph.extend_from_slice(&0u16.to_be_bytes());
    single_glyph.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    for dx in [50i16, 0, box_w, 0] {
        single_glyph.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 700, 0, -700] {
        single_glyph.extend_from_slice(&dy.to_be_bytes());
    }
    while !single_glyph.len().is_multiple_of(4) {
        single_glyph.push(0);
    }

    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    loca.extend_from_slice(&0u32.to_be_bytes()); // gid 0 (.notdef empty)
    loca.extend_from_slice(&0u32.to_be_bytes()); // gid 1 (space empty)
    for _ in 0..unique.len() {
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        glyf.extend_from_slice(&single_glyph);
    }
    loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());

    // 6. `cmap`: format 4 (BMP) + format 12 (full Unicode including SMP `𠮷` U+20BB7)
    let mut bmp_entries: Vec<(u16, u16)> = vec![(0x0020, 1)];
    let mut all_entries: Vec<(u32, u32)> = vec![(0x0020, 1)];
    for (idx, &ch) in unique.iter().enumerate() {
        let gid = (idx + 2) as u32;
        let cp = ch as u32;
        all_entries.push((cp, gid));
        if let Ok(bmp) = u16::try_from(cp) {
            bmp_entries.push((bmp, gid as u16));
        }
    }
    bmp_entries.sort_by_key(|&(c, _)| c);
    all_entries.sort_by_key(|&(c, _)| c);

    let f4 = build_cmap_format4(&bmp_entries);
    let f12 = build_cmap_format12(&all_entries);
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&2u16.to_be_bytes()); // numTables
    let f4_off = 4u32 + 16u32;
    let f12_off = f4_off + f4.len() as u32;
    // Record 0: Windows BMP (3, 1)
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&f4_off.to_be_bytes());
    // Record 1: Windows Full Unicode (3, 10)
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&10u16.to_be_bytes());
    cmap.extend_from_slice(&f12_off.to_be_bytes());
    cmap.extend_from_slice(&f4);
    cmap.extend_from_slice(&f12);

    // 7. `name`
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
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
    ];

    // 8. Optional `OS/2` v1 table (86 bytes) carrying `ulCodePageRange1` at bytes 78..82
    if let Some(cp1) = os2_cp1 {
        let mut os2 = vec![0u8; 86];
        os2[0..2].copy_from_slice(&1u16.to_be_bytes()); // version 1
        os2[68..70].copy_from_slice(&800i16.to_be_bytes()); // sTypoAscender
        os2[70..72].copy_from_slice(&(-200i16).to_be_bytes()); // sTypoDescender
        os2[74..76].copy_from_slice(&800u16.to_be_bytes()); // usWinAscent
        os2[76..78].copy_from_slice(&200u16.to_be_bytes()); // usWinDescent
        os2[78..82].copy_from_slice(&cp1.to_be_bytes()); // ulCodePageRange1
        tables.push((*b"OS/2", os2));
    }

    tables.sort_by_key(|(tag, _)| *tag);
    serialize_sfnt_tables(*b"\x00\x01\x00\x00", &tables)
}

fn cff_encode_int(val: i32) -> Vec<u8> {
    if (-107..=107).contains(&val) {
        vec![(val + 139) as u8]
    } else if (108..=1131).contains(&val) {
        let v = val - 108;
        vec![(v / 256 + 247) as u8, (v % 256) as u8]
    } else if (-1131..=-108).contains(&val) {
        let v = -val - 108;
        vec![(v / 256 + 251) as u8, (v % 256) as u8]
    } else {
        let mut out = vec![29u8];
        out.extend_from_slice(&val.to_be_bytes());
        out
    }
}

fn cff_encode_index(items: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(items.len() as u16).to_be_bytes());
    if items.is_empty() {
        return out;
    }
    let total_data: usize = items.iter().map(|it| it.len()).sum();
    let off_size: u8 = if total_data < 255 { 1 } else { 4 };
    out.push(off_size);
    let mut off = 1u32;
    let push_off = |buf: &mut Vec<u8>, v: u32| {
        if off_size == 1 {
            buf.push(v as u8);
        } else {
            buf.extend_from_slice(&v.to_be_bytes());
        }
    };
    push_off(&mut out, off);
    for item in items {
        off += item.len() as u32;
        push_off(&mut out, off);
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

fn build_minimal_cff_table(num_glyphs: u16, glyph_adv: u16) -> Vec<u8> {
    // Type 2 CharString for a solid rectangle: 50 0 rmoveto (box_w) hlineto 700 vlineto (-box_w) hlineto endchar
    let box_w = i32::from(glyph_adv).saturating_sub(100).max(200);
    let mut rect_cs = Vec::new();
    rect_cs.extend_from_slice(&cff_encode_int(50));
    rect_cs.extend_from_slice(&cff_encode_int(0));
    rect_cs.push(21); // rmoveto
    rect_cs.extend_from_slice(&cff_encode_int(box_w));
    rect_cs.push(6); // hlineto
    rect_cs.extend_from_slice(&cff_encode_int(700));
    rect_cs.push(7); // vlineto
    rect_cs.extend_from_slice(&cff_encode_int(-box_w));
    rect_cs.push(6); // hlineto
    rect_cs.push(14); // endchar

    let empty_cs: &[u8] = &[14]; // endchar only (.notdef and space)
    let mut cs_items: Vec<&[u8]> = Vec::with_capacity(usize::from(num_glyphs));
    cs_items.push(empty_cs); // gid 0 (.notdef)
    cs_items.push(empty_cs); // gid 1 (space)
    for _ in 2..num_glyphs {
        cs_items.push(&rect_cs);
    }
    let charstrings_idx = cff_encode_index(&cs_items);
    let name_idx = cff_encode_index(&[b"NotoSansCJKsc-Regular"]);
    let string_idx = cff_encode_index(&[]);
    let gsubr_idx = cff_encode_index(&[]);

    // Private DICT: defaultWidthX (op 20) + nominalWidthX (op 21)
    let mut private_dict = Vec::new();
    private_dict.extend_from_slice(&cff_encode_int(i32::from(glyph_adv)));
    private_dict.push(20);
    private_dict.extend_from_slice(&cff_encode_int(i32::from(glyph_adv)));
    private_dict.push(21);

    // Build Top DICT with fixed-size 5-byte i32 offsets (op 29) so offsets stay exact.
    let encode_top_dict = |cs_off: i32, priv_off: i32| -> Vec<u8> {
        let mut d = Vec::new();
        // charset = 0 (ISOAdobe, op 15)
        d.push(139);
        d.push(15);
        // CharStrings offset (op 17)
        d.push(29);
        d.extend_from_slice(&cs_off.to_be_bytes());
        d.push(17);
        // Private (size, offset, op 18)
        d.push(29);
        d.extend_from_slice(&(private_dict.len() as i32).to_be_bytes());
        d.push(29);
        d.extend_from_slice(&priv_off.to_be_bytes());
        d.push(18);
        d
    };

    let header = [1u8, 0, 4, 1];
    let dummy_top_idx = cff_encode_index(&[&encode_top_dict(0, 0)]);
    let cs_offset =
        (header.len() + name_idx.len() + dummy_top_idx.len() + string_idx.len() + gsubr_idx.len())
            as i32;
    let priv_offset = cs_offset + charstrings_idx.len() as i32;
    let top_idx = cff_encode_index(&[&encode_top_dict(cs_offset, priv_offset)]);
    assert_eq!(top_idx.len(), dummy_top_idx.len());

    let mut cff = Vec::new();
    cff.extend_from_slice(&header);
    cff.extend_from_slice(&name_idx);
    cff.extend_from_slice(&top_idx);
    cff.extend_from_slice(&string_idx);
    cff.extend_from_slice(&gsubr_idx);
    cff.extend_from_slice(&charstrings_idx);
    cff.extend_from_slice(&private_dict);
    cff
}

/// Build a synthetic valid OpenType CFF (`OTTO`) font mirroring `NotoSansCJKsc-Regular.otf`:
/// no `glyf`/`loca`, `maxp` v0.5, `CFF ` outlines, `cmap` Format 4 + Format 12 (SMP), `OS/2`, `name`.
fn build_sc_test_cff_otf(
    family: &str,
    chars: &[char],
    glyph_adv: u16,
    os2_cp1: Option<u32>,
) -> Vec<u8> {
    let mut unique: Vec<char> = chars.iter().copied().filter(|&c| c != ' ').collect();
    unique.sort_unstable();
    unique.dedup();
    let num_glyphs = (2 + unique.len()) as u16;

    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[36..38].copy_from_slice(&0i16.to_be_bytes());
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
    head[40..42].copy_from_slice(&(glyph_adv as i16).to_be_bytes());
    head[42..44].copy_from_slice(&800i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&glyph_adv.to_be_bytes());
    hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());

    // CFF OpenType uses `maxp` version 0.5 (6 bytes).
    let mut maxp = vec![0u8; 6];
    maxp[0..4].copy_from_slice(&0x0000_5000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());

    let mut hmtx = Vec::with_capacity(usize::from(num_glyphs) * 4);
    hmtx.extend_from_slice(&600u16.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    hmtx.extend_from_slice(&400u16.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    for _ in 0..unique.len() {
        hmtx.extend_from_slice(&glyph_adv.to_be_bytes());
        hmtx.extend_from_slice(&50i16.to_be_bytes());
    }

    let mut bmp_entries: Vec<(u16, u16)> = vec![(0x0020, 1)];
    let mut all_entries: Vec<(u32, u32)> = vec![(0x0020, 1)];
    for (idx, &ch) in unique.iter().enumerate() {
        let gid = (idx + 2) as u32;
        let cp = ch as u32;
        all_entries.push((cp, gid));
        if let Ok(bmp) = u16::try_from(cp) {
            bmp_entries.push((bmp, gid as u16));
        }
    }
    bmp_entries.sort_by_key(|&(c, _)| c);
    all_entries.sort_by_key(|&(c, _)| c);
    let f4 = build_cmap_format4(&bmp_entries);
    let f12 = build_cmap_format12(&all_entries);
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&2u16.to_be_bytes());
    let f4_off = 20u32;
    let f12_off = f4_off + f4.len() as u32;
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&f4_off.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&10u16.to_be_bytes());
    cmap.extend_from_slice(&f12_off.to_be_bytes());
    cmap.extend_from_slice(&f4);
    cmap.extend_from_slice(&f12);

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

    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

    let cff = build_minimal_cff_table(num_glyphs, glyph_adv);
    let mut tables = vec![
        (*b"CFF ", cff),
        (*b"cmap", cmap),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"maxp", maxp),
        (*b"name", name),
        (*b"post", post),
    ];
    if let Some(cp1) = os2_cp1 {
        let mut os2 = vec![0u8; 86];
        os2[0..2].copy_from_slice(&1u16.to_be_bytes());
        os2[4..6].copy_from_slice(&400u16.to_be_bytes());
        os2[68..70].copy_from_slice(&800i16.to_be_bytes());
        os2[70..72].copy_from_slice(&(-200i16).to_be_bytes());
        os2[74..76].copy_from_slice(&800u16.to_be_bytes());
        os2[76..78].copy_from_slice(&200u16.to_be_bytes());
        os2[78..82].copy_from_slice(&cp1.to_be_bytes());
        tables.push((*b"OS/2", os2));
    }
    tables.sort_by_key(|(tag, _)| *tag);
    serialize_sfnt_tables(*b"OTTO", &tables)
}

fn build_cmap_format4(entries: &[(u16, u16)]) -> Vec<u8> {
    let seg_count = (entries.len() + 1) as u16;
    let seg_count_x2 = seg_count * 2;
    let max_pow2 = seg_count.next_power_of_two() / if seg_count.is_power_of_two() { 1 } else { 2 };
    let search_range = max_pow2 * 2;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let range_shift = seg_count_x2 - search_range;

    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes());
    let len_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&seg_count_x2.to_be_bytes());
    f4.extend_from_slice(&search_range.to_be_bytes());
    f4.extend_from_slice(&entry_selector.to_be_bytes());
    f4.extend_from_slice(&range_shift.to_be_bytes());
    for &(cp, _) in entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    for &(cp, _) in entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    for &(cp, gid) in entries {
        f4.extend_from_slice(&(gid.wrapping_sub(cp) as i16).to_be_bytes());
    }
    f4.extend_from_slice(&1i16.to_be_bytes());
    for _ in 0..seg_count {
        f4.extend_from_slice(&0u16.to_be_bytes());
    }
    let len = f4.len() as u16;
    f4[len_pos..len_pos + 2].copy_from_slice(&len.to_be_bytes());
    f4
}

fn build_cmap_format12(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut f12 = Vec::new();
    f12.extend_from_slice(&12u16.to_be_bytes()); // format = 12
    f12.extend_from_slice(&0u16.to_be_bytes()); // reserved
    let total_len = 16u32 + (entries.len() as u32) * 12;
    f12.extend_from_slice(&total_len.to_be_bytes());
    f12.extend_from_slice(&0u32.to_be_bytes()); // language
    f12.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(cp, gid) in entries {
        f12.extend_from_slice(&cp.to_be_bytes());
        f12.extend_from_slice(&cp.to_be_bytes());
        f12.extend_from_slice(&gid.to_be_bytes());
    }
    f12
}

fn serialize_sfnt_tables(sfnt_version: [u8; 4], tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut cursor = 12 + tables.len() * 16;
    let mut records = Vec::with_capacity(tables.len());
    let mut payloads = Vec::new();
    for (tag, data) in tables {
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
    let num = records.len() as u16;
    let max_pow2 = num.next_power_of_two() / if num.is_power_of_two() { 1 } else { 2 };
    let search_range = max_pow2 * 16;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let range_shift = num * 16 - search_range;
    let mut out = Vec::with_capacity(cursor);
    out.extend_from_slice(&sfnt_version);
    out.extend_from_slice(&num.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());
    for &(tag, checksum, offset, length) in &records {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&checksum.to_be_bytes());
        out.extend_from_slice(&offset.to_be_bytes());
        out.extend_from_slice(&length.to_be_bytes());
    }
    out.extend_from_slice(&payloads);
    out
}

#[test]
fn sc_coverage_probe_and_region_classification_work_accurately() {
    let mut full_sc_chars: Vec<char> = SC_CORE_COVERAGE_PROBE.to_vec();
    full_sc_chars.extend_from_slice(SC_EXTENDED_COVERAGE_PROBE);

    // 1. Noto Sans SC with full 20/20 core + 4/4 extended + OS/2 CP936 bit 18.
    let sc_ttf = build_sc_test_ttf("Noto Sans SC", &full_sc_chars, 900, Some(1 << 18));
    let sc_assess = assess_sc_font_bytes(&sc_ttf, 0).expect("assess SC font");
    assert_eq!(sc_assess.region, CjkFontRegion::SimplifiedChinese);
    assert_eq!(sc_assess.core_covered, 20);
    assert_eq!(sc_assess.extended_covered, 4);
    assert!(sc_assess.is_acceptable_sc());
    assert_eq!(sc_assess.sc_rank(), Some((2, 4)));

    // 2. Japanese font ("MS Gothic" / OS/2 CP932 bit 17) is rejected even with 20/20 coverage.
    let jp_ttf = build_sc_test_ttf("MS Gothic", &full_sc_chars, 700, Some(1 << 17));
    let jp_assess = assess_sc_font_bytes(&jp_ttf, 0).expect("assess JP font");
    assert_eq!(jp_assess.region, CjkFontRegion::NonScCjk);
    assert!(!jp_assess.is_acceptable_sc());
    assert_eq!(jp_assess.sc_rank(), None);

    // 3. Neutral font missing one core char fails core probe.
    let partial_ttf = build_sc_test_ttf(
        "Synthetic Neutral",
        &SC_CORE_COVERAGE_PROBE[..19],
        800,
        None,
    );
    let partial_assess = assess_sc_font_bytes(&partial_ttf, 0).expect("assess partial font");
    assert_eq!(partial_assess.region, CjkFontRegion::Neutral);
    assert_eq!(partial_assess.core_covered, 19);
    assert!(!partial_assess.is_acceptable_sc());

    // 4. Neutral font covering 20/20 passes with lower tier than explicit SC.
    let neutral_full = build_sc_test_ttf("Synthetic Neutral", SC_CORE_COVERAGE_PROBE, 800, None);
    let neutral_assess = assess_sc_font_bytes(&neutral_full, 0).unwrap();
    assert!(neutral_assess.is_acceptable_sc());
    assert_eq!(neutral_assess.sc_rank(), Some((1, 0)));
    assert!(sc_assess.sc_rank() > neutral_assess.sc_rank());
}

#[test]
fn font_bank_sc_priority_routes_cjk_to_sc_while_preserving_game_font_for_ascii_and_symbols() {
    // Game-bundled JP font: covers ASCII, custom symbol `★`, and overlap kanji `门`/`复`/`鬱`
    // (narrow JP width 500) but fails SC probe & carries JP region.
    let jp_chars = ['H', 'P', '5', '0', '%', '★', '门', '复', '鬱', '「', '」'];
    let jp_ttf = build_sc_test_ttf("Mgen+ 1pp", &jp_chars, 500, Some(1 << 17));

    // Preloaded host NotoSansSC: covers full 20/20 SC probe + rare/SMP CJK (`广`, `齉`, `𠮷`)
    // and CJK punctuation (`「`, `」`, `…`, `—`) at width 900.
    let mut sc_chars: Vec<char> = SC_CORE_COVERAGE_PROBE.to_vec();
    sc_chars.extend_from_slice(SC_EXTENDED_COVERAGE_PROBE);
    sc_chars.extend_from_slice(&[
        'H', 'P', '门', '广', '复', '鬱', '齉', '𠮷', '「', '」', '…', '—',
    ]);
    let sc_ttf = build_sc_test_ttf("Noto Sans SC", &sc_chars, 900, Some(1 << 18));

    let mut bank = FontBank::new();
    let jp_id = bank.register_font_bytes(jp_ttf).unwrap()[0];
    let sc_id = bank.register_font_bytes(sc_ttf).unwrap()[0];
    bank.bind_slot(0, jp_id).unwrap();
    bank.add_fallback(jp_id).unwrap();
    bank.add_fallback(sc_id).unwrap();
    bank.set_system_fallback(sc_id).unwrap();

    assert!(!bank.face_supports_sc(jp_id));
    assert!(bank.face_supports_sc(sc_id));

    // With `sc_font_priority = false`: JP primary serves overlap kanji `门`/`复`/`鬱`.
    assert!(!bank.sc_font_priority());
    assert_eq!(bank.resolve_glyph_for_test(jp_id, 'H').0, jp_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '★').0, jp_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '门').0, jp_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '复').0, jp_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '鬱').0, jp_id);
    // Missing from JP falls back to SC.
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '广').0, sc_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '齉').0, sc_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '𠮷').0, sc_id);

    // Enable `sc_font_priority = true`:
    bank.set_sc_font_priority(true);
    assert!(bank.sc_font_priority());

    // ASCII & custom game symbols STAY on the game's primary JP font!
    assert_eq!(bank.resolve_glyph_for_test(jp_id, 'H').0, jp_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '5').0, jp_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '%').0, jp_id);
    assert_eq!(bank.resolve_glyph_for_test(jp_id, '★').0, jp_id);

    // CJK ideographs, CJK punctuation, and SMP CJK ALL route first to `Noto Sans SC`!
    for ch in ['门', '广', '复', '鬱', '齉', '𠮷', '「', '」', '…', '—'] {
        assert_eq!(
            bank.resolve_glyph_for_test(jp_id, ch).0,
            sc_id,
            "expected '{ch}' (U+{:04X}) to route to SC font",
            ch as u32
        );
    }

    // Measuring and rasterizing mixed ASCII + symbols + CJK + rare/SMP CJK + absent SMP CJK (`𠀀`)
    // must succeed cleanly without crashing!
    let sample = "HP50% ★「门广复鬱齉𠮷𠀀」……——";
    let metrics = bank
        .measure_text(sample, FontSelector::Slot(0), 20, 0.0)
        .expect("measure mixed SC+ASCII+SMP text");
    assert!(metrics.advance > 0.0);
    let raster = bank
        .rasterize_text(
            sample,
            FontSelector::Slot(0),
            TextStyle::new(20, [255, 255, 255]),
        )
        .expect("rasterize mixed SC+ASCII+SMP text");
    assert!(raster.image.width > 0 && raster.image.height > 0);
    // Absent SMP char `𠀀` (U+20000) degrades gracefully to `.notdef` without panic.
    let absent = bank
        .rasterize_glyph('\u{20000}', FontSelector::Slot(0), 20)
        .expect("absent SMP char must not error");
    assert!(absent.advance >= 0.0);
}

#[test]
fn font_bank_keeps_sc_capable_primary_font_when_primary_passes_probe() {
    let mut chars: Vec<char> = SC_CORE_COVERAGE_PROBE.to_vec();
    chars.extend_from_slice(&['A', '门', '复']);
    let custom_sc = build_sc_test_ttf("Source Han Sans SC", &chars, 800, Some(1 << 18));
    let fallback_sc = build_sc_test_ttf("Noto Sans SC", &chars, 900, Some(1 << 18));

    let mut bank = FontBank::new();
    let custom_id = bank.register_font_bytes(custom_sc).unwrap()[0];
    let fallback_id = bank.register_font_bytes(fallback_sc).unwrap()[0];
    bank.bind_slot(0, custom_id).unwrap();
    bank.set_system_fallback(fallback_id).unwrap();
    bank.set_sc_font_priority(true);

    // Primary font itself passes the SC probe -> stays primary for CJK too!
    assert_eq!(bank.resolve_glyph_for_test(custom_id, '门').0, custom_id);
    assert_eq!(bank.resolve_glyph_for_test(custom_id, 'A').0, custom_id);
}

#[test]
fn font_bank_sc_priority_loads_otto_cff_pan_cjk_and_renders_ext_a_and_ext_b_smp() {
    // Primary JP font covers ASCII + common kanji, lacks Ext-A/Ext-B and fails SC probe.
    let jp_ttf = build_sc_test_ttf("MS Gothic", &['A', 'B', '门', '复'], 500, Some(1 << 17));

    // Bundled Pan-CJK `OTTO` CFF/OTF (`NotoSansCJKsc-Regular.otf` equivalent): covers full SC
    // core/extended probes + Ext-A (`㐀`) + JIS/GB Ext-B SMP (`𠮷`, `𠮟`, `𩸽`).
    let mut pan_cjk_chars: Vec<char> = SC_CORE_COVERAGE_PROBE.to_vec();
    pan_cjk_chars.extend_from_slice(SC_EXTENDED_COVERAGE_PROBE);
    pan_cjk_chars.extend_from_slice(&['A', '门', '广', '复', '㐀', '𠮷', '𠮟', '𩸽']);
    let cff_otf = build_sc_test_cff_otf(
        "Noto Sans CJK SC",
        &pan_cjk_chars,
        900,
        Some((1 << 18) | (1 << 17)),
    );
    assert_eq!(&cff_otf[..4], b"OTTO");

    let assess = assess_sc_font_bytes(&cff_otf, 0).expect("assess OTTO CFF Pan-CJK SC");
    assert_eq!(assess.region, CjkFontRegion::SimplifiedChinese);
    assert!(assess.is_acceptable_sc());

    let mut bank = FontBank::new();
    let jp_id = bank.register_font_bytes(jp_ttf).unwrap()[0];
    let otf_id = bank.register_font_bytes(cff_otf).unwrap()[0];
    bank.bind_slot(0, jp_id).unwrap();
    bank.add_fallback(jp_id).unwrap();
    bank.add_fallback(otf_id).unwrap();
    bank.set_system_fallback(otf_id).unwrap();
    bank.set_sc_font_priority(true);

    // ASCII stays on primary JP font.
    assert_eq!(bank.resolve_glyph_for_test(jp_id, 'A').0, jp_id);

    // BMP SC + Ext-A + Ext-B SMP (`𠮷` U+20BB7, `𠮟` U+20B9F, `𩸽` U+29E3D) resolve to `OTTO`
    // CFF/OTF with non-`.notdef` glyph IDs and rasterize visible non-empty coverage pixels.
    for ch in ['门', '广', '复', '㐀', '𠮷', '𠮟', '𩸽'] {
        let (resolved_id, gid) = bank.resolve_glyph_for_test(jp_id, ch);
        assert_eq!(
            resolved_id, otf_id,
            "expected '{ch}' (U+{:04X}) to route to OTTO Pan-CJK SC face",
            ch as u32
        );
        assert_ne!(
            gid,
            GlyphId(0),
            "expected '{ch}' (U+{:04X}) to resolve to non-.notdef glyph",
            ch as u32
        );
        let glyph = bank
            .rasterize_glyph(ch, FontSelector::Slot(0), 24)
            .expect("rasterize OTTO CFF glyph");
        assert!(
            glyph.width > 0 && glyph.height > 0 && glyph.coverage.iter().any(|&a| a > 0),
            "expected '{ch}' (U+{:04X}) to rasterize visible CFF outline pixels",
            ch as u32
        );
    }

    let raster = bank
        .rasterize_text(
            "A𠮷𠮟𩸽㐀门广复",
            FontSelector::Slot(0),
            TextStyle::new(24, [255, 255, 255]),
        )
        .expect("rasterize mixed ASCII + OTTO CFF Ext-A/Ext-B run");
    assert!(raster.image.width > 0 && raster.image.height > 0);
    assert!(
        raster
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] > 0),
        "expected visible RGBA pixels from OTTO CFF text run"
    );
}
