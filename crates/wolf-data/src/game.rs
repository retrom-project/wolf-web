use serde::{Deserialize, Serialize};

use crate::encoding::{TextEncoding, WolfString};
use crate::error::{DataError, Domain, Result};
use crate::reader::{ParseOptions, Reader, Span, check_stored_limit, strip_guidelines_notice};

const GAME_DAT_MAGIC_PREFIX: &[u8; 9] = &[0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D];
const GAME_DAT_MAGIC_STRING: &str = "0000-0000";

/// Normalized cross-version (`WOLF 2.0x–2.3x` and `WOLF 3.0x–3.5x`) `BasicData/Game.dat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameConfig {
    /// `true` when header byte 9 is `0x55` (`'U'`, WOLF 3.x UTF-8); `false` for `0x00` (WOLF 2.x).
    pub is_utf8: bool,
    /// Whether the 62-byte encrypted guidelines notice preceded the header.
    pub had_guidelines_notice: bool,
    /// Raw engine configuration bytes (length varies across WOLF 2.x and 3.x versions).
    pub configuration: Vec<u8>,
    /// Number of entries declared in the `Game.dat` string table.
    pub string_count: u32,
    pub title: WolfString,
    /// Length of the consumed protection key metadata blob (key bytes are intentionally not stored).
    pub decrypt_key_len: usize,
    pub font: WolfString,
    pub fallback_fonts: Vec<WolfString>,
    pub default_character_graphic: WolfString,
    /// Version-dependent strings beyond index 7:
    /// - `[0]` (`string_count >= 9`): `title_plus`
    /// - `[1]` (`string_count > 9`): loading image (`road_img`)
    /// - `[2]` (`string_count > 9`): gauge image (`gauge_img`)
    /// - `[3]` (`string_count > 9`): startup message
    /// - `[4]` (`string_count > 9`): title message
    /// - `[5..]` (`string_count > 13`): additional WOLF 3.5x+ strings
    pub extra_strings: Vec<WolfString>,
    /// Stored file size field (`m_fileSize`).
    pub declared_size: u32,
    /// Actual byte length of the `Game.dat` buffer (after stripping any guidelines notice).
    pub stored_size: usize,
    pub unknown_size: u32,
    /// Raw little-endian 16-bit configuration words (`word[1..=14]` walking speeds, `word[16]`
    /// width, `word[17]` height, `word[18]` native engine version, `word[22]` scale permille).
    pub unknown_words: Vec<u8>,
    pub internal_offsets: [u32; 2],
    pub opaque_tail: Vec<u8>,
    pub opaque_tail_span: Span,
}

impl GameConfig {
    /// Read a signed 16-bit word from `unknown_words` at word `index`.
    pub fn word(&self, index: usize) -> Option<i16> {
        let start = index.checked_mul(2)?;
        let bytes = self.unknown_words.get(start..start + 2)?;
        Some(i16::from_le_bytes([bytes[0], bytes[1]]))
    }

