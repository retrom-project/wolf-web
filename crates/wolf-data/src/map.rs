use serde::{Deserialize, Serialize};

use crate::command::{RawCommand, RouteCommand, parse_command, parse_route_command};
use crate::encoding::WolfString;
use crate::error::{DataError, Domain, Result};
use crate::lz4;
use crate::reader::{
    ParseOptions, Parsed, Reader, Span, check_stored_limit, strip_guidelines_notice,
};

const MAP_ZERO_PREFIX: [u8; 10] = [0; 10];
const MAP_MAGIC: &[u8; 6] = b"WOLFM\0";
const EVENT_HEADER_MAGIC: [u8; 5] = [0x6F, 0x39, 0x30, 0x00, 0x00];
const EVENT_MID_MAGIC: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
const PAGE_START_MARKER: u8 = 0x79;
const PAGE_END_MARKER: u8 = 0x7A;
const EVENT_END_MARKER: u8 = 0x70;
const MAP_END_MARKER: u8 = 0x66;

/// Graphic configuration of an event page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageGraphic {
    /// Tile chip ID when displaying a tileset chip (`-1` when using a character graphic file).
    pub tile_id: i32,
    pub name: WolfString,
    pub direction: u8,
    pub frame: u8,
    pub opacity: u8,
    pub render_mode: u8,
}

/// One of the four activation variable conditions on a map event page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageCondition {
    /// Condition operator / enable byte (`0` = unused).
    pub op: u8,
    /// Encoded left-hand-side variable address.
    pub var: i32,
    /// Right-hand-side comparison value.
    pub value: i32,
}

/// Parsed 37-byte page trigger and activation condition block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageConditions {
    /// Activation trigger (`0` decide key, `1` auto, `2` parallel, `3` player touch, `4` event touch).
    pub trigger: u8,
    pub conditions: [PageCondition; 4],
    /// Exact 37 raw bytes preserved for low-level inspection.
    pub raw: Vec<u8>,
}

impl PageConditions {
    pub fn from_bytes(raw: Vec<u8>) -> Self {
        let trigger = raw.first().copied().unwrap_or(0);
        let mut conditions = [PageCondition {
            op: 0,
            var: 0,
            value: 0,
        }; 4];
        if raw.len() == 37 {
            for (i, cond) in conditions.iter_mut().enumerate() {
                let op = raw[1 + i];
                let v_off = 5 + i * 4;
                let r_off = 21 + i * 4;
                let var = i32::from_le_bytes([
                    raw[v_off],
                    raw[v_off + 1],
                    raw[v_off + 2],
                    raw[v_off + 3],
                ]);
                let value = i32::from_le_bytes([
                    raw[r_off],
                    raw[r_off + 1],
                    raw[r_off + 2],
                    raw[r_off + 3],
                ]);
                *cond = PageCondition { op, var, value };
            }
        }
        Self {
            trigger,
            conditions,
            raw,
        }
    }
}

/// Autonomous movement parameters for a map event page (4 raw bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageMovement {
    pub animation_speed: u8,
    pub move_speed: u8,
    pub move_frequency: u8,
    pub move_type: u8,
}

impl PageMovement {
    pub fn from_bytes(b: [u8; 4]) -> Self {
        Self {
            animation_speed: b[0],
            move_speed: b[1],
            move_frequency: b[2],
            move_type: b[3],
        }
    }

    pub fn to_bytes(self) -> [u8; 4] {
        [
            self.animation_speed,
            self.move_speed,
            self.move_frequency,
            self.move_type,
        ]
    }
}

/// One page of a map event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub span: Span,
    pub graphic: PageGraphic,
    pub conditions: PageConditions,
    pub movement: PageMovement,
    pub flags: u8,
    pub route_flags: u8,
    pub routes: Vec<RouteCommand>,
    pub commands: Vec<RawCommand>,
    pub features_count: u32,
    pub shadow_graphic: u8,
    pub collision_width: u8,
    pub collision_height: u8,
    /// Fourth feature byte (present when `features_count > 3`), controlling direction/frame retention.
    pub page_transfer: Option<u8>,
    /// Any additional feature bytes beyond the 4th byte (`features_count > 4`).
    pub extra_features: Vec<u8>,
}

