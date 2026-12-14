//! IDA-verified WOLF rich-text control parser, variable expansion hooks, pure layout, and
//! [`TextReveal`] progressive timing state.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_text.rs`, `native_media/text.rs`, `native_values.rs`:
//! `94D980`, `94FC50`, `973B30`, `975D10`, `98E2F0`, `9737C0`, `993B90`).
//! Performs zero CPU glyph rasterization; layout consumes [`TextMetricsProvider`] and emits
//! positioned runs + reveal schedule for downstream texture/GPU rendering.

use crate::host::{HostError, TextMeasureStyle, TextMetricsProvider};
use crate::render_scene::{DynamicTextRun, DynamicTextRunKind};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use thiserror::Error;

/// Maximum input/expanded byte budget (`1 MiB` for markup, `16 MiB` for window title).
const MAX_MARKUP_BYTES: usize = 1 << 20;
const MAX_TITLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_OPERATIONS: usize = 16_384;
const MAX_EXPANSION_PASSES: usize = 100;

/// Standard WOLF frame pauses for `\.` (quarter-second at 60fps) and `\|` (1 second at 60fps).
pub const SHORT_WAIT_FRAMES: u32 = 15;
pub const LONG_WAIT_FRAMES: u32 = 60;

/// Errors returned by rich-text expansion, parsing, saved-packet decoding, or layout.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RichTextError {
    #[error("rich text source exceeds byte budget or contains forbidden control bytes")]
    SourceLimitOrControl,
    #[error("rich text token count exceeded limit")]
    OperationLimit,
    #[error("rich text integer overflow")]
    IntegerOverflow,
    #[error("unterminated rich text control sequence")]
    UnterminatedControl,
    #[error("unsupported inline image path")]
    InvalidImagePath,
    #[error("unsupported rich text control near {0:?}")]
    UnsupportedControl(String),
    #[error("variable expansion failed: {0}")]
    ExpansionFailed(String),
    #[error("variable expansion did not settle within 100 passes")]
    ExpansionDidNotSettle,
    #[error("saved text packet error: {0}")]
    SavedPacket(String),
    #[error("rich text layout overflow or extent budget exceeded: {0}")]
    LayoutLimit(String),
    #[error("host text metrics error: {0}")]
    Host(#[from] HostError),
}

/// Text line alignment selected by `<L>`, `<C>`, and `<R>`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum TextAlign {
    #[default]
    Left = 0,
    Center = 1,
    Right = 2,
}

/// Parsed WOLF rich-text inline token (`94D980` / `94FC50`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RichTextToken {
    /// Literal visible text segment.
    Text(String),
    /// `\f[n]` — font pixel size clamped to `2..=999`.
    FontSize(u32),
    /// `\f+[n]` — relative font pixel size delta (`style.font_size + n`, clamped to `2..=999`, IDA `sub_95B460 case 38`).
    FontSizeDelta(i32),
    /// `\font[n]` — font face slot clamped to `0..=4` (main + 4 sub-fonts, incl. `SysS[67]`).
    FontFace(u8),
    /// `\c[n]` — palette/color index.
    Color(i32),
    /// `\cE[n]` — outline color index clamped to `-1..=9999`.
    OutlineColor(i32),
    /// `\wE[n]` — outline pixel width clamped to `1..=5`.
    OutlineWidth(u8),
    /// `\-[n]` — character horizontal compression clamped to `-100..=100`.
    CharacterCompression(i32),
    /// `\space[n]` — line spacing delta clamped to `-1000..=1000`.
    LineSpacing(i32),
    /// `<L>`, `<C>`, `<R>` — horizontal line alignment.
    Align(TextAlign),
    /// `\ax[n]` — absolute horizontal cursor position clamped to `-5000..=5000`.
    AbsoluteX(i32),
    /// `\mx[n]` — relative horizontal cursor delta clamped to `-5000..=5000`.
    OffsetX(i32),
    /// `\my[n]` — relative vertical cursor delta clamped to `-5000..=5000`.
    OffsetY(i32),
    /// `\img[path]` — inline image resource path (native dimensions, scaled by `\isize[n]`).
    Image(String),
    /// `\imgS[path]` — sharp (`くっきり` / `DX_DRAWMODE_NEAREST`) inline image using native
    /// dimensions scaled ONLY by `\isize[n] / 100` (`GamePro.exe` `0x45df0c`, `0x45e7cb..0x45e7d5`).
    ImageScaled(String),
    /// `\i[n]` — built-in `BasicData/icon{:03}.png` inline icon (scaled by `\isize[n]`).
    Icon(i32),
    /// `\isize[n]` — inline image/icon scale percentage clamped to `1..=1000` (default `100`).
    ImageScalePercent(u32),
    /// `\n` or `\r\n` — line break.
    NewLine,
    /// `\>` — begin instant text reveal span.
    InstantStart,
    /// `\<` — end instant text reveal span.
    InstantEnd,
    /// `\w[n]` — pause progressive text reveal for `n` frames (`0..=1_000_000`).
    WaitFrames(u32),
    /// `\|` — long pause during progressive text reveal (`60` frames).
    WaitLong,
    /// `\.` — short pause during progressive text reveal (`15` frames).
    WaitShort,
    /// `\E` / `\e` — enable or disable text outline/edge rendering.
    Edge(bool),
    /// `\ay[n]` — absolute vertical cursor position clamped to `-5000..=5000`.
    AbsoluteY(i32),
    /// `\!` — wait for player confirmation mid-message.
    WaitConfirm,
    /// `\^` — auto-close message without waiting for confirmation.
    AutoClose,
    /// `\iS[n]` — sharp (`くっきり` / `DX_DRAWMODE_NEAREST`) built-in `BasicData/icon{:03}.png`
    /// inline icon using native dimensions scaled ONLY by `\isize[n] / 100` (`GamePro.exe`
    /// `0x45ddd8`, `0x45e7cb..0x45e7d5`).
    IconScaled(i32),
    /// `\cS[n]` — drop-shadow palette/color index clamped to `-1..=9999` (`-1` = default black,
    /// `GamePro.exe` `0x45f5e8` / `0x45a020`).
    ShadowColor(i32),
    /// `\cR[n]` — ruby text palette/color index clamped to `-1..=9999` (`GamePro.exe` `0x94949e`).
    RubyColor(i32),
    /// `\sh+` / `\sh-` — enable or disable text drop-shadow rendering (`GamePro.exe` `0x45f753` / `0x45f76e`).
    Shadow(bool),
    /// `\r[base,ruby]` — WOLF 3.x ruby annotation rendered centered above `base` text.
    Ruby { base: String, ruby: String },
    /// `\sp[n]` — inline progressive reveal speed change (`0` = instant, `1..=10_000` units/sec).
    TextSpeed(i32),
    /// `\m[n]` — explicit line maximum height / baseline floor (`0` resets to natural glyph height,
    /// `1..=999` snaps to native WOLF font steps and governs baseline alignment & newline pitch).
    LineHeight(u32),
    /// `\A+` / `\A-` — enable or disable antialiased text rasterization.
    Antialias(bool),
}

/// Value returned by a variable-expansion callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandedValue {
    Number(i32),
    Text(String),
}

impl ExpandedValue {
    pub fn into_text(self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::Text(s) => s,
        }
    }
}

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
                    .ok_or_else(|| {
                        RichTextError::ExpansionFailed("common address overflow".into())
                    })?;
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
                    && ![
                        "\\f[", "\\mx[", "\\my[", "\\img[", "\\imgS[", "\\i[", "\\iS[", "\\isize[",
                        "\\font[", "\\space[", "\\c[", "\\ax[", "\\ay[", "\\wE[", "\\cE[", "\\cS[",
                        "\\cR[", "\\r[", "\\at[", "\\sp[", "\\m[", "\\-[", "\\w[",
                    ]
                    .iter()
                    .any(|p| suffix.starts_with(p))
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
        if tail.starts_with('\n') {
            items.push(RichTextToken::NewLine);
            cursor += 1;
            continue;
        }
        if tail.starts_with("\r\n") {
            items.push(RichTextToken::NewLine);
            cursor += 2;
            continue;
        }
        if tail.starts_with('\r') && lenient {
            cursor += 1;
            continue;
        }
        if tail.starts_with("\\>") {
            items.push(RichTextToken::InstantStart);
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\<") {
            items.push(RichTextToken::InstantEnd);
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\|") {
            items.push(RichTextToken::WaitLong);
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\.") {
            items.push(RichTextToken::WaitShort);
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\n") {
            items.push(RichTextToken::NewLine);
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\N") {
            items.push(RichTextToken::Edge(false));
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\A-") {
            items.push(RichTextToken::Antialias(false));
            cursor += 3;
            continue;
        }
        if tail.starts_with("\\A+") {
            items.push(RichTextToken::Antialias(true));
            cursor += 3;
            continue;
        }
        if tail.starts_with("\\sh+") {
            items.push(RichTextToken::Shadow(true));
            cursor += 4;
            continue;
        }
        if tail.starts_with("\\sh-") {
            items.push(RichTextToken::Shadow(false));
            cursor += 4;
            continue;
        }
        if tail.starts_with("\\E") {
            items.push(RichTextToken::Edge(true));
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\e") {
            items.push(RichTextToken::Edge(false));
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\!") {
            items.push(RichTextToken::WaitConfirm);
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\^") {
            items.push(RichTextToken::AutoClose);
            cursor += 2;
            continue;
        }
        if tail.starts_with("\\\\") {
            items.push(RichTextToken::Text("\\".to_owned()));
            cursor += 2;
            continue;
        }
        if let Some((tag, align)) = [
            ("<L>", TextAlign::Left),
            ("<C>", TextAlign::Center),
            ("<R>", TextAlign::Right),
        ]
        .into_iter()
        .find(|(tag, _)| tail.starts_with(tag))
        {
            items.push(RichTextToken::Align(align));
            cursor += tag.len();
            continue;
        }
        let bracket_control = [
            ("\\f+[", 23u8),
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
        ]
        .into_iter()
        .find(|(prefix, _)| tail.starts_with(prefix));

        if let Some((prefix, kind)) = bracket_control {
            let Some(rel_end) = tail[prefix.len()..].find(']') else {
                if lenient {
                    items.push(RichTextToken::Text(tail.to_owned()));
                    break;
                }
                return Err(RichTextError::UnterminatedControl);
            };
            let end = rel_end + prefix.len();
            let argument = &tail[prefix.len()..end];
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
                18 => {
                    // `\sp[n]` — inline progressive reveal speed change (`0` = instant, else units/sec).
                    if let Ok(speed) = parse_control_int(argument) {
                        items.push(RichTextToken::TextSpeed(speed.clamp(0, 10_000)));
                    }
                }
                14 => {
                    // `\at[n]` — validated and consumed cleanly.
                    let _ = parse_control_int(argument);
                }
                19 => {
                    // `\m[n]` — explicit line maximum height / baseline floor (`0..=999`).
                    items.push(RichTextToken::LineHeight(
                        parse_control_int(argument)?.clamp(0, 999) as u32,
                    ));
                }
                15 => {
                    let icon_id = parse_control_int(argument)?;
                    if icon_id >= 0 {
                        items.push(RichTextToken::Icon(icon_id));
                    }
                }
                16 => {
                    if argument.is_empty()
                        || argument.len() > 4096
                        || argument.contains(['[', '\n', '\r'])
                    {
                        if !lenient {
                            return Err(RichTextError::InvalidImagePath);
                        }
                    } else {
                        items.push(RichTextToken::ImageScaled(argument.to_owned()));
                    }
                }
                17 => items.push(RichTextToken::ImageScalePercent(
                    parse_control_int(argument)?.clamp(1, 1000) as u32,
                )),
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
                _ => {
                    if argument.is_empty()
                        || argument.len() > 4096
                        || argument.contains(['[', '\n', '\r'])
                    {
                        if !lenient {
                            return Err(RichTextError::InvalidImagePath);
                        }
                    } else {
                        items.push(RichTextToken::Image(argument.to_owned()));
                    }
                }
            }
            cursor += end + 1;
        } else if tail.starts_with(['\\', '\r']) {
            if lenient {
                // Skip unrecognized backslash escape (`\X[...]` or `\X`) without failing gameplay.
                if let Some(after_bs) = tail.strip_prefix('\\') {
                    let alpha_len = after_bs
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
                        .count();
                    if after_bs.as_bytes().get(alpha_len) == Some(&b'[')
                        && let Some(close) = after_bs[alpha_len..].find(']')
                    {
                        cursor += 1 + alpha_len + close + 1;
                    } else if let Some(ch) = after_bs.chars().next() {
                        cursor += 1 + ch.len_utf8();
                    } else {
                        cursor += 1;
                    }
                } else {
                    cursor += 1;
                }
            } else {
                return Err(RichTextError::UnsupportedControl(tail.to_owned()));
            }
        } else {
            let len = tail.find(['\\', '\r', '\n', '<']).unwrap_or(tail.len());
            let len = if len == 0 {
                tail.chars().next().unwrap().len_utf8()
            } else {
                len
            };
            items.push(RichTextToken::Text(tail[..len].to_owned()));
            cursor += len;
        }
    }
    Ok(items)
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
        let code = packet[2];
        let data = &packet[3..];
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
            2 => result.push_str(&format!("\\c[{}]", numeric(3, true)?)),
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
                result.push_str(&format!("\\f[{}]", numeric(digits, true)?));
            }
            0x11 => result.push_str(&format!("\\font[{}]", numeric(1, true)?.clamp(0, 4))),
            0x12 => result.push_str(&format!("\\space[{}]", numeric(2, false)? - 1000)),
            0x13..=0x15 if data.is_empty() => {
                result.push_str(["<L>", "<C>", "<R>"][usize::from(code - 0x13)]);
            }
            0x18 | 0x19 | 0x1d => {
                let tag = match code {
                    0x18 => "mx",
                    0x19 => "my",
                    _ => "ax",
                };
                result.push_str(&format!("\\{tag}[{}]", numeric(2, true)? - 5000));
            }
            7 if data.len() == 1 => {
                result.push_str(&format!("\\-[{}]", i32::from(data[0]) - 120));
            }
            // Instant reveal does not alter final saved pixels.
            0x20 if data.is_empty() => {}
            0x21 => {
                let value = numeric(3, false)? - 1;
                result.push_str(&format!("\\cE[{value}]"));
            }
            0x23 => {
                let value = numeric(2, true)?;
                result.push_str(&format!("\\wE[{value}]"));
            }
            0x24 => {
                let value = numeric(3, false)? - 1;
                result.push_str(&format!("\\cS[{value}]"));
            }
            0x28 if data.is_empty() => {
                result.push_str("\\sh+");
            }
            0x29 if data.is_empty() => {
                result.push_str("\\sh-");
            }
            0x2b => {
                let value = numeric(3, false)? - 1;
                result.push_str(&format!("\\cR[{value}]"));
            }
            _ => {
                return Err(RichTextError::SavedPacket(format!(
                    "unsupported saved text packet {code:#x}"
                )));
            }
        }
        cursor += length;
    }
    if !visible {
        return Ok(String::new());
    }
    Ok(result)
}

