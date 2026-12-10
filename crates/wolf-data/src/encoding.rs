use std::fmt;

use encoding_rs::{BIG5, GBK, SHIFT_JIS};
use serde::{Deserialize, Serialize};

use crate::reader::Span;

/// Character encoding selection for WOLF 2.x and 3.x text fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TextEncoding {
    /// Follow the binary file header (`0x55` `'U'` -> UTF-8; `0x00` -> legacy CP932
    /// with fallback across GBK/Big5/UTF-8 on decode errors).
    #[default]
    Auto,
    /// UTF-8 (WOLF 3.x native encoding).
    Utf8,
    /// Windows-31J / Shift-JIS (Japanese WOLF 2.x default).
    Cp932,
    /// Simplified Chinese GBK (localized WOLF 2.x titles).
    Gbk,
    /// Traditional Chinese Big5 (localized WOLF 2.x titles).
    Big5,
}

impl TextEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Utf8 => "utf-8",
            Self::Cp932 => "cp932",
            Self::Gbk => "gbk",
            Self::Big5 => "big5",
        }
    }
}

/// Lossless WOLF string preserving raw stored bytes, decoded UTF-8 text, and stream span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WolfString {
    /// Raw stored bytes, including the terminal NUL byte when stored NUL-terminated.
    pub raw: Vec<u8>,
    /// Decoded UTF-8 text (without any trailing NUL terminator).
    pub text: String,
    /// Resolved concrete encoding used to decode `text`.
    pub encoding: TextEncoding,
    /// Byte span in the reader's stream (including the 4-byte length prefix).
    pub span: Span,
}

impl WolfString {
    /// Construct a `WolfString` from raw stored bytes (including optional trailing NUL).
    pub fn from_raw(
        raw: Vec<u8>,
        span: Span,
        requested: TextEncoding,
        file_is_utf8: bool,
    ) -> Self {
        let payload = raw.strip_suffix(&[0]).unwrap_or(&raw);
        let (text, encoding, _) = decode_bytes(payload, requested, file_is_utf8);
        Self {
            raw,
            text,
            encoding,
            span,
        }
    }

    /// Construct an empty synthetic `WolfString`.
    pub fn empty(span: Span, encoding: TextEncoding) -> Self {
        Self {
            raw: Vec::new(),
            text: String::new(),
            encoding,
            span,
        }
    }

    /// Decoded UTF-8 text without trailing NUL.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether the decoded text is empty.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Raw payload bytes without trailing NUL terminator.
    pub fn raw_bytes(&self) -> &[u8] {
        self.raw.strip_suffix(&[0]).unwrap_or(&self.raw)
    }

    /// Strictly borrow the payload as UTF-8 without fallback decoding.
    pub fn utf8_strict(&self) -> std::result::Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.raw_bytes())
    }

    /// Re-decode the preserved raw bytes with an explicit encoding.
    /// Returns `(decoded_text, had_replacement_errors)`.
    pub fn decode_with(&self, encoding: TextEncoding) -> (String, bool) {
        let (text, _, had_errors) = decode_bytes(
            self.raw_bytes(),
            encoding,
            encoding == TextEncoding::Utf8,
        );
        (text, had_errors)
    }

    /// Re-decode the preserved raw bytes in place if `encoding` succeeds without replacement errors.
    /// Returns `true` if re-decoded cleanly.
    pub fn redecode_in_place(&mut self, encoding: TextEncoding) -> bool {
        if self.encoding == encoding {
            return true;
        }
        let (text, resolved, had_errors) =
            decode_bytes(self.raw_bytes(), encoding, encoding == TextEncoding::Utf8);
        if !had_errors {
            self.text = text;
            self.encoding = resolved;
            true
        } else {
            false
        }
    }
}

