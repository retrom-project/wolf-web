use super::expansion::find_matching_closing_bracket;
use super::{MAX_STRING_BYTES, WorldError};
use crate::arithmetic::WolfInteger;
use crate::host::AssetHost;

pub(super) fn split_first_line(s: &str) -> (&str, &str) {
    if let Some(pos) = s.find('\n') {
        let line = s[..pos].strip_suffix('\r').unwrap_or(&s[..pos]);
        (line, &s[pos + 1..])
    } else {
        (s.strip_suffix('\r').unwrap_or(s), "")
    }
}

/// Returns the byte length of a WOLF rich-text display control token at the start of `s`,
/// matching the escape tokens compiled into opaque binary `0x01 <len> ...` sequences by native
/// `Game.exe` (`sub_4250D0` / `sub_4262D0`):
/// - Bracketed display codes: `\c[...]`, `\cs[...]`, `\cr[...]`, `\f[...]`, `\font[...]`,
///   `\m[...]`, `\-[...]`, `\i[...]`, `\sp[...]`, `\space[...]`, `\mx[...]`, `\my[...]`,
///   `\ax[...]`, `\ay[...]`, `\w[...]`, `\at[...]` (when closed by `]` on the same line)
/// - Prefix tokens: `\img[`, `\r[` (native `sub_4262D0` encodes only the prefix, keeping the
///   filename / ruby base text and closing `]` visible)
/// - Short display codes: `\E`, `\N`, `\.`, `\!`, `\|`, `\^`, `\<`, `\>`, `\A+`, `\A-`, `\A0`,
///   `<L>`, `<C>`, `<R>`.
///
/// Variable-expansion tokens (`\v[...]`, `\s[...]`, `\udb[...]`, etc.), literal `\\`, and `\n`
/// are NOT rich-text display tokens here.
pub(crate) fn wolf_rich_text_token_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let &first = bytes.first()?;
    if first == b'<' {
        if bytes.len() >= 3 && matches!(bytes[1], b'L' | b'C' | b'R') && bytes[2] == b'>' {
            return Some(3);
        }
        return None;
    }
    if first != b'\\' || bytes.len() < 2 {
        return None;
    }
    let second = bytes[1];
    if matches!(
        second,
        b'E' | b'N' | b'.' | b'!' | b'|' | b'^' | b'<' | b'>'
    ) {
        return Some(2);
    }
    if second == b'A' && matches!(bytes.get(2), Some(b'+' | b'-' | b'0')) {
        return Some(3);
    }
    if second == b'-' && bytes.get(2) == Some(&b'[') {
        let rest = &s[3..];
        let rel_end = rest.find(']')?;
        if !rest[..rel_end].contains('\n') {
            return Some(3 + rel_end + 1);
        }
        return None;
    }
    if (second == b'r' || second == b'R') && bytes.get(2) == Some(&b'[') {
        return Some(3);
    }
    if bytes.len() >= 5 && s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("\\img[")) {
        return Some(5);
    }
    let mut tag_end = 1;
    while tag_end < bytes.len() && bytes[tag_end].is_ascii_alphabetic() {
        tag_end += 1;
    }
    if tag_end > 1 && bytes.get(tag_end) == Some(&b'[') {
        let tag = &s[1..tag_end];
        let is_display_code = tag.eq_ignore_ascii_case("c")
            || tag.eq_ignore_ascii_case("cs")
            || tag.eq_ignore_ascii_case("cr")
            || tag.eq_ignore_ascii_case("f")
            || tag.eq_ignore_ascii_case("font")
            || tag.eq_ignore_ascii_case("m")
            || tag.eq_ignore_ascii_case("i")
            || tag.eq_ignore_ascii_case("sp")
            || tag.eq_ignore_ascii_case("space")
            || tag.eq_ignore_ascii_case("mx")
            || tag.eq_ignore_ascii_case("my")
            || tag.eq_ignore_ascii_case("ax")
            || tag.eq_ignore_ascii_case("ay")
            || tag.eq_ignore_ascii_case("w")
            || tag.eq_ignore_ascii_case("at");
        if is_display_code {
            let rest = &s[tag_end + 1..];
            let rel_end = rest.find(']')?;
            if !rest[..rel_end].contains('\n') {
                return Some(tag_end + 1 + rel_end + 1);
            }
        }
    }
    None
}