/// Native WOLF 3.5+ inline rich-text image slice mode (`kalwud_372` `Game.exe` `sub_95B460`
/// `0x95F363..0x95FF3F`, `GamePro.exe` `0x979C23..0x97A076`, Official WOLF 3.739 Changelog).
///
/// Mutually exclusive leading `<...>` prefix before the asset path inside `\img[...]` / `\imgS[...]`
/// (and supported uniformly on resolved `\i[...]` / `\iS[...]` icon paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InlineImageSlice {
    /// Plain uncropped inline image.
    Full,
    /// `<CUT/X<x0>-<x1>/Y<y0>-<y1>><path>` — crop pixel rectangle `[x0, x1) × [y0, y1)`.
    Cut { x0: i32, x1: i32, y0: i32, y1: i32 },
    /// `<DIV/X<cols>/Y<rows>/<cell>><path>` — 1-based row-major divided sprite-sheet cell.
    Div {
        cols: u32,
        rows: u32,
        /// 1-based cell index (`>= 1`), clamped to `1..=(actual_cols * actual_rows)`.
        cell: u32,
    },
    /// `<ANIME/X<cols>/Y<rows>/<speed_frames>><path>` — row-major animated sprite sheet advancing
    /// 1 frame every `speed_frames` ticks (`(dword_14AD598 / speed_frames) % total_frames`).
    Anime {
        cols: u32,
        rows: u32,
        /// Frames per animation step (`>= 1`).
        speed_frames: u32,
    },
}

/// Parsed WOLF 3.5+ inline rich-text graphic specification (`sub_95B460` `0x95F363..0x95FF3F`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InlineImageSpec {
    /// Underlying VFS/asset image path with any valid `<CUT/...>`/`<DIV/...>`/`<ANIME/...>`
    /// prefix stripped.
    pub path: String,
    /// Slice/crop/animation directive extracted from the prefix, or [`InlineImageSlice::Full`].
    pub kind: InlineImageSlice,
}

impl InlineImageSpec {
    /// Parses a raw inline image argument (e.g. `"<DIV/X3/Y4/5>Pic/Test.jpg"` or `"BasicData/icon001.png"`).
    pub fn parse(raw: &str) -> Self {
        parse_inline_image_spec(raw)
    }

    /// Returns `true` when this inline image animates over time (`<ANIME/...>`).
    pub const fn is_animated(&self) -> bool {
        matches!(self.kind, InlineImageSlice::Anime { .. })
    }

    /// Returns the animation step bucket `(tick % 10_000_000) / speed_frames` for `<ANIME/...>`
    /// specs, or `None` for static specs (`Full`, `Cut`, `Div`).
    ///
    /// Downstream dynamic-text raster caches (e.g. `wolf-web/src/host_bridge.rs`) can include this
    /// step value in their cache key so animated inline icons re-rasterize only on frame advances.
    pub const fn animation_step(&self, tick: u64) -> Option<u64> {
        match self.kind {
            InlineImageSlice::Anime { speed_frames, .. } => {
                let speed = if speed_frames == 0 { 1 } else { speed_frames };
                Some((tick % 10_000_000) / (speed as u64))
            }
            InlineImageSlice::Full
            | InlineImageSlice::Cut { .. }
            | InlineImageSlice::Div { .. } => None,
        }
    }

    /// Resolves the `[src_x, src_y, src_w, src_h]` pixel sub-rectangle within a decoded texture
    /// of dimensions `sheet_size = [width, height]` at global frame counter `tick`
    /// (`dword_14AD598`, wrapping modulo `10_000_000` per `sub_A25A20` `0xA26146..0xA2615B`).
    ///
    /// Returns `[0, 0, 0, 0]` if either dimension of `sheet_size` is `0`.
    pub fn resolve_rect(&self, sheet_size: [u32; 2], tick: u64) -> [u32; 4] {
        let [sheet_w, sheet_h] = sheet_size;
        if sheet_w == 0 || sheet_h == 0 {
            return [0, 0, 0, 0];
        }
        match self.kind {
            InlineImageSlice::Full => [0, 0, sheet_w, sheet_h],
            InlineImageSlice::Cut { x0, x1, y0, y1 } => {
                let bw = sheet_w.min(i32::MAX as u32) as i32;
                let bh = sheet_h.min(i32::MAX as u32) as i32;
                let cx = x0.clamp(0, bw - 1);
                let cy = y0.clamp(0, bh - 1);
                let max_w = (bw - cx).max(1);
                let max_h = (bh - cy).max(1);
                let cw = x1.saturating_sub(x0).clamp(1, max_w);
                let ch = y1.saturating_sub(y0).clamp(1, max_h);
                [cx as u32, cy as u32, cw as u32, ch as u32]
            }
            InlineImageSlice::Div { cols, rows, cell } => {
                // Exact `sub_95B460` `0x95FE46..0x95FEF5`:
                // cell_w = max(W / cols, 1), cell_h = max(H / rows, 1),
                // actual_cols = W / cell_w, actual_rows = H / cell_h,
                // idx0 = clamp(cell - 1, 0, actual_cols * actual_rows - 1), row-major.
                let cols = cols.max(1);
                let rows = rows.max(1);
                let cell_w = (sheet_w / cols).max(1);
                let cell_h = (sheet_h / rows).max(1);
                let actual_cols = (sheet_w / cell_w).max(1);
                let actual_rows = (sheet_h / cell_h).max(1);
                let total_cells = actual_cols.saturating_mul(actual_rows).max(1);
                let idx0 = cell.saturating_sub(1).min(total_cells - 1);
                let col = idx0 % actual_cols;
                let row = idx0 / actual_cols;
                [col * cell_w, row * cell_h, cell_w, cell_h]
            }
            InlineImageSlice::Anime {
                cols,
                rows,
                speed_frames,
            } => {
                // Exact `sub_95B460` `0x95FD69..0x95FDEB`:
                // frame_idx = ((dword_14AD598 / speed_frames) % (actual_cols * actual_rows)),
                // row-major (col = frame_idx % actual_cols, row = frame_idx / actual_cols).
                let cols = cols.max(1);
                let rows = rows.max(1);
                let speed = u64::from(speed_frames.max(1));
                let cell_w = (sheet_w / cols).max(1);
                let cell_h = (sheet_h / rows).max(1);
                let actual_cols = (sheet_w / cell_w).max(1);
                let actual_rows = (sheet_h / cell_h).max(1);
                let total_frames = u64::from(actual_cols)
                    .saturating_mul(u64::from(actual_rows))
                    .max(1);
                let frame_idx = ((tick % 10_000_000) / speed) % total_frames;
                let col = (frame_idx % u64::from(actual_cols)) as u32;
                let row = (frame_idx / u64::from(actual_cols)) as u32;
                [col * cell_w, row * cell_h, cell_w, cell_h]
            }
        }
    }
}