/// One event placed on a map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapEvent {
    pub span: Span,
    pub id: u32,
    pub name: WolfString,
    pub x: u32,
    pub y: u32,
    pub pages: Vec<Page>,
}

/// Normalized WOLF `.mps` map across v100, v101, v102, and v103 (LZ4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Map {
    /// Map format version (`100`, `101`, `102`, or `103`).
    pub version: u32,
    /// `true` when header byte 16 is `0x55` (`'U'`, WOLF 3.x UTF-8); `false` for `0x00` (WOLF 2.x).
    pub is_utf8: bool,
    /// Whether the body was LZ4-compressed.
    pub compressed: bool,
    /// Whether the optional 62-byte encrypted guidelines notice preceded the header.
    pub had_guidelines_notice: bool,
    /// Preserved byte at offset 24 (typically `0x66`).
    pub unknown_byte_24: u8,
    pub label: WolfString,
    pub tileset: u32,
    pub width: u32,
    pub height: u32,
    /// Extra map header word present on v103+.
    pub unknown: Option<u32>,
    /// Number of tile layers (`3` on v100–v102; explicit on v103+).
    pub layers: u32,
    /// Contiguous signed tile words in native WOLF column-major layer order:
    /// index = `(layer * width + x) * height + y`.
    /// `None` when a UTF-8 map omits tile data via the `-1` sentinel.
    pub tiles: Option<Vec<i32>>,
    pub tiles_span: Span,
    pub events: Vec<MapEvent>,
}

impl Map {
    /// Look up the tile word at `(layer, x, y)` in native WOLF storage order
    /// `((layer * width) + x) * height + y`.
    pub fn tile(&self, layer: usize, x: usize, y: usize) -> Option<i32> {
        let width = self.width as usize;
        let height = self.height as usize;
        let layers = self.layers as usize;
        if layer >= layers || x >= width || y >= height {
            return None;
        }
        let idx = layer
            .checked_mul(width)?
            .checked_add(x)?
            .checked_mul(height)?
            .checked_add(y)?;
        self.tiles.as_ref()?.get(idx).copied()
    }
}

struct MapHeader {
    version: u32,
    is_utf8: bool,
    compressed: bool,
    unknown_byte_24: u8,
}

fn parse_map_header(stripped: &[u8], options: &ParseOptions) -> Result<MapHeader> {
    let mut header = Reader::new(
        stripped,
        0,
        Domain::Stored,
        &options.limits,
        options.encoding,
        false,
    )?;

    header.expect(&MAP_ZERO_PREFIX)?;
    header.expect(MAP_MAGIC)?;

    let enc_pos = header.pos();
    let enc_byte = header.u8()?;
    let is_utf8 = match enc_byte {
        0x00 => false,
        0x55 => true,
        other => {
            return Err(DataError::parse(
                enc_pos,
                Domain::Stored,
                format!("invalid map encoding flag 0x{other:02x} (expected 0x00 or 0x55)"),
            ));
        }
    };
    header.expect(&[0x00, 0x00, 0x00])?;

    let ver_pos = header.pos();
    let version = header.u32()?;
    if !matches!(version, 100..=103) {
        return Err(DataError::parse(
            ver_pos,
            Domain::Stored,
            format!("unsupported map version {version} (expected 100..=103)"),
        ));
    }
    let unknown_byte_24 = header.u8()?;

    let compressed = match version {
        100 => false,
        101 | 102 => has_exact_lz4_frame(stripped, 25),
        103 => true,
        _ => unreachable!(),
    };

    Ok(MapHeader {
        version,
        is_utf8,
        compressed,
        unknown_byte_24,
    })
}

fn harmonize_map_strings(map: &mut Map, cjk_hint: Option<crate::encoding::TextEncoding>) {
    let mut all_strings = Vec::new();
    all_strings.push(&mut map.label);
    for ev in &mut map.events {
        all_strings.push(&mut ev.name);
        for page in &mut ev.pages {
            all_strings.push(&mut page.graphic.name);
            for cmd in &mut page.commands {
                all_strings.extend(cmd.strings.iter_mut());
            }
        }
    }
    crate::encoding::harmonize_legacy_cjk_with_hint(all_strings, cjk_hint);
}