    /// Decode all 16-bit little-endian words from `unknown_words`.
    pub fn words(&self) -> Vec<i16> {
        self.unknown_words
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    /// Native engine version word (`word[18]`, e.g., `220`/`222`/`228`/`229` on WOLF 2.2x,
    /// `317` on WOLF 3.14, `369` on WOLF 3.50; `None` on WOLF 2.0x–2.1x with `< 19` words).
    pub fn native_version_word(&self) -> Option<i16> {
        self.word(18)
    }

    /// Effective behavior-adjustment version word (`動作バージョン調整`, `dword_A8890C` in `Game.exe`):
    /// uses `word[15]` when it specifies a concrete engine version (`100..10_000`, e.g., `202` on
    /// WOLF 2.02 games or `229`/`331` on compat-pinned games), otherwise falls back to
    /// [`Self::native_version_word`] (`word[18]`).
    pub fn behavior_version_word(&self) -> Option<i16> {
        if let Some(w15) = self.word(15)
            && (100..10_000).contains(&w15)
        {
            return Some(w15);
        }
        self.native_version_word()
    }

    /// Logical display width and height.
    ///
    /// Uses `word[16]` and `word[17]` on WOLF 2.20+ / 3.x when present and positive.
    /// Older WOLF 2.0x–2.1x `Game.dat` files omit `word[16]`/`word[17]` and use a fixed
    /// 20x15-tile screen derived from `configuration[0]` (`tile_size`):
    /// `16 -> 320x240`, `32 -> 640x480`, `40 -> 800x600`.
    pub fn logical_resolution(&self) -> Option<(u32, u32)> {
        if let (Some(w), Some(h)) = (self.word(16), self.word(17))
            && w > 0
            && h > 0
        {
            return Some((w as u32, h as u32));
        }
        let tile = u32::from(self.tile_size().filter(|&t| t > 0)?);
        Some((tile * 20, tile * 15))
    }

    /// Default presentation window scale in permille (`word[22]`, where `0` means `1000` = `1.0x`).
    pub fn default_window_scale_permille(&self) -> Option<i16> {
        self.word(22)
    }

    /// Optional subtitle/version suffix string (string index 8, when `string_count >= 9`).
    pub fn title_plus(&self) -> Option<&WolfString> {
        self.extra_strings.first()
    }

    /// Optional loading graphic path (string index 9).
    pub fn loading_image(&self) -> Option<&WolfString> {
        self.extra_strings.get(1)
    }

    /// Optional loading gauge graphic path (string index 10).
    pub fn gauge_image(&self) -> Option<&WolfString> {
        self.extra_strings.get(2)
    }

    /// Optional startup message string (string index 11).
    pub fn startup_message(&self) -> Option<&WolfString> {
        self.extra_strings.get(3)
    }

    /// Optional title message string (string index 12).
    pub fn title_message(&self) -> Option<&WolfString> {
        self.extra_strings.get(4)
    }

    /// Tile size in pixels from `configuration[0]` (typically 16, 32, 40, or 48).
    pub fn tile_size(&self) -> Option<u8> {
        self.configuration.first().copied()
    }

    /// Player/character direction count from `configuration[1]` (typically 4 or 8).
    pub fn direction_count(&self) -> Option<u8> {
        self.configuration.get(1).copied()
    }

    /// Character animation frame pattern count from `configuration[7]` (typically 3 or 5).
    pub fn pattern_count(&self) -> Option<u8> {
        self.configuration.get(7).copied()
    }

    /// Whether WOLF treats `volume == 0` on non-empty audio tracks as `100%`
    /// (`Game.dat configuration[39]`).
    ///
    /// Binary-verified across `Game.exe` (WOLF 2.x), `misao_GamePro.exe` (WOLF 3.1x,
    /// `0x4565e5`/`0x45698d`: unconditional `volume == 0 => 100`), and `insanity_GamePro.exe`
    /// (WOLF 3.50, `0x965162`/`0x9653a3`/`0x9655d3`/`0x965bcc`/`0x9664f3`/`0xa03d30`:
    /// guarded by `configuration[39] != 0`). Legacy `Game.dat` files with
    /// `configuration.len() <= 39` omit byte 39 and always treat `volume == 0` as `100%`.
    pub fn audio_zero_volume_is_default(&self) -> bool {
        self.configuration.get(39).copied().unwrap_or(1) != 0
    }

    /// Whether `declared_size` equals `stored_size.saturating_sub(1)`.
    pub fn declared_size_matches(&self) -> bool {
        self.declared_size as usize == self.stored_size.saturating_sub(1)
    }
}

/// Parse `BasicData/Game.dat` across WOLF 2.0x–2.3x and WOLF 3.0x–3.5x.
///
/// Accepts raw or notice-prefixed unprotected buffers. Spans are relative to the
/// `Game.dat` header (after stripping any optional 62-byte guidelines notice).
pub fn parse_game(input: &[u8], options: &ParseOptions) -> Result<GameConfig> {
    check_stored_limit(input, &options.limits)?;
    let (bytes, had_guidelines_notice) = strip_guidelines_notice(input);

    let mut r = Reader::new(
        bytes,
        0,
        Domain::Stored,
        &options.limits,
        options.encoding,
        false,
    )?;

    r.expect(GAME_DAT_MAGIC_PREFIX)?;
    let enc_pos = r.pos();
    let enc_marker = r.u8()?;
    let is_utf8 = match enc_marker {
        0x00 => false,
        0x55 => true,
        other => {
            return Err(DataError::parse(
                enc_pos,
                Domain::Stored,
                format!("invalid Game.dat encoding flag 0x{other:02x} (expected 0x00 or 0x55)"),
            ));
        }
    };
    r.set_file_is_utf8(is_utf8);

    let configuration = r.byte_array()?;

    let sc_pos = r.pos();
    let string_count = r.u32()?;
    if string_count < 4 || string_count as usize > options.limits.max_records {
        return Err(DataError::parse(
            sc_pos,
            Domain::Stored,
            format!("unsupported Game.dat string count {string_count}"),
        ));
    }

    // String 0: Title.
    let title = r.string()?;

    // String 1: Magic prefix "0000-0000" (official Translation Tool editions append a suffix such as
    // `"0000-0000 + Translation Tool [for Free Game Edition]"`, and English WOLF 3.x editors
    // write an empty string `""` here while keeping the exact same binary header and layout).
    let magic_pos = r.pos();
    let magic = r.string()?;
    if !magic.as_str().is_empty() && !magic.as_str().starts_with(GAME_DAT_MAGIC_STRING) {
        return Err(DataError::parse(
            magic_pos,
            Domain::Stored,
            format!(
                "invalid Game.dat magic string {:?} (expected empty or prefix {:?})",
                magic.as_str(),
                GAME_DAT_MAGIC_STRING
            ),
        ));
    }

    // Entry 2: Protection key metadata byte array (consumed without exposing contents).
    let key_bytes = r.byte_array()?;
    let decrypt_key_len = key_bytes.len();
    drop(key_bytes);

    // String 3: Primary font name.
    let font = r.string()?;

    let resolved_enc = match options.encoding {
        TextEncoding::Auto => {
            if is_utf8 {
                TextEncoding::Utf8
            } else {
                TextEncoding::Cp932
            }
        }
        explicit => explicit,
    };

    let (fallback_fonts, default_character_graphic, extra_strings) = if string_count >= 8 {
        let mut fallback_fonts = Vec::with_capacity(3);
        for _ in 0..3 {
            fallback_fonts.push(r.string()?);
        }
        let default_character_graphic = r.string()?;
        let extra_count = (string_count - 8) as usize;
        let mut extra_strings = r.vec_capacity(extra_count, 4)?;
        for _ in 0..extra_count {
            extra_strings.push(r.string()?);
        }
        (fallback_fonts, default_character_graphic, extra_strings)
    } else if string_count == 4 {
        (
            Vec::new(),
            WolfString::empty(r.span(r.pos()), resolved_enc),
            Vec::new(),
        )
    } else {
        // Older 2.0x layout with fewer than 3 fallback fonts before default_character_graphic.
        let sub_count = (string_count - 5) as usize;
        let mut fallback_fonts = r.vec_capacity(sub_count, 4)?;
        for _ in 0..sub_count {
            fallback_fonts.push(r.string()?);
        }
        let default_character_graphic = r.string()?;
        (fallback_fonts, default_character_graphic, Vec::new())
    };

    let declared_size = r.u32()?;
    let unknown_size = r.u32()?;
    let word_count = r.count()?;
    let word_bytes = word_count
        .checked_mul(2)
        .ok_or_else(|| r.error("Game.dat word array size overflow"))?;
    let unknown_words = r.blob(word_bytes)?;
    let internal_offsets = [r.u32()?, r.u32()?];
    let tail_start = r.pos();
    let opaque_tail = r.blob(r.remaining())?;
    let opaque_tail_span = r.span(tail_start);
    r.eof()?;

    let mut cfg = GameConfig {
        is_utf8,
        had_guidelines_notice,
        configuration,
        string_count,
        title,
        decrypt_key_len,
        font,
        fallback_fonts,
        default_character_graphic,
        extra_strings,
        declared_size,
        stored_size: bytes.len(),
        unknown_size,
        unknown_words,
        internal_offsets,
        opaque_tail,
        opaque_tail_span,
    };
    if !is_utf8 && options.encoding == crate::encoding::TextEncoding::Auto {
        let mut all_strings = Vec::new();
        all_strings.push(&mut cfg.title);
        all_strings.push(&mut cfg.font);
        all_strings.extend(cfg.fallback_fonts.iter_mut());
        all_strings.push(&mut cfg.default_character_graphic);
        all_strings.extend(cfg.extra_strings.iter_mut());
        crate::encoding::harmonize_legacy_cjk(all_strings);
    }

    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_game_dat(enc_marker: u8, magic_str: &str) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(GAME_DAT_MAGIC_PREFIX);
        buf.push(enc_marker);
        // configuration byte array (42 bytes)
        let cfg = vec![16u8; 42];
        buf.extend_from_slice(&(cfg.len() as u32).to_le_bytes());
        buf.extend_from_slice(&cfg);
        // string_count = 4 (Title, Magic, Key, Primary font)
        buf.extend_from_slice(&4u32.to_le_bytes());
        let push_str = |out: &mut Vec<u8>, s: &str| {
            let mut raw = s.as_bytes().to_vec();
            raw.push(0);
            out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            out.extend_from_slice(&raw);
        };
        push_str(&mut buf, "Wolfarl's Sample Game");
        push_str(&mut buf, magic_str);
        // Entry 2: protection key metadata byte array (empty)
        buf.extend_from_slice(&0u32.to_le_bytes());
        push_str(&mut buf, "Segoe UI");
        // declared_size, unknown_size, word_count = 0, internal_offsets = [0, 0]
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf
    }

