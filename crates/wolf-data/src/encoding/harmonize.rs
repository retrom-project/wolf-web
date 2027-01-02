//! File-level and project-wide legacy CJK encoding harmonization helpers (`#73`).

use super::{
    TextEncoding, WolfString, count_cp932_jis_l1_kanji_pairs, decode_for_harmonize, decode_legacy,
    detect_best_legacy_from, score_legacy_sample,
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
/// - When a Chinese project hint (`Gbk`/`Big5`) is supplied, even a file containing only one
///   non-ASCII string (such as a title bootstrap map calling `op=300` `"タイトル_ゲーム開始"`)
///   harmonizes to the project's dominant Chinese codepage.
/// - When a Japanese project hint (`Cp932`) or overwhelming file-level CP932 dominance is
///   detected, zero-error Case-2 `Cp1252` guesses (and JIS-L1-anchored halfwidth-kana
///   `Gbk`/`Big5` false positives) demote back to `Cp932` while preserving Case-1 CP1252
///   (`cp932_had_errors == true`) and genuine Western/Chinese content.
/// - A `Cp932` project hint NEVER acts as a Chinese harmonization `winner` and NEVER overwrites
///   genuine Big5/GBK strings into Shift-JIS mojibake: whenever a file contains genuine Chinese
///   content (either a Chinese majority, or mixed CP932 + surviving Chinese strings where CP932
///   is not overwhelmingly dominant), the Chinese `winner` (`Gbk` vs `Big5`) is chosen strictly
///   from the file's own Chinese strings.
pub fn harmonize_legacy_cjk_with_hint<'a>(
    strings: impl IntoIterator<Item = &'a mut WolfString>,
    cjk_hint: Option<TextEncoding>,
) {
    let project_hint = match cjk_hint {
        Some(enc @ (TextEncoding::Cp932 | TextEncoding::Gbk | TextEncoding::Big5)) => Some(enc),
        _ => None,
    };
    let chinese_hint = match project_hint {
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

    let mut counts = LegacyEncodingCounts::from_strings(&all_non_ascii);
    let run_cp932_demote = (project_hint == Some(TextEncoding::Cp932)
        && !counts.has_non_cp932_majority())
        || (project_hint.is_none() && counts.is_cp932_dominant());
    if run_cp932_demote {
        demote_spurious_non_cp932(&mut all_non_ascii);
        if project_hint.is_none() {
            return;
        }
        // Recount after demoting CP932 false positives: if the file still carries substantial
        // localized Chinese strings (e.g., translated `CDataBase.dat`/`DataBase.dat` or mixed
        // maps inside a game whose `CommonEvent.dat` stayed Japanese CP932), continue to
        // file-local Chinese harmonization instead of abandoning ambiguous GBK/Big5 entries.
        counts = LegacyEncodingCounts::from_strings(&all_non_ascii);
        let post_zh = counts.zh();
        if post_zh < 2 || counts.is_cp932_dominant() || counts.cp932 >= post_zh.saturating_mul(20) {
            return;
        }
    }

    if chinese_hint.is_none() && counts.zh() == 0 {
        return;
    }

    let winner = resolve_chinese_winner(&all_non_ascii, counts, chinese_hint);
    apply_chinese_harmonization(
        &mut all_non_ascii,
        winner,
        counts.zh(),
        chinese_hint.is_some(),
    );
}

#[derive(Debug, Clone, Copy, Default)]
struct LegacyEncodingCounts {
    cp932: usize,
    gbk: usize,
    big5: usize,
    cp1252: usize,
}

impl LegacyEncodingCounts {
    fn from_strings(strings: &[&mut WolfString]) -> Self {
        let mut counts = Self::default();
        for ws in strings {
            match ws.encoding {
                TextEncoding::Cp932 => counts.cp932 += 1,
                TextEncoding::Gbk => counts.gbk += 1,
                TextEncoding::Big5 => counts.big5 += 1,
                TextEncoding::Cp1252 => counts.cp1252 += 1,
                _ => {}
            }
        }
        counts
    }

    const fn zh(self) -> usize {
        self.gbk + self.big5
    }

    const fn has_non_cp932_majority(self) -> bool {
        (self.zh() > self.cp932 && self.zh() >= 2) || (self.cp1252 > self.cp932 && self.cp1252 >= 3)
    }

    const fn is_cp932_dominant(self) -> bool {
        is_cp932_dominant(self.cp932, self.zh(), self.cp1252)
    }
}

fn resolve_chinese_winner(
    all_non_ascii: &[&mut WolfString],
    counts: LegacyEncodingCounts,
    chinese_hint: Option<TextEncoding>,
) -> TextEncoding {
    if let Some(hint) = chinese_hint {
        return hint;
    }
    if counts.gbk > 0 && counts.big5 > 0 {
        let samples: Vec<&[u8]> = all_non_ascii
            .iter()
            .filter(|ws| matches!(ws.encoding, TextEncoding::Gbk | TextEncoding::Big5))
            .map(|ws| ws.raw_bytes())
            .collect();
        detect_best_legacy_from(&[TextEncoding::Gbk, TextEncoding::Big5], &samples)
    } else if counts.big5 > 0 {
        TextEncoding::Big5
    } else {
        TextEncoding::Gbk
    }
}

fn apply_chinese_harmonization(
    all_non_ascii: &mut [&mut WolfString],
    winner: TextEncoding,
    dominant_cjk_count: usize,
    has_chinese_hint: bool,
) {
    for ws in all_non_ascii {
        let should_redecode = (matches!(ws.encoding, TextEncoding::Gbk | TextEncoding::Big5)
            && ws.encoding != winner)
            || (ws.encoding == TextEncoding::Cp932
                && (dominant_cjk_count >= 2 || has_chinese_hint)
                && should_rescue_short_cjk_as_dominant(ws.raw_bytes(), &ws.text, winner));
        if !should_redecode {
            continue;
        }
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
            if !had_errors && !has_pua_or_hw_punct && count_cp932_jis_l1_kanji_pairs(raw) >= 2 {
                ws.text = cp932_text;
                ws.encoding = TextEncoding::Cp932;
            }
        }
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
    let cp932_score = score_legacy_sample(raw, cp932_text, TextEncoding::Cp932);
    let cand_score = score_legacy_sample(raw, &cand_text, dominant);
    cand_score >= cp932_score + 8
}
