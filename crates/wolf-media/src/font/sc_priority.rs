//! Simplified Chinese coverage probe, OpenType CJK region classification, and SC glyph
//! priority routing helpers for [`super::FontBank`].

use ab_glyph::Font;
use ttf_parser::{Face, PlatformId, Tag, name_id};

use super::face_visible_glyph_id;

/// High-frequency 20-character Simplified Chinese core coverage probe.
/// Every character in this set MUST exist with a visible outline for a font to be accepted
/// as a primary Simplified Chinese font under `sc_font_priority`.
pub const SC_CORE_COVERAGE_PROBE: &[char] = &[
    '这', '们', '说', '没', '对', '让', '还', '进', '给', '过', '会', '来', '着', '里', '么', '为',
    '种', '样', '点', '头',
];

/// Rare 4-character Simplified Chinese extended coverage probe used for graded ranking.
pub const SC_EXTENDED_COVERAGE_PROBE: &[char] = &['鲷', '邋', '遢', '骤'];

/// OpenType CJK region classification derived from the `name` table and `OS/2` `ulCodePageRange1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CjkFontRegion {
    /// Explicitly declares Simplified Chinese (`name` SC tag or `OS/2` CP936 bit 18).
    SimplifiedChinese,
    /// Explicitly declares a non-SC CJK region (JP/KR/TC/HK) without SC.
    NonScCjk,
    /// No CJK region declared in `name` or `OS/2` codepage bits (e.g., synthetic/neutral TTF).
    Neutral,
}

/// Graded Simplified Chinese suitability assessment for a single font face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScFontAssessment {
    pub core_covered: usize,
    pub core_total: usize,
    pub extended_covered: usize,
    pub extended_total: usize,
    pub region: CjkFontRegion,
}

impl ScFontAssessment {
    /// Returns `true` when this face covers 100% of [`SC_CORE_COVERAGE_PROBE`] (20/20) and is
    /// not explicitly tagged as a non-SC CJK region (JP/KR/TC/HK).
    #[inline]
    pub const fn is_acceptable_sc(self) -> bool {
        self.core_covered == self.core_total && !matches!(self.region, CjkFontRegion::NonScCjk)
    }

    /// Deterministic ranking tuple for comparing SC candidates (higher wins):
    /// SC-region + full extended > SC-region + partial extended >
    /// neutral + full extended > neutral + partial extended.
    #[inline]
    pub const fn sc_rank(self) -> Option<(u8, usize)> {
        if !self.is_acceptable_sc() {
            return None;
        }
        let region_tier = match self.region {
            CjkFontRegion::SimplifiedChinese => 2,
            CjkFontRegion::Neutral => 1,
            CjkFontRegion::NonScCjk => return None,
        };
        Some((region_tier, self.extended_covered))
    }
}

const OS2_CP_JIS_JP: u32 = 1 << 17;
const OS2_CP_SC: u32 = 1 << 18;
const OS2_CP_KR: u32 = 1 << 19;
const OS2_CP_TC: u32 = 1 << 20;

/// Returns `true` when `ch` is a CJK ideograph or CJK punctuation character that should route
/// first to the SC priority font when `sc_font_priority` is enabled and the primary game font
/// fails [`ScFontAssessment::is_acceptable_sc`].
///
/// ASCII, Latin, digits, and custom/geometric/arrow symbols return `false` so game-bundled UI
/// fonts keep rendering numeric HUDs, English labels, and bespoke symbols.
#[inline]
pub const fn is_cjk_sc_priority_char(ch: char) -> bool {
    matches!(
        ch as u32,
        // CJK Symbols & Punctuation (`、。「」『』【】《》々〇` etc., excluding U+3000 space)
        0x3001..=0x303F
        // CJK Radicals Supplement & Kangxi Radicals
        | 0x2E80..=0x2FDF
        // CJK Strokes
        | 0x31C0..=0x31EF
        // Enclosed CJK Letters/Months & CJK Compatibility
        | 0x3200..=0x33FF
        // CJK Unified Ideographs Extension A
        | 0x3400..=0x4DBF
        // CJK Unified Ideographs (core BMP Hanzi)
        | 0x4E00..=0x9FFF
        // CJK Compatibility Ideographs
        | 0xF900..=0xFAFF
        // CJK Compatibility Forms & Small Form Variants
        | 0xFE30..=0xFE6F
        // Fullwidth CJK punctuation & brackets (`！`, `，`, `：`, `；`, `？`, `（`, `）`, etc.)
        | 0xFF01..=0xFF0F
        | 0xFF1A..=0xFF20
        | 0xFF3B..=0xFF40
        | 0xFF5B..=0xFF65
        // Dialogue quotation marks, em-dash, and ellipsis (`—`, `‘`, `’`, `“`, `”`, `…`)
        | 0x2014
        | 0x2018
        | 0x2019
        | 0x201C
        | 0x201D
        | 0x2026
        // SMP CJK Unified Ideographs Extensions B..I & Compatibility Supplement (`𠮷` U+20BB7)
        | 0x20000..=0x323AF
    )
}

