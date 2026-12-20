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
    let mut non_ascii = 0usize;
    let mut typographic_punct = 0usize;
    let mut valid_punct_contexts = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        if b < 0x80 {
            if b.is_ascii_alphabetic() {
                ascii_letters += 1;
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

        let prev = i.checked_sub(1).map(|idx| bytes[idx]);
        let next = bytes.get(i + 1).copied();
        if is_cp1252_typographic_punct(b) {
            typographic_punct += 1;
            if is_english_punct_context(b, prev, next) {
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
    // `\x93This` -> `典his`), leaving every non-ASCII byte as a valid English punctuation marker.
    ascii_letters >= 6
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

const fn is_english_punct_context(b: u8, prev: Option<u8>, next: Option<u8>) -> bool {
    let prev_alpha = matches!(prev, Some(c) if c.is_ascii_alphabetic());
    let next_alpha = matches!(next, Some(c) if c.is_ascii_alphabetic());
    let prev_alnum = matches!(prev, Some(c) if c.is_ascii_alphanumeric());
    let next_alnum = matches!(next, Some(c) if c.is_ascii_alphanumeric());
    match b {
        // Right single quote / apostrophe: `Don’t`, `it’ll`, `Rou’s`, `friends’ `, `'word’`.
        0x92 => (prev_alpha && next_alpha) || (prev_alnum && is_word_or_boundary(next)),
        // Left single/double quote: `‘Great`, `“This`.
        0x91 | 0x93 => is_word_or_boundary(prev) && next_alnum,
        // Right double quote: `today”`, `you.”`.
        0x94 => (prev_alnum || is_word_or_boundary(prev)) && is_word_or_boundary(next),
        // Ellipsis / en-dash / em-dash / bullet: `once….`, `again—\r\n`, `word–word`.
        0x85 | 0x95 | 0x96 | 0x97 => {
            prev_alnum || next_alnum || is_word_or_boundary(prev) || is_word_or_boundary(next)
        }
        _ => false,
    }
}