/// Parses a WOLF 3.5+ inline graphic specification (`sub_95B460` `0x95F363..0x95FA39`):
/// - `<CUT/X<x0>-<x1>/Y<y0>-<y1>><path>`
/// - `<ANIME/X<cols>/Y<rows>/<speed_frames>><path>`
/// - `<DIV/X<cols>/Y<rows>/<cell_1based>><path>`
///
/// Only a single leading tag is recognized (matching native mutually-exclusive `if/else if`).
/// Malformed or unrecognized prefixes fall back to [`InlineImageSlice::Full`] with `raw` intact.
pub fn parse_inline_image_spec(raw: &str) -> InlineImageSpec {
    if !raw.starts_with('<') {
        return InlineImageSpec {
            path: raw.to_owned(),
            kind: InlineImageSlice::Full,
        };
    }

    let Some(gt) = raw.find('>') else {
        return InlineImageSpec {
            path: raw.to_owned(),
            kind: InlineImageSlice::Full,
        };
    };
    let rest = &raw[gt + 1..];

    // 1. `<CUT/X<x0>-<x1>/Y<y0>-<y1>><path>` (native `0x95F363`, `len >= 14`)
    if raw.len() >= 14
        && raw
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("<CUT/X"))
        && gt > 6
    {
        let body = &raw[6..gt];
        if let Some(slash_y) = body.to_ascii_uppercase().find("/Y") {
            let parse_span = |part: &str| -> Option<(i32, i32)> {
                let dash = part.get(1..)?.find('-').map(|idx| idx + 1)?;
                let a: i32 = part[..dash].trim().parse().ok()?;
                let b: i32 = part[dash + 1..].trim().parse().ok()?;
                Some((a, b))
            };
            if let Some((x0, x1)) = parse_span(&body[..slash_y])
                && let Some((y0, y1)) = parse_span(&body[slash_y + 2..])
            {
                return InlineImageSpec {
                    path: rest.to_owned(),
                    kind: InlineImageSlice::Cut { x0, x1, y0, y1 },
                };
            }
        }
        return InlineImageSpec {
            path: raw.to_owned(),
            kind: InlineImageSlice::Full,
        };
    }

    // 2. `<ANIME/X<cols>/Y<rows>/<speed_frames>><path>` (native `0x95F548`, `len >= 14`)
    if raw.len() >= 14
        && raw
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("<ANIME/X"))
        && gt > 8
    {
        let body = &raw[8..gt];
        if let Some(slash_y) = body.to_ascii_uppercase().find("/Y") {
            let after_y = &body[slash_y + 2..];
            if let Some(slash_speed) = after_y.find('/')
                && let Ok(cols) = body[..slash_y].trim().parse::<i32>()
                && let Ok(rows) = after_y[..slash_speed].trim().parse::<i32>()
                && let Ok(speed) = after_y[slash_speed + 1..].trim().parse::<i32>()
            {
                return InlineImageSpec {
                    path: rest.to_owned(),
                    kind: InlineImageSlice::Anime {
                        cols: cols.max(1) as u32,
                        rows: rows.max(1) as u32,
                        speed_frames: speed.max(1) as u32,
                    },
                };
            }
        }
        return InlineImageSpec {
            path: raw.to_owned(),
            kind: InlineImageSlice::Full,
        };
    }

    // 3. `<DIV/X<cols>/Y<rows>/<cell_1based>><path>` (native `0x95F7B6`, `len >= 12`)
    if raw.len() >= 12
        && raw
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("<DIV/X"))
        && gt > 6
    {
        let body = &raw[6..gt];
        if let Some(slash_y) = body.to_ascii_uppercase().find("/Y") {
            let after_y = &body[slash_y + 2..];
            if let Some(slash_cell) = after_y.find('/')
                && let Ok(cols) = body[..slash_y].trim().parse::<i32>()
                && let Ok(rows) = after_y[..slash_cell].trim().parse::<i32>()
                && let Ok(cell) = after_y[slash_cell + 1..].trim().parse::<i32>()
            {
                return InlineImageSpec {
                    path: rest.to_owned(),
                    kind: InlineImageSlice::Div {
                        cols: cols.max(1) as u32,
                        rows: rows.max(1) as u32,
                        cell: cell.max(1) as u32,
                    },
                };
            }
        }
        return InlineImageSpec {
            path: raw.to_owned(),
            kind: InlineImageSlice::Full,
        };
    }

    InlineImageSpec {
        path: raw.to_owned(),
        kind: InlineImageSlice::Full,
    }
}

/// Kind of laid-out visual element inside a [`RichTextLayout`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutRunKind {
    Text {
        text: String,
        style: TextMeasureStyle,
    },
    Image {
        /// Raw inline image specification string (may carry a leading `<CUT/...>`, `<DIV/...>`,
        /// or `<ANIME/...>` prefix — decode with [`parse_inline_image_spec`]).
        path: String,
    },
}

fn default_shadow_color() -> i32 {
    -1
}

/// Single positioned glyph/text/image element inside a laid-out text box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionedRun {
    pub kind: LayoutRunKind,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Progressive reveal threshold unit (ASCII = 1, non-ASCII = 2, newline = 1).
    pub reveal_at: u32,
    /// Active line alignment when this run was emitted.
    #[serde(default)]
    pub align: TextAlign,
    /// Active character compression (`\-[n]` / `cfg[10]`) when this run was emitted.
    #[serde(default)]
    pub letter_spacing: i32,
    /// Active `\cS[n]` drop-shadow color palette index (`-1` = default black, `0..=9999` = palette).
    #[serde(default = "default_shadow_color")]
    pub shadow_color: i32,
    /// Per-run `\sh+` (`Some(true)`) / `\sh-` (`Some(false)`) drop-shadow toggle override
    /// (`None` = inherit global `Sys[21]`).
    #[serde(default)]
    pub shadow_override: Option<bool>,
}

/// Resolved per-run drop-shadow specification aligned 1-to-1 with [`OverlayRunsLayout::runs`]
/// and [`TextReveal::runs`], carrying `\sh+`/`\sh-` offset overrides and `\cS[n]` RGB colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunShadowStyle {
    /// Effective drop-shadow pixel offset (`-8..=8`, `0` = disabled).
    pub offset: i32,
    /// Palette-resolved drop-shadow RGB color (`[0, 0, 0]` by default).
    pub color_rgb: [u8; 3],
}

/// Snaps a text overlay's `[x, y, width, height]` origin to integer pixel coordinates when
/// `snap` is `true` (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
pub fn snap_text_overlay_rect(rect: [f32; 4], snap: bool) -> [f32; 4] {
    if snap {
        [rect[0].round(), rect[1].round(), rect[2], rect[3]]
    } else {
        rect
    }
}

/// Pause point injected into progressive reveal by `\w[n]`, `\|`, or `\.`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevealWait {
    /// Reveal unit boundary at which this pause triggers.
    pub at_unit: u32,
    /// Number of host ticks to pause before resuming reveal.
    pub frames: u32,
}

/// Inline progressive reveal speed change injected by `\sp[n]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevealSpeedChange {
    /// Reveal unit boundary at which the new speed takes effect.
    pub at_unit: u32,
    /// New reveal rate (`0` = instant, `1..=10_000` units per 30 ticks).
    pub rate: i32,
}

/// Pure-data laid-out rich text ready for on-demand rasterization or progressive reveal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RichTextLayout {
    pub width: u32,
    pub height: u32,
    pub runs: Vec<PositionedRun>,
    pub reveal_units: u32,
    pub instant_ranges: Vec<[u32; 2]>,
    pub wait_points: Vec<RevealWait>,
    #[serde(default)]
    pub speed_changes: Vec<RevealSpeedChange>,
    /// Whether downstream text-overlay placement should snap origins to integer pixel coordinates
    /// (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
    #[serde(default)]
    pub snap_integer_coords: bool,
}

/// Options controlling [`layout_rich_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOptions {
    pub default_font_size: u32,
    pub default_line_spacing: i32,
    pub spacing_scale: i32,
    /// Split text runs per character so progressive reveal advances glyph-by-glyph.
    pub progressive: bool,
    /// Reset `line_height = 0` on `\ay[n]` (WOLF `v >= 220`, `cappy_game.exe 0x4a216a..0x4a217a`).
    pub reset_line_height_on_ay: bool,
    /// Native WOLF text backbuffer divisor (`base_draw_scale`, `GamePro.exe` `0x4c382d..0x4c3874`)
    /// for `\ax[n]`, `\ay[n]`, `\mx[n]`, `\my[n]` (`2` on `320×240` logical viewports or when
    /// `base_screen_scale == 2`, `3` when `base_screen_scale >= 3`, `1` otherwise). Text metrics,
    /// inline icon advances, newlines, and `(line_height - item_h)` scale by `cursor_scale`,
    /// whereas cursor tags operate directly in raw backbuffer sub-units.
    pub cursor_scale: i32,
    /// Global horizontal character tracking squeeze in pixels from `Game.dat` `configuration[10]`
    /// (`GamePro.exe` `0x46090e..0x460952`: subtracts `(cfg10 * width_class * cursor_scale) / 2`
    /// sub-units per glyph, additive with `\-[n]`; `0` = disabled).
    pub char_spacing_squeeze: i32,
    /// Snap text overlay coordinates to integer pixel boundaries (`Game.dat` `configuration[14] >= 1`,
    /// `GamePro.exe` `0x4b03dd`).
    pub snap_integer_coords: bool,
    /// Explicit ruby annotation font size from `Sys[23]` (`0` = automatic `(font_size / 2).max(4)`).
    pub ruby_font_size: u32,
    /// Legacy WOLF `<= 2.02` (`Game.dat` `behavior_version_word <= 202`, `Game.exe` `0x49f667` +
    /// `0x49f6f5`): a leading `\n` emitted before any visible glyph/icon/cursor tag advances Y by 0.
    pub skip_leading_newline: bool,
}

/// Resolves WOLF's native text backbuffer cursor divisor (`base_draw_scale` in
/// `GamePro.exe` `0x4c382d..0x4c3874`) from logical `viewport` and `base_screen_scale`.
pub const fn resolve_rich_text_cursor_scale(viewport: [u32; 2], base_screen_scale: u32) -> i32 {
    if viewport[0] == 320 && viewport[1] == 240 {
        2
    } else if base_screen_scale >= 3 {
        3
    } else if base_screen_scale >= 2 {
        2
    } else {
        1
    }
}

/// Snaps small font sizes to native WOLF quantization steps when `cursor_scale >= 2`
/// (`GamePro.exe` `0x45a250..0x45a2bf` jump table `0x45a378`: `4 -> 3`, `5 -> 6`, `9 -> 8`,
/// `11 -> 10`, `13 -> 12`), leaving `cursor_scale <= 1` (`640×480`+) and all other sizes unchanged.
pub const fn snap_native_font_size(size_px: u32, cursor_scale: i32) -> u32 {
    let clamped = if size_px < 2 {
        2
    } else if size_px > 999 {
        999
    } else {
        size_px
    };
    if cursor_scale >= 2 {
        match clamped {
            4 => 3,
            5 => 6,
            9 => 8,
            11 => 10,
            13 => 12,
            other => other,
        }
    } else {
        clamped
    }
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            default_font_size: 20,
            default_line_spacing: 0,
            spacing_scale: 32,
            progressive: false,
            reset_line_height_on_ay: true,
            cursor_scale: 1,
            char_spacing_squeeze: 0,
            snap_integer_coords: false,
            ruby_font_size: 0,
            skip_leading_newline: false,
        }
    }
}

/// Lays out WOLF rich-text markup using [`TextMetricsProvider`] without rasterizing pixels.
///
/// Matches GamePro `973B30` / `975D10` / `975AC3` baseline alignment, row widths,
/// `<L>`/`<C>`/`<R>` centering, `\-[n]` per-glyph compression, `\>`/`\<` instant ranges,
/// and `\w[]`/`\|`/`\.` wait points.
pub fn layout_rich_text(
    source: &str,
    options: LayoutOptions,
    metrics: &mut impl TextMetricsProvider,
) -> Result<RichTextLayout, RichTextError> {
    let tokens = parse_rich_text(source)?;
    layout_rich_text_tokens(tokens, options, metrics)
}

