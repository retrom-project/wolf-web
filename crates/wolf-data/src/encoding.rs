mod cp1252;

use std::fmt;

use encoding_rs::{BIG5, GBK, SHIFT_JIS, UTF_16BE, UTF_16LE, WINDOWS_1252};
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
    /// Windows-1252 Western European (English WOLF 2.x titles using curly quotes/dashes, `#79`).
    Cp1252,
}

impl TextEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Utf8 => "utf-8",
            Self::Cp932 => "cp932",
            Self::Gbk => "gbk",
            Self::Big5 => "big5",
            Self::Cp1252 => "cp1252",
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
    pub fn from_raw(raw: Vec<u8>, span: Span, requested: TextEncoding, file_is_utf8: bool) -> Self {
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
    pub fn utf8_strict(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.raw_bytes())
    }

    /// Re-decode the preserved raw bytes with an explicit encoding.
    /// Returns `(decoded_text, had_replacement_errors)`.
    pub fn decode_with(&self, encoding: TextEncoding) -> (String, bool) {
        let (text, _, had_errors) =
            decode_bytes(self.raw_bytes(), encoding, encoding == TextEncoding::Utf8);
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
        let text = String::from_utf8_lossy(bytes).into_owned();
        return (text, resolved, false);
    }

    match requested {
        TextEncoding::Utf8 => decode_utf8(bytes),
        TextEncoding::Cp932 => decode_legacy(bytes, TextEncoding::Cp932),
        TextEncoding::Gbk => decode_legacy(bytes, TextEncoding::Gbk),
        TextEncoding::Big5 => decode_legacy(bytes, TextEncoding::Big5),
        TextEncoding::Cp1252 => decode_legacy(bytes, TextEncoding::Cp1252),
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
                if let Some(mixed) = decode_legacy_with_img_escapes(bytes) {
                    return mixed;
                }
                decode_legacy_auto_plain(bytes)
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

/// File-level legacy encoding consistency pass for non-UTF-8 WOLF 2.x files parsed under
/// `TextEncoding::Auto` (`#73`).
///
/// Localized WOLF 2.x files routinely mix original Japanese CP932 system/event names with
/// translated Chinese (either Simplified GBK or Traditional Big5), but never mix GBK and Big5
/// in the same file. This pass:
/// 1. Resolves mixed GBK/Big5 strings to the file's dominant Chinese codepage (`Gbk` or `Big5`).
/// 2. When a file has a clear dominant Chinese codepage (`Gbk` or `Big5`), re-evaluates short
///    kana-less `Cp932` strings containing halfwidth katakana or JIS-L2 lead bytes (`0xE0..=0xFC`)
///    and upgrades them to the file's Chinese codepage when it decodes cleanly with a strictly
///    higher score (rescuing short translated names such as Big5 `艾菲娜` -> CP932 `ｦ羞皸R`).
pub fn harmonize_legacy_cjk<'a>(strings: impl IntoIterator<Item = &'a mut WolfString>) {
    harmonize_legacy_cjk_with_hint(strings, None);
}