/// Parse a WOLF `.mps` map file across v100 (including events), v101, v102, and v103 (LZ4).
pub fn parse_map(input: &[u8], options: &ParseOptions) -> Result<Parsed<Map>> {
    check_stored_limit(input, &options.limits)?;
    let (stripped, had_guidelines_notice) = strip_guidelines_notice(input);
    let MapHeader {
        version,
        is_utf8,
        compressed,
        unknown_byte_24,
    } = parse_map_header(stripped, options)?;
    let has_command_extension = version >= 103;

    let reconstructed = if compressed {
        lz4::reconstruct(stripped, 25, &options.limits)?
    } else {
        if stripped.len() > options.limits.max_decoded_bytes {
            return Err(DataError::BudgetExceeded {
                offset: 0,
                domain: Domain::Stored,
                kind: "decoded_bytes",
                actual: stripped.len(),
                limit: options.limits.max_decoded_bytes,
            });
        }
        stripped.to_vec()
    };

    let mut r = Reader::new(
        &reconstructed,
        25,
        Domain::Reconstructed,
        &options.limits,
        options.encoding,
        is_utf8,
    )?;

    let label = r.string()?;
    let tileset = r.u32()?;
    let width = r.u32()?;
    let height = r.u32()?;
    let event_count = r.count()?;

    let (unknown, layers) = if version >= 103 {
        (Some(r.u32()?), r.u32()?)
    } else {
        (None, 3)
    };

    if layers == 0 {
        return Err(r.error(format!(
            "invalid map layer count {layers} for {width}x{height} map"
        )));
    }
    let tile_words = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|wh| usize::try_from(layers).ok().and_then(|l| wh.checked_mul(l)))
        .ok_or_else(|| r.error("map tile dimension overflow"))?;
    if tile_words > options.limits.max_tile_words {
        return Err(DataError::BudgetExceeded {
            offset: r.pos(),
            domain: Domain::Reconstructed,
            kind: "tile_words",
            actual: tile_words,
            limit: options.limits.max_tile_words,
        });
    }

    let tiles_start = r.pos();
    let has_no_tiles_sentinel = r.peek(4) == Some(&[0xFF, 0xFF, 0xFF, 0xFF])
        && if event_count > 0 {
            r.peek(9).is_some_and(|p| p[4..9] == EVENT_HEADER_MAGIC)
        } else {
            let min_full_tiles = tile_words.saturating_mul(4).saturating_add(1);
            r.peek(5).is_some_and(|p| p[4] == MAP_END_MARKER)
                && (is_utf8 || tile_words == 0 || r.remaining() < min_full_tiles)
        };

    let tiles = if has_no_tiles_sentinel {
        r.take(4)?;
        None
    } else if tile_words == 0 {
        None
    } else {
        let mut values = r.vec_capacity(tile_words, 4)?;
        for _ in 0..tile_words {
            values.push(r.i32()?);
        }
        Some(values)
    };
    let tiles_span = r.span(tiles_start);

    let mut events = r.vec_capacity(event_count, 30)?;
    for _ in 0..event_count {
        events.push(parse_event(&mut r, has_command_extension, &options.limits)?);
    }

    r.expect(&[MAP_END_MARKER])?;
    r.eof()?;

    let mut map = Map {
        version,
        is_utf8,
        compressed,
        had_guidelines_notice,
        unknown_byte_24,
        label,
        tileset,
        width,
        height,
        unknown,
        layers,
        tiles,
        tiles_span,
        events,
    };
    if !is_utf8 && options.encoding == crate::encoding::TextEncoding::Auto {
        harmonize_map_strings(&mut map, options.cjk_hint);
    }

    Ok(Parsed {
        value: map,
        reconstructed,
    })
}

/// Detect whether `stripped[prefix..]` carries WOLF's exact `(uncompressed_size, compressed_size, block)`
/// LZ4 frame (used to support both LZ4-packed and rare uncompressed v101/v102 maps cleanly).
fn has_exact_lz4_frame(stripped: &[u8], prefix: usize) -> bool {
    let Some(header) = stripped.get(prefix..prefix + 8) else {
        return false;
    };
    let uncompressed = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let compressed = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    let remaining_after_header = stripped.len() - (prefix + 8);
    uncompressed > 0 && compressed > 0 && compressed == remaining_after_header
}