/// Lenient variant of [`layout_rich_text`] for runtime `150` text pictures and `101` messages.
pub fn layout_rich_text_lenient(
    source: &str,
    options: LayoutOptions,
    metrics: &mut impl TextMetricsProvider,
) -> Result<RichTextLayout, RichTextError> {
    let tokens = parse_rich_text_lenient(source)?;
    layout_rich_text_tokens(tokens, options, metrics)
}

/// Persistent formatting state carried across newline-joined `102` choice rows (`Game.exe`
/// `sub_458E60` + `sub_4DB5B0` + `sub_48F900`: all options are concatenated with `"\n"` and laid
/// out by one rich-text pass, so `\f[N]`, `\E`, `\c[N]`, `\font[N]`, etc. carry to later options).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RichTextLayoutCarry {
    pub style: TextMeasureStyle,
    pub line_spacing: i32,
    pub alignment: TextAlign,
    pub compression: i32,
    pub icon_scale_pct: u32,
    pub shadow_color: i32,
    pub ruby_color: Option<i32>,
    pub shadow_override: Option<bool>,
}

impl RichTextLayoutCarry {
    /// Initializes persistent rich-text formatting state from [`LayoutOptions`].
    pub const fn from_options(options: LayoutOptions) -> Self {
        let cursor_scale = if options.cursor_scale < 1 {
            1
        } else {
            options.cursor_scale
        };
        Self {
            style: TextMeasureStyle {
                font_size: snap_native_font_size(options.default_font_size, cursor_scale),
                font_face: 0,
                color: 0,
                outline_width: 0,
                outline_color: -1,
                antialias: true,
            },
            line_spacing: options.default_line_spacing,
            alignment: TextAlign::Left,
            compression: 0,
            icon_scale_pct: 100,
            shadow_color: -1,
            ruby_color: None,
            shadow_override: None,
        }
    }
}

/// Lenient variant of [`layout_rich_text`] that reads and updates a [`RichTextLayoutCarry`]
/// across consecutive option strings (matching native `102` choice concatenation).
pub fn layout_rich_text_lenient_with_carry(
    source: &str,
    options: LayoutOptions,
    carry: &mut RichTextLayoutCarry,
    metrics: &mut impl TextMetricsProvider,
) -> Result<RichTextLayout, RichTextError> {
    let tokens = parse_rich_text_lenient(source)?;
    layout_rich_text_tokens_with_carry(tokens, options, carry, metrics)
}

/// Lays out a pre-parsed [`RichTextToken`] sequence using [`TextMetricsProvider`].
pub fn layout_rich_text_tokens(
    tokens: Vec<RichTextToken>,
    options: LayoutOptions,
    metrics: &mut impl TextMetricsProvider,
) -> Result<RichTextLayout, RichTextError> {
    let mut carry = RichTextLayoutCarry::from_options(options);
    layout_rich_text_tokens_with_carry(tokens, options, &mut carry, metrics)
}