/// File-level legacy encoding consistency pass with an optional project-wide Chinese codepage
/// hint (`Some(TextEncoding::Gbk)` or `Some(TextEncoding::Big5)`).
///
/// When a project-wide hint is supplied, even a file containing only one non-ASCII string (such as
/// a title bootstrap map calling `op=300` `"タイトル_ゲーム開始"`) harmonizes to the project's
/// dominant Chinese codepage instead of remaining mis-decoded as the competing CJK codepage.
pub fn harmonize_legacy_cjk_with_hint<'a>(
    strings: impl IntoIterator<Item = &'a mut WolfString>,
    cjk_hint: Option<TextEncoding>,
) {
    let project_hint = match cjk_hint {
        Some(enc @ (TextEncoding::Gbk | TextEncoding::Big5)) => Some(enc),
        _ => None,
    };
    let mut all_non_ascii: Vec<&'a mut WolfString> = strings
        .into_iter()
        .filter(|ws| !ws.raw_bytes().is_ascii())
        .collect();
    if all_non_ascii.is_empty() || (project_hint.is_none() && all_non_ascii.len() < 2) {
        return;
    }
    let gbk_count = all_non_ascii
        .iter()
        .filter(|ws| ws.encoding == TextEncoding::Gbk)
        .count();
    let big5_count = all_non_ascii
        .iter()
        .filter(|ws| ws.encoding == TextEncoding::Big5)
        .count();
    if project_hint.is_none() && gbk_count == 0 && big5_count == 0 {
        return;
    }

    let winner = if let Some(hint) = project_hint {
        hint
    } else if gbk_count > 0 && big5_count > 0 {
        let samples: Vec<&[u8]> = all_non_ascii
            .iter()
            .filter(|ws| matches!(ws.encoding, TextEncoding::Gbk | TextEncoding::Big5))
            .map(|ws| ws.raw_bytes())
            .collect();
        detect_best_legacy_from(&[TextEncoding::Gbk, TextEncoding::Big5], &samples)
    } else if big5_count > 0 {
        TextEncoding::Big5
    } else {
        TextEncoding::Gbk
    };

    let dominant_cjk_count = gbk_count + big5_count;
    for ws in &mut all_non_ascii {
        if matches!(ws.encoding, TextEncoding::Gbk | TextEncoding::Big5) && ws.encoding != winner {
            let (candidate_text, had_errors) = decode_for_harmonize(ws.raw_bytes(), winner);
            let has_pua = candidate_text
                .chars()
                .any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c));
            if !had_errors && !has_pua {
                ws.text = candidate_text;
                ws.encoding = winner;
            }
        } else if ws.encoding == TextEncoding::Cp932
            && (dominant_cjk_count >= 2 || project_hint.is_some())
            && should_rescue_short_cjk_as_dominant(ws.raw_bytes(), &ws.text, winner)
        {
            let (candidate_text, had_errors) = decode_for_harmonize(ws.raw_bytes(), winner);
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

/// Detect the dominant Chinese legacy codepage (`Some(Gbk)` or `Some(Big5)`) across a collection
/// of already-parsed [`WolfString`]s from a non-UTF-8 WOLF 2.x project.
///
/// Returns `None` when the samples contain no GBK/Big5 strings (e.g. a pure Japanese CP932 game).
pub fn detect_dominant_cjk_hint<'a>(
    strings: impl IntoIterator<Item = &'a WolfString>,
) -> Option<TextEncoding> {
    let mut gbk_count = 0usize;
    let mut big5_count = 0usize;
    let mut samples: Vec<&'a [u8]> = Vec::new();
    for ws in strings {
        if ws.raw_bytes().is_ascii() {
            continue;
        }
        match ws.encoding {
            TextEncoding::Gbk => {
                gbk_count += 1;
                if samples.len() < 256 {
                    samples.push(ws.raw_bytes());
                }
            }
            TextEncoding::Big5 => {
                big5_count += 1;
                if samples.len() < 256 {
                    samples.push(ws.raw_bytes());
                }
            }
            _ => {}
        }
    }
    if gbk_count == 0 && big5_count == 0 {
        return None;
    }
    if gbk_count > 0 && big5_count > 0 {
        Some(detect_best_legacy_from(
            &[TextEncoding::Gbk, TextEncoding::Big5],
            &samples,
        ))
    } else if big5_count > 0 {
        Some(TextEncoding::Big5)
    } else {
        Some(TextEncoding::Gbk)
    }
}

fn should_rescue_short_cjk_as_dominant(
    raw: &[u8],
    cp932_text: &str,
    dominant: TextEncoding,
) -> bool {
    let fullwidth_kana = cp932_text
        .chars()
        .filter(|&c| matches!(c, '\u{3040}'..='\u{309F}' | '\u{30A1}'..='\u{30FA}'))
        .count();
    let halfwidth_kana = cp932_text
        .chars()
        .filter(|&c| matches!(c, '\u{FF61}'..='\u{FF9F}'))
        .count();
    // Preserve genuine Japanese fullwidth-kana strings, but allow rescue when CP932 decoding
    // produces predominantly halfwidth-katakana mojibake with an incidental hiragana collision
    // (e.g. GBK `"装備のタイプ"` -> CP932 `"ﾗｰゆ､ﾎ･ｿ･､･ﾗ"`).
    if fullwidth_kana > 0 && halfwidth_kana <= fullwidth_kana {
        return false;
    }
    let has_suspicious_cp932 =
        halfwidth_kana > 0 || raw.iter().any(|&b| (0xE0..=0xFC).contains(&b));
    if !has_suspicious_cp932 {
        return false;
    }
    let (cand_text, _, had_errors) = decode_legacy(raw, dominant);
    if had_errors
        || cand_text
            .chars()
            .any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c))
    {
        return false;
    }
    let cp932_score = score_decoded_text(cp932_text, TextEncoding::Cp932)
        + score_raw_mbcs_bytes(raw, TextEncoding::Cp932);
    let cand_score = score_decoded_text(&cand_text, dominant) + score_raw_mbcs_bytes(raw, dominant);
    cand_score >= cp932_score + 8
}