/// Finds `needle` inside `haystack` following native WOLF `sub_41A4C0` / `sub_4262D0` semantics:
/// when `needle` does NOT itself begin with a WOLF rich-text control token, compiled rich-text
/// display tokens (such as `\c[16]` or `\c[18]`) are skipped as opaque units so plain-text
/// searches for `"]"` or `"[16]"` never falsely match inside display control tags.
pub(crate) fn wolf_find_substring(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if wolf_rich_text_token_len(needle).is_some() {
        return haystack.find(needle);
    }
    let mut i = 0;
    while i < haystack.len() {
        let rest = &haystack[i..];
        if let Some(tok_len) = wolf_rich_text_token_len(rest) {
            i += tok_len;
            continue;
        }
        if rest.starts_with(needle) {
            return Some(i);
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        i += ch.len_utf8();
    }
    None
}

pub(super) fn split_first_char(s: &str) -> (&str, &str) {
    // Native `Game.exe` `sub_4596F0` (`0x45a665`): `op=122 0x400` consumes a compiled rich-text
    // control token (`0x01 <len> ...`) as one atomic unit instead of slicing inside `\c[N]`.
    if let Some(tok_len) = wolf_rich_text_token_len(s) {
        return s.split_at(tok_len);
    }
    match s.chars().next() {
        Some(ch) => s.split_at(ch.len_utf8()),
        None => ("", ""),
    }
}

pub(super) fn split_last_char(s: &str) -> (&str, &str) {
    match s.char_indices().next_back() {
        Some((idx, _)) => s.split_at(idx),
        None => ("", ""),
    }
}

/// Strips WOLF RPG Editor rich-text control codes (`op=122 flags=0x40000`, IDA `kalwud_372`
/// `sub_424440` + `sub_93F4B0` on `ver >= 356`, #45).
///
/// - Preserves ruby base text before `,` in `\r[base,furigana]`.
/// - Converts `\\` to literal `\` (and when `escape_backslashes` is true on `ver >= 356`,
///   re-escapes every literal `\` as `\\`).
/// - Strips bracketed tags (`\c[...]`, `\f[...]`, `\font[...]`, `\i[...]`, `\m[...]`, `\w[...]`,
///   `\ax[...]`, `\ay[...]`, `\mx[...]`, `\my[...]`, `\space[...]`, `\at[...]`, `\s[...]`, `\v[...]`,
///   `\udb[...]`, `\cdb[...]`, `\sdb[...]`, `\cself[...]`, `\self[...]`, `\sys[...]`, `\sysS[...]`,
///   `\xy[...]`, `\xyN[...]`) and short control sequences (`\A+`, `\A-`, `\A0`, `\E`, `\!`, `\.`,
///   `\|`, `\^`, `\<`, `\>`, `\-`, `\+`, `\_`, `\/`, `\@`, `\x`, `\y`).
pub(crate) fn strip_wolf_special_codes(src: &str, escape_backslashes: bool) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let Some(ch) = src[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if i + 1 >= bytes.len() {
            if escape_backslashes {
                out.push_str("\\\\");
            } else {
                out.push('\\');
            }
            break;
        }
        let next = bytes[i + 1];
        if next == b'\\' {
            if escape_backslashes {
                out.push_str("\\\\");
            } else {
                out.push('\\');
            }
            i += 2;
            continue;
        }
        // Ruby `\r[base,furigana]`: keep `base`, drop `,furigana]`.
        if (next == b'r' || next == b'R')
            && bytes.get(i + 2) == Some(&b'[')
            && let Some(rel_end) = find_matching_closing_bracket(&src[i + 3..])
        {
            let inner = &src[i + 3..i + 3 + rel_end];
            let base = inner.split(',').next().unwrap_or(inner);
            if escape_backslashes {
                out.push_str(&base.replace('\\', "\\\\"));
            } else {
                out.push_str(base);
            }
            i = i + 3 + rel_end + 1;
            continue;
        }
        // Known bracketed tag `\name[...]` (ASCII letters/digits followed by `[`).
        let mut tag_end = i + 1;
        while tag_end < bytes.len() && bytes[tag_end].is_ascii_alphanumeric() {
            tag_end += 1;
        }
        if tag_end > i + 1 && bytes.get(tag_end) == Some(&b'[') {
            let tag = &src[i + 1..tag_end];
            let is_known_bracket = matches!(
                tag.to_ascii_lowercase().as_str(),
                "c" | "cs"
                    | "cr"
                    | "f"
                    | "font"
                    | "i"
                    | "m"
                    | "w"
                    | "s"
                    | "sp"
                    | "v"
                    | "u"
                    | "ax"
                    | "ay"
                    | "mx"
                    | "my"
                    | "space"
                    | "at"
                    | "udb"
                    | "cdb"
                    | "sdb"
                    | "cself"
                    | "self"
                    | "sys"
                    | "syss"
                    | "xy"
                    | "xyn"
            ) || (tag.len() == 2
                && matches!(tag.as_bytes()[0], b'v' | b's')
                && (b'1'..=b'9').contains(&tag.as_bytes()[1]));
            if is_known_bracket
                && let Some(rel_end) = find_matching_closing_bracket(&src[tag_end + 1..])
            {
                i = tag_end + 1 + rel_end + 1;
                continue;
            }
        }
        // `\A+`, `\A-`, `\A0` and `\sh+`, `\sh-` toggles (`kalwud_372` / OWH)
        if next == b'A' && matches!(bytes.get(i + 2), Some(b'+' | b'-' | b'0')) {
            i += 3;
            continue;
        }
        if (next == b's' || next == b'S')
            && matches!(bytes.get(i + 2), Some(b'h' | b'H'))
            && matches!(bytes.get(i + 3), Some(b'+' | b'-'))
        {
            i += 4;
            continue;
        }
        // Single-char control codes (`\!`, `\.`, `\|`, `\^`, `\<`, `\>`, `\-`, `\+`, `\_`, `\/`, `\E`, `\@`)
        if matches!(
            next,
            b'!' | b'.' | b'|' | b'^' | b'<' | b'>' | b'-' | b'+' | b'_' | b'/' | b'E' | b'@'
        ) {
            i += 2;
            continue;
        }
        // Unrecognized literal backslash
        if escape_backslashes {
            out.push_str("\\\\");
        } else {
            out.push('\\');
        }
        i += 1;
    }
    out
}