fn layout_rich_text_tokens_with_carry(
    tokens: Vec<RichTextToken>,
    options: LayoutOptions,
    carry: &mut RichTextLayoutCarry,
    metrics: &mut impl TextMetricsProvider,
) -> Result<RichTextLayout, RichTextError> {
    let cursor_scale = options.cursor_scale.max(1);
    let mut style = carry.style;
    let mut line_spacing = carry.line_spacing;
    let char_squeeze = options.char_spacing_squeeze.clamp(-100, 100);
    let mut alignment = carry.alignment;
    // Track cursor coordinates in native `cursor_scale` backbuffer sub-units so consecutive
    // odd `\mx[]`/`\my[]` deltas (e.g. `\my[-9]...\my[-9]` at `cursor_scale = 2`) accumulate
    // without per-tag integer truncation loss (`GamePro.exe` `0x45f246` / `0x45f313..0x45f3a9`).
    let (mut x_scaled, mut y_scaled) = (0_i32, 0_i32);
    let mut width = 0_i32;
    // 973B30 initializes the first row height to zero so an initial \f[22] does not
    // inherit a larger default font height before any glyph is emitted.
    let mut line_height = 0_u32;
    let mut runs = Vec::new();
    let mut run_rows = Vec::new();
    // Binary-verified `Game.exe` (`sub_4A1530` + `0x49f6c9..0x49f967` + `sub_4A7710`):
    // tracks per-row `(width, y, h)` vectors so `\n\ay[0]` overwrites the current row's Y/H
    // instead of inflating total height, and `\n` spacing checks `row_hs[row] != 0` rather
    // than `row_widths[row] > 0` (keeping empty lines aligned under `\space[n]`).
    let mut row_widths: Vec<i32> = vec![0];
    let mut row_ys: Vec<i32> = vec![0];
    let mut row_hs: Vec<u32> = vec![0];
    let mut row_has_content: Vec<bool> = vec![false];
    let mut current_row: usize = 0;
    let mut compression = carry.compression;
    let mut icon_scale_pct = carry.icon_scale_pct;
    let mut shadow_color = carry.shadow_color;
    let mut ruby_color = carry.ruby_color;
    let mut shadow_override = carry.shadow_override;
    let mut reveal_units = 0_u32;
    let mut instant_ranges = Vec::new();
    let mut instant_start: Option<u32> = None;
    let mut wait_points = Vec::new();
    let mut speed_changes = Vec::new();

    let mut pending = VecDeque::from(tokens);
    while let Some(item) = pending.pop_front() {
        let is_text = matches!(item, RichTextToken::Text(_));
        let (kind, advance, item_w, item_h, item_line_h) = match item {
            RichTextToken::CharacterCompression(v) => {
                compression = v;
                continue;
            }
            RichTextToken::FontSize(size) => {
                let effective = if size == 0 {
                    options.default_font_size.max(2)
                } else {
                    size
                };
                let snapped = snap_native_font_size(effective, cursor_scale);
                style.font_size = snapped;
                line_height = line_height.max(snapped);
                continue;
            }
            RichTextToken::FontSizeDelta(delta) => {
                // IDA `sub_95B460 case 38`: `\f+[n]` adjusts current font size by signed `n`,
                // clamping to `2..=999` and snapping to native draw-scale multiples.
                let target = (style.font_size as i32).saturating_add(delta).clamp(2, 999) as u32;
                let snapped = snap_native_font_size(target, cursor_scale);
                style.font_size = snapped;
                line_height = line_height.max(snapped);
                continue;
            }
            RichTextToken::FontFace(face) => {
                style.font_face = face;
                continue;
            }
            RichTextToken::Color(c) => {
                style.color = c;
                continue;
            }
            RichTextToken::OutlineColor(c) => {
                style.outline_color = c;
                continue;
            }
            RichTextToken::OutlineWidth(w) => {
                style.outline_width = w;
                continue;
            }
            RichTextToken::Edge(on) => {
                style.outline_width = if on { style.outline_width.max(1) } else { 0 };
                continue;
            }
            RichTextToken::Antialias(on) => {
                style.antialias = on;
                continue;
            }
            RichTextToken::LineHeight(h) => {
                // Binary-verified `Game.exe` `0x49b266` (`case 3`): `\m[n]` unconditionally sets
                // the current row's baseline/maximum line height (`v557 = n`; `0` resets to 0).
                if h == 0 {
                    line_height = 0;
                } else {
                    line_height = snap_native_font_size(h, cursor_scale);
                    row_ys[current_row] = y_scaled / cursor_scale;
                    row_hs[current_row] = row_hs[current_row].max(line_height);
                }
                continue;
            }
            RichTextToken::LineSpacing(s) => {
                line_spacing = s;
                continue;
            }
            RichTextToken::Align(a) => {
                alignment = a;
                continue;
            }
            RichTextToken::AbsoluteX(val) => {
                x_scaled = val;
                let x = x_scaled / cursor_scale;
                let y = y_scaled / cursor_scale;
                width = width.max(x);
                row_widths[current_row] = row_widths[current_row].max(x);
                row_ys[current_row] = y;
                row_hs[current_row] = line_height;
                continue;
            }
            RichTextToken::AbsoluteY(val) => {
                y_scaled = val;
                if options.reset_line_height_on_ay {
                    line_height = 0;
                }
                let x = x_scaled / cursor_scale;
                let y = y_scaled / cursor_scale;
                row_widths[current_row] = row_widths[current_row].max(x);
                row_ys[current_row] = y;
                row_hs[current_row] = line_height;
                continue;
            }
            RichTextToken::WaitConfirm | RichTextToken::AutoClose => {
                continue;
            }
            RichTextToken::OffsetX(delta) => {
                x_scaled = x_scaled
                    .checked_add(delta)
                    .ok_or_else(|| RichTextError::LayoutLimit("text x overflow".into()))?;
                let x = x_scaled / cursor_scale;
                let y = y_scaled / cursor_scale;
                width = width.max(x);
                row_widths[current_row] = row_widths[current_row].max(x);
                row_ys[current_row] = y;
                row_hs[current_row] = line_height;
                continue;
            }
            RichTextToken::OffsetY(delta) => {
                y_scaled = y_scaled
                    .checked_add(delta)
                    .ok_or_else(|| RichTextError::LayoutLimit("text y overflow".into()))?;
                let x = x_scaled / cursor_scale;
                let y = y_scaled / cursor_scale;
                row_widths[current_row] = row_widths[current_row].max(x);
                row_ys[current_row] = y;
                row_hs[current_row] = line_height;
                continue;
            }
            RichTextToken::NewLine => {
                reveal_units += 1;
                let cur_row_h = row_hs[current_row];
                // Binary-verified `Game.exe` `0x49f640..0x49f967`:
                // - In WOLF `<= 2.02` (`skip_leading_newline`), a leading `\n` on a zero-height
                //   initial row (`cur_row_h == 0`) skips BOTH `line_height` and `line_spacing`.
                // - Every subsequent row created by `\n` gets `row_hs[next] = style.font_size`
                //   (`0x49f967`), so empty lines after `\n` DO add `line_spacing` (`0x49f6c9`).
                let skip_advance = options.skip_leading_newline && cur_row_h == 0;
                if !skip_advance {
                    let spacing_add = if cur_row_h != 0 || !options.skip_leading_newline {
                        line_spacing * options.spacing_scale / 32
                    } else {
                        0
                    };
                    let line_step = line_height as i32 + spacing_add;
                    let scaled_step = line_step.checked_mul(cursor_scale).ok_or_else(|| {
                        RichTextError::LayoutLimit("text newline overflow".into())
                    })?;
                    y_scaled = y_scaled.checked_add(scaled_step).ok_or_else(|| {
                        RichTextError::LayoutLimit("text newline overflow".into())
                    })?;
                }
                x_scaled = 0;
                line_height = style.font_size;
                current_row += 1;
                row_widths.push(0);
                row_ys.push(y_scaled / cursor_scale);
                row_hs.push(line_height);
                row_has_content.push(false);
                continue;
            }
            RichTextToken::InstantStart => {
                instant_start.get_or_insert(reveal_units + 1);
                continue;
            }
            RichTextToken::InstantEnd => {
                if let Some(start) = instant_start.take()
                    && start <= reveal_units
                {
                    instant_ranges.push([start, reveal_units]);
                }
                continue;
            }
            RichTextToken::WaitFrames(frames) => {
                if frames > 0 {
                    wait_points.push(RevealWait {
                        at_unit: reveal_units,
                        frames,
                    });
                }
                continue;
            }
            RichTextToken::WaitLong => {
                wait_points.push(RevealWait {
                    at_unit: reveal_units,
                    frames: LONG_WAIT_FRAMES,
                });
                continue;
            }
            RichTextToken::WaitShort => {
                wait_points.push(RevealWait {
                    at_unit: reveal_units,
                    frames: SHORT_WAIT_FRAMES,
                });
                continue;
            }
            RichTextToken::TextSpeed(rate) => {
                speed_changes.push(RevealSpeedChange {
                    at_unit: reveal_units,
                    rate,
                });
                continue;
            }
            RichTextToken::ImageScalePercent(pct) => {
                icon_scale_pct = pct.clamp(1, 1000);
                continue;
            }
            RichTextToken::Image(path) | RichTextToken::ImageScaled(path) => {
                // Both `\img[path]` (`0x17`) and sharp `\imgS[path]` (`0x22`, `DX_DRAWMODE_NEAREST`)
                // support leading `<CUT/...>`, `<ANIME/...>`, and `<DIV/...>` prefixes (`sub_95B460`
                // `0x95F363..0x95FF3F`). Measure the underlying asset path and size the run from
                // the sliced/cropped cell dimensions scaled ONLY by `\isize[n] / 100`.
                let spec = parse_inline_image_spec(&path);
                let Ok(sheet_size) = metrics.measure_inline_image(&spec.path) else {
                    continue;
                };
                let [_, _, slice_w, slice_h] = spec.resolve_rect(sheet_size, 0);
                if slice_w == 0 || slice_h == 0 {
                    continue;
                }
                let w = ((u64::from(slice_w) * u64::from(icon_scale_pct) + 50) / 100).clamp(1, 4096)
                    as u32;
                let h = ((u64::from(slice_h) * u64::from(icon_scale_pct) + 50) / 100).clamp(1, 4096)
                    as u32;
                (LayoutRunKind::Image { path }, w as i32, w, h, h)
            }
            RichTextToken::Icon(icon_id) | RichTextToken::IconScaled(icon_id) => {
                // Both `\i[n]` (`0x16`) and sharp `\iS[n]` (`0x1f`, `DX_DRAWMODE_NEAREST`)
                // use sliced/raw icon dimensions scaled ONLY by `\isize[n] / 100` (`GamePro.exe` `0x45ddd8`).
                let Ok(icon_u32) = u32::try_from(icon_id) else {
                    continue;
                };
                let Some(path) = metrics.resolve_icon_path(icon_u32) else {
                    continue;
                };
                let spec = parse_inline_image_spec(&path);
                let Ok(sheet_size) = metrics.measure_inline_image(&spec.path) else {
                    continue;
                };
                let [_, _, slice_w, slice_h] = spec.resolve_rect(sheet_size, 0);
                if slice_w == 0 || slice_h == 0 {
                    continue;
                }
                let w = ((u64::from(slice_w) * u64::from(icon_scale_pct) + 50) / 100).clamp(1, 4096)
                    as u32;
                let h = ((u64::from(slice_h) * u64::from(icon_scale_pct) + 50) / 100).clamp(1, 4096)
                    as u32;
                (LayoutRunKind::Image { path }, w as i32, w, h, h)
            }
            RichTextToken::ShadowColor(c) => {
                shadow_color = c;
                continue;
            }
            RichTextToken::RubyColor(c) => {
                ruby_color = if c < 0 { None } else { Some(c) };
                continue;
            }
            RichTextToken::Shadow(on) => {
                shadow_override = Some(on);
                continue;
            }
            RichTextToken::Ruby { base, ruby } => {
                reveal_units += base
                    .chars()
                    .map(|c| c.len_utf8().min(2) as u32)
                    .sum::<u32>();
                let m = metrics.measure_text(&base, &style)?;
                let base_x = x_scaled / cursor_scale;
                line_height = line_height.max(m.line_height);
                let baseline_delta = ((line_height - m.line_height) as i32)
                    .checked_mul(cursor_scale)
                    .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?;
                let base_y = y_scaled
                    .checked_add(baseline_delta)
                    .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?
                    / cursor_scale;

                runs.push(PositionedRun {
                    kind: LayoutRunKind::Text { text: base, style },
                    x: base_x,
                    y: base_y,
                    width: m.width,
                    height: m.height,
                    reveal_at: reveal_units,
                    align: alignment,
                    letter_spacing: 0,
                    shadow_color,
                    shadow_override,
                });
                run_rows.push((current_row, alignment));

                let ruby_px = if options.ruby_font_size > 0 {
                    options.ruby_font_size
                } else {
                    (style.font_size / 2).max(4)
                };
                let ruby_style = TextMeasureStyle {
                    font_size: snap_native_font_size(ruby_px, cursor_scale),
                    font_face: style.font_face,
                    color: ruby_color.unwrap_or(style.color),
                    outline_width: style.outline_width.min(1),
                    outline_color: style.outline_color,
                    antialias: style.antialias,
                };
                let rm = metrics.measure_text(&ruby, &ruby_style)?;
                let ruby_x = (base_x + (m.width as i32 - rm.width as i32) / 2).max(0);
                // IDA `sub_95B460 case 8` (`0x95e8e2`): ruby renders directly above `base_y` at
                // `base_y - ruby_font_size` without shifting Line 0 downward (`layout_to_overlay_runs_padded`
                // expands the raster canvas upward via `pad_y` when `ruby_y < 0`).
                let ruby_y = base_y - ruby_style.font_size as i32;
                width = width.max(ruby_x + rm.width as i32);
                runs.push(PositionedRun {
                    kind: LayoutRunKind::Text {
                        text: ruby,
                        style: ruby_style,
                    },
                    x: ruby_x,
                    y: ruby_y,
                    width: rm.width,
                    height: rm.height,
                    reveal_at: reveal_units,
                    align: alignment,
                    letter_spacing: 0,
                    shadow_color,
                    shadow_override,
                });
                run_rows.push((current_row, alignment));
                row_has_content[current_row] = true;

                let scaled_advance = m
                    .advance
                    .checked_mul(cursor_scale)
                    .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?
                    .max(0);
                x_scaled = x_scaled
                    .checked_add(scaled_advance)
                    .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
                let next_x = x_scaled / cursor_scale;
                let y = y_scaled / cursor_scale;
                width = width.max(next_x);
                row_widths[current_row] = row_widths[current_row].max(next_x);
                row_ys[current_row] = y;
                row_hs[current_row] = line_height;
                continue;
            }
            RichTextToken::Text(text) => {
                let segment = if (options.progressive || compression != 0 || char_squeeze != 0)
                    && text.chars().count() > 1
                {
                    let mut chars = text.chars();
                    let first = chars.next().unwrap();
                    for ch in chars.rev() {
                        pending.push_front(RichTextToken::Text(ch.to_string()));
                    }
                    first.to_string()
                } else {
                    text
                };
                reveal_units += segment
                    .chars()
                    .map(|c| c.len_utf8().min(2) as u32)
                    .sum::<u32>();
                let m = metrics.measure_text(&segment, &style)?;
                (
                    LayoutRunKind::Text {
                        text: segment,
                        style,
                    },
                    m.advance,
                    m.width,
                    m.height,
                    m.line_height,
                )
            }
        };

        let is_whitespace = matches!(
            &kind,
            LayoutRunKind::Text { text, .. } if text.chars().all(char::is_whitespace)
        );
        // Positive `\-[n]` / `cfg[10]` compression must never crush whitespace word gaps or
        // collapse narrow glyphs at tiny/outlined font sizes (e.g. `\E\-[1]\f[8]` Latin hints
        // where `' '` and `'i'`/`'l'` have 2px natural advance and 1px outlines).
        let protect_positive_squeeze = is_whitespace
            || (is_text
                && (style.font_size <= 9 || (style.font_size <= 10 && style.outline_width > 0)));
        let eff_compression = if compression > 0 && protect_positive_squeeze {
            0
        } else {
            compression
        };
        let eff_cfg10 = if !is_text || (char_squeeze > 0 && protect_positive_squeeze) {
            0
        } else {
            char_squeeze
        };
        let width_class = match &kind {
            LayoutRunKind::Text { text, .. }
                if text.chars().next().is_some_and(|c| c.is_ascii()) =>
            {
                1
            }
            LayoutRunKind::Text { .. } => 2,
            LayoutRunKind::Image { .. } => 0,
        };
        // Native `GamePro.exe` `0x46090e..0x460952`:
        // `scaled_delta = -(compression * cursor_scale) - (cfg10 * width_class * cursor_scale) / 2`.
        let scaled_cfg10_squeeze = eff_cfg10
            .checked_mul(width_class)
            .and_then(|v| v.checked_mul(cursor_scale))
            .map(|v| v / 2)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        let scaled_comp = eff_compression
            .checked_mul(cursor_scale)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        let mut scaled_advance = advance
            .checked_mul(cursor_scale)
            .and_then(|v| v.checked_sub(scaled_comp))
            .and_then(|v| v.checked_sub(scaled_cfg10_squeeze))
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        if is_text {
            scaled_advance = scaled_advance.max(0);
        }
        let effective_letter_spacing = if scaled_cfg10_squeeze == 0 {
            eff_compression
        } else {
            let cfg10_logical = scaled_cfg10_squeeze / cursor_scale;
            let cfg10_marker = if cfg10_logical != 0 {
                cfg10_logical
            } else {
                scaled_cfg10_squeeze.signum()
            };
            eff_compression.saturating_add(cfg10_marker)
        };
        line_height = line_height.max(item_line_h);
        let x = x_scaled / cursor_scale;
        let baseline_delta = ((line_height - item_line_h) as i32)
            .checked_mul(cursor_scale)
            .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?;
        let placed_y = y_scaled
            .checked_add(baseline_delta)
            .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?
            / cursor_scale;
        runs.push(PositionedRun {
            kind,
            x,
            y: placed_y,
            width: item_w,
            height: item_h,
            reveal_at: reveal_units,
            align: alignment,
            letter_spacing: effective_letter_spacing,
            shadow_color,
            shadow_override,
        });
        run_rows.push((current_row, alignment));
        row_has_content[current_row] = true;
        x_scaled = x_scaled
            .checked_add(scaled_advance)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        let next_x = x_scaled / cursor_scale;
        let y = y_scaled / cursor_scale;
        width = width.max(next_x);
        row_widths[current_row] = row_widths[current_row].max(next_x);
        row_ys[current_row] = y;
        row_hs[current_row] = line_height;
        let row_bottom = y.saturating_add(line_height as i32);
        if next_x.abs() > 32_768 || y.abs() > 32_768 || width > 32_768 || row_bottom > 32_768 {
            return Err(RichTextError::LayoutLimit("rich text extent limit".into()));
        }
    }

    if let Some(start) = instant_start {
        instant_ranges.push([start, reveal_units]);
    }
    for (run, (row, align)) in runs.iter_mut().zip(run_rows) {
        run.x += (width - row_widths[row]) * i32::from(align as u8) / 2;
    }
    // Native `Game.exe` `sub_958E30` (`0x958ea7..0x958ee2`): bounding height iterates only over
    // rows that produced drawn content, so trailing empty rows after a final `\n` / `\r\n`
    // never inflate box height or shift center/bottom-anchored text pictures upward.
    let mut height = 0_i32;
    for ((&ry, &rh), &has_content) in row_ys.iter().zip(row_hs.iter()).zip(row_has_content.iter()) {
        if has_content {
            height = height.max(ry.saturating_add(rh as i32));
        }
    }
    if height == 0 {
        for (&ry, &rh) in row_ys.iter().zip(row_hs.iter()) {
            height = height.max(ry.saturating_add(rh as i32));
        }
    }
    let width = width.max(1) as u32;
    let height = height.max(1) as u32;
    if u64::from(width) * u64::from(height) > 16_000_000 {
        return Err(RichTextError::LayoutLimit("rich text pixel budget".into()));
    }
    carry.style = style;
    carry.line_spacing = line_spacing;
    carry.alignment = alignment;
    carry.compression = compression;
    carry.icon_scale_pct = icon_scale_pct;
    carry.shadow_color = shadow_color;
    carry.ruby_color = ruby_color;
    carry.shadow_override = shadow_override;
    Ok(RichTextLayout {
        width,
        height,
        runs,
        reveal_units,
        instant_ranges,
        wait_points,
        speed_changes,
        snap_integer_coords: options.snap_integer_coords,
    })
}