    #[test]
    fn accepts_english_editor_empty_magic_string_and_rejects_unknown_magic() {
        // Issue #2: English WOLF 3.x editors write an empty String 1 `""` instead of `"0000-0000"`.
        let en_dat = build_minimal_game_dat(0x55, "");
        let parsed = parse_game(&en_dat, &ParseOptions::default()).expect("parse English Game.dat");
        assert!(parsed.is_utf8);
        assert_eq!(parsed.title.as_str(), "Wolfarl's Sample Game");
        assert_eq!(parsed.font.as_str(), "Segoe UI");

        let jp_dat = build_minimal_game_dat(0x00, "0000-0000");
        let parsed_jp = parse_game(&jp_dat, &ParseOptions::default()).expect("parse JP Game.dat");
        assert!(!parsed_jp.is_utf8);

        let bad_dat = build_minimal_game_dat(0x55, "NOT-WOLF-MAGIC");
        let err = parse_game(&bad_dat, &ParseOptions::default()).unwrap_err();
        assert!(err.to_string().contains("invalid Game.dat magic string"));
    }

    #[test]
    fn behavior_version_word_prefers_word15_pin_over_word18_build() {
        let parsed = parse_game(
            &build_minimal_game_dat(0x00, "0000-0000"),
            &ParseOptions::default(),
        )
        .expect("parse");
        let set_word = |buf: &mut Vec<u8>, idx: usize, val: i16| {
            let start = idx * 2;
            buf[start..start + 2].copy_from_slice(&val.to_le_bytes());
        };
        let mut pinned = parsed.clone();
        pinned.unknown_words = vec![0u8; 40];
        set_word(&mut pinned.unknown_words, 15, 202);
        set_word(&mut pinned.unknown_words, 18, 222);
        assert_eq!(pinned.behavior_version_word(), Some(202));

        let mut latest = parsed;
        latest.unknown_words = vec![0u8; 40];
        set_word(&mut latest.unknown_words, 15, 10_000);
        set_word(&mut latest.unknown_words, 18, 350);
        assert_eq!(latest.behavior_version_word(), Some(350));
    }
}
