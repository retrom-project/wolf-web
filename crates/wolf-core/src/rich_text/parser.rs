//! WOLF rich-text control parser, variable expansion, saved-text packet decoding, and
//! visible-text extraction (`94D980` / `94FC50` / `A11ADC`).

use super::{ExpandedValue, RichTextError, RichTextToken, TextAlign};
use std::fmt::Write as _;

/// Maximum input/expanded byte budget (`1 MiB` for markup, `16 MiB` for window title).
const MAX_MARKUP_BYTES: usize = 1 << 20;
const MAX_TITLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_OPERATIONS: usize = 16_384;
const MAX_EXPANSION_PASSES: usize = 100;

/// Expands `<TITLE>`, `<TITLE_PLUS>`, and `<SOFT>` in GamePro `9EB45C..9EB644` order.
pub fn expand_window_title(
    template: &str,
    game_title: &str,
    title_plus: &str,
    software_label: &str,
) -> Result<String, RichTextError> {
    if [template, game_title, title_plus, software_label]
        .iter()
        .any(|s| s.len() > MAX_TITLE_BYTES || s.contains('\0'))
    {
        return Err(RichTextError::SourceLimitOrControl);
    }
    let mut text = template.to_owned();
    for (token, value) in [
        ("<TITLE>", game_title),
        ("<TITLE_PLUS>", title_plus),
        ("<SOFT>", software_label),
    ] {
        let count = text.matches(token).count();
        let kept = text.len() - count * token.len();
        if count
            .checked_mul(value.len())
            .and_then(|n| kept.checked_add(n))
            .is_none_or(|n| n > MAX_TITLE_BYTES)
        {
            return Err(RichTextError::SourceLimitOrControl);
        }
        text = text.replace(token, value);
    }
    Ok(text)
}

/// Read-only display-translated variant of [`expand_window_title`], applying `text_hook`
/// to the title components and post-expansion fallback without mutating `SysS[60]` / `SysS[80]`.
pub fn expand_window_title_with_hook(
    template: &str,
    game_title: &str,
    title_plus: &str,
    software_label: &str,
    text_hook: Option<&crate::text_hook::TextHook>,
) -> Result<String, RichTextError> {
    let Some(hook) = text_hook.filter(|h| h.is_active()) else {
        return expand_window_title(template, game_title, title_plus, software_label);
    };
    let mapped_template = hook.resolve_text(template);
    let mapped_title = hook.resolve_text(game_title);
    let mapped_plus = hook.resolve_text(title_plus);
    let expanded = expand_window_title(
        mapped_template.as_deref().unwrap_or(template),
        mapped_title.as_deref().unwrap_or(game_title),
        mapped_plus.as_deref().unwrap_or(title_plus),
        software_label,
    )?;
    if mapped_template.is_none()
        && mapped_title.is_none()
        && mapped_plus.is_none()
        && let Some(mapped) = hook.resolve_text(&expanded)
    {
        return Ok(mapped);
    }
    Ok(expanded)
}

/// Expands WOLF variable tokens (`\cself[n]`, `\v[n]`, `\s[n]`, `\sysS[n]`) while preserving
/// rich-text display controls (`94FC50` / `94FF3F..94FF50`).
///
/// `read` receives the resolved native WOLF address (`15_000_000 + common*100 + n`,
/// `2_000_000 + n`, `3_000_000 + n`, or `9_900_000 + n`). Matches are replaced in
/// descending order across up to 100 passes so nested expansions settle deterministically.
pub fn expand_variables(
    source: &str,
    common_event: Option<u32>,
    max_bytes: usize,
    mut read: impl FnMut(i32) -> Result<ExpandedValue, String>,
) -> Result<String, RichTextError> {
    if source.len() > max_bytes || source.bytes().any(|b| b == 1) {
        return Err(RichTextError::SourceLimitOrControl);
    }
    // 94FE82..94FEC3 removes CR bytes; LF remains the native line separator.
    let mut result = source.replace('\r', "");
    for _ in 0..MAX_EXPANSION_PASSES {
        let replacements = collect_variable_replacements(&result, common_event)?;
        if replacements.is_empty() {
            return Ok(result);
        }
        // 94FF3F..94FF50 scans matched token positions in descending order.
        for (start, end, address) in replacements.into_iter().rev() {
            let value = read(address)
                .map_err(RichTextError::ExpansionFailed)?
                .into_text();
            let length = result
                .len()
                .checked_sub(end - start)
                .and_then(|n| n.checked_add(value.len()))
                .ok_or(RichTextError::SourceLimitOrControl)?;
            if length > max_bytes {
                return Err(RichTextError::SourceLimitOrControl);
            }
            result.replace_range(start..end, &value);
        }
    }
    let unresolved = ["\\cself[", "\\v[", "\\s[", "\\sysS["]
        .iter()
        .any(|token| result.contains(token));
    if unresolved {
        Err(RichTextError::ExpansionDidNotSettle)
    } else {
        Ok(result)
    }
}

