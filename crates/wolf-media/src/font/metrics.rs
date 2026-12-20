//! OpenType face metadata extraction, DxLib-aligned vertical metrics, and input validation.

use ab_glyph::{Font, FontArc, PxScale};
use ttf_parser::{Face, PlatformId, Tag, name_id};

use crate::MediaError;

use super::{MAX_FONT_SIZE_PX, MAX_TEXT_INPUT_BYTES, MIN_FONT_SIZE_PX};

/// Minimum `wght` variation weight instantiated for variable fonts whose default master is
/// Thin/ExtraLight (e.g. Google Fonts `NotoSansSC[wght].ttf`, where `fvar` defaults to `100`).
const DEFAULT_VARIABLE_WEIGHT_FLOOR: f32 = 400.0;

#[derive(Debug, Clone, Copy)]
pub(super) struct VerticalMetrics {
    ascender: f32,
    descender: f32,
    units_per_em: f32,
    dxlib_em_ratio: f32,
}

pub(super) fn target_variable_weight(default_value: f32, max_value: f32) -> Option<f32> {
    if default_value < DEFAULT_VARIABLE_WEIGHT_FLOOR && max_value > default_value {
        Some(DEFAULT_VARIABLE_WEIGHT_FLOOR.min(max_value))
    } else {
        None
    }
}

fn sample_representative_glyph_y_extents(face: &Face<'_>) -> (Option<f32>, Option<f32>) {
    // Sample unaccented uppercase Latin, digits, lowercase descenders, and representative CJK
    // glyphs. Exclude tall uppercase diacritics (`Å`, `É`, `Ä`, etc.) whose marks intentionally
    // rise into internal leading / negative overhang above the em square: clamping baseline ascent
    // to diacritic peaks shifts all normal CJK/Latin baselines downward out of fixed UI boxes,
    // while `compose_placed_glyphs` + overlay `top_shift` already preserve overhanging diacritics.
    const SAMPLE_CHARS: &[char] = &[
        'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R',
        'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'g', 'j', 'p', 'q', 'y', '0', '1', '2', '3', '4',
        '5', '6', '7', '8', '9', 'あ', 'ア', '一', '永', '國', '開', '漢', '字', '魔', '戲', '鬱',
    ];
    let mut max_y: Option<i16> = None;
    let mut min_y: Option<i16> = None;
    for &ch in SAMPLE_CHARS {
        let Some(gid) = face.glyph_index(ch) else {
            continue;
        };
        if let Some(bbox) = face.glyph_bounding_box(gid) {
            max_y = Some(max_y.map_or(bbox.y_max, |prev| prev.max(bbox.y_max)));
            min_y = Some(min_y.map_or(bbox.y_min, |prev| prev.min(bbox.y_min)));
        }
    }
    (max_y.map(f32::from), min_y.map(f32::from))
}

