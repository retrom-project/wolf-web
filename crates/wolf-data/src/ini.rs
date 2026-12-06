use serde::{Deserialize, Serialize};

use crate::encoding::{decode_text_document, TextEncoding};
use crate::error::Result;
use crate::game::GameConfig;
use crate::reader::{check_stored_limit, ParseOptions};

/// Parsed `Game.ini` configuration matching native WOLF RPG Editor semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameIni {
    /// Encoding detected or used to decode the INI document.
    pub encoding: TextEncoding,
    /// Ordered `(key, value)` pairs with inline `#` comments stripped and whitespace trimmed.
    pub entries: Vec<(String, String)>,
    pub start: i32,
    pub soft_mode_flag: i32,
    /// Native `WindowModeFlag=` (first 2 bytes parsed with `atoi`; default `1` = windowed, `0` = borderless fullscreen).
    pub window_mode_flag: i32,
    /// `SEandBGM=` bitmask (`0`=mute, `1`=SE only, `2`=BGM only, `3`=SE+BGM; default `3`).
    pub se_and_bgm: i32,
    /// `FrameSkip=` (first 1 byte, clamped to `0..=2`; default `0`).
    pub frame_skip: i32,
    /// `Display_Number=` (first 1 byte; `0` = auto, `>= 1` = 1-based monitor index; default `0`).
    pub display_number: i32,
    /// `Start_Window_Scale[x0.1]=` (raw native thousandths value when present and > 0; `None` if absent or `<= 0`).
    pub start_window_scale: Option<i32>,
    pub screenshot_flag: i32,
    pub f12_reset: i32,
    pub old_directx_use: i32,
    pub clipboard_use: i32,
    pub main_text_to_clipboard: i32,
    pub selected_text_to_clipboard_f2: i32,
    pub proxy: String,
    pub proxy_port: String,
}

impl Default for GameIni {
    fn default() -> Self {
        Self {
            encoding: TextEncoding::Utf8,
            entries: Vec::new(),
            start: 0,
            soft_mode_flag: 0,
            window_mode_flag: 1,
            se_and_bgm: 3,
            frame_skip: 0,
            display_number: 0,
            start_window_scale: None,
            screenshot_flag: 1,
            f12_reset: 1,
            old_directx_use: 0,
            clipboard_use: 1,
            main_text_to_clipboard: 0,
            selected_text_to_clipboard_f2: 0,
            proxy: String::new(),
            proxy_port: String::new(),
        }
    }
}

impl GameIni {
    /// Return the value for the first occurrence of `key` (matching native WOLF lookup order).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Parse the leading integer value of `key` (C `atoi`-compatible).
    pub fn get_i32(&self, key: &str) -> Option<i32> {
        let raw = self.get(key)?;
        Some(parse_c_atoi(raw.as_bytes()))
    }

    /// Convert 1-based `display_number` to a 0-based monitor index (`0` or negative -> `None` = auto).
    pub fn monitor_index(&self) -> Option<usize> {
        (self.display_number > 0).then(|| (self.display_number - 1) as usize)
    }

    /// Resolve the initial window scale factor combining `Game.ini` and `Game.dat`.
    ///
    /// Matches native `A592B5..A594BF`: positive `Start_Window_Scale[x0.1]` overrides
    /// `Game.dat` `word[22]` (where `0` maps to `1000`), multiplied by `0.001` and
    /// narrowed via `f32`, normalizing non-positive results to `1.0`.
    pub fn resolve_initial_scale(&self, game: &GameConfig) -> f64 {
        let units = if let Some(ini_scale) = self.start_window_scale.filter(|&v| v > 0) {
            ini_scale
        } else {
            let configured = i32::from(game.default_window_scale_permille().unwrap_or(1000));
            if configured == 0 {
                1000
            } else {
                configured
            }
        };
        let scale = ((units as f64 * 0.001) as f32) as f64;
        if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        }
    }
}