/// Progressive text reveal state machine (`98E2F0` / `9737C0` / `993B90` selector 10).
///
/// Advances by `step * rate / 30` units per tick, honors `\>`..`\<` instant spans and
/// `\w[]`/`\|`/`\.` pause frames, and tracks how many layout runs are currently visible
/// without holding any pixel buffers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextReveal {
    pub width: u32,
    pub height: u32,
    /// Reveal thresholds (`reveal_at`) for each laid-out run in ascending order.
    pub run_thresholds: Vec<u32>,
    pub units: u32,
    pub instant_ranges: Vec<[u32; 2]>,
    pub wait_points: Vec<RevealWait>,
    #[serde(default)]
    pub speed_changes: Vec<RevealSpeedChange>,
    pub rate: i32,
    pub accumulator: f64,
    pub last_step: i32,
    pub visible: usize,
    pub next_wait_index: usize,
    #[serde(default)]
    pub next_speed_index: usize,
    pub wait_remaining: u32,
    /// Optional pre-resolved styled runs aligned 1-to-1 with `run_thresholds` for
    /// structured [`crate::render_scene::DynamicTextOverlay`] emission.
    #[serde(default)]
    pub runs: Vec<DynamicTextRun>,
    /// Padded raster canvas dimensions `[width, height]` matching `runs` coordinates.
    /// `[0, 0]` in legacy checkpoints falls back to `[width, height]`.
    #[serde(default)]
    pub canvas_size: [u32; 2],
    /// Left/top padding `[pad_x, pad_y]` baked into `runs` relative to the unpadded logical
    /// `(width, height)` box so picture anchoring uses exact logical dimensions while the
    /// rendered quad shifts by `(-pad_x * scale_x, -pad_y * scale_y)`.
    #[serde(default)]
    pub pad: [i32; 2],
    /// Native `Sys[21]` text drop-shadow pixel offset (`-8..=8`, `0` = disabled).
    #[serde(default)]
    pub shadow_offset: i32,
    /// Optional per-run drop-shadow overrides (`\cS[n]`, `\sh+`, `\sh-`) aligned 1-to-1 with
    /// `runs`. Empty in legacy checkpoints, which fall back to `shadow_offset` + black shadow.
    #[serde(default)]
    pub run_shadows: Vec<RunShadowStyle>,
}

impl TextReveal {
    /// Creates a new progressive reveal controller from a [`RichTextLayout`] and reveal `rate`.
    pub fn from_layout(layout: &RichTextLayout, rate: i32) -> Self {
        Self {
            width: layout.width,
            height: layout.height,
            run_thresholds: layout.runs.iter().map(|r| r.reveal_at).collect(),
            units: layout.reveal_units,
            instant_ranges: layout.instant_ranges.clone(),
            wait_points: layout.wait_points.clone(),
            speed_changes: layout.speed_changes.clone(),
            rate,
            accumulator: 0.0,
            last_step: 0,
            visible: 0,
            next_wait_index: 0,
            next_speed_index: 0,
            wait_remaining: 0,
            runs: Vec::new(),
            canvas_size: [0, 0],
            pad: [0, 0],
            shadow_offset: 0,
            run_shadows: Vec::new(),
        }
    }

    /// Creates a progressive reveal controller with palette-resolved [`DynamicTextRun`]s,
    /// preserving exact unpadded logical `(width, height)` for anchoring & `124` size queries
    /// while storing outline/descent-padded `canvas_size` and `pad` offsets for rasterization.
    pub fn from_layout_styled(
        layout: &RichTextLayout,
        rate: i32,
        palette: &[[u8; 3]],
        default_outline_width: u8,
    ) -> Self {
        Self::from_layout_styled_with_shadow(layout, rate, palette, default_outline_width, 0)
    }

    /// Variant of [`Self::from_layout_styled`] that also records the native `Sys[21]` text
    /// drop-shadow pixel offset (`-8..=8`, `0` = disabled) and reserves canvas headroom for it.
    pub fn from_layout_styled_with_shadow(
        layout: &RichTextLayout,
        rate: i32,
        palette: &[[u8; 3]],
        default_outline_width: u8,
        shadow_offset: i32,
    ) -> Self {
        let shadow = shadow_offset.clamp(-8, 8);
        let laid = layout_to_overlay_runs_padded(layout, palette, default_outline_width, shadow);
        let mut reveal = Self::from_layout(layout, rate);
        reveal.runs = laid.runs;
        reveal.canvas_size = laid.canvas_size;
        reveal.pad = laid.pad;
        reveal.shadow_offset = shadow;
        reveal.run_shadows = laid.run_shadows;
        reveal
    }

    /// Effective raster canvas dimensions (`canvas_size` when populated, else `[width, height]`).
    pub fn effective_canvas_size(&self) -> [u32; 2] {
        if self.canvas_size[0] > 0 && self.canvas_size[1] > 0 {
            self.canvas_size
        } else {
            [self.width.max(1), self.height.max(1)]
        }
    }

    /// Validates serialized state invariants (`98E2F0` host bounds).
    pub fn valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && u64::from(self.width) * u64::from(self.height) <= 16_000_000
            && self.run_thresholds.len() <= 1_048_576
            && self.units <= 2_097_152
            && self.accumulator.is_finite()
            && self.accumulator.abs() <= 50_000_000.0
            && (0..=1_000_000).contains(&self.last_step)
            && self.visible <= self.run_thresholds.len()
            && self.run_thresholds.iter().all(|&t| t <= self.units)
            && self
                .instant_ranges
                .iter()
                .all(|r| r[0] <= self.units + 1 && r[1] <= self.units)
            && self.next_wait_index <= self.wait_points.len()
            && self.next_speed_index <= self.speed_changes.len()
    }

    /// Returns `true` when progressive text reveal has finished (`993B90` selector 10).
    ///
    /// Native tests the previous reveal step:
    /// `accumulator.trunc() - last_step * rate / 30.0 + 1.0 >= units`.
    pub fn finished(&self) -> bool {
        if self.wait_remaining > 0 || self.next_wait_index < self.wait_points.len() {
            return false;
        }
        self.accumulator.trunc() - f64::from(self.last_step) * f64::from(self.rate) / 30.0 + 1.0
            >= f64::from(self.units)
    }

    /// Immediately reveals all remaining text and clears any pending wait frames.
    pub fn reveal_all(&mut self) {
        self.wait_remaining = 0;
        self.next_wait_index = self.wait_points.len();
        if let Some(&last_sc) = self.speed_changes.last() {
            self.rate = if last_sc.rate <= 0 {
                1_000_000
            } else {
                last_sc.rate
            };
        }
        self.next_speed_index = self.speed_changes.len();
        self.accumulator = f64::from(self.units).max(self.accumulator)
            + f64::from(self.last_step) * f64::from(self.rate).max(0.0) / 30.0;
        self.visible = self.run_thresholds.len();
    }

    /// Fast-forwards progressive reveal up to `target_unit`, consuming timed wait points strictly
    /// preceding `target_wait_index` so an inline `\!` confirm pause stops cleanly at its boundary.
    pub fn reveal_up_to(&mut self, target_unit: u32, target_wait_index: usize) {
        self.wait_remaining = 0;
        self.next_wait_index = self
            .next_wait_index
            .max(target_wait_index.min(self.wait_points.len()));
        while let Some(&sc) = self.speed_changes.get(self.next_speed_index) {
            if sc.at_unit <= target_unit {
                self.rate = if sc.rate <= 0 { 1_000_000 } else { sc.rate };
                self.next_speed_index += 1;
            } else {
                break;
            }
        }
        self.accumulator = self.accumulator.max(f64::from(target_unit));
        self.visible = self
            .run_thresholds
            .iter()
            .take_while(|&&t| f64::from(t) <= self.accumulator)
            .count();
    }

    /// Advances progressive reveal by `step` host ticks (`step * rate / 30`).
    ///
    /// Returns `true` if `self.visible` changed on this tick.
    pub fn tick(&mut self, step: i32) -> bool {
        self.tick_with_stop(step, None).0
    }

    /// Advances progressive reveal by `step` host ticks while honoring an optional inline `\!`
    /// confirm-wait barrier `(stop_unit, before_next_wait)`.
    ///
    /// Returns `(visible_changed, hit_stop)`. Instant `\>`..`\<` spans are evaluated before
    /// barrier clamping so timed waits (`\w[]`/`\|`/`\.`) and `\!` pauses embedded inside `\>`
    /// (for example when `SysS[26]` prepends `\>`) never leak subsequent text early.
    pub fn tick_with_stop(&mut self, step: i32, stop_at_unit: Option<(u32, bool)>) -> (bool, bool) {
        let step = step.max(0);
        self.last_step = step;

        // Drain active pause timer (\w[], \|, \.) before advancing reveal accumulator.
        if self.wait_remaining > 0 {
            self.wait_remaining = self.wait_remaining.saturating_sub(step as u32);
            return (false, false);
        }

        // Check if an unconsumed confirm-wait (`\!`) is already due before any same-unit wait.
        if let Some((stop_unit, before_next_wait)) = stop_at_unit {
            let wait_ready = self
                .wait_points
                .get(self.next_wait_index)
                .is_some_and(|wp| self.accumulator >= f64::from(wp.at_unit));
            if self.accumulator >= f64::from(stop_unit) && (before_next_wait || !wait_ready) {
                return (false, true);
            }
        }

        // Check if we hit an unconsumed wait point at the current accumulator position.
        if let Some(&wp) = self.wait_points.get(self.next_wait_index)
            && self.accumulator >= f64::from(wp.at_unit)
        {
            self.next_wait_index += 1;
            self.wait_remaining = wp.frames.saturating_sub(step as u32);
            return (false, false);
        }

        // Apply any `\sp[n]` speed changes already reached at the current accumulator position.
        while let Some(&sc) = self.speed_changes.get(self.next_speed_index) {
            if self.accumulator >= f64::from(sc.at_unit) {
                self.rate = if sc.rate <= 0 { 1_000_000 } else { sc.rate };
                self.next_speed_index += 1;
            } else {
                break;
            }
        }

        let earliest_barrier_unit =
            |stop_at: Option<(u32, bool)>, next_wp: Option<RevealWait>| match (stop_at, next_wp) {
                (Some((su, _)), Some(wp)) => Some(su.min(wp.at_unit)),
                (Some((su, _)), None) => Some(su),
                (None, Some(wp)) => Some(wp.at_unit),
                (None, None) => None,
            };
        let barrier_cap = earliest_barrier_unit(
            stop_at_unit,
            self.wait_points.get(self.next_wait_index).copied(),
        );

        let mut cur_acc = self.accumulator;
        let mut step_rem = f64::from(step);
        let mut next_acc = (cur_acc + step_rem * f64::from(self.rate) / 30.0).min(50_000_000.0);
        for &[start, end] in &self.instant_ranges {
            if next_acc >= f64::from(start) {
                next_acc = next_acc.max(f64::from(end));
            }
        }

        // Advance across any inline `\sp[n]` speed changes that occur strictly before the next
        // wait/confirm barrier, switching reveal speed mid-tick proportionally.
        while let Some(&sc) = self.speed_changes.get(self.next_speed_index) {
            if barrier_cap.is_some_and(|b| sc.at_unit > b) {
                break;
            }
            if next_acc < f64::from(sc.at_unit) {
                break;
            }
            if self.rate > 0 && self.rate < 1_000_000 {
                let used_units = (f64::from(sc.at_unit) - cur_acc).max(0.0);
                let used_step = used_units * 30.0 / f64::from(self.rate);
                step_rem = (step_rem - used_step).max(0.0);
            }
            cur_acc = cur_acc.max(f64::from(sc.at_unit));
            self.rate = if sc.rate <= 0 { 1_000_000 } else { sc.rate };
            self.next_speed_index += 1;
            if self.rate >= 1_000_000 {
                // Instant speed (`\sp[0]`) takes zero ticks to advance to the next finite speed
                // change or wait/confirm barrier (even when reached right at the end of a tick).
                next_acc = (cur_acc + f64::from(self.units).max(1.0) + 1.0).min(50_000_000.0);
            } else {
                next_acc = (cur_acc + step_rem * f64::from(self.rate) / 30.0).min(50_000_000.0);
            }
            for &[start, end] in &self.instant_ranges {
                if next_acc >= f64::from(start) {
                    next_acc = next_acc.max(f64::from(end));
                }
            }
        }

        // Clamp accumulator at the earliest pending barrier (\w[]/\|/\. vs \!) so characters
        // after a pause never leak early even inside `\>`..`\<` instant spans.
        let mut hit_stop = false;
        let stop_hits = stop_at_unit.filter(|&(u, _)| next_acc >= f64::from(u));
        let wp_hits = self
            .wait_points
            .get(self.next_wait_index)
            .copied()
            .filter(|wp| next_acc >= f64::from(wp.at_unit));

        match (stop_hits, wp_hits) {
            (Some((su, before_next_wait)), Some(wp))
                if su < wp.at_unit || (su == wp.at_unit && before_next_wait) =>
            {
                next_acc = f64::from(su);
                hit_stop = true;
            }
            (_, Some(wp)) => {
                next_acc = f64::from(wp.at_unit);
                self.next_wait_index += 1;
                self.wait_remaining = wp.frames;
            }
            (Some((su, _)), None) => {
                next_acc = f64::from(su);
                hit_stop = true;
            }
            (None, None) => {}
        }

        self.accumulator = next_acc;
        let new_visible = self
            .run_thresholds
            .iter()
            .take_while(|&&t| f64::from(t) <= self.accumulator)
            .count();
        let changed = new_visible != self.visible;
        self.visible = new_visible;
        (changed, hit_stop)
    }
}

