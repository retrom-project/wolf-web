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