impl AsRef<str> for WolfString {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for WolfString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// Decode a byte slice (without trailing NUL) into `(text, resolved_encoding, had_errors)`.
pub fn decode_bytes(
    bytes: &[u8],
    requested: TextEncoding,
    file_is_utf8: bool,
) -> (String, TextEncoding, bool) {
    if bytes.is_ascii() {
        let resolved = match requested {
            TextEncoding::Auto => {
                if file_is_utf8 {
                    TextEncoding::Utf8
                } else {
                    TextEncoding::Cp932
                }
            }
            explicit => explicit,
        };
        let text = String::from_utf8(bytes.to_vec()).expect("ASCII is always valid UTF-8");
        return (text, resolved, false);
    }

    match requested {
        TextEncoding::Utf8 => decode_utf8(bytes),
        TextEncoding::Cp932 => decode_legacy(bytes, TextEncoding::Cp932),
        TextEncoding::Gbk => decode_legacy(bytes, TextEncoding::Gbk),
        TextEncoding::Big5 => decode_legacy(bytes, TextEncoding::Big5),
        TextEncoding::Auto => {
            if file_is_utf8 {
                if let Ok(s) = std::str::from_utf8(bytes) {
                    return (s.to_owned(), TextEncoding::Utf8, false);
                }
                // Fallback for migrated 3.x projects containing stray CP932 comments/names.
                let (cp932_text, _, cp932_err) = decode_legacy(bytes, TextEncoding::Cp932);
                if !cp932_err {
                    return (cp932_text, TextEncoding::Cp932, false);
                }
                decode_utf8(bytes)
            } else {
                // WOLF 2.x binary files are ANSI/MBCS (CP932 default on JP Windows,
                // or GBK/Big5 on localized games). Never try UTF-8 before legacy MBCS
                // on a single short string, because 2-byte GBK sequences (e.g. 0xC3 0xBB)
                // can collide with valid 2-byte UTF-8 Latin-1 sequences.
                let (cp932_text, _, cp932_err) = decode_legacy(bytes, TextEncoding::Cp932);
                if !cp932_err && !looks_like_misdecoded_cp932(&cp932_text) {
                    return (cp932_text, TextEncoding::Cp932, false);
                }
                let best = detect_legacy_encoding(&[bytes]);
                if best != TextEncoding::Cp932 {
                    let (text, enc, err) = decode_legacy(bytes, best);
                    if !err {
                        return (text, enc, false);
                    }
                }
                if !cp932_err {
                    return (cp932_text, TextEncoding::Cp932, false);
                }
                if let Ok(s) = std::str::from_utf8(bytes) {
                    return (s.to_owned(), TextEncoding::Utf8, false);
                }
                (cp932_text, TextEncoding::Cp932, true)
            }
        }
    }
}

/// Detect the most likely legacy MBCS encoding (`Cp932`, `Gbk`, or `Big5`) across one or more
/// raw byte samples from a WOLF 2.x file or `Game.ini`.
pub fn detect_legacy_encoding(samples: &[&[u8]]) -> TextEncoding {
    detect_best_legacy_from(
        &[TextEncoding::Cp932, TextEncoding::Gbk, TextEncoding::Big5],
        samples,
    )
}

fn detect_best_legacy_from(candidates: &[TextEncoding], samples: &[&[u8]]) -> TextEncoding {
    let mut best_encoding = candidates.first().copied().unwrap_or(TextEncoding::Cp932);
    let mut best_score = i64::MIN;

    for &candidate in candidates {
        let mut score: i64 = 0;
        for &sample in samples {
            if sample.is_ascii() {
                continue;
            }
            let (decoded, _, had_errors) = decode_legacy(sample, candidate);
            if had_errors {
                score -= 200;
            }
            score += score_decoded_text(&decoded, candidate);
            score += score_raw_mbcs_bytes(sample, candidate);
        }
        if score > best_score {
            best_score = score;
            best_encoding = candidate;
        }
    }

    best_encoding
}

/// File-level GBK vs Big5 consistency pass for legacy (non-UTF-8) WOLF 2.x files parsed under
/// `TextEncoding::Auto`.
///
/// Localized WOLF 2.x files routinely mix original Japanese CP932 system/event names with
/// translated Chinese (either Simplified GBK or Traditional Big5), but never mix GBK and Big5
/// in the same file. This pass leaves `Cp932` and ASCII strings untouched while resolving any
/// short ambiguous Chinese strings to the file's dominant Chinese codepage (`Gbk` or `Big5`).
pub fn harmonize_legacy_cjk<'a>(strings: impl IntoIterator<Item = &'a mut WolfString>) {
    let cjk_strings: Vec<&'a mut WolfString> = strings
        .into_iter()
        .filter(|ws| {
            !ws.raw_bytes().is_ascii()
                && matches!(ws.encoding, TextEncoding::Gbk | TextEncoding::Big5)
        })
        .collect();
    if cjk_strings.len() < 2 {
        return;
    }
    let has_gbk = cjk_strings.iter().any(|ws| ws.encoding == TextEncoding::Gbk);
    let has_big5 = cjk_strings
        .iter()
        .any(|ws| ws.encoding == TextEncoding::Big5);
    if !(has_gbk && has_big5) {
        return;
    }
    let samples: Vec<&[u8]> = cjk_strings.iter().map(|ws| ws.raw_bytes()).collect();
    let winner = detect_best_legacy_from(&[TextEncoding::Gbk, TextEncoding::Big5], &samples);
    for ws in cjk_strings {
        if ws.encoding != winner {
            let (candidate_text, had_errors) = ws.decode_with(winner);
            let has_pua = candidate_text
                .chars()
                .any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c));
            if !had_errors && !has_pua {
                ws.text = candidate_text;
                ws.encoding = winner;
            }
        }
    }
}

