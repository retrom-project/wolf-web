//! Conversion from [`RichTextLayout`] into raster-ready [`DynamicTextRun`] overlays,
//! drop-shadow passes, and same-style run coalescing.

use super::{LayoutRunKind, RichTextLayout, RunShadowStyle, resolve_palette_color};
use crate::render_scene::{DynamicTextRun, DynamicTextRunKind};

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
                .map_or_else(
                    || (*font_size / 2).max(1),
                    |next| (next.x - runs[i].x).clamp(0, *font_size as i32) as u32,
                );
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
        if let Some(shadow_run) = make_shadow_run(run, shadow, [0, 0, 0]) {
            out.push(shadow_run);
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
        record_plain_text(
            run,
            &mut plain,
            &mut primary_font_size,
            &mut saw_font,
            &mut last_plain_span,
        );
        if !merged
            .last_mut()
            .is_some_and(|prev| try_merge_text_run(prev, run, false))
        {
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
        record_plain_text(
            run,
            &mut plain,
            &mut primary_font_size,
            &mut saw_font,
            &mut last_plain_span,
        );
        if !merged.last_mut().is_some_and(|(prev, prev_shadow)| {
            *prev_shadow == shadow && try_merge_text_run(prev, run, true)
        }) {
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
            && let Some(shadow_run) = make_shadow_run(run, offset, shadow.color_rgb)
        {
            out.push(shadow_run);
        }
    }
    out.extend(merged.into_iter().map(|(run, _)| run));
    (out, plain, primary_font_size)
}

fn make_shadow_run(
    run: &DynamicTextRun,
    offset: i32,
    color_rgb: [u8; 3],
) -> Option<DynamicTextRun> {
    let DynamicTextRunKind::Text {
        text,
        font_size,
        font_slot,
        outline_width,
        letter_spacing,
        antialias,
        ..
    } = &run.kind
    else {
        return None;
    };
    // Native `Game.exe` `sub_49A8F0` (`0x49fdde..0x49fe59`): draws the drop-shadow pass
    // using the SAME edged font handle (`outline_width`) with fill = outline = shadow color
    // so per-glyph `2 * EdgeSize` advance stays 1:1 aligned with the foreground pass.
    Some(DynamicTextRun {
        kind: DynamicTextRunKind::Text {
            text: text.clone(),
            font_size: *font_size,
            font_slot: *font_slot,
            color_rgb,
            outline_width: *outline_width,
            outline_color_rgb: color_rgb,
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
    })
}

fn record_plain_text(
    run: &DynamicTextRun,
    plain: &mut String,
    primary_font_size: &mut u32,
    saw_font: &mut bool,
    last_plain_span: &mut Option<(i32, i32)>,
) {
    let DynamicTextRunKind::Text {
        text, font_size, ..
    } = &run.kind
    else {
        return;
    };
    if !*saw_font {
        *primary_font_size = *font_size;
        *saw_font = true;
    }
    let run_bottom = run.y.saturating_add(run.height as i32);
    if let Some((prev_y, prev_bottom)) = *last_plain_span {
        let prev_mid = prev_y.saturating_add((prev_bottom - prev_y).max(1) / 2);
        if run.y >= prev_bottom || (run_bottom > prev_bottom && run.y >= prev_mid) {
            plain.push('\n');
        }
    }
    plain.push_str(text);
    *last_plain_span = Some((run.y, run_bottom));
}

fn try_merge_text_run(
    prev: &mut DynamicTextRun,
    run: &DynamicTextRun,
    check_antialias: bool,
) -> bool {
    let (
        DynamicTextRunKind::Text {
            text: pt,
            font_size: ps,
            font_slot: pf,
            color_rgb: pc,
            outline_width: pow,
            outline_color_rgb: poc,
            letter_spacing: pls,
            antialias: paa,
        },
        DynamicTextRunKind::Text {
            text: nt,
            font_size: ns,
            font_slot: nf,
            color_rgb: nc,
            outline_width: now,
            outline_color_rgb: noc,
            letter_spacing: nls,
            antialias: naa,
        },
    ) = (&mut prev.kind, &run.kind)
    else {
        return false;
    };

    let prev_end = prev.x.saturating_add(prev.width as i32);
    let overlap_slack = i32::from(*pow).saturating_mul(2).saturating_add(2);
    let can_merge = prev.y == run.y
        && prev.backbuffer_offset == run.backbuffer_offset
        && prev.align == run.align
        && ps == ns
        && pf == nf
        && pc == nc
        && pow == now
        && poc == noc
        && (!check_antialias || paa == naa)
        && *pls == 0
        && *nls == 0
        && run.x >= prev.x
        && run.x >= prev_end.saturating_sub(overlap_slack)
        && run.x <= prev_end.saturating_add(2);

    if !can_merge {
        return false;
    }

    pt.push_str(nt);
    let new_end = run
        .x
        .saturating_add(run.width as i32)
        .max(prev.x.saturating_add(prev.width as i32));
    prev.width = (new_end - prev.x).max(0) as u32;
    prev.height = prev.height.max(run.height);
    true
}