/// Extracts plain visible text (honoring optional `max_units` progressive reveal character count)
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

/// Standard WOLF fallback text color palette used when `SysDatabase` type 12 is absent or empty.
pub const DEFAULT_TEXT_PALETTE: [[u8; 3]; 10] = [
    [255, 255, 255], // 0: White
    [255, 100, 100], // 1: Red
    [120, 180, 255], // 2: Blue
    [120, 255, 120], // 3: Green
    [255, 255, 100], // 4: Yellow
    [100, 255, 255], // 5: Cyan
    [255, 120, 255], // 6: Magenta
    [160, 160, 160], // 7: Gray
    [96, 96, 96],    // 8: Dark Gray
    [0, 0, 0],       // 9: Black
];

/// Resolves a WOLF `\c[n]` / `\cE[n]` palette index against `palette` (`SysDatabase` type 12).
///
/// Negative indices return `default_rgb` (used for `\cE[-1]` default black outline); non-negative
/// indices clamp to the last entry of `palette` matching GamePro `native_services.rs:103-109`.
pub fn resolve_palette_color(palette: &[[u8; 3]], index: i32, default_rgb: [u8; 3]) -> [u8; 3] {
    if index < 0 {
        return default_rgb;
    }
    let table: &[[u8; 3]] = if palette.is_empty() {
        &DEFAULT_TEXT_PALETTE
    } else {
        palette
    };
    let idx = (index as usize).min(table.len() - 1);
    table[idx]
}

/// Converts a laid-out [`RichTextLayout`] into outline- and descent-padded [`DynamicTextRun`]s
/// with resolved RGB colors and safe raster `canvas_size` `[width, height]`.
///
/// All emitted runs remain 1-to-1 aligned with `layout.runs` so progressive reveal slicing
/// (`&runs[..visible]`) works identically to `TextReveal::run_thresholds`.
/// Result of converting a [`RichTextLayout`] into raster-ready [`DynamicTextRun`]s,
/// separating the padded raster `canvas_size` + `pad` origin offset from the unpadded logical
/// `(layout.width, layout.height)` anchoring box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayRunsLayout {
    pub runs: Vec<DynamicTextRun>,
    pub canvas_size: [u32; 2],
    pub pad: [i32; 2],
    /// Resolved per-run drop-shadow specs (`\cS[n]`, `\sh+`, `\sh-`) aligned 1-to-1 with `runs`.
    pub run_shadows: Vec<RunShadowStyle>,
}

/// Converts a [`RichTextLayout`] into raster-ready [`DynamicTextRun`]s paired with a
/// `SysDatabase` type 12 color `palette`, `default_outline_width`, and native `Sys[21]`
/// `shadow_offset` (`-8..=8`), returning the padded `canvas_size`, `[pad_x, pad_y]` origin,
/// and per-run [`RunShadowStyle`] metadata.
///
/// All emitted runs remain 1-to-1 aligned with `layout.runs` so progressive reveal slicing
/// (`&runs[..visible]`) works identically to `TextReveal::run_thresholds`. Call
/// [`merge_visible_overlay_runs_with_shadows`] (or [`merge_visible_overlay_runs`] +
/// [`apply_text_drop_shadow`]) to emit the shadow pass behind foreground text runs.
pub fn layout_to_overlay_runs_padded(
    layout: &RichTextLayout,
    palette: &[[u8; 3]],
    default_outline_width: u8,
    shadow_offset: i32,
) -> OverlayRunsLayout {
    const RIGHT_SAFETY_MARGIN: i32 = 2;
    const TOP_SAFETY_MARGIN: i32 = 1;
    const BOTTOM_SAFETY_MARGIN: i32 = 1;

    let default_shadow = shadow_offset.clamp(-8, 8);

    let mut min_x = 0i32;
    let mut min_y = 0i32;
    let mut max_right = layout.width as i32;
    let mut max_bottom = layout.height as i32;
    let mut max_outline = i32::from(default_outline_width);
    let mut max_text_neg_shadow = 0i32;
    let mut run_shadows = Vec::with_capacity(layout.runs.len());

    for run in &layout.runs {
        let (outline, eff_shadow, shadow_rgb) = match &run.kind {
            LayoutRunKind::Text { style, .. } => {
                // `GamePro.exe 0x45f753..0x45f778`: `\sh+` enables shadow with `Sys[21].max(1)`,
                // `\sh-` forces shadow offset `0`, and unset inherits `Sys[21]`.
                let eff_shadow = match run.shadow_override {
                    Some(true) => default_shadow.max(1),
                    Some(false) => 0,
                    None => default_shadow,
                }
                .clamp(-8, 8);
                let shadow_rgb = resolve_palette_color(palette, run.shadow_color, [0, 0, 0]);
                max_text_neg_shadow = max_text_neg_shadow.max((-eff_shadow).max(0));
                (
                    i32::from(style.outline_width.max(default_outline_width)),
                    eff_shadow,
                    shadow_rgb,
                )
            }
            LayoutRunKind::Image { .. } => (0, 0, [0, 0, 0]),
        };
        run_shadows.push(RunShadowStyle {
            offset: eff_shadow,
            color_rgb: shadow_rgb,
        });
        let s_neg = (-eff_shadow).max(0);
        let s_pos = eff_shadow.max(0);
        max_outline = max_outline.max(outline);
        let neg_pad = outline.max(s_neg);
        let pos_pad = outline.max(s_pos);
        min_x = min_x.min(run.x.saturating_sub(neg_pad));
        min_y = min_y.min(run.y.saturating_sub(neg_pad));
        // Reserve 1*pos_pad on right/bottom here because `pad_x`/`pad_y` already add the
        // matching left/top outline/shadow headroom.
        let run_right = run
            .x
            .saturating_add(run.width as i32)
            .saturating_add(pos_pad);
        let run_bottom = run
            .y
            .saturating_add(run.height as i32)
            .saturating_add(pos_pad);
        max_right = max_right.max(run_right);
        max_bottom = max_bottom.max(run_bottom);
    }

    let pad_x = (-min_x).max(max_outline).max(max_text_neg_shadow);
    let pad_y = (-min_y)
        .max(max_outline)
        .max(max_text_neg_shadow)
        .saturating_add(TOP_SAFETY_MARGIN);
    let canvas_w = pad_x
        .saturating_add(max_right)
        .saturating_add(RIGHT_SAFETY_MARGIN)
        .clamp(1, 4096) as u32;
    let canvas_h = pad_y
        .saturating_add(max_bottom)
        .saturating_add(BOTTOM_SAFETY_MARGIN)
        .clamp(1, 4096) as u32;

    let mut runs: Vec<DynamicTextRun> = layout
        .runs
        .iter()
        .map(|run| {
            let kind = match &run.kind {
                LayoutRunKind::Text { text, style } => {
                    let color_rgb = resolve_palette_color(palette, style.color, [255, 255, 255]);
                    let outline_width = style.outline_width.max(default_outline_width);
                    let outline_color_rgb =
                        resolve_palette_color(palette, style.outline_color, [0, 0, 0]);
                    DynamicTextRunKind::Text {
                        text: text.clone(),
                        font_size: style.font_size,
                        font_slot: style.font_face,
                        color_rgb,
                        outline_width,
                        outline_color_rgb,
                        letter_spacing: run.letter_spacing,
                        antialias: style.antialias,
                    }
                }
                LayoutRunKind::Image { path } => {
                    DynamicTextRunKind::InlineImage { path: path.clone() }
                }
            };
            DynamicTextRun {
                kind,
                x: run.x.saturating_add(pad_x),
                y: run.y.saturating_add(pad_y),
                backbuffer_offset: [0, 0],
                width: run.width,
                height: run.height,
                align: run.align,
            }
        })
        .collect();

    // Real glyph rasterizers (e.g. fontdue) often report `width == 0` for spaces while still
    // advancing `x`. Infer their visible span from the following same-line run so contiguous
    // sentence merging preserves spaces instead of splitting every word into separate runs.
    for i in 0..runs.len() {
        if runs[i].width == 0
            && let DynamicTextRunKind::Text {
                text, font_size, ..
            } = &runs[i].kind
            && text.chars().all(char::is_whitespace)
        {
            let inferred = runs
                .get(i + 1)
                .filter(|next| next.y == runs[i].y && next.x > runs[i].x)
                .map(|next| (next.x - runs[i].x).clamp(0, *font_size as i32) as u32)
                .unwrap_or_else(|| (*font_size / 2).max(1));
            runs[i].width = inferred;
        }
    }

    OverlayRunsLayout {
        runs,
        canvas_size: [canvas_w, canvas_h],
        pad: [pad_x, pad_y],
        run_shadows,
    }
}