/// Decode plain-text bytes (such as `Game.ini`) where there is no binary UTF-8 header byte.
pub fn decode_text_document(bytes: &[u8], requested: TextEncoding) -> (String, TextEncoding) {
    if let Some(stripped) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let (text, _, _) = decode_utf8(stripped);
        return (text, TextEncoding::Utf8);
    }

    match requested {
        TextEncoding::Utf8 => {
            let (text, _, _) = decode_utf8(bytes);
            (text, TextEncoding::Utf8)
        }
        TextEncoding::Cp932 | TextEncoding::Gbk | TextEncoding::Big5 => {
            let (text, enc, _) = decode_legacy(bytes, requested);
            (text, enc)
        }
        TextEncoding::Auto => {
            if let Ok(s) = std::str::from_utf8(bytes) {
                return (s.to_owned(), TextEncoding::Utf8);
            }
            let detected = detect_legacy_encoding(&[bytes]);
            let (text, enc, _) = decode_legacy(bytes, detected);
            (text, enc)
        }
    }
}

fn decode_utf8(bytes: &[u8]) -> (String, TextEncoding, bool) {
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_owned(), TextEncoding::Utf8, false),
        Err(_) => (
            String::from_utf8_lossy(bytes).into_owned(),
            TextEncoding::Utf8,
            true,
        ),
    }
}

fn decode_legacy(bytes: &[u8], encoding: TextEncoding) -> (String, TextEncoding, bool) {
    let decoder = match encoding {
        TextEncoding::Cp932 => SHIFT_JIS,
        TextEncoding::Gbk => GBK,
        TextEncoding::Big5 => BIG5,
        TextEncoding::Utf8 | TextEncoding::Auto => return decode_utf8(bytes),
    };
    let (cow, had_errors) = decoder.decode_without_bom_handling(bytes);
    (cow.into_owned(), encoding, had_errors)
}

fn looks_like_misdecoded_cp932(text: &str) -> bool {
    let mut halfwidth_punct = 0usize;
    let mut halfwidth_kana = 0usize;
    let mut fullwidth_kana = 0usize;
    let mut non_ascii = 0usize;

    for ch in text.chars() {
        if ch.is_ascii() {
            continue;
        }
        non_ascii += 1;
        match ch {
            '\u{E000}'..='\u{F8FF}' | '\u{F900}'..='\u{FAFF}' => return true,
            '\u{FF61}'..='\u{FF65}' => {
                // Halfwidth CJK punctuation (`｡｢｣､･`, raw bytes 0xA1..0xA5) is a telltale sign
                // of GBK/Big5 punctuation or kana bytes being misread as single-byte CP932.
                halfwidth_punct += 1;
            }
            '\u{FF66}'..='\u{FF9F}' => {
                halfwidth_kana += 1;
            }
            '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' => {
                fullwidth_kana += 1;
            }
            _ => {}
        }
    }

    if halfwidth_punct > 0 && fullwidth_kana == 0 {
        return true;
    }
    non_ascii >= 2 && (halfwidth_kana + halfwidth_punct) * 2 >= non_ascii && fullwidth_kana == 0
}