fn collect_variable_replacements(
    result: &str,
    common_event: Option<u32>,
) -> Result<Vec<(usize, usize, i32)>, RichTextError> {
    const KNOWN_DISPLAY_CONTROLS: &[&str] = &[
        "\\f[", "\\mx[", "\\my[", "\\img[", "\\imgS[", "\\i[", "\\iS[", "\\isize[", "\\font[",
        "\\space[", "\\c[", "\\ax[", "\\ay[", "\\wE[", "\\cE[", "\\cS[", "\\cR[", "\\r[", "\\at[",
        "\\sp[", "\\m[", "\\-[", "\\w[",
    ];
    let mut replacements = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = result[cursor..].find('\\') {
        let start = cursor + offset;
        let suffix = &result[start..];
        let (prefix, base, max_index) = if suffix.starts_with("\\cself[") {
            let id = common_event.ok_or_else(|| {
                RichTextError::ExpansionFailed("cself expansion without common context".into())
            })?;
            let base = i32::try_from(id)
                .ok()
                .and_then(|v| v.checked_mul(100))
                .and_then(|v| v.checked_add(15_000_000))
                .ok_or_else(|| RichTextError::ExpansionFailed("common address overflow".into()))?;
            (7, base, 99)
        } else if suffix.starts_with("\\v[") {
            (3, 2_000_000, 99_999)
        } else if suffix.starts_with("\\s[") {
            (3, 3_000_000, 999_999)
        } else if suffix.starts_with("\\sysS[") {
            (6, 9_900_000, 99_999)
        } else {
            let name_len = suffix[1..]
                .bytes()
                .take_while(u8::is_ascii_alphabetic)
                .count();
            if suffix.as_bytes().get(1 + name_len) == Some(&b'[')
                && !KNOWN_DISPLAY_CONTROLS.iter().any(|p| suffix.starts_with(p))
            {
                return Err(RichTextError::UnsupportedControl(suffix.to_owned()));
            }
            cursor = start + 1;
            continue;
        };
        let end = suffix[prefix..]
            .find(']')
            .map(|n| start + prefix + n)
            .ok_or(RichTextError::UnterminatedControl)?;
        let digits = &result[start + prefix..end];
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RichTextError::ExpansionFailed(
                "non-literal variable token index".into(),
            ));
        }
        let index = digits
            .parse::<i32>()
            .map_err(|_| RichTextError::IntegerOverflow)?;
        if index > max_index {
            return Err(RichTextError::ExpansionFailed(
                "variable token index outside supported range".into(),
            ));
        }
        replacements.push((start, end + 1, base + index));
        cursor = end + 1;
    }
    Ok(replacements)
}

fn parse_control_int(text: &str) -> Result<i32, RichTextError> {
    let s = text.trim_start_matches([' ', '\t', '\r', '\n']);
    let sign_len = usize::from(s.starts_with(['+', '-']));
    let digits = s[sign_len..].bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return Ok(0);
    }
    s[..sign_len + digits]
        .parse()
        .map_err(|_| RichTextError::IntegerOverflow)
}

/// Parses expanded WOLF rich text into a token stream (`94D980` / `94FC50`).
pub fn parse_rich_text(source: &str) -> Result<Vec<RichTextToken>, RichTextError> {
    parse_rich_text_inner(source, false)
}

