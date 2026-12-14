//! WOLF 3.5+ inline rich-text image slice directives (`<CUT/...>`, `<DIV/...>`, `<ANIME/...>`).

use serde::{Deserialize, Serialize};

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
    let fallback = || InlineImageSpec {
        path: raw.to_owned(),
        kind: InlineImageSlice::Full,
    };
    if !raw.starts_with('<') {
        return fallback();
    }
    let Some(gt) = raw.find('>') else {
        return fallback();
    };
    let rest = &raw[gt + 1..];

    // 1. `<CUT/X<x0>-<x1>/Y<y0>-<y1>><path>` (native `0x95F363`, `len >= 14`)
    if raw.len() >= 14
        && raw
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("<CUT/X"))
        && gt > 6
    {
        return parse_cut_spec(&raw[6..gt], rest).unwrap_or_else(fallback);
    }

    // 2. `<ANIME/X<cols>/Y<rows>/<speed_frames>><path>` (native `0x95F548`, `len >= 14`)
    if raw.len() >= 14
        && raw
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("<ANIME/X"))
        && gt > 8
    {
        return parse_grid_spec(&raw[8..gt]).map_or_else(fallback, |(cols, rows, speed)| {
            InlineImageSpec {
                path: rest.to_owned(),
                kind: InlineImageSlice::Anime {
                    cols,
                    rows,
                    speed_frames: speed,
                },
            }
        });
    }

    // 3. `<DIV/X<cols>/Y<rows>/<cell_1based>><path>` (native `0x95F7B6`, `len >= 12`)
    if raw.len() >= 12
        && raw
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("<DIV/X"))
        && gt > 6
    {
        return parse_grid_spec(&raw[6..gt]).map_or_else(fallback, |(cols, rows, cell)| {
            InlineImageSpec {
                path: rest.to_owned(),
                kind: InlineImageSlice::Div { cols, rows, cell },
            }
        });
    }

    fallback()
}

fn parse_cut_spec(body: &str, rest: &str) -> Option<InlineImageSpec> {
    let slash_y = body.to_ascii_uppercase().find("/Y")?;
    let parse_span = |part: &str| -> Option<(i32, i32)> {
        let dash = part.get(1..)?.find('-').map(|idx| idx + 1)?;
        let a: i32 = part[..dash].trim().parse().ok()?;
        let b: i32 = part[dash + 1..].trim().parse().ok()?;
        Some((a, b))
    };
    let (x0, x1) = parse_span(&body[..slash_y])?;
    let (y0, y1) = parse_span(&body[slash_y + 2..])?;
    Some(InlineImageSpec {
        path: rest.to_owned(),
        kind: InlineImageSlice::Cut { x0, x1, y0, y1 },
    })
}

fn parse_grid_spec(body: &str) -> Option<(u32, u32, u32)> {
    let slash_y = body.to_ascii_uppercase().find("/Y")?;
    let after_y = &body[slash_y + 2..];
    let slash_third = after_y.find('/')?;
    let cols = body[..slash_y].trim().parse::<i32>().ok()?;
    let rows = after_y[..slash_third].trim().parse::<i32>().ok()?;
    let third = after_y[slash_third + 1..].trim().parse::<i32>().ok()?;
    Some((cols.max(1) as u32, rows.max(1) as u32, third.max(1) as u32))
}