fn score_decoded_text(text: &str, candidate: TextEncoding) -> i64 {
    let mut score: i64 = 0;
    let mut halfwidth_punct: i64 = 0;
    let mut halfwidth_kana: i64 = 0;
    let mut valid_jp_hw_markers: i64 = 0;
    let mut fullwidth_kana: i64 = 0;
    let mut cjk_ideographs: i64 = 0;
    let mut prev_hw_kana = false;

    for ch in text.chars() {
        if ch.is_ascii() {
            prev_hw_kana = false;
            if ch.is_control() && !matches!(ch, '\t' | '\n' | '\r') {
                score -= 50;
            }
            continue;
        }
        match ch {
            '\u{FFFD}' => {
                score -= 500;
                prev_hw_kana = false;
            }
            '\u{E000}'..='\u{F8FF}' => {
                // Private Use Area characters are a strong sign of wrong codepage.
                score -= 200;
                prev_hw_kana = false;
            }
            '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' => {
                // Hiragana & Katakana: native to CP932 AND also encoded in GBK (0xA4xx/0xA5xx)
                // for JP asset names/credits in GBK-localized WOLF 2.x games. Scoring GBK kana
                // above generic CJK prevents Big5 from turning `アイテム`/`バット` into random Hanzi.
                fullwidth_kana += 1;
                score += match candidate {
                    TextEncoding::Cp932 => 14,
                    TextEncoding::Gbk => 10,
                    _ => 4,
                };
                prev_hw_kana = false;
            }
            '\u{4E00}'..='\u{9FFF}' => {
                cjk_ideographs += 1;
                score += 8;
                prev_hw_kana = false;
            }
            // Core CJK prose & fullwidth sentence punctuation (`　、。，．：；？！（）－「」『』《》…—‘’“”·`).
            // Excludes `U+301E` (`〞`) and rare fullwidth ASCII (`＃`, etc.) which are classic
            // Big5 mis-decodes of GBK `—` (`0xA1 0xAA`) and `…` (`0xA1 0xAD`).
            '\u{3000}'..='\u{301D}'
            | '\u{301F}'..='\u{303F}'
            | '\u{2014}'
            | '\u{2018}'..='\u{201D}'
            | '\u{2026}'
            | '\u{00B7}' => {
                score += 8;
                prev_hw_kana = false;
            }
            '\u{FF01}'
            | '\u{FF08}'
            | '\u{FF09}'
            | '\u{FF0C}'
            | '\u{FF0D}'
            | '\u{FF0E}'
            | '\u{FF10}'..='\u{FF1B}'
            | '\u{FF1F}'
            | '\u{FF21}'..='\u{FF3A}'
            | '\u{FF41}'..='\u{FF5A}' => {
                score += 7;
                prev_hw_kana = false;
            }
            '\u{FF02}'..='\u{FF5E}' => {
                score += 1;
                prev_hw_kana = false;
            }
            // Strong cross-codepage mojibake indicators:
            // - Bopomofo (`ㄐ..ㄩ`) & tone marks (`ˋ` etc.) from Big5 reading GBK `！`/`：`/`？`
            // - Small/Vertical form variants (`﹛`/`﹜`/`﹚`/`︗`) from GBK<->Big5 mismatch
            // - `U+301E` (`〞`) from Big5 reading GBK em-dash `—`
            '\u{3105}'..='\u{312F}' => {
                score -= 24;
                prev_hw_kana = false;
            }
            '\u{02C7}' | '\u{02CA}' | '\u{02CB}' | '\u{02D9}' => {
                score -= 20;
                prev_hw_kana = false;
            }
            '\u{FE10}'..='\u{FE19}' | '\u{FE30}'..='\u{FE6B}' => {
                score -= 16;
                prev_hw_kana = false;
            }
            '\u{301E}' => {
                score -= 8;
                prev_hw_kana = false;
            }
            '\u{FF61}'..='\u{FF65}' => {
                halfwidth_punct += 1;
                score -= 18;
                prev_hw_kana = false;
            }
            '\u{FF66}'..='\u{FF9F}' => {
                halfwidth_kana += 1;
                if matches!(ch, '\u{FF70}' | '\u{FF9E}' | '\u{FF9F}') && prev_hw_kana {
                    valid_jp_hw_markers += 1;
                }
                prev_hw_kana = !matches!(ch, '\u{FF9E}' | '\u{FF9F}');
                score -= 3;
            }
            // Common game UI symbols (`★☆○●◎◇□■△▲▽▼→←↑↓♪※`) stay mildly positive, while
            // Greek/Cyrillic/Math/Box-drawing/Enclosed-alnum (`⊿Τ╰⑤⒃⒈⌒`) indicate GBK<->Big5 noise.
            '★' | '☆' | '○' | '●' | '◎' | '◇' | '□' | '■' | '△' | '▲' | '▽' | '▼' | '→' | '←'
            | '↑' | '↓' | '♪' | '※' => {
                score += 2;
                prev_hw_kana = false;
            }
            '\u{0370}'..='\u{04FF}' | '\u{2200}'..='\u{257F}' => {
                score -= 8;
                prev_hw_kana = false;
            }
            c if c.is_control() => {
                score -= 50;
                prev_hw_kana = false;
            }
            _ => {
                score += 1;
                prev_hw_kana = false;
            }
        }
    }

    if candidate == TextEncoding::Cp932 && halfwidth_kana > 0 && fullwidth_kana == 0 {
        // Only grant a mild offset for real JP halfwidth katakana when paired with common
        // CP932 kanji (never pure GB2312 byte pairs like `吉野` -> `ｼｪﾒｰ` or `无法` -> `ﾎﾞｷｨ`).
        if valid_jp_hw_markers > 0 && halfwidth_punct == 0 && cjk_ideographs >= 2 {
            score += valid_jp_hw_markers * 4;
        } else {
            score -= halfwidth_kana * 6;
        }
    }
    if candidate != TextEncoding::Cp932 && cjk_ideographs > 0 && fullwidth_kana == 0 {
        score += 2;
    }

    score
}