/// Parses expanded WOLF rich text leniently for runtime text pictures (`150` variant 2)
/// and messages (`101`), skipping unknown escape controls cleanly instead of aborting.
pub fn parse_rich_text_lenient(source: &str) -> Result<Vec<RichTextToken>, RichTextError> {
    parse_rich_text_inner(source, true)
}

fn parse_rich_text_inner(source: &str, lenient: bool) -> Result<Vec<RichTextToken>, RichTextError> {
    if source.len() > MAX_MARKUP_BYTES || source.contains('\0') || source.contains('\u{1}') {
        return Err(RichTextError::SourceLimitOrControl);
    }
    let mut items = Vec::new();
    let mut cursor = 0;
    while cursor < source.len() {
        if items.len() >= MAX_OPERATIONS {
            return Err(RichTextError::OperationLimit);
        }
        let tail = &source[cursor..];
        if let Some((token, consumed)) = try_parse_simple_control(tail, lenient) {
            if let Some(tok) = token {
                items.push(tok);
            }
            cursor += consumed;
            continue;
        }
        if let Some(consumed) = try_parse_bracket_control(tail, lenient, &mut items)? {
            cursor += consumed;
            continue;
        }
        if tail.starts_with(['\\', '\r']) {
            if lenient {
                cursor += skip_lenient_escape(tail);
            } else {
                return Err(RichTextError::UnsupportedControl(tail.to_owned()));
            }
        } else {
            let len = tail.find(['\\', '\r', '\n', '<']).unwrap_or(tail.len());
            let len = if len == 0 {
                tail.chars().next().map_or(1, char::len_utf8)
            } else {
                len
            };
            items.push(RichTextToken::Text(tail[..len].to_owned()));
            cursor += len;
        }
    }
    Ok(items)
}

type TokenBuilder = fn() -> RichTextToken;

const SIMPLE_ESCAPES: &[(&str, TokenBuilder)] = &[
    ("\\>", || RichTextToken::InstantStart),
    ("\\<", || RichTextToken::InstantEnd),
    ("\\|", || RichTextToken::WaitLong),
    ("\\.", || RichTextToken::WaitShort),
    ("\\N", || RichTextToken::Edge(false)),
    ("\\A-", || RichTextToken::Antialias(false)),
    ("\\A+", || RichTextToken::Antialias(true)),
    ("\\sh+", || RichTextToken::Shadow(true)),
    ("\\sh-", || RichTextToken::Shadow(false)),
    ("\\E", || RichTextToken::Edge(true)),
    ("\\e", || RichTextToken::Edge(false)),
    ("\\!", || RichTextToken::WaitConfirm),
    ("\\^", || RichTextToken::AutoClose),
    ("<L>", || RichTextToken::Align(TextAlign::Left)),
    ("<C>", || RichTextToken::Align(TextAlign::Center)),
    ("<R>", || RichTextToken::Align(TextAlign::Right)),
];

fn try_parse_simple_control(tail: &str, lenient: bool) -> Option<(Option<RichTextToken>, usize)> {
    if tail.starts_with('\n') {
        return Some((Some(RichTextToken::NewLine), 1));
    }
    if tail.starts_with("\r\n") {
        return Some((Some(RichTextToken::NewLine), 2));
    }
    if tail.starts_with('\r') && lenient {
        return Some((None, 1));
    }
    if tail.starts_with("\\\\") {
        return Some((Some(RichTextToken::Text("\\".to_owned())), 2));
    }
    // Native WOLF (`Game.exe` 3.72 / Browser Woditor): two-character `\n` is NOT a
    // line-break control code (only real LF `0x0A` breaks lines); preserve it literally
    // rather than letting `skip_lenient_escape` consume it.
    if tail.starts_with("\\n") {
        return Some((Some(RichTextToken::Text("\\n".to_owned())), 2));
    }
    for &(prefix, build) in SIMPLE_ESCAPES {
        if tail.starts_with(prefix) {
            return Some((Some(build()), prefix.len()));
        }
    }
    None
}

