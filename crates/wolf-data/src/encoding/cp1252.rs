//! Detection of single-byte Windows-1252 (CP1252) typographic punctuation and Latin-1 text
//! embedded inside legacy WOLF 2.x English/Western game packages (`#79`).

/// Returns `true` when `bytes` is overwhelmingly ASCII Latin prose whose non-ASCII bytes are
/// isolated single-byte CP1252 typographic punctuation or accented Latin-1 characters rather than
/// multi-byte CP932/GBK/Big5 sequences.
pub(super) fn looks_like_cp1252_english(bytes: &[u8], cp932_had_errors: bool) -> bool {
    if bytes.is_ascii() {
        return false;
    }

    let mut ascii_letters = 0usize;
    let mut ascii_lowercase = 0usize;
    let mut non_ascii = 0usize;
    let mut typographic_punct = 0usize;
    let mut valid_punct_contexts = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        if b < 0x80 {
            if b.is_ascii_alphabetic() {
                ascii_letters += 1;
                if b.is_ascii_lowercase() {
                    ascii_lowercase += 1;
                }
            }
            continue;
        }
        // Reject undefined CP1252 slots (`0x81`, `0x8D`, `0x8F`, `0x90`, `0x9D`) and rare
        // control-like C1 bytes outside common Western punctuation / Latin-1.
        if !is_common_cp1252_byte(b) {
            return false;
        }
        // Adjacent non-ASCII bytes indicate multi-byte CJK (CP932/GBK/Big5) UNLESS both are
        // CP1252 typographic punctuation pairs inside English prose (e.g. `…”` = `0x85 0x94`,
        // `—”` = `0x97 0x94`, `“‘` = `0x93 0x91`) with no 3-byte non-ASCII run.
        let prev_hi = i > 0 && bytes[i - 1] >= 0x80;
        let next_hi = i + 1 < bytes.len() && bytes[i + 1] >= 0x80;
        if prev_hi && next_hi {
            return false;
        }
        if prev_hi && !(is_cp1252_typographic_punct(b) && is_cp1252_typographic_punct(bytes[i - 1]))
        {
            return false;
        }
        if next_hi && !(is_cp1252_typographic_punct(b) && is_cp1252_typographic_punct(bytes[i + 1]))
        {
            return false;
        }
        non_ascii += 1;

        if is_cp1252_typographic_punct(b) {
            typographic_punct += 1;
            if is_english_punct_context(bytes, i) {
                valid_punct_contexts += 1;
            }
        }
    }

    if non_ascii == 0 || ascii_letters < 4 {
        return false;
    }
    // Non-ASCII bytes must remain a small minority of the string (`<= 25%`).
    if non_ascii * 4 > bytes.len() {
        return false;
    }

    // Case 1: CP932 itself reported a decode error (e.g., `0x92 0x2E`, `0x94 0x0D`, `0x97 0x0D`,
    // `0x85 0x2E`, trailing `0x94` at EOF, or isolated accented vowel before space/punct).
    if cp932_had_errors {
        return true;
    }

    // Case 2: CP932 decoded without error by pairing a CP1252 quote/dash (`0x91..=0x97`/`0x85`)
    // with the following ASCII letter (e.g. `Don\x92t` -> `Don痴`, `it\x92ll` -> `it値l`,
    // `\x93This` -> `典his`). Never override valid Shift-JIS on asset paths or WOLF script
    // variable tokens (e.g. `MaincharaChip/友達 (1).png`, `BGM/UP08風_B9_18299.ogg`,
    // `LV1必要AP`, `dotH用男id`), and require genuine English prose punctuation contexts.
    if is_path_or_wolf_token(bytes) {
        return false;
    }
    ascii_letters >= 6
        && (ascii_lowercase >= 4 || (ascii_letters >= 8 && bytes.contains(&b' ')))
        && typographic_punct == non_ascii
        && valid_punct_contexts == typographic_punct
}

const fn is_cp1252_typographic_punct(b: u8) -> bool {
    matches!(b, 0x85 | 0x91..=0x97)
}

const fn is_common_cp1252_byte(b: u8) -> bool {
    matches!(
        b,
        0x85 | 0x91..=0x97 | 0xA0..=0xBF | 0xC0..=0xFF
    )
}

const fn is_word_or_boundary(b: Option<u8>) -> bool {
    match b {
        None => true,
        Some(c) => {
            c.is_ascii_whitespace()
                || is_cp1252_typographic_punct(c)
                || matches!(
                    c,
                    b'.' | b','
                        | b'!'
                        | b'?'
                        | b':'
                        | b';'
                        | b'-'
                        | b'('
                        | b')'
                        | b'['
                        | b']'
                        | b'"'
                        | b'\''
                )
        }
    }
}

fn is_path_or_wolf_token(bytes: &[u8]) -> bool {
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'/' {
            let spaced =
                i > 0 && i + 1 < bytes.len() && bytes[i - 1] == b' ' && bytes[i + 1] == b' ';
            if !spaced {
                return true;
            }
        } else if b == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] >= 0x80 {
                return true;
            }
            if starts_with_wolf_script_token(&bytes[i..]) {
                return true;
            }
        }
    }
    has_asset_file_extension(bytes)
}

fn starts_with_wolf_script_token(slice: &[u8]) -> bool {
    const TOKENS: &[&[u8]] = &[
        b"\\cself[",
        b"\\self[",
        b"\\udb[",
        b"\\cdb[",
        b"\\sdb[",
        b"\\sys[",
        b"\\syss[",
        b"\\font[",
        b"\\v[",
        b"\\i[",
        b"\\img[",
    ];
    TOKENS.iter().any(|tok| {
        slice
            .get(..tok.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(tok))
    })
}