/// Parse `Game.ini` bytes, supporting CP932, GBK, Big5, and UTF-8 comments and values.
///
/// Mirrors native `9B8B30` behavior:
/// - Empty input produces default settings.
/// - Input is truncated at the first NUL byte (`0x00`), matching native `strlen`.
/// - First occurrence of a key wins.
/// - Inline `#` comments (in any supported encoding) are stripped cleanly from values.
pub fn parse_game_ini(input: &[u8], options: &ParseOptions) -> Result<GameIni> {
    check_stored_limit(input, &options.limits)?;

    // Native parser constructs its string via strlen, stopping at the first NUL byte.
    let truncated = input.split(|&b| b == 0).next().unwrap_or(&[]);
    if truncated.is_empty() {
        return Ok(GameIni::default());
    }

    let (text, encoding) = decode_text_document(truncated, options.encoding);

    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        let value = raw_value.split('#').next().unwrap_or("").trim();
        entries.push((key.to_owned(), value.to_owned()));
    }

    let window_mode_flag = ini_native_int(&text, "WindowModeFlag=", Some(2)).unwrap_or(1);
    let display_number = ini_native_int(&text, "Display_Number=", Some(1)).unwrap_or(0);
    let frame_skip = ini_native_int(&text, "FrameSkip=", Some(1))
        .unwrap_or(0)
        .clamp(0, 2);
    let start_window_scale = ini_native_int(&text, "Start_Window_Scale[x0.1]=", None)
        .filter(|&v| v > 0);

    let mut ini = GameIni {
        encoding,
        entries,
        window_mode_flag,
        display_number,
        frame_skip,
        start_window_scale,
        ..GameIni::default()
    };

    if let Some(v) = ini.get_i32("Start") {
        ini.start = v;
    }
    if let Some(v) = ini.get_i32("SoftModeFlag") {
        ini.soft_mode_flag = v;
    }
    if let Some(v) = ini.get_i32("SEandBGM") {
        ini.se_and_bgm = v;
    }
    if let Some(v) = ini.get_i32("ScreenShotFlag") {
        ini.screenshot_flag = v;
    }
    if let Some(v) = ini.get_i32("F12_Reset") {
        ini.f12_reset = v;
    }
    if let Some(v) = ini.get_i32("Old_DirectX_Use") {
        ini.old_directx_use = v;
    }
    if let Some(v) = ini.get_i32("ClipBoard_Use") {
        ini.clipboard_use = v;
    }
    if let Some(v) = ini.get_i32("MainText_to_ClipBoard") {
        ini.main_text_to_clipboard = v;
    }
    if let Some(v) = ini.get_i32("SelectedText_to_ClipBoard_F2") {
        ini.selected_text_to_clipboard_f2 = v;
    }
    if let Some(v) = ini.get("Proxy") {
        ini.proxy = v.to_owned();
    }
    if let Some(v) = ini.get("ProxyPort") {
        ini.proxy_port = v.to_owned();
    }

    Ok(ini)
}

/// Native `9B8B30` lookup: finds the first exact token, stops at newline, optionally slices
/// to `max_bytes`, and applies C `atoi`.
fn ini_native_int(text: &str, key: &str, max_bytes: Option<usize>) -> Option<i32> {
    let start = text.find(key)? + key.len();
    let rest = text.as_bytes().get(start..)?;
    let line = rest.split(|&b| b == b'\n' || b == b'\r').next().unwrap_or(&[]);
    let bounded = match max_bytes {
        Some(limit) => &line[..limit.min(line.len())],
        None => line,
    };
    Some(parse_c_atoi(bounded))
}

fn parse_c_atoi(bytes: &[u8]) -> i32 {
    let mut i = 0;
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    let negative = bytes.get(i) == Some(&b'-');
    if negative || bytes.get(i) == Some(&b'+') {
        i += 1;
    }
    let mut value: i64 = 0;
    while let Some(&digit) = bytes.get(i).filter(|b| b.is_ascii_digit()) {
        value = (value * 10 + i64::from(digit - b'0')).min(i64::from(i32::MAX) + 1);
        i += 1;
    }
    let signed = if negative { -value } else { value };
    signed.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}
