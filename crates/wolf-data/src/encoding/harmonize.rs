//! File-level and project-wide legacy CJK encoding harmonization helpers (`#73`).

use super::{
    TextEncoding, WolfString, decode_for_harmonize, decode_legacy, detect_best_legacy_from,
    score_decoded_text, score_raw_mbcs_bytes,
};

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

/// File-level legacy encoding consistency pass with an optional project-wide CJK codepage
/// hint (`Some(TextEncoding::Cp932)`, `Some(TextEncoding::Gbk)`, or `Some(TextEncoding::Big5)`).
///
/// When a Chinese project hint (`Gbk`/`Big5`) is supplied, even a file containing only one
/// non-ASCII string (such as a title bootstrap map calling `op=300` `"タイトル_ゲーム開始"`)
/// harmonizes to the project's dominant Chinese codepage. When a Japanese project hint (`Cp932`)
/// or overwhelming file-level CP932 dominance is detected, zero-error Case-2 `Cp1252` guesses
/// (and JIS-L1-anchored halfwidth-kana `Gbk`/`Big5` false positives) demote back to `Cp932` while
/// preserving Case-1 CP1252 (`cp932_had_errors == true`) and genuine Western/Chinese titles.
pub fn harmonize_legacy_cjk_with_hint<'a>(
    strings: impl IntoIterator<Item = &'a mut WolfString>,
    cjk_hint: Option<TextEncoding>,
) {
    let project_hint = match cjk_hint {
        Some(enc @ (TextEncoding::Cp932 | TextEncoding::Gbk | TextEncoding::Big5)) => Some(enc),
        _ => None,
    };
    let mut all_non_ascii: Vec<&'a mut WolfString> = strings
        .into_iter()
        .filter(|ws| !ws.raw_bytes().is_ascii())
        .collect();
    if all_non_ascii.is_empty() || (project_hint.is_none() && all_non_ascii.len() < 2) {
        return;
    }
    let cp932_count = all_non_ascii
        .iter()
        .filter(|ws| ws.encoding == TextEncoding::Cp932)
        .count();
    let gbk_count = all_non_ascii
        .iter()
        .filter(|ws| ws.encoding == TextEncoding::Gbk)
        .count();
    let big5_count = all_non_ascii
        .iter()
        .filter(|ws| ws.encoding == TextEncoding::Big5)
        .count();
    let cp1252_count = all_non_ascii
        .iter()
        .filter(|ws| ws.encoding == TextEncoding::Cp1252)
        .count();

    let cp932_dominant = project_hint == Some(TextEncoding::Cp932)
        || (project_hint.is_none()
            && is_cp932_dominant(cp932_count, gbk_count + big5_count, cp1252_count));
    if cp932_dominant {
        demote_spurious_non_cp932(&mut all_non_ascii);
        return;
    }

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

/// Detect the dominant legacy CJK codepage (`Some(Cp932)`, `Some(Gbk)`, or `Some(Big5)`) across a
/// collection of already-parsed [`WolfString`]s from a non-UTF-8 WOLF 2.x project.
///
/// Returns `Some(Cp932)` for overwhelmingly Japanese CP932 projects (`>= 50` CP932 strings and
/// `>= 20x` both GBK+Big5 and CP1252), `Some(Gbk)`/`Some(Big5)` for localized Chinese projects,
/// and `None` for tiny pure-CP932 or non-CJK samples.
pub fn detect_dominant_cjk_hint<'a>(
    strings: impl IntoIterator<Item = &'a WolfString>,
) -> Option<TextEncoding> {
    let mut cp932_count = 0usize;
    let mut gbk_count = 0usize;
    let mut big5_count = 0usize;
    let mut cp1252_count = 0usize;
    let mut samples: Vec<&'a [u8]> = Vec::new();
    for ws in strings {
        if ws.raw_bytes().is_ascii() {
            continue;
        }
        match ws.encoding {
            TextEncoding::Cp932 => cp932_count += 1,
            TextEncoding::Cp1252 => cp1252_count += 1,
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
    if is_cp932_dominant(cp932_count, gbk_count + big5_count, cp1252_count) {
        return Some(TextEncoding::Cp932);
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

const fn is_cp932_dominant(cp932_count: usize, zh_count: usize, cp1252_count: usize) -> bool {
    cp932_count >= 50
        && cp932_count >= zh_count.saturating_mul(20)
        && cp932_count >= cp1252_count.saturating_mul(20)
}

fn demote_spurious_non_cp932(all_non_ascii: &mut [&mut WolfString]) {
    for ws in all_non_ascii {
        if ws.encoding == TextEncoding::Cp1252 {
            // Preserve Case-1 CP1252 strings where CP932 fails to decode cleanly.
            let (cp932_text, _, had_errors) = decode_legacy(ws.raw_bytes(), TextEncoding::Cp932);
            let has_pua = cp932_text
                .chars()
                .any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c));
            if !had_errors && !has_pua {
                ws.text = cp932_text;
                ws.encoding = TextEncoding::Cp932;
            }
        } else if matches!(ws.encoding, TextEncoding::Gbk | TextEncoding::Big5) {
            let raw = ws.raw_bytes();
            let (cp932_text, _, had_errors) = decode_legacy(raw, TextEncoding::Cp932);
            let has_pua_or_hw_punct = cp932_text.chars().any(|c| {
                ('\u{E000}'..='\u{F8FF}').contains(&c) || ('\u{FF61}'..='\u{FF65}').contains(&c)
            });
            if !had_errors && !has_pua_or_hw_punct && count_cp932_jis_l1_pairs(raw) >= 2 {
                ws.text = cp932_text;
                ws.encoding = TextEncoding::Cp932;
            }
        }
    }
}

/// Counts Shift-JIS JIS-L1 kanji/kana lead-byte pairs (`0x81..=0x98`, disjoint from GB2312/Big5).
fn count_cp932_jis_l1_pairs(bytes: &[u8]) -> usize {
    let mut count = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 || (0xA1..=0xDF).contains(&b0) {
            i += 1;
            continue;
        }
        if ((0x81..=0x9F).contains(&b0) || (0xE0..=0xFC).contains(&b0)) && i + 1 < bytes.len() {
            let b1 = bytes[i + 1];
            if (0x40..=0x7E).contains(&b1) || (0x80..=0xFC).contains(&b1) {
                if (0x81..=0x98).contains(&b0) {
                    count += 1;
                }
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    count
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