fn has_asset_file_extension(bytes: &[u8]) -> bool {
    const EXTS: &[&[u8]] = &[
        b".png", b".bmp", b".jpg", b".jpeg", b".gif", b".webp", b".ogg", b".wav", b".mp3", b".mid",
        b".midi", b".m4a", b".ogv", b".mp4", b".webm", b".mps", b".dat", b".txt", b".csv", b".sav",
        b".ttf", b".otf", b".ttc", b".wolf", b".wolfx",
    ];
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'.' {
            continue;
        }
        let rest = &bytes[i..];
        for ext in EXTS {
            if rest.len() >= ext.len()
                && rest[..ext.len()].eq_ignore_ascii_case(ext)
                && rest
                    .get(ext.len())
                    .is_none_or(|&after| !after.is_ascii_alphanumeric())
            {
                return true;
            }
        }
    }
    false
}

fn has_word_before(bytes: &[u8], idx: usize, min_len: usize) -> bool {
    let mut len = 0usize;
    let mut pos = idx;
    while pos > 0 && bytes[pos - 1].is_ascii_alphabetic() {
        len += 1;
        pos -= 1;
    }
    len >= min_len
}

fn has_lower_word_after(bytes: &[u8], idx: usize, min_lower: usize) -> bool {
    let mut lower = 0usize;
    let mut pos = idx + 1;
    while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
        if bytes[pos].is_ascii_lowercase() {
            lower += 1;
        }
        pos += 1;
    }
    lower >= min_lower
}

fn is_english_contraction_or_possessive(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 || idx + 1 >= bytes.len() {
        return false;
    }
    let prev = bytes[idx - 1];
    let mut end = idx + 1;
    while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
        end += 1;
    }
    let suffix = &bytes[idx + 1..end];
    if prev.is_ascii_lowercase() {
        matches!(suffix, b"t" | b"s" | b"d" | b"m" | b"ll" | b"re" | b"ve")
    } else if prev == b'I' && (idx == 1 || !bytes[idx - 2].is_ascii_alphabetic()) {
        matches!(
            suffix,
            b"m" | b"d" | b"ll" | b"ve" | b"M" | b"D" | b"LL" | b"VE"
        )
    } else if prev.is_ascii_uppercase() && idx >= 2 && bytes[idx - 2].is_ascii_uppercase() {
        matches!(suffix, b"T" | b"S" | b"D" | b"M" | b"LL" | b"RE" | b"VE")
    } else {
        false
    }
}

fn is_english_punct_context(bytes: &[u8], i: usize) -> bool {
    let b = bytes[i];
    let prev = i.checked_sub(1).map(|idx| bytes[idx]);
    let next = bytes.get(i + 1).copied();
    let prev_alpha = matches!(prev, Some(c) if c.is_ascii_alphabetic());
    let next_alpha = matches!(next, Some(c) if c.is_ascii_alphabetic());
    match b {
        // Right single quote / apostrophe: `Don’t`, `it’ll`, `I’m`, `Rou’s`, `friends’ `, `‘word’`.
        0x92 => {
            if prev_alpha && next_alpha {
                is_english_contraction_or_possessive(bytes, i)
            } else {
                has_word_before(bytes, i, 2) && is_word_or_boundary(next)
            }
        }
        // Left single/double quote: `‘Great`, `“This`, `“I’m`.
        0x91 | 0x93 => {
            if !is_word_or_boundary(prev) {
                return false;
            }
            let next2 = bytes.get(i + 2).copied();
            match next {
                Some(c) if c.is_ascii_alphabetic() => {
                    matches!(next2, Some(n2) if n2.is_ascii_lowercase())
                        || (matches!(c, b'I' | b'A') && matches!(next2, Some(b' ' | 0x92 | b'\'')))
                }
                _ => false,
            }
        }
        // Right double quote: `today”`, `you.”`, `Wait…”`.
        0x94 => {
            (has_word_before(bytes, i, 2)
                || matches!(prev, Some(b'.' | b'!' | b'?' | b',' | 0x85 | 0x97)))
                && is_word_or_boundary(next)
        }
        // Bullet `•` only as whitespace-delimited list marker (`• Item`), never glued to letters.
        0x95 => {
            matches!(prev, None | Some(b'\n' | b'\r' | b' ' | b'\t'))
                && matches!(next, Some(b' ' | b'\t'))
        }
        // En-dash / em-dash: `she said—softly.`, `word — word`, `again—\r\n`.
        0x96 | 0x97 => {
            if matches!(prev, Some(b'/' | b'\\')) || matches!(next, Some(b'/' | b'\\')) {
                return false;
            }
            if next_alpha {
                has_lower_word_after(bytes, i, 2)
                    && (is_word_or_boundary(prev) || has_word_before(bytes, i, 2))
            } else {
                is_word_or_boundary(next)
                    && (has_word_before(bytes, i, 2)
                        || matches!(prev, Some(b' ' | b'\t' | b'.' | b'!' | b'?')))
            }
        }
        // Ellipsis: `Wait…”`, `once….`, `… wait`.
        0x85 => {
            (has_word_before(bytes, i, 2) || is_word_or_boundary(prev)) && is_word_or_boundary(next)
        }
        _ => false,
    }
}