/// Score raw multi-byte lead/trail byte distributions against standard CP932, GB2312/GBK,
/// and Big5 Level 1/2 codepage geometry.
fn score_raw_mbcs_bytes(bytes: &[u8], candidate: TextEncoding) -> i64 {
    let mut score: i64 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            i += 1;
            continue;
        }
        match candidate {
            TextEncoding::Cp932 => {
                if (0xA1..=0xDF).contains(&b0) {
                    // Single-byte halfwidth katakana (common false hit on GBK/Big5 bytes).
                    score -= 4;
                    i += 1;
                } else if ((0x81..=0x9F).contains(&b0) || (0xE0..=0xFC).contains(&b0))
                    && i + 1 < bytes.len()
                {
                    let b1 = bytes[i + 1];
                    if (0x40..=0x7E).contains(&b1) || (0x80..=0xFC).contains(&b1) {
                        if (0x81..=0x84).contains(&b0) || (0x88..=0x98).contains(&b0) {
                            score += 6;
                        } else {
                            score += 1;
                        }
                        i += 2;
                    } else {
                        score -= 40;
                        i += 1;
                    }
                } else {
                    score -= 40;
                    i += 1;
                }
            }
            TextEncoding::Gbk => {
                if (0x81..=0xFE).contains(&b0) && i + 1 < bytes.len() {
                    let b1 = bytes[i + 1];
                    if ((0xA1..=0xA9).contains(&b0) || (0xB0..=0xF7).contains(&b0))
                        && (0xA1..=0xFE).contains(&b1)
                    {
                        // Standard GB2312 common Simplified Chinese & punctuation plane.
                        score += 10;
                        i += 2;
                    } else if (0x40..=0x7E).contains(&b1) || (0x80..=0xFE).contains(&b1) {
                        // Rare GBK/3 or GBK/4 extension plane (0x81..=0xA0 lead bytes or
                        // 0x40..=0x7E trail bytes: frequent false hit on CP932/Big5).
                        score -= 14;
                        i += 2;
                    } else {
                        score -= 40;
                        i += 1;
                    }
                } else {
                    score -= 40;
                    i += 1;
                }
            }
            TextEncoding::Big5 => {
                if (0xA1..=0xF9).contains(&b0) && i + 1 < bytes.len() {
                    let b1 = bytes[i + 1];
                    let valid_trail = (0x40..=0x7E).contains(&b1) || (0xA1..=0xFE).contains(&b1);
                    if valid_trail {
                        if (0xA1..=0xC6).contains(&b0) {
                            // Big5 Level 1 common Traditional Chinese & punctuation.
                            score += 10;
                        } else if (0xC9..=0xF9).contains(&b0) {
                            // Big5 Level 2 less common Traditional Chinese.
                            score += 2;
                        } else {
                            score -= 10;
                        }
                        i += 2;
                    } else {
                        score -= 40;
                        i += 1;
                    }
                } else {
                    score -= 40;
                    i += 1;
                }
            }
            TextEncoding::Utf8 | TextEncoding::Auto => {
                i += 1;
            }
        }
    }
    score
}