impl VerticalMetrics {
    pub(super) fn from_face(face: &Face<'_>) -> Self {
        let units_per_em = f32::from(face.units_per_em().max(1));
        let (sample_ymax, sample_ymin) = sample_representative_glyph_y_extents(face);
        let sample_desc_floor = sample_ymin.filter(|&y| y < 0.0);
        let hhea_asc = f32::from(face.ascender());
        let hhea_desc = f32::from(face.descender());

        // Match native WOLF RPG Editor / DxLib (`CreateFontW` positive cell height +
        // `AddSize / 2` vertical centering in `DrawStringToHandle`):
        // - When `usWinAscent + usWinDescent > upem` (`tmInternalLeading > 0`), DxLib
        //   re-creates the font at `em == FontSize` and shifts drawing upward by
        //   `AddSize / 2 = (usWinAscent + usWinDescent - upem) / 2`, yielding effective
        //   baseline `(usWinAscent - usWinDescent + upem) / 2`
        //   (`(win_asc + win_desc + upem) / 2` with `ttf-parser`'s negative `win_desc`).
        // - When `usWinAscent + usWinDescent <= upem`, the same closed form centers the
        //   Windows ink box `[win_desc..win_asc]` inside the `[0..upem]` em square.
        // - Clamp `ascender >= sample_ymax` so display/pixel/legacy CJK fonts whose glyphs
        //   rise above the DxLib baseline never clip their tops.
        // - Keep `descender` compact (`sTypoDescender.max(win_desc)` when valid, else
        //   `win_desc`), clamped `<= sample_ymin` so lowercase descenders (`g`/`j`/`p`/`q`/`y`)
        //   never clip at canvas bottom while unpadded logical anchoring keeps centering invariant.
        if let Some(os2) = face.tables().os2 {
            let win_asc = f32::from(os2.windows_ascender());
            let win_desc = f32::from(os2.windows_descender());
            let win_cell = win_asc - win_desc;
            let win_valid = win_asc > 0.0 && win_desc <= 0.0 && win_cell > 0.0;

            let typo_asc = f32::from(os2.typographic_ascender());
            let typo_desc = f32::from(os2.typographic_descender());
            let typo_valid = typo_asc > 0.0 && typo_desc <= 0.0 && (typo_asc - typo_desc) > 0.0;

            if win_valid {
                // Binary-verified DxLib `CreateFontToHandle_PF` (`0x8abecd..0x8abf1c`):
                // Pass 1 creates the GDI font with positive `nHeight = +size_px`, reads
                // `tmInternalLeading` and `tmExternalLeading`, and when their sum is > 0
                // re-creates with `new_cell = size_px / (1 - (int_lead + ext_lead) / tmHeight)`.
                // When `tmExternalLeading == 0` (most fonts), `new_em == size_px` (`ratio = 1.0`).
                // When `hhea.lineGap` produces positive `tmExternalLeading` (e.g. M PLUS 1p,
                // GenJyuuGothic), `new_em = size_px * upem / (upem - ext_leading)`.
                let hhea_line_gap = f32::from(face.line_gap()).max(0.0);
                let ext_leading = if hhea_line_gap > 0.0 && win_cell >= units_per_em {
                    ((hhea_asc - hhea_desc + hhea_line_gap) - win_cell).clamp(0.0, hhea_line_gap)
                } else {
                    0.0
                };
                let dxlib_em_ratio = if ext_leading > 0.0 && ext_leading < units_per_em {
                    (units_per_em / (units_per_em - ext_leading)).clamp(1.0, 1.5)
                } else {
                    1.0
                };
                let dxlib_asc = ((win_asc + win_desc) * dxlib_em_ratio + units_per_em) * 0.5;
                let scaled_ymax = sample_ymax.map(|ymax| ymax * dxlib_em_ratio);
                let ascender = scaled_ymax.map_or(dxlib_asc, |ymax| dxlib_asc.max(ymax));
                let base_desc = if typo_valid {
                    typo_desc.max(win_desc)
                } else {
                    win_desc
                } * dxlib_em_ratio;
                let scaled_ymin = sample_desc_floor.map(|ymin| ymin * dxlib_em_ratio);
                let descender = scaled_ymin.map_or(base_desc, |ymin| base_desc.min(ymin));
                return Self {
                    ascender,
                    descender,
                    units_per_em,
                    dxlib_em_ratio,
                };
            }

            if typo_valid {
                return Self {
                    ascender: sample_ymax.map_or(typo_asc, |ymax| typo_asc.max(ymax)),
                    descender: sample_desc_floor.map_or(typo_desc, |ymin| typo_desc.min(ymin)),
                    units_per_em,
                    dxlib_em_ratio: 1.0,
                };
            }
        }

        Self {
            ascender: sample_ymax.map_or(hhea_asc, |ymax| hhea_asc.max(ymax)),
            descender: sample_desc_floor.map_or(hhea_desc, |ymin| hhea_desc.min(ymin)),
            units_per_em,
            dxlib_em_ratio: 1.0,
        }
    }

    #[inline]
    pub(super) fn scaled_ascent_descent(self, size_px: u32) -> (f32, f32) {
        let scale = size_px as f32 / self.units_per_em;
        (self.ascender * scale, self.descender * scale)
    }

    #[inline]
    pub(super) fn dxlib_em_ratio(self) -> f32 {
        self.dxlib_em_ratio
    }
}

pub(super) fn em_px_scale(font: &FontArc, size_px: u32, dxlib_em_ratio: f32) -> PxScale {
    let px = size_px as f32 * dxlib_em_ratio;
    let height = font.height_unscaled();
    match font.units_per_em() {
        Some(upem) if upem > 0.0 && height > 0.0 => PxScale::from(px * height / upem),
        _ => PxScale::from(px),
    }
}

#[inline]
pub(super) fn is_invisible_format_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{E0100}'..='\u{E01EF}'
        )
}

pub(super) fn normalize_family_name(name: &str) -> String {
    name.trim().to_lowercase()
}

pub(super) fn validate_font_size(size_px: u32) -> Result<(), MediaError> {
    if !(MIN_FONT_SIZE_PX..=MAX_FONT_SIZE_PX).contains(&size_px) {
        return Err(MediaError::InvalidFontSize(size_px));
    }
    Ok(())
}

pub(super) fn validate_text_input(text: &str) -> Result<(), MediaError> {
    if text.len() > MAX_TEXT_INPUT_BYTES {
        return Err(MediaError::InvalidTextInput(format!(
            "text length {} exceeds limit {MAX_TEXT_INPUT_BYTES}",
            text.len()
        )));
    }
    if text.contains('\0') {
        return Err(MediaError::InvalidTextInput(
            "embedded NUL byte is not allowed".into(),
        ));
    }
    Ok(())
}