fn try_parse_bracket_control(
    tail: &str,
    lenient: bool,
    items: &mut Vec<RichTextToken>,
) -> Result<Option<usize>, RichTextError> {
    const BRACKET_CONTROLS: &[(&str, u8)] = &[
        ("\\f+[", 23),
        ("\\f[", 0),
        ("\\mx[", 1),
        ("\\my[", 2),
        ("\\imgS[", 16),
        ("\\img[", 3),
        ("\\font[", 4),
        ("\\c[", 5),
        ("\\space[", 6),
        ("\\ax[", 7),
        ("\\cE[", 8),
        ("\\wE[", 9),
        ("\\-[", 10),
        ("\\w[", 11),
        ("\\ay[", 12),
        ("\\r[", 13),
        ("\\at[", 14),
        ("\\iS[", 20),
        ("\\i[", 15),
        ("\\isize[", 17),
        ("\\cS[", 21),
        ("\\cR[", 22),
        ("\\sp[", 18),
        ("\\m[", 19),
    ];
    let Some(&(prefix, kind)) = BRACKET_CONTROLS
        .iter()
        .find(|(prefix, _)| tail.starts_with(prefix))
    else {
        return Ok(None);
    };
    let Some(rel_end) = tail[prefix.len()..].find(']') else {
        if lenient {
            items.push(RichTextToken::Text(tail.to_owned()));
            return Ok(Some(tail.len()));
        }
        return Err(RichTextError::UnterminatedControl);
    };
    let end = rel_end + prefix.len();
    let argument = &tail[prefix.len()..end];
    push_bracket_token(kind, argument, lenient, items)?;
    Ok(Some(end + 1))
}

fn push_bracket_token(
    kind: u8,
    argument: &str,
    lenient: bool,
    items: &mut Vec<RichTextToken>,
) -> Result<(), RichTextError> {
    match kind {
        0 => {
            let parsed = parse_control_int(argument)?;
            // Native WOLF `\f[0]` resets to the base default font size (e.g. RIMWING
            // CE#91 `\c[7]\font[1]\f[0]...`, #47), while negative values clamp to 2px.
            let size = if parsed == 0 {
                0
            } else {
                parsed.clamp(2, 999) as u32
            };
            items.push(RichTextToken::FontSize(size));
        }
        1 => items.push(RichTextToken::OffsetX(
            parse_control_int(argument)?.clamp(-5000, 5000),
        )),
        2 => items.push(RichTextToken::OffsetY(
            parse_control_int(argument)?.clamp(-5000, 5000),
        )),
        4 => items.push(RichTextToken::FontFace(
            parse_control_int(argument)?.clamp(0, 4) as u8,
        )),
        5 => items.push(RichTextToken::Color(parse_control_int(argument)?)),
        6 => items.push(RichTextToken::LineSpacing(
            parse_control_int(argument)?.clamp(-1000, 1000),
        )),
        7 => items.push(RichTextToken::AbsoluteX(
            parse_control_int(argument)?.clamp(-5000, 5000),
        )),
        8 => items.push(RichTextToken::OutlineColor(
            parse_control_int(argument)?.clamp(-1, 9999),
        )),
        9 => items.push(RichTextToken::OutlineWidth(
            parse_control_int(argument)?.clamp(1, 5) as u8,
        )),
        10 => items.push(RichTextToken::CharacterCompression(
            parse_control_int(argument)?.clamp(-100, 100),
        )),
        11 => items.push(RichTextToken::WaitFrames(
            parse_control_int(argument)?.clamp(0, 1_000_000) as u32,
        )),
        12 => items.push(RichTextToken::AbsoluteY(
            parse_control_int(argument)?.clamp(-5000, 5000),
        )),
        13 => {
            // WOLF 3.x ruby `\r[base,ruby]` — emit structured ruby annotation when both
            // base and ruby parts are non-empty, falling back to plain base text otherwise.
            let mut parts = argument.splitn(2, ',');
            let base = parts.next().unwrap_or("");
            let ruby = parts.next().unwrap_or("");
            if !base.is_empty() && !ruby.is_empty() {
                items.push(RichTextToken::Ruby {
                    base: base.to_owned(),
                    ruby: ruby.to_owned(),
                });
            } else if !base.is_empty() {
                items.push(RichTextToken::Text(base.to_owned()));
            }
        }
        14 => {
            // `\at[n]` — validated and consumed cleanly.
            let _ = parse_control_int(argument);
        }
        15 => {
            let icon_id = parse_control_int(argument)?;
            if icon_id >= 0 {
                items.push(RichTextToken::Icon(icon_id));
            }
        }
        16 => push_image_token(argument, lenient, true, items)?,
        17 => items.push(RichTextToken::ImageScalePercent(
            parse_control_int(argument)?.clamp(1, 1000) as u32,
        )),
        18 => {
            // `\sp[n]` — inline progressive reveal speed change (`0` = instant, else units/sec).
            if let Ok(speed) = parse_control_int(argument) {
                items.push(RichTextToken::TextSpeed(speed.clamp(0, 10_000)));
            }
        }
        19 => {
            // `\m[n]` — explicit line maximum height / baseline floor (`0..=999`).
            items.push(RichTextToken::LineHeight(
                parse_control_int(argument)?.clamp(0, 999) as u32,
            ));
        }
        20 => {
            let icon_id = parse_control_int(argument)?;
            if icon_id >= 0 {
                items.push(RichTextToken::IconScaled(icon_id));
            }
        }
        21 => items.push(RichTextToken::ShadowColor(
            parse_control_int(argument)?.clamp(-1, 9999),
        )),
        22 => items.push(RichTextToken::RubyColor(
            parse_control_int(argument)?.clamp(-1, 9999),
        )),
        23 => items.push(RichTextToken::FontSizeDelta(
            parse_control_int(argument)?.clamp(-999, 999),
        )),
        _ => push_image_token(argument, lenient, false, items)?,
    }
    Ok(())
}