/// Decode plain-text bytes (such as `Game.ini`) where there is no binary UTF-8 header byte.
pub fn decode_text_document(bytes: &[u8], requested: TextEncoding) -> (String, TextEncoding) {
    if let Some(stripped) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let (text, _, _) = decode_utf8(stripped);
        return (text, TextEncoding::Utf8);
    }
    if let Some(stripped) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (decoded, _) = UTF_16LE.decode_without_bom_handling(stripped);
        return (decoded.into_owned(), TextEncoding::Utf8);
    }
    if let Some(stripped) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (decoded, _) = UTF_16BE.decode_without_bom_handling(stripped);
        return (decoded.into_owned(), TextEncoding::Utf8);
    }

    match requested {
        TextEncoding::Utf8 => {
            let (text, _, _) = decode_utf8(bytes);
            (text, TextEncoding::Utf8)
        }
        TextEncoding::Cp932 | TextEncoding::Gbk | TextEncoding::Big5 | TextEncoding::Cp1252 => {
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

/// Encodes a UTF-8 string into Shift-JIS / CP932 bytes for WOLF `op=122 0x600` encoding mode `2` (#101).
pub fn encode_cp932(text: &str) -> Vec<u8> {
    SHIFT_JIS.encode(text).0.into_owned()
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
        TextEncoding::Cp1252 => WINDOWS_1252,
        TextEncoding::Utf8 | TextEncoding::Auto => return decode_utf8(bytes),
    };
    let (cow, had_errors) = decoder.decode_without_bom_handling(bytes);
    (cow.into_owned(), encoding, had_errors)
}

fn decode_legacy_auto_plain(bytes: &[u8]) -> (String, TextEncoding, bool) {
    let (cp932_text, _, cp932_err) = decode_legacy(bytes, TextEncoding::Cp932);
    if cp1252::looks_like_cp1252_english(bytes, cp932_err) {
        return decode_legacy(bytes, TextEncoding::Cp1252);
    }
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
    if let Some((text, enc)) = try_decode_truncated_cjk(bytes, &cp932_text) {
        return (text, enc, false);
    }
    if !cp932_err {
        return (cp932_text, TextEncoding::Cp932, false);
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_owned(), TextEncoding::Utf8, false);
    }
    (cp932_text, TextEncoding::Cp932, true)
}

/// Split a WOLF 2.x rich-text byte slice into `(is_img_inner, slice)` segments when
/// non-ASCII bytes appear BOTH inside an `\img[...]` path escape and outside it.
///
/// Localized WOLF 2.x games commonly keep original Japanese CP932 asset paths inside
/// `\img[Icon/トロフィー.png]` while translating the surrounding visible text to GBK/Big5.
fn split_img_escape_segments(bytes: &[u8]) -> Option<Vec<(bool, &[u8])>> {
    let mut segments: Vec<(bool, &[u8])> = Vec::new();
    let mut has_non_ascii_img = false;
    let mut has_non_ascii_outside = false;
    let mut seg_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if i + 5 <= bytes.len()
            && bytes[i] == b'\\'
            && bytes[i + 1].eq_ignore_ascii_case(&b'i')
            && bytes[i + 2].eq_ignore_ascii_case(&b'm')
            && bytes[i + 3].eq_ignore_ascii_case(&b'g')
            && bytes[i + 4] == b'['
        {
            let inner_start = i + 5;
            let mut j = inner_start;
            let mut depth = 1usize;
            while j < bytes.len() && depth > 0 {
                let b = bytes[j];
                if ((0x81..=0x9F).contains(&b) || (0xE0..=0xFC).contains(&b)) && j + 1 < bytes.len()
                {
                    // Skip 2-byte MBCS character so Shift-JIS trail bytes like `0x5B` (`ー`)
                    // or `0x5D` never alter bracket depth.
                    j += 2;
                    continue;
                }
                if (0xA1..=0xDF).contains(&b) && j + 1 < bytes.len() && bytes[j + 1] >= 0xA1 {
                    j += 2;
                    continue;
                }
                match b {
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                let inner_end = j - 1;
                let outside = &bytes[seg_start..inner_start];
                if !outside.is_ascii() {
                    has_non_ascii_outside = true;
                }
                segments.push((false, outside));
                let inner = &bytes[inner_start..inner_end];
                if !inner.is_ascii() {
                    has_non_ascii_img = true;
                }
                segments.push((true, inner));
                seg_start = inner_end;
                i = j;
                continue;
            }
        }
        let b = bytes[i];
        let is_mbcs_pair = i + 1 < bytes.len()
            && ((0x81..=0x9F).contains(&b)
                || (0xE0..=0xFC).contains(&b)
                || ((0xA1..=0xFE).contains(&b) && bytes[i + 1] >= 0xA1));
        if is_mbcs_pair {
            i += 2;
        } else {
            i += 1;
        }
    }

    if seg_start < bytes.len() {
        let tail = &bytes[seg_start..];
        if !tail.is_ascii() {
            has_non_ascii_outside = true;
        }
        segments.push((false, tail));
    }

    if has_non_ascii_img && has_non_ascii_outside {
        Some(segments)
    } else {
        None
    }
}