/// Inspects `face_index` inside raw TTF/OTF/TTC/OTC `bytes` and returns its graded Simplified
/// Chinese suitability assessment.
pub fn assess_sc_font_bytes(bytes: &[u8], face_index: u32) -> Option<ScFontAssessment> {
    let face = Face::parse(bytes, face_index).ok()?;
    let has_visible = |ch: char| {
        face.glyph_index(ch)
            .is_some_and(|gid| gid.0 != 0 && face.glyph_bounding_box(gid).is_some())
    };
    let core_covered = SC_CORE_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| has_visible(ch))
        .count();
    let extended_covered = SC_EXTENDED_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| has_visible(ch))
        .count();
    let region = classify_face_cjk_region(&face);
    Some(ScFontAssessment {
        core_covered,
        core_total: SC_CORE_COVERAGE_PROBE.len(),
        extended_covered,
        extended_total: SC_EXTENDED_COVERAGE_PROBE.len(),
        region,
    })
}

pub(super) fn assess_loaded_sc_face(
    data: &[u8],
    face_index: u32,
    font: &impl Font,
) -> ScFontAssessment {
    let core_covered = SC_CORE_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| face_visible_glyph_id(font, ch).is_some())
        .count();
    let extended_covered = SC_EXTENDED_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| face_visible_glyph_id(font, ch).is_some())
        .count();
    let region = Face::parse(data, face_index)
        .map(|face| classify_face_cjk_region(&face))
        .unwrap_or(CjkFontRegion::Neutral);
    ScFontAssessment {
        core_covered,
        core_total: SC_CORE_COVERAGE_PROBE.len(),
        extended_covered,
        extended_total: SC_EXTENDED_COVERAGE_PROBE.len(),
        region,
    }
}

fn classify_face_cjk_region(face: &Face<'_>) -> CjkFontRegion {
    let (name_sc, name_non_sc) = classify_name_records(face);
    if name_sc && !name_non_sc {
        return CjkFontRegion::SimplifiedChinese;
    }
    if name_non_sc && !name_sc {
        return CjkFontRegion::NonScCjk;
    }
    let os2_bytes = face.raw_face().table(Tag::from_bytes(b"OS/2"));
    let (os2_sc, os2_non_sc) = os2_bytes.map_or((false, false), classify_os2_codepage_region);
    if os2_sc {
        CjkFontRegion::SimplifiedChinese
    } else if os2_non_sc {
        CjkFontRegion::NonScCjk
    } else {
        CjkFontRegion::Neutral
    }
}