fn push_image_token(
    argument: &str,
    lenient: bool,
    scaled: bool,
    items: &mut Vec<RichTextToken>,
) -> Result<(), RichTextError> {
    if argument.is_empty() || argument.len() > 4096 || argument.contains(['[', '\n', '\r']) {
        if !lenient {
            return Err(RichTextError::InvalidImagePath);
        }
    } else if scaled {
        items.push(RichTextToken::ImageScaled(argument.to_owned()));
    } else {
        items.push(RichTextToken::Image(argument.to_owned()));
    }
    Ok(())
}

fn skip_lenient_escape(tail: &str) -> usize {
    // Skip unrecognized backslash escape (`\X[...]` or `\X`) without failing gameplay.
    let Some(after_bs) = tail.strip_prefix('\\') else {
        return 1;
    };
    let alpha_len = after_bs
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count();
    if after_bs.as_bytes().get(alpha_len) == Some(&b'[')
        && let Some(close) = after_bs[alpha_len..].find(']')
    {
        1 + alpha_len + close + 1
    } else if let Some(ch) = after_bs.chars().next() {
        1 + ch.len_utf8()
    } else {
        1
    }
}

/// Decodes native WOLF saved-picture binary control packets (`0x01` prefix, `A11ADC`)
/// back into rich-text markup.
pub fn decode_saved_text(source: &[u8]) -> Result<String, RichTextError> {
    if source.len() > MAX_MARKUP_BYTES || source.contains(&0) {
        return Err(RichTextError::SourceLimitOrControl);
    }
    let mut result = String::new();
    let mut cursor = 0;
    let mut visible = false;
    while cursor < source.len() {
        if source[cursor] != 1 {
            let length = source[cursor..]
                .iter()
                .position(|&b| b == 1)
                .unwrap_or(source.len() - cursor);
            let text = std::str::from_utf8(&source[cursor..cursor + length])
                .map_err(|_| RichTextError::SavedPacket("invalid UTF-8 in saved text".into()))?;
            visible |= text.chars().any(|c| !c.is_whitespace());
            result.push_str(text);
            cursor += length;
            continue;
        }
        let length = usize::from(
            *source
                .get(cursor + 1)
                .ok_or_else(|| RichTextError::SavedPacket("truncated saved text packet".into()))?,
        ) + 1;
        if length < 3 {
            return Err(RichTextError::SavedPacket(
                "invalid saved text packet length".into(),
            ));
        }
        let packet = source
            .get(cursor..cursor + length)
            .ok_or_else(|| RichTextError::SavedPacket("truncated saved text packet".into()))?;
        decode_saved_packet(packet[2], length, &packet[3..], &mut result)?;
        cursor += length;
    }
    if !visible {
        return Ok(String::new());
    }
    Ok(result)
}