fn decode_legacy_with_img_escapes(bytes: &[u8]) -> Option<(String, TextEncoding, bool)> {
    let segments = split_img_escape_segments(bytes)?;
    let outside_samples: Vec<&[u8]> = segments
        .iter()
        .filter_map(|&(is_img, seg)| (!is_img && !seg.is_ascii()).then_some(seg))
        .collect();
    let mut outside_joined = Vec::new();
    for seg in &outside_samples {
        if !outside_joined.is_empty() {
            outside_joined.push(b' ');
        }
        outside_joined.extend_from_slice(seg);
    }
    let (_, outside_enc, _) = decode_legacy_auto_plain(&outside_joined);

    let mut out = String::with_capacity(bytes.len());
    let mut had_any_errors = false;
    for (is_img, seg) in segments {
        if seg.is_ascii() {
            out.push_str(&String::from_utf8_lossy(seg));
        } else if is_img {
            let (decoded, _, err) = decode_legacy_auto_plain(seg);
            had_any_errors |= err;
            out.push_str(&decoded);
        } else {
            let (decoded, _, err) = decode_legacy_segment_with_fallback(seg, outside_enc);
            had_any_errors |= err;
            out.push_str(&decoded);
        }
    }
    Some((out, outside_enc, had_any_errors))
}

fn decode_legacy_segment_with_fallback(
    seg: &[u8],
    encoding: TextEncoding,
) -> (String, TextEncoding, bool) {
    let (decoded, enc, err) = decode_legacy(seg, encoding);
    if !err {
        return (decoded, enc, false);
    }
    if matches!(encoding, TextEncoding::Gbk | TextEncoding::Big5) {
        let (cp932_text, _, _) = decode_legacy(seg, TextEncoding::Cp932);
        if let Some((repaired, repaired_enc)) = try_decode_truncated_cjk(seg, &cp932_text) {
            return (repaired, repaired_enc, false);
        }
    }
    (decoded, enc, err)
}

fn decode_for_harmonize(bytes: &[u8], winner: TextEncoding) -> (String, bool) {
    if let Some(segments) = split_img_escape_segments(bytes) {
        let mut out = String::with_capacity(bytes.len());
        let mut had_errors = false;
        for (is_img, seg) in segments {
            if seg.is_ascii() {
                out.push_str(&String::from_utf8_lossy(seg));
            } else if is_img {
                let (decoded, _, err) = decode_legacy_auto_plain(seg);
                had_errors |= err;
                out.push_str(&decoded);
            } else {
                let (decoded, _, err) = decode_legacy_segment_with_fallback(seg, winner);
                had_errors |= err;
                out.push_str(&decoded);
            }
        }
        return (out, had_errors);
    }
    let (text, _, had_errors) = decode_bytes(bytes, winner, winner == TextEncoding::Utf8);
    (text, had_errors)
}