/// Converts a [`RichTextLayout`] into raster-ready [`DynamicTextRun`]s with zero drop shadow.
pub fn layout_to_overlay_runs(
    layout: &RichTextLayout,
    palette: &[[u8; 3]],
    default_outline_width: u8,
) -> (Vec<DynamicTextRun>, [u32; 2]) {
    let laid = layout_to_overlay_runs_padded(layout, palette, default_outline_width, 0);
    (laid.runs, laid.canvas_size)
}

/// Prepends pure-black (`[0, 0, 0]`, zero-outline) native `Sys[21]` drop-shadow copies at
/// `(x + shadow, y + shadow)` before foreground text runs (`Game.exe` `0x440cf0`).
///
/// Inline image runs are not duplicated, and `shadow_offset == 0` returns `runs` untouched.
pub fn apply_text_drop_shadow(
    runs: Vec<DynamicTextRun>,
    shadow_offset: i32,
) -> Vec<DynamicTextRun> {
    let shadow = shadow_offset.clamp(-8, 8);
    if shadow == 0 || runs.is_empty() {
        return runs;
    }
    let mut out = Vec::with_capacity(runs.len().saturating_mul(2));
    for run in &runs {
        if let DynamicTextRunKind::Text {
            text,
            font_size,
            font_slot,
            outline_width,
            letter_spacing,
            antialias,
            ..
        } = &run.kind
        {
            // Native `Game.exe` `sub_49A8F0` (`0x49fdde..0x49fe59`): draws the drop-shadow pass
            // using the SAME edged font handle (`outline_width`) with fill = outline = shadow color
            // so per-glyph `2 * EdgeSize` advance stays 1:1 aligned with the foreground pass.
            out.push(DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: text.clone(),
                    font_size: *font_size,
                    font_slot: *font_slot,
                    color_rgb: [0, 0, 0],
                    outline_width: *outline_width,
                    outline_color_rgb: [0, 0, 0],
                    letter_spacing: *letter_spacing,
                    antialias: *antialias,
                },
                x: run.x,
                y: run.y,
                backbuffer_offset: [
                    run.backbuffer_offset[0].saturating_add(shadow),
                    run.backbuffer_offset[1].saturating_add(shadow),
                ],
                width: run.width,
                height: run.height,
                align: run.align,
            });
        }
    }
    out.extend(runs);
    out
}

/// Slices `runs` to the currently visible prefix, coalesces contiguous same-line same-style
/// text runs (so host fonts get full kerning & minimal draw calls), and extracts plain fallback
/// text plus primary font size.
pub fn merge_visible_overlay_runs(
    runs: &[DynamicTextRun],
    visible_limit: Option<usize>,
    default_font_size: u32,
) -> (Vec<DynamicTextRun>, String, u32) {
    let limit = visible_limit.unwrap_or(runs.len()).min(runs.len());
    let slice = &runs[..limit];
    let mut merged: Vec<DynamicTextRun> = Vec::with_capacity(slice.len());
    let mut plain = String::new();
    let mut primary_font_size = default_font_size;
    let mut saw_font = false;
    let mut last_plain_span: Option<(i32, i32)> = None;

    for run in slice {
        if let DynamicTextRunKind::Text {
            text, font_size, ..
        } = &run.kind
        {
            if !saw_font {
                primary_font_size = *font_size;
                saw_font = true;
            }
            let run_bottom = run.y.saturating_add(run.height as i32);
            if let Some((prev_y, prev_bottom)) = last_plain_span {
                let prev_mid = prev_y.saturating_add((prev_bottom - prev_y).max(1) / 2);
                if run.y >= prev_bottom || (run_bottom > prev_bottom && run.y >= prev_mid) {
                    plain.push('\n');
                }
            }
            plain.push_str(text);
            last_plain_span = Some((run.y, run_bottom));
        }

        let can_merge = if let (
            Some(prev),
            DynamicTextRunKind::Text {
                font_size: ns,
                font_slot: nf,
                color_rgb: nc,
                outline_width: now,
                outline_color_rgb: noc,
                letter_spacing: nls,
                ..
            },
        ) = (merged.last(), &run.kind)
            && let DynamicTextRunKind::Text {
                font_size: ps,
                font_slot: pf,
                color_rgb: pc,
                outline_width: pow,
                outline_color_rgb: poc,
                letter_spacing: pls,
                ..
            } = &prev.kind
        {
            let prev_end = prev.x.saturating_add(prev.width as i32);
            let overlap_slack = i32::from(*pow).saturating_mul(2).saturating_add(2);
            prev.y == run.y
                && prev.backbuffer_offset == run.backbuffer_offset
                && prev.align == run.align
                && ps == ns
                && pf == nf
                && pc == nc
                && pow == now
                && poc == noc
                && *pls == 0
                && *nls == 0
                && run.x >= prev.x
                && run.x >= prev_end.saturating_sub(overlap_slack)
                && run.x <= prev_end.saturating_add(2)
        } else {
            false
        };

        if can_merge {
            let prev = merged.last_mut().unwrap();
            if let (
                DynamicTextRunKind::Text { text: pt, .. },
                DynamicTextRunKind::Text { text: nt, .. },
            ) = (&mut prev.kind, &run.kind)
            {
                pt.push_str(nt);
            }
            let new_end = run
                .x
                .saturating_add(run.width as i32)
                .max(prev.x.saturating_add(prev.width as i32));
            prev.width = (new_end - prev.x).max(0) as u32;
            prev.height = prev.height.max(run.height);
        } else {
            merged.push(run.clone());
        }
    }

    (merged, plain, primary_font_size)
}

/// Shadow-aware variant of [`merge_visible_overlay_runs`] that honors per-run `\cS[n]` shadow
/// colors and `\sh+`/`\sh-` toggles recorded in `run_shadows`, prepending each text run's shadow
/// pass behind the foreground text.
///
/// When `run_shadows` is empty or does not match `runs.len()` (e.g., legacy `#316` checkpoints),
/// cleanly falls back to [`merge_visible_overlay_runs`] + [`apply_text_drop_shadow`] using
/// `fallback_shadow_offset`.
pub fn merge_visible_overlay_runs_with_shadows(
    runs: &[DynamicTextRun],
    run_shadows: &[RunShadowStyle],
    visible_limit: Option<usize>,
    default_font_size: u32,
    fallback_shadow_offset: i32,
) -> (Vec<DynamicTextRun>, String, u32) {
    if run_shadows.len() != runs.len() {
        let (merged, plain, primary_fs) =
            merge_visible_overlay_runs(runs, visible_limit, default_font_size);
        return (
            apply_text_drop_shadow(merged, fallback_shadow_offset),
            plain,
            primary_fs,
        );
    }

    let limit = visible_limit.unwrap_or(runs.len()).min(runs.len());
    let mut merged: Vec<(DynamicTextRun, RunShadowStyle)> = Vec::with_capacity(limit);
    let mut plain = String::new();
    let mut primary_font_size = default_font_size;
    let mut saw_font = false;
    let mut last_plain_span: Option<(i32, i32)> = None;

    for (run, &shadow) in runs[..limit].iter().zip(&run_shadows[..limit]) {
        if let DynamicTextRunKind::Text {
            text, font_size, ..
        } = &run.kind
        {
            if !saw_font {
                primary_font_size = *font_size;
                saw_font = true;
            }
            let run_bottom = run.y.saturating_add(run.height as i32);
            if let Some((prev_y, prev_bottom)) = last_plain_span {
                let prev_mid = prev_y.saturating_add((prev_bottom - prev_y).max(1) / 2);
                if run.y >= prev_bottom || (run_bottom > prev_bottom && run.y >= prev_mid) {
                    plain.push('\n');
                }
            }
            plain.push_str(text);
            last_plain_span = Some((run.y, run_bottom));
        }

        let can_merge = if let (
            Some((prev, prev_shadow)),
            DynamicTextRunKind::Text {
                font_size: ns,
                font_slot: nf,
                color_rgb: nc,
                outline_width: now,
                outline_color_rgb: noc,
                letter_spacing: nls,
                antialias: naa,
                ..
            },
        ) = (merged.last(), &run.kind)
            && *prev_shadow == shadow
            && let DynamicTextRunKind::Text {
                font_size: ps,
                font_slot: pf,
                color_rgb: pc,
                outline_width: pow,
                outline_color_rgb: poc,
                letter_spacing: pls,
                antialias: paa,
                ..
            } = &prev.kind
        {
            let prev_end = prev.x.saturating_add(prev.width as i32);
            let overlap_slack = i32::from(*pow).saturating_mul(2).saturating_add(2);
            prev.y == run.y
                && prev.backbuffer_offset == run.backbuffer_offset
                && prev.align == run.align
                && ps == ns
                && pf == nf
                && pc == nc
                && pow == now
                && poc == noc
                && paa == naa
                && *pls == 0
                && *nls == 0
                && run.x >= prev.x
                && run.x >= prev_end.saturating_sub(overlap_slack)
                && run.x <= prev_end.saturating_add(2)
        } else {
            false
        };

        if can_merge {
            let (prev, _) = merged.last_mut().unwrap();
            if let (
                DynamicTextRunKind::Text { text: pt, .. },
                DynamicTextRunKind::Text { text: nt, .. },
            ) = (&mut prev.kind, &run.kind)
            {
                pt.push_str(nt);
            }
            let new_end = run
                .x
                .saturating_add(run.width as i32)
                .max(prev.x.saturating_add(prev.width as i32));
            prev.width = (new_end - prev.x).max(0) as u32;
            prev.height = prev.height.max(run.height);
        } else {
            merged.push((run.clone(), shadow));
        }
    }

    let has_any_shadow = merged.iter().any(|(run, shadow)| {
        shadow.offset != 0 && matches!(run.kind, DynamicTextRunKind::Text { .. })
    });
    if !has_any_shadow {
        return (
            merged.into_iter().map(|(run, _)| run).collect(),
            plain,
            primary_font_size,
        );
    }

    let mut out = Vec::with_capacity(merged.len().saturating_mul(2));
    for (run, shadow) in &merged {
        let offset = shadow.offset.clamp(-8, 8);
        if offset != 0
            && let DynamicTextRunKind::Text {
                text,
                font_size,
                font_slot,
                outline_width,
                letter_spacing,
                antialias,
                ..
            } = &run.kind
        {
            out.push(DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: text.clone(),
                    font_size: *font_size,
                    font_slot: *font_slot,
                    color_rgb: shadow.color_rgb,
                    outline_width: *outline_width,
                    outline_color_rgb: shadow.color_rgb,
                    letter_spacing: *letter_spacing,
                    antialias: *antialias,
                },
                x: run.x,
                y: run.y,
                backbuffer_offset: [
                    run.backbuffer_offset[0].saturating_add(offset),
                    run.backbuffer_offset[1].saturating_add(offset),
                ],
                width: run.width,
                height: run.height,
                align: run.align,
            });
        }
    }
    out.extend(merged.into_iter().map(|(run, _)| run));
    (out, plain, primary_font_size)
}

#[cfg(test)]
mod tests;