fn decode_saved_packet(
    code: u8,
    length: usize,
    data: &[u8],
    result: &mut String,
) -> Result<(), RichTextError> {
    let numeric = |digits: usize, terminator: bool| -> Result<i32, RichTextError> {
        if data.len() != digits + usize::from(terminator)
            || (terminator && data.last() != Some(&1))
            || data.first().is_none_or(|&b| b < 14)
            || data[1..digits].iter().any(|&b| !(14..78).contains(&b))
        {
            return Err(RichTextError::SavedPacket(format!(
                "invalid saved text packet {code:#x} numeric payload"
            )));
        }
        Ok(data[..digits]
            .iter()
            .fold(0, |value, &b| value * 64 + i32::from(b - 14)))
    };
    match code {
        2 => {
            let value = numeric(3, true)?;
            let _ = write!(result, "\\c[{value}]");
        }
        3 => {
            let digits = match length {
                5 => 1,
                6 => 2,
                _ => {
                    return Err(RichTextError::SavedPacket(
                        "invalid saved font-size packet".into(),
                    ));
                }
            };
            let value = numeric(digits, true)?;
            let _ = write!(result, "\\f[{value}]");
        }
        0x11 => {
            let value = numeric(1, true)?.clamp(0, 4);
            let _ = write!(result, "\\font[{value}]");
        }
        0x12 => {
            let value = numeric(2, false)? - 1000;
            let _ = write!(result, "\\space[{value}]");
        }
        0x13..=0x15 if data.is_empty() => {
            result.push_str(["<L>", "<C>", "<R>"][usize::from(code - 0x13)]);
        }
        0x18 | 0x19 | 0x1d => {
            let tag = match code {
                0x18 => "mx",
                0x19 => "my",
                _ => "ax",
            };
            let value = numeric(2, true)? - 5000;
            let _ = write!(result, "\\{tag}[{value}]");
        }
        7 if data.len() == 1 => {
            let value = i32::from(data[0]) - 120;
            let _ = write!(result, "\\-[{value}]");
        }
        // Instant reveal does not alter final saved pixels.
        0x20 if data.is_empty() => {}
        0x21 => {
            let value = numeric(3, false)? - 1;
            let _ = write!(result, "\\cE[{value}]");
        }
        0x23 => {
            let value = numeric(2, true)?;
            let _ = write!(result, "\\wE[{value}]");
        }
        0x24 => {
            let value = numeric(3, false)? - 1;
            let _ = write!(result, "\\cS[{value}]");
        }
        0x28 if data.is_empty() => result.push_str("\\sh+"),
        0x29 if data.is_empty() => result.push_str("\\sh-"),
        0x2b => {
            let value = numeric(3, false)? - 1;
            let _ = write!(result, "\\cR[{value}]");
        }
        _ => {
            return Err(RichTextError::SavedPacket(format!(
                "unsupported saved text packet {code:#x}"
            )));
        }
    }
    Ok(())
}

/// Extracts plain visible text (honoring optional `max_runs` progressive reveal character count)
/// and the first specified `\f[n]` font size from WOLF rich-text markup.
pub fn extract_visible_text(
    source: &str,
    max_runs: Option<usize>,
    default_font_size: u32,
) -> (String, u32) {
    let Ok(tokens) = parse_rich_text_lenient(source) else {
        return (source.to_owned(), default_font_size);
    };
    let mut font_size = default_font_size;
    let mut found_font = false;
    let mut out = String::new();
    let mut emitted_runs = 0usize;
    for tok in tokens {
        match tok {
            RichTextToken::FontSize(sz) if !found_font => {
                font_size = if sz == 0 { default_font_size } else { sz };
                found_font = true;
            }
            RichTextToken::FontSizeDelta(delta) if !found_font => {
                font_size = (font_size as i32).saturating_add(delta).clamp(2, 999) as u32;
                found_font = true;
            }
            RichTextToken::NewLine => {
                out.push('\n');
            }
            RichTextToken::Text(s) | RichTextToken::Ruby { base: s, .. } => {
                for ch in s.chars() {
                    if let Some(limit) = max_runs
                        && emitted_runs >= limit
                    {
                        return (out, font_size);
                    }
                    out.push(ch);
                    emitted_runs += 1;
                }
            }
            _ => {}
        }
    }
    (out, font_size)
}
