use serde::{Deserialize, Serialize};

use crate::encoding::WolfString;
use crate::error::{DataError, Domain, Result};
use crate::reader::{ParseOptions, Reader, Span, check_stored_limit, strip_guidelines_notice};

const TILESET_MAGIC_HEAD: &[u8; 6] = &[0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C];
const TILESET_MAGIC_TAIL: &[u8; 3] = &[0x46, 0x4D, 0x00];

/// Parsed `BasicData/TileSetData.dat` across WOLF 2.x (`0xCF..=0xD1`, 16 images)
/// and WOLF 2.3x/3.x (`0xD2..=0xD3`, 32 images).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileSetData {
    /// Format version byte (`0xCF..=0xD1` for 16-image 2.x, `0xD2..=0xD3` for 32-image 3.x).
    pub version: u8,
    /// `true` when header byte 6 is `0x55` (`'U'`, WOLF 3.x UTF-8); `false` for `0x00` (WOLF 2.x).
    pub is_utf8: bool,
    /// Whether the optional 62-byte encrypted guidelines notice preceded the header.
    pub had_guidelines_notice: bool,
    /// Number of image slots per tileset (`16` for 2.x, `32` for 3.x).
    pub images_per_set: usize,
    pub tilesets: Vec<TileSet>,
    pub terminator: u8,
}

/// One tileset definition (base tile sheet + autotile sheets + per-tile tags and passability flags).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileSet {
    pub span: Span,
    pub name: WolfString,
    /// `[0]` is the base tile atlas; `[1..]` are the 15 (WOLF 2.x) or 31 (WOLF 3.x) autotile atlases.
    pub images: Vec<WolfString>,
    /// Per-tile terrain/tag byte array.
    pub tags: Vec<u8>,
    /// Unchecked marker byte preceding `flags` (preserved from the binary stream).
    pub flags_marker: u8,
    /// Per-tile passability and priority bitflags.
    pub flags: Vec<i32>,
}

impl TileSet {
    /// Base tile atlas image entry (`images[0]`).
    pub fn base_image(&self) -> Option<&WolfString> {
        self.images.first()
    }

    /// Autotile atlas image entries (`images[1..]`: 15 entries in 2.x, 31 in 3.x).
    pub fn autotile_images(&self) -> &[WolfString] {
        self.images.get(1..).unwrap_or(&[])
    }

    /// Number of image slots (base + autotiles): `16` for WOLF 2.x, `32` for WOLF 3.x.
    pub fn slot_count(&self) -> usize {
        self.images.len()
    }

    /// Map a raw `.mps` tile word to its index in `tags` / `flags`, respecting 16-slot (2.x)
    /// vs 32-slot (3.x) tileset layouts.
    pub fn tile_slot_index(&self, tile_word: i32) -> Option<usize> {
        if tile_word < 0 {
            return None;
        }
        let slots = self.images.len();
        if tile_word >= 100_000 {
            let group = (tile_word as usize) / 100_000;
            let idx = group.checked_sub(1)?;
            (idx < slots).then_some(idx)
        } else {
            (tile_word as usize).checked_add(slots)
        }
    }

    /// Look up the passability/priority flag word for a map `tile_word`.
    pub fn tile_flag(&self, tile_word: i32) -> Option<i32> {
        let idx = self.tile_slot_index(tile_word)?;
        self.flags.get(idx).copied()
    }

    /// Look up the terrain/tag byte for a map `tile_word`.
    pub fn tile_tag(&self, tile_word: i32) -> Option<u8> {
        let idx = self.tile_slot_index(tile_word)?;
        self.tags.get(idx).copied()
    }
}

/// Parse `BasicData/TileSetData.dat` across WOLF 2.x (`0xCF..=0xD1`, 16 images)
/// and WOLF 2.3x/3.x (`0xD2..=0xD3`, 32 images).
pub fn parse_tilesets(input: &[u8], options: &ParseOptions) -> Result<TileSetData> {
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

    r.expect(TILESET_MAGIC_HEAD)?;
    let enc_pos = r.pos();
    let enc_byte = r.u8()?;
    let is_utf8 = match enc_byte {
        0x00 => false,
        0x55 => true,
        other => {
            return Err(DataError::parse(
                enc_pos,
                Domain::Stored,
                format!("invalid tileset encoding flag 0x{other:02x} (expected 0x00 or 0x55)"),
            ));
        }
    };
    r.set_file_is_utf8(is_utf8);
    r.expect(TILESET_MAGIC_TAIL)?;

    let ver_pos = r.pos();
    let version = r.u8()?;
    let images_per_set = match version {
        // WOLF 1.x (`0xCF..=0xD0`): 1 base tileset + 7 autotiles = 8 images per set (#26).
        0xCF..=0xD0 => 8,
        // WOLF 2.0x–2.2x (`0xD1`): 1 base tileset + 15 autotiles = 16 images per set.
        0xD1 => 16,
        // WOLF 3.x (`0xD2..=0xD3`): 1 base tileset + 31 autotiles = 32 images per set.
        0xD2 | 0xD3 => 32,
        other => {
            return Err(DataError::parse(
                ver_pos,
                Domain::Stored,
                format!("unsupported TileSetData version 0x{other:02x} (expected 0xCF..=0xD3)"),
            ));
        }
    };

    // Minimum bytes per tileset: name (4) + images (images_per_set * 4) + 0xFF (1) +
    // tag_count (4) + flags_marker (1) + flag_count (4).
    let min_set_bytes = 4 + images_per_set * 4 + 10;

    let tilesets = r.vector(min_set_bytes, |r| {
        let start = r.pos();
        let name = r.string()?;
        let mut images = r.vec_capacity(images_per_set, 4)?;
        for _ in 0..images_per_set {
            images.push(r.string()?);
        }
        r.expect(&[0xFF])?;
        let tag_count = r.count()?;
        let tags = r.blob(tag_count)?;
        let flags_marker = r.u8()?;
        let flags = r.vector(4, Reader::i32)?;
        Ok(TileSet {
            span: r.span(start),
            name,
            images,
            tags,
            flags_marker,
            flags,
        })
    })?;

    let term_pos = r.pos();
    let terminator = r.u8()?;
    // Native WOLF 3.50 (`0xD3`) terminates with `0xCF`; accept `0xCF` or matching version byte.
    if terminator != 0xCF && terminator != version {
        return Err(DataError::parse(
            term_pos,
            Domain::Stored,
            format!(
                "unexpected TileSetData terminator 0x{terminator:02x} (expected 0xCF or 0x{version:02x})"
            ),
        ));
    }
    r.eof()?;

    let mut data = TileSetData {
        version,
        is_utf8,
        had_guidelines_notice,
        images_per_set,
        tilesets,
        terminator,
    };
    if !is_utf8 && options.encoding == crate::encoding::TextEncoding::Auto {
        let mut all_strings = Vec::new();
        for ts in &mut data.tilesets {
            all_strings.push(&mut ts.name);
            all_strings.extend(ts.images.iter_mut());
        }
        crate::encoding::harmonize_legacy_cjk_with_hint(all_strings, options.cjk_hint);
    }

    Ok(data)
}