/// Computes WOLF RPG Editor halfwidth-unit string width (`<<GET_STRING_WIDTH_COUNT>>`,
/// IDA `kalwud_372` `sub_4274E0`): ASCII and UTF-8 halfwidth katakana (`U+FF61..=U+FF9F`)
/// count as `1`; all other multi-byte characters count as `2`.
pub(crate) fn wolf_char_width_units(ch: char) -> usize {
    if ch.len_utf8() <= 1 || ('\u{FF61}'..='\u{FF9F}').contains(&ch) {
        1
    } else {
        2
    }
}

pub(crate) fn wolf_string_width_count(s: &str) -> usize {
    let stripped = strip_wolf_special_codes(s, false);
    stripped.chars().map(wolf_char_width_units).sum()
}

/// Truncates `s` to at most `max_width` halfwidth units, stopping at `\n`
/// (`<<CUT_STRING_WIDTH_COUNT=...>>`, IDA `kalwud_372` `sub_4275E0`).
pub(crate) fn wolf_cut_string_width_count(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for ch in s.chars() {
        if ch == '\n' {
            break;
        }
        let w = wolf_char_width_units(ch);
        if width + w > max_width {
            break;
        }
        width += w;
        out.push(ch);
    }
    out
}

/// UTF-8-safe byte-range substring (`<<CUT_STRING_{start}_{end}>>`, IDA `kalwud_372` `sub_427AC0`).
pub(crate) fn wolf_cut_string_bytes(s: &str, start: i32, end: i32) -> String {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut lo = start.max(0) as usize;
    let mut hi = end.max(lo as i32) as usize;
    if hi > len {
        hi = len;
    }
    if lo > hi {
        return String::new();
    }
    while lo > 0 && lo < hi && (bytes[lo] & 0xC0) == 0x80 {
        lo += 1;
    }
    while hi < len && (bytes[hi] & 0xC0) == 0x80 {
        hi += 1;
    }
    if lo >= hi || hi > len {
        return String::new();
    }
    String::from_utf8_lossy(&bytes[lo..hi]).into_owned()
}

/// 0-based inclusive line-range slice joined by `"\n"` (`<<CUT_LINE_STRING_{start}_{end}>>`,
/// IDA `kalwud_372` `sub_427BA0`).
pub(crate) fn wolf_cut_line_string(s: &str, start: i32, end: i32) -> String {
    let lo = start.max(0) as usize;
    let hi = end.max(lo as i32) as usize;
    let lines: Vec<&str> = s.split('\n').collect();
    if lo >= lines.len() {
        return String::new();
    }
    let clamped_hi = hi.min(lines.len() - 1);
    lines[lo..=clamped_hi].join("\n")
}

/// Inserts `\n` line breaks so each line has at most `max_width` halfwidth units
/// (`<<AUTO_RETURN_STRING_WIDTH_COUNT=...>>`).
pub(crate) fn wolf_auto_return_string_width_count(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 16);
    for (line_idx, line) in s.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let mut width = 0usize;
        for ch in line.chars() {
            let w = wolf_char_width_units(ch);
            if width > 0 && width + w > max_width {
                out.push('\n');
                width = 0;
            }
            out.push(ch);
            width += w;
        }
    }
    out
}