fn parse_event(
    r: &mut Reader<'_>,
    has_command_extension: bool,
    limits: &crate::reader::Limits,
) -> Result<MapEvent> {
    let start = r.pos();
    r.expect(&EVENT_HEADER_MAGIC)?;
    let id = r.u32()?;
    let name = r.string()?;
    let x = r.u32()?;
    let y = r.u32()?;
    let page_count = r.count()?;
    r.expect(&EVENT_MID_MAGIC)?;

    let mut pages = r.vec_capacity(page_count, 69)?;
    for _ in 0..page_count {
        r.expect(&[PAGE_START_MARKER])?;
        pages.push(parse_page(r, has_command_extension, limits)?);
    }

    r.expect(&[EVENT_END_MARKER])?;
    Ok(MapEvent {
        span: r.span(start),
        id,
        name,
        x,
        y,
        pages,
    })
}

fn parse_page(
    r: &mut Reader<'_>,
    has_command_extension: bool,
    limits: &crate::reader::Limits,
) -> Result<Page> {
    let start = r.pos();
    let tile_id = r.i32()?;
    let graphic_name = r.string()?;
    let gf = r.take(4)?;
    let graphic = PageGraphic {
        tile_id,
        name: graphic_name,
        direction: gf[0],
        frame: gf[1],
        opacity: gf[2],
        render_mode: gf[3],
    };

    let conditions_raw = r.blob(37)?;
    let conditions = PageConditions::from_bytes(conditions_raw);

    let mv = r.take(4)?;
    let movement = PageMovement::from_bytes([mv[0], mv[1], mv[2], mv[3]]);

    let flags = r.u8()?;
    let route_flags = r.u8()?;
    let routes = r.vector(4, parse_route_command)?;

    let min_cmd_bytes = if has_command_extension { 9 } else { 8 };
    let commands = r.vector(min_cmd_bytes, |r| parse_command(r, has_command_extension))?;

    let feat_pos = r.pos();
    let features_count = r.u32()?;
    let features_len = usize::try_from(features_count).map_err(|_| DataError::BudgetExceeded {
        offset: feat_pos,
        domain: r.domain(),
        kind: "string_bytes",
        actual: usize::MAX,
        limit: limits.max_string_bytes,
    })?;
    if features_len > limits.max_string_bytes {
        return Err(DataError::BudgetExceeded {
            offset: feat_pos,
            domain: r.domain(),
            kind: "string_bytes",
            actual: features_len,
            limit: limits.max_string_bytes,
        });
    }
    let feature_bytes = r.blob(features_len)?;
    let shadow_graphic = feature_bytes.first().copied().unwrap_or(0);
    let collision_width = feature_bytes.get(1).copied().unwrap_or(0);
    let collision_height = feature_bytes.get(2).copied().unwrap_or(0);
    let page_transfer = feature_bytes.get(3).copied();
    let extra_features = feature_bytes.get(4..).unwrap_or(&[]).to_vec();

    let end_pos = r.pos();
    let end_marker = r.u8()?;
    // Standard WOLF maps terminate each page with `0x7A`, while WOLF 2.25 `b24=0x65` maps may
    // store `0x00` on the final page. Native `Game.exe` (`sub_472F00`) consumes this byte without
    // rejecting `0x00`, while still strictly enforcing `0x70` (event end) and `0x66` (map end).
    if end_marker != PAGE_END_MARKER && end_marker != 0x00 {
        return Err(DataError::parse(
            end_pos,
            r.domain(),
            format!("expected marker [{PAGE_END_MARKER:02x}], got [{end_marker:02x}]"),
        ));
    }

    Ok(Page {
        span: r.span(start),
        graphic,
        conditions,
        movement,
        flags,
        route_flags,
        routes,
        commands,
        features_count,
        shadow_graphic,
        collision_width,
        collision_height,
        page_transfer,
        extra_features,
    })
}