fn classify_name_records(face: &Face<'_>) -> (bool, bool) {
    let mut has_sc = false;
    let mut has_non_sc = false;
    for record in face.names() {
        if !matches!(
            record.name_id,
            name_id::FAMILY
                | name_id::SUBFAMILY
                | name_id::FULL_NAME
                | name_id::POST_SCRIPT_NAME
                | name_id::TYPOGRAPHIC_FAMILY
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
        if let Some(raw) = decoded {
            let (sc, non_sc) = classify_font_name_markers(&raw);
            has_sc |= sc;
            has_non_sc |= non_sc;
        }
    }
    (has_sc, has_non_sc)
}

const SC_NAME_PHRASES: &[&str] = &[
    "cjk sc",
    "cjksc",
    "sans sc",
    "serif sc",
    "mono sc",
    "source han sans sc",
    "source han serif sc",
    "source han sans cn",
    "source han serif cn",
    "notosanssc",
    "notoserifsc",
    "notosanscjksc",
    "notoserifcjksc",
    "sourcehansanssc",
    "sourcehanserifsc",
    "sourcehansanscn",
    "sourcehanserifcn",
    "hans",
    "simsun",
    "nsimsun",
    "simhei",
    "fangsong",
    "kaiti",
    "microsoft yahei",
    "yahei",
    "pingfang sc",
    "pingfangsc",
    "heiti sc",
    "songti sc",
    "kaiti sc",
    "siyuan",
    "wenquanyi",
    "wqy",
    "gb2312",
    "gb18030",
    "gbk",
    "zh cn",
    "zh hans",
    "简体",
    "简中",
    "思源黑体 cn",
    "思源宋体 cn",
    "微软雅黑",
    "黑体",
    "宋体",
    "楷体",
    "仿宋",
    "华文",
    "方正",
    "霞鹜",
];

const NON_SC_NAME_PHRASES: &[&str] = &[
    "cjk jp",
    "cjkjp",
    "sans jp",
    "serif jp",
    "mono jp",
    "source han sans jp",
    "source han serif jp",
    "notosansjp",
    "notoserifjp",
    "notosanscjkjp",
    "notoserifcjkjp",
    "sourcehansansjp",
    "sourcehanserifjp",
    "ms gothic",
    "ms pgothic",
    "ms ui gothic",
    "ms mincho",
    "ms pmincho",
    "msgothic",
    "msmincho",
    "yu gothic",
    "yugothic",
    "yu mincho",
    "yumincho",
    "meiryo",
    "hiragino",
    "ipaex",
    "ipagothic",
    "ipamincho",
    "vl gothic",
    "vlgothic",
    "takao",
    "mplus",
    "mgen+",
    "kozuka",
    "biz udgothic",
    "biz udmincho",
    "hggothic",
    "hgmincho",
    "motoya",
    "genjyuu",
    "genshin",
    "ja jp",
    "ｍｓ ゴシック",
    "ｍｓ 明朝",
    "游ゴシック",
    "游明朝",
    "メイリオ",
    "ヒラギノ",
    "源ノ角ゴシック",
    "源ノ明朝",
    "cjk kr",
    "cjkkr",
    "sans kr",
    "serif kr",
    "notosanskr",
    "notoserifkr",
    "malgun",
    "gulim",
    "dotum",
    "batang",
    "nanum",
    "ko kr",
    "cjk tc",
    "cjktc",
    "cjk hk",
    "cjkhk",
    "sans tc",
    "serif tc",
    "sans hk",
    "serif hk",
    "notosanstc",
    "notoseriftc",
    "notosanshk",
    "notoserifhk",
    "hant",
    "mingliu",
    "pmingliu",
    "microsoft jhenghei",
    "jhenghei",
    "pingfang tc",
    "pingfang hk",
    "zh tw",
    "zh hk",
    "zh hant",
    "繁體",
    "正黑體",
    "新細明體",
];

fn classify_font_name_markers(raw: &str) -> (bool, bool) {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return (false, false);
    }
    let spaced: String = lower
        .chars()
        .map(|ch| {
            if matches!(ch, '-' | '_' | '.' | '/') {
                ' '
            } else {
                ch
            }
        })
        .collect();

    let mut has_sc = SC_NAME_PHRASES
        .iter()
        .any(|p| spaced.contains(p) || lower.contains(p));
    let mut has_non_sc = NON_SC_NAME_PHRASES
        .iter()
        .any(|p| spaced.contains(p) || lower.contains(p));

    for token in spaced.split(|ch: char| !ch.is_ascii_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        match token {
            "sc" | "cn" | "chs" | "gb" | "gbk" | "gb2312" | "gb18030" => has_sc = true,
            "jp" | "jpn" | "ja" | "kr" | "kor" | "ko" | "tc" | "tw" | "hk" | "cht" | "big5"
            | "jis" | "sjis" | "cp932" | "cp949" | "cp950" => has_non_sc = true,
            _ => {}
        }
    }
    (has_sc, has_non_sc)
}

fn classify_os2_codepage_region(os2_bytes: &[u8]) -> (bool, bool) {
    if os2_bytes.len() < 82 {
        return (false, false);
    }
    let version = u16::from_be_bytes([os2_bytes[0], os2_bytes[1]]);
    if version < 1 {
        return (false, false);
    }
    let cp1 = u32::from_be_bytes([os2_bytes[78], os2_bytes[79], os2_bytes[80], os2_bytes[81]]);
    let has_sc = (cp1 & OS2_CP_SC) != 0;
    let has_non_sc = (cp1 & (OS2_CP_JIS_JP | OS2_CP_KR | OS2_CP_TC)) != 0;
    (has_sc, has_non_sc)
}