pub(super) fn extract_face_metadata(
    data: &[u8],
    face_index: u32,
) -> Result<(Vec<String>, VerticalMetrics), MediaError> {
    let mut face = Face::parse(data, face_index).map_err(|err| {
        MediaError::FontLoad(format!("ttf-parser error (face {face_index}): {err}"))
    })?;
    let wght_tag = Tag::from_bytes(b"wght");
    if let Some(target_wght) = face
        .variation_axes()
        .into_iter()
        .find(|axis| axis.tag == wght_tag)
        .and_then(|axis| target_variable_weight(axis.def_value, axis.max_value))
    {
        face.set_variation(wght_tag, target_wght);
    }
    let vertical_metrics = VerticalMetrics::from_face(&face);
    let mut names = Vec::new();
    for record in face.names() {
        if !matches!(
            record.name_id,
            name_id::TYPOGRAPHIC_FAMILY | name_id::FAMILY | name_id::FULL_NAME
        ) {
            continue;
        }
        let decoded = if record.is_unicode() {
            record.to_string()
        } else if record.platform_id == PlatformId::Macintosh
            && record.encoding_id == 0
            && record
                .name
                .iter()
                .all(|&b| b.is_ascii() && !b.is_ascii_control())
        {
            String::from_utf8(record.name.to_vec()).ok()
        } else {
            None
        };
        if let Some(s) = decoded {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !names.iter().any(|existing: &String| existing == trimmed) {
                names.push(trimmed.to_string());
            }
        }
    }
    Ok((names, vertical_metrics))
}

struct OutlineHasher(u64);

impl OutlineHasher {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn mix(&mut self, tag: u8, coords: &[f32]) {
        self.0 ^= u64::from(tag);
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        for &c in coords {
            let bits = u64::from(c.to_bits());
            self.0 ^= bits;
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

impl ttf_parser::OutlineBuilder for OutlineHasher {
    fn move_to(&mut self, x: f32, y: f32) {
        self.mix(1, &[x, y]);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.mix(2, &[x, y]);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.mix(3, &[x1, y1, x, y]);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.mix(4, &[x1, y1, x2, y2, x, y]);
    }

    fn close(&mut self) {
        self.mix(5, &[]);
    }
}

/// Returns `true` when `data` is a degenerate NotDef / Blank placeholder font (such as Adobe
/// NotDef / Adobe Blank bundled inside third-party translation tools) whose faces either declare a
/// NotDef/Blank family name or map distinct ASCII letters and digits to identical glyph outlines.
///
/// Such placeholder fonts return non-zero glyph IDs for every Unicode codepoint while drawing only
/// tofu boxes (or blank space), which would otherwise mask legitimate host fallback fonts during
/// VFS font auto-discovery.
pub fn is_placeholder_notdef_font(data: &[u8]) -> bool {
    let count = ttf_parser::fonts_in_collection(data).unwrap_or(1);
    if count == 0 {
        return false;
    }
    let mut parsed_any = false;
    for face_index in 0..count.min(super::MAX_COLLECTION_FACES) {
        let Ok(face) = Face::parse(data, face_index) else {
            continue;
        };
        parsed_any = true;
        if !face_is_placeholder_notdef(&face) {
            return false;
        }
    }
    parsed_any
}

fn face_is_placeholder_notdef(face: &Face<'_>) -> bool {
    for record in face.names() {
        if !matches!(
            record.name_id,
            name_id::TYPOGRAPHIC_FAMILY
                | name_id::FAMILY
                | name_id::FULL_NAME
                | name_id::POST_SCRIPT_NAME
        ) {
            continue;
        }
        let decoded = if record.is_unicode() {
            record.to_string()
        } else if record.platform_id == PlatformId::Macintosh && record.encoding_id == 0 {
            String::from_utf8(record.name.to_vec()).ok()
        } else {
            None
        };
        if let Some(name) = decoded {
            let norm = normalize_family_name(&name);
            if norm.contains("notdef")
                || norm.contains("adobe blank")
                || norm.contains("adobeblank")
            {
                return true;
            }
        }
    }

    // Structural check: if all 6 distinct printable ASCII letters/digits map to glyphs and every
    // one shares the identical glyph outline signature (or identical GlyphId), the face is a
    // NotDef/Blank placeholder font regardless of its name table.
    const PROBE: [char; 6] = ['A', 'B', 'C', 'a', '0', '1'];
    let mut first_sig: Option<(Option<ttf_parser::Rect>, u64)> = None;
    let mut first_gid: Option<ttf_parser::GlyphId> = None;
    let mut all_same_gid = true;
    for ch in PROBE {
        let Some(gid) = face.glyph_index(ch) else {
            return false;
        };
        if let Some(prev_gid) = first_gid {
            if prev_gid != gid {
                all_same_gid = false;
            }
        } else {
            first_gid = Some(gid);
        }
        let mut hasher = OutlineHasher::new();
        let bbox = face.outline_glyph(gid, &mut hasher);
        let sig = (bbox, hasher.0);
        if let Some(prev_sig) = first_sig {
            if prev_sig != sig {
                return false;
            }
        } else {
            first_sig = Some(sig);
        }
    }
    all_same_gid || first_sig.is_some()
}