pub(super) fn wolf_auto_return_string_width_px(
    s: &str,
    max_px: u32,
    font_px: u32,
    mut assets: Option<&mut (dyn AssetHost + '_)>,
) -> String {
    if max_px == 0 {
        return s.to_owned();
    }
    let style = crate::host::TextMeasureStyle {
        font_face: 0,
        font_size: font_px,
        outline_width: 0,
        ..Default::default()
    };
    let mut out = String::with_capacity(s.len() + 16);
    for (line_idx, line) in s.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let mut width_px = 0u32;
        let mut buf = [0u8; 4];
        for ch in line.chars() {
            let ch_str = ch.encode_utf8(&mut buf);
            let ch_px = assets
                .as_deref_mut()
                .and_then(|h| h.measure_text(ch_str, &style).ok().flatten())
                .map_or_else(
                    || {
                        (wolf_char_width_units(ch) as u32 * font_px)
                            .div_ceil(2)
                            .max(1)
                    },
                    |m| m.advance.max(1) as u32,
                );
            if width_px > 0 && width_px.saturating_add(ch_px) > max_px {
                out.push('\n');
                width_px = 0;
            }
            out.push(ch);
            width_px = width_px.saturating_add(ch_px);
        }
    }
    out
}

pub(super) fn extract_slash_tag<'a>(header: &'a str, tag: &str) -> Option<&'a str> {
    let pos = header.find(tag)?;
    let rest = &header[pos + tag.len()..];
    let end = rest
        .find('/')
        .or_else(|| rest.find(">>"))
        .unwrap_or(rest.len());
    let val = rest[..end].trim();
    (!val.is_empty()).then_some(val)
}

pub(super) fn parse_tag_int(s: &str) -> Option<i32> {
    let token = s.split(['/', '>']).next().unwrap_or(s).trim();
    WolfInteger::parse_native_integer(token).ok()
}

pub(super) fn replace_bounded(
    source: &str,
    pattern: &str,
    replacement: &str,
) -> Result<String, WorldError> {
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    while let Some(offset) = wolf_find_substring(&source[cursor..], pattern) {
        let match_pos = cursor + offset;
        let next_len = out
            .len()
            .saturating_add(match_pos - cursor)
            .saturating_add(replacement.len());
        if next_len > MAX_STRING_BYTES {
            return Err(WorldError::StringLimit {
                limit: MAX_STRING_BYTES,
            });
        }
        out.push_str(&source[cursor..match_pos]);
        out.push_str(replacement);
        cursor = match_pos + pattern.len();
    }
    if out.len().saturating_add(source.len() - cursor) > MAX_STRING_BYTES {
        return Err(WorldError::StringLimit {
            limit: MAX_STRING_BYTES,
        });
    }
    out.push_str(&source[cursor..]);
    Ok(out)
}

pub(super) fn resolve_vfs_candidate(
    host: &(dyn AssetHost + '_),
    normalized: &str,
) -> Option<String> {
    if host.exists(normalized) {
        return Some(normalized.to_owned());
    }
    if normalized
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data/"))
    {
        let stripped = &normalized[5..];
        if !stripped.is_empty() && host.exists(stripped) {
            return Some(stripped.to_owned());
        }
    }
    None
}

pub(super) fn normalize_virtual_save_path(raw: &str) -> Result<String, WorldError> {
    let cleaned = raw.trim().replace('\\', "/");
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains(':')
        || cleaned.contains('\0')
    {
        return Err(WorldError::ProtectedPath(raw.to_owned()));
    }
    let mut parts = Vec::new();
    for segment in cleaned.split('/') {
        match segment {
            "" | "." => {}
            ".." => return Err(WorldError::ProtectedPath(raw.to_owned())),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(WorldError::ProtectedPath(raw.to_owned()));
    }
    Ok(parts.join("/"))
}

pub(super) fn reject_protected_write_path(normalized: &str) -> Result<(), WorldError> {
    // Native WOLF (`Game.exe` `sub_45FF70`): only block writes targeting core `BasicData/*.dat`
    // or `.project` files; custom runtime data files under `Data/BasicData/` (such as
    // `Data/BasicData/DestinyDrive.program`) or `Save/*.dat` virtualize cleanly in `SaveStore`.
    let lower = normalized.to_ascii_lowercase();
    let in_basic_data = lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.contains("/basicdata/");
    if (in_basic_data && lower.as_bytes().ends_with(b".dat"))
        || lower.as_bytes().ends_with(b".project")
    {
        return Err(WorldError::ProtectedPath(normalized.to_owned()));
    }
    Ok(())
}