/// Repair localized GBK/Big5 strings where an in-place translation tool sliced a 2-byte
/// character in half at a fixed byte boundary (leaving 1-2 dangling lead bytes at EOF or
/// immediately before ASCII). Windows CP936/CP950 silently skips such trailing lead bytes
/// rather than falling back to CP932 halfwidth-katakana mojibake.
fn try_decode_truncated_cjk(bytes: &[u8], cp932_text: &str) -> Option<(String, TextEncoding)> {
    let cp932_has_high_or_corrupt = bytes.iter().any(|&b| b >= 0xE0)
        || cp932_text.chars().any(|c| {
            ('\u{E000}'..='\u{F8FF}').contains(&c) || ('\u{FF61}'..='\u{FF65}').contains(&c)
        });
    let cp932_has_jp_hw_markers = cp932_text
        .chars()
        .any(|c| matches!(c, '\u{FF70}' | '\u{FF9E}' | '\u{FF9F}'));
    let cp932_score = score_decoded_text(cp932_text, TextEncoding::Cp932)
        + score_raw_mbcs_bytes(bytes, TextEncoding::Cp932);

    let mut best: Option<(String, TextEncoding, i64)> = None;
    for candidate in [TextEncoding::Gbk, TextEncoding::Big5] {
        let Some((repaired, valid_pairs, dropped)) =
            strip_dangling_cjk_lead_bytes(bytes, candidate)
        else {
            continue;
        };
        if dropped == 0 || dropped > 2 || valid_pairs < 2 || dropped > valid_pairs {
            continue;
        }
        if !cp932_has_high_or_corrupt && (valid_pairs < 3 || cp932_has_jp_hw_markers) {
            continue;
        }
        let (decoded, _, had_errors) = decode_legacy(&repaired, candidate);
        if had_errors
            || decoded
                .chars()
                .any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c))
        {
            continue;
        }
        let cand_score =
            score_decoded_text(&decoded, candidate) + score_raw_mbcs_bytes(&repaired, candidate);
        if cand_score >= cp932_score + 15 && best.as_ref().is_none_or(|(_, _, s)| cand_score > *s) {
            best = Some((decoded, candidate, cand_score));
        }
    }

    best.map(|(text, enc, _)| (text, enc))
}

/// Scan `bytes` as strict 2-byte GB2312/Big5-L1 pairs, dropping at most a small number of
/// dangling lead bytes that sit at EOF or immediately before an ASCII control/digit/symbol
/// byte (`< 0x40`). Returns `None` if any non-ASCII pair falls outside the common plane or
/// fails to match a clean dangling-lead pattern.
fn strip_dangling_cjk_lead_bytes(
    bytes: &[u8],
    encoding: TextEncoding,
) -> Option<(Vec<u8>, usize, usize)> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut valid_pairs = 0usize;
    let mut dropped = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            out.push(b0);
            i += 1;
            continue;
        }
        let is_common_lead = match encoding {
            TextEncoding::Gbk => (0xA1..=0xA9).contains(&b0) || (0xB0..=0xF7).contains(&b0),
            TextEncoding::Big5 => (0xA1..=0xC6).contains(&b0),
            _ => return None,
        };
        if !is_common_lead {
            return None;
        }
        if i + 1 < bytes.len() {
            let b1 = bytes[i + 1];
            let is_common_trail = match encoding {
                TextEncoding::Gbk => (0xA1..=0xFE).contains(&b1),
                TextEncoding::Big5 => (0x40..=0x7E).contains(&b1) || (0xA1..=0xFE).contains(&b1),
                _ => false,
            };
            if is_common_trail {
                out.push(b0);
                out.push(b1);
                valid_pairs += 1;
                i += 2;
                continue;
            }
            if b1 < 0x40 {
                // Dangling lead byte immediately before ASCII (e.g. truncated word + digit `'2'`).
                dropped += 1;
                i += 1;
                continue;
            }
            return None;
        }
        // Dangling lead byte at EOF.
        dropped += 1;
        i += 1;
    }

    Some((out, valid_pairs, dropped))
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
            '\u{3040}'..='\u{309F}' | '\u{30A1}'..='\u{30FA}' => {
                // Only count actual Hiragana and Katakana letters, excluding punctuation
                // and iteration marks (`゠・ーヽヾヿ`, e.g. CP932 `ヾ` = 0x81 0x53 which
                // collides with GBK `丼`).
                fullwidth_kana += 1;
            }
            _ => {}
        }
    }

    if (halfwidth_punct > 0 || halfwidth_kana > 0) && fullwidth_kana == 0 {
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
            // `U+301E` (`〞`) and Greek/Cyrillic/Math/Box-drawing/Enclosed-alnum (`⊿Τ╰⑤⒃⒈⌒`)
            // indicate GBK<->Big5 noise.
            '★' | '☆' | '○' | '●' | '◎' | '◇' | '□' | '■' | '△' | '▲' | '▽' | '▼' | '→' | '←'
            | '↑' | '↓' | '♪' | '※' => {
                score += 2;
                prev_hw_kana = false;
            }
            '\u{301E}' | '\u{0370}'..='\u{04FF}' | '\u{2200}'..='\u{257F}' => {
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
            TextEncoding::Utf8 | TextEncoding::Auto | TextEncoding::Cp1252 => {
                i += 1;
            }
        }
    }
    score
}
