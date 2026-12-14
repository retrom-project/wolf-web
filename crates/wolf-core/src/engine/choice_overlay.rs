//! Built-in `102` Choice window overlay layout, anchoring, cursor bar, and hit-rect emission.

use super::CHOICE_OVERLAY_PICTURE_ID_BASE;
use super::overlay::{emit_ui_cursor_box, emit_ui_window_box};
use crate::host::TextMetricsProvider;
use crate::render_scene::{
    BlendMode, DrawQuad, DynamicTextOverlay, DynamicTextRun, QuadGeometry, RenderLayer,
    RenderScene, TextureRef, UvRect,
};
use crate::rich_text::{
    LayoutOptions, RichTextLayoutCarry, TextAlign, layout_rich_text_lenient_with_carry,
    layout_to_overlay_runs_padded, merge_visible_overlay_runs_with_shadows,
    resolve_rich_text_cursor_scale, snap_text_overlay_rect,
};
use crate::vm::ChoiceState;

/// Grouped rendering and layout options for built-in `102` choice overlays.
pub(super) struct ChoiceOverlayParams<'a> {
    pub revision: u64,
    pub viewport: [u32; 2],
    pub has_message: bool,
    pub msg_y: f32,
    pub sys_pos: [i32; 2],
    pub default_sys_pos: [i32; 2],
    pub default_choice_font: u32,
    pub ruby_font_size: u32,
    pub show_window_box: bool,
    pub skin: Option<(&'a str, [u32; 2])>,
    pub cursor_skin: Option<(&'a str, [u32; 2])>,
    pub palette: &'a [[u8; 3]],
    pub spacing_scale: i32,
    pub reset_line_height_on_ay: bool,
    pub skip_leading_newline: bool,
    pub shadow_offset: i32,
    pub base_screen_scale: u32,
    pub choice_line_spacing: i32,
    pub choice_cursor_blend: BlendMode,
    pub char_spacing_squeeze: i32,
    pub snap_integer_coords: bool,
    pub eff_ver: i32,
    pub sys_choice_margin: [i32; 2],
}

#[cfg(test)]
impl Default for ChoiceOverlayParams<'_> {
    fn default() -> Self {
        Self {
            revision: 1,
            viewport: [320, 240],
            has_message: false,
            msg_y: 160.0,
            sys_pos: [-1, -1],
            default_sys_pos: [160, 85],
            default_choice_font: 12,
            ruby_font_size: 0,
            show_window_box: true,
            skin: None,
            cursor_skin: None,
            palette: &[],
            spacing_scale: 32,
            reset_line_height_on_ay: true,
            skip_leading_newline: false,
            shadow_offset: 0,
            base_screen_scale: 1,
            choice_line_spacing: 9,
            choice_cursor_blend: BlendMode::Normal,
            char_spacing_squeeze: 0,
            snap_integer_coords: false,
            eff_ver: 0,
            sys_choice_margin: [-999, -999],
        }
    }
}

struct LaidOutChoice {
    plain_text: String,
    font_size: u32,
    logical_size: [u32; 2],
    canvas_size: [u32; 2],
    pad: [i32; 2],
    row_gap_after: f32,
    row_align: TextAlign,
    runs: Vec<DynamicTextRun>,
}

struct ChoiceBoxMetrics {
    row_ys: Vec<f32>,
    row_heights: Vec<f32>,
    max_opt_w: f32,
    pad_x: f32,
    pad_y: f32,
    inner_extra_w: f32,
    box_w: f32,
    box_h: f32,
}

pub(super) fn emit_choice_overlay(
    scene: &mut RenderScene,
    choice: &ChoiceState,
    params: &ChoiceOverlayParams<'_>,
    metrics: &mut dyn TextMetricsProvider,
) -> Vec<[f32; 4]> {
    let use_sys26_margins = params.eff_ver >= 230
        && params.sys_choice_margin[0] > -900
        && params.sys_choice_margin[1] > -900;
    let laid_out = layout_choice_options(choice, params, metrics);
    let box_metrics = measure_choice_box(&laid_out, params, use_sys26_margins);
    let Some([box_x, box_y]) = compute_choice_box_origin(&box_metrics, params) else {
        return Vec::new();
    };

    if params.show_window_box {
        emit_ui_window_box(
            &mut scene.quads,
            900_100,
            [box_x, box_y, box_metrics.box_w, box_metrics.box_h],
            params.skin,
        );
    }

    let font_f = params.default_choice_font.max(6) as f32;
    let count = laid_out.len().max(1);
    let cursor_idx = choice.cursor.min(count.saturating_sub(1));
    let active_row_y = box_metrics.row_ys.get(cursor_idx).copied().unwrap_or(0.0);
    let active_row_h = box_metrics
        .row_heights
        .get(cursor_idx)
        .copied()
        .unwrap_or(font_f);
    let scale_f = params.base_screen_scale.max(1) as f32;
    let (cursor_rect, row_hit_x, row_hit_w, row_hit_pad_y) = if use_sys26_margins {
        // IDA `sub_963370` + `sub_963BA0`: cursor hugs text X by `min(Sys[26], 4) / scale` and
        // text Y by `3 / scale`.
        let cx_pad = (params.sys_choice_margin[0].clamp(0, 4) as f32) / scale_f;
        let cy_pad = 3.0 / scale_f;
        let text_left = box_x + box_metrics.pad_x;
        let cw = (box_metrics.max_opt_w + cx_pad * 2.0).max(8.0);
        let rect = [
            text_left - cx_pad,
            box_y + box_metrics.pad_y + active_row_y - cy_pad,
            cw,
            active_row_h + cy_pad * 2.0,
        ];
        (rect, text_left - cx_pad, cw, cy_pad)
    } else {
        let cursor_inset_x = if params.show_window_box {
            (box_metrics.pad_x * 0.5).clamp(3.0, 6.0)
        } else {
            0.0
        };
        let cw = (box_metrics.box_w - cursor_inset_x * 2.0).max(8.0);
        let rect = [
            box_x + cursor_inset_x,
            box_y + box_metrics.pad_y + active_row_y,
            cw,
            active_row_h,
        ];
        (rect, box_x + cursor_inset_x, cw, 0.0)
    };
    emit_ui_cursor_box(
        &mut scene.quads,
        900_109,
        cursor_rect,
        params.cursor_skin,
        params.choice_cursor_blend,
    );

    emit_choice_option_quads(
        scene,
        laid_out,
        &box_metrics,
        [box_x, box_y],
        [row_hit_x, row_hit_w, row_hit_pad_y],
        params,
        use_sys26_margins,
    )
}

fn layout_choice_options(
    choice: &ChoiceState,
    params: &ChoiceOverlayParams<'_>,
    metrics: &mut dyn TextMetricsProvider,
) -> Vec<LaidOutChoice> {
    let vw = params.viewport[0];
    let shadow = params.shadow_offset.clamp(-8, 8);
    let choice_layout_opts = LayoutOptions {
        default_font_size: params.default_choice_font,
        ruby_font_size: params.ruby_font_size,
        // Native WOLF initializes `op=102` line spacing from `Game.dat cfg[12]` (`選択肢の改行間隔`),
        // which inline `\space[N]` inside any option may override and carry to subsequent options.
        default_line_spacing: params.choice_line_spacing,
        spacing_scale: params.spacing_scale,
        progressive: false,
        reset_line_height_on_ay: params.reset_line_height_on_ay,
        skip_leading_newline: params.skip_leading_newline,
        cursor_scale: resolve_rich_text_cursor_scale(params.viewport, params.base_screen_scale),
        char_spacing_squeeze: params.char_spacing_squeeze,
        snap_integer_coords: params.snap_integer_coords,
    };
    // Native WOLF (`Game.exe` `sub_458E60` + `sub_4DB5B0` + `sub_48F900`): concatenates all
    // `102` options with `"\n"` into one rich-text pass, so formatting carries forward.
    let mut carry = RichTextLayoutCarry::from_options(choice_layout_opts);
    let mut laid_out: Vec<LaidOutChoice> = Vec::with_capacity(choice.options.len());
    for raw_opt in &choice.options {
        let mut adapter = &mut *metrics;
        let layout_res = layout_rich_text_lenient_with_carry(
            raw_opt,
            choice_layout_opts,
            &mut carry,
            &mut adapter,
        );
        let fallback_font = carry.style.font_size.max(6);
        let row_gap_after = (carry.line_spacing * params.spacing_scale / 32) as f32;
        if let Ok(layout) = layout_res {
            let laid = layout_to_overlay_runs_padded(&layout, params.palette, 0, shadow);
            let (runs, plain_text, font_size) = merge_visible_overlay_runs_with_shadows(
                &laid.runs,
                &laid.run_shadows,
                None,
                fallback_font,
                shadow,
            );
            laid_out.push(LaidOutChoice {
                plain_text,
                font_size,
                logical_size: [layout.width.max(1), layout.height.max(1)],
                canvas_size: laid.canvas_size,
                pad: laid.pad,
                row_gap_after,
                row_align: carry.alignment,
                runs,
            });
        } else {
            let fallback_h = fallback_font + 6;
            let fallback_w = (raw_opt.chars().count().max(1) as u32 * fallback_font)
                .min(vw.saturating_sub(40).max(32));
            laid_out.push(LaidOutChoice {
                plain_text: raw_opt.clone(),
                font_size: fallback_font,
                logical_size: [fallback_w.max(1), fallback_h],
                canvas_size: [fallback_w.max(1), fallback_h],
                pad: [0, 0],
                row_gap_after,
                row_align: carry.alignment,
                runs: Vec::new(),
            });
        }
    }
    laid_out
}

fn measure_choice_box(
    laid_out: &[LaidOutChoice],
    params: &ChoiceOverlayParams<'_>,
    use_sys26_margins: bool,
) -> ChoiceBoxMetrics {
    let [vw, vh] = params.viewport;
    let vw_f = vw as f32;
    let vh_f = vh as f32;
    let font_f = params.default_choice_font.max(6) as f32;

    let mut row_heights = Vec::with_capacity(laid_out.len());
    let mut row_ys = Vec::with_capacity(laid_out.len());
    let mut cursor_row_y = 0.0_f32;
    let mut max_opt_w = 0.0_f32;
    for (idx, opt) in laid_out.iter().enumerate() {
        let rh = if use_sys26_margins {
            (opt.logical_size[1] as f32).max(6.0)
        } else {
            (opt.canvas_size[1] as f32).max(font_f)
        };
        row_ys.push(cursor_row_y);
        row_heights.push(rh);
        if idx + 1 < laid_out.len() {
            let gap = if use_sys26_margins {
                opt.row_gap_after
            } else {
                opt.row_gap_after.max((font_f * 0.2).clamp(2.0, 6.0))
            };
            cursor_row_y += (rh + gap).max(4.0);
        } else {
            cursor_row_y += rh;
        }
        let opt_w = if use_sys26_margins {
            opt.logical_size[0] as f32
        } else {
            opt.canvas_size[0] as f32
        };
        max_opt_w = max_opt_w.max(opt_w);
    }

    let max_box_w = (vw_f - 16.0).max(48.0);
    let (pad_x, pad_y, inner_extra_w, box_w, box_h) = if use_sys26_margins {
        let px = params.sys_choice_margin[0].max(0) as f32;
        let py = params.sys_choice_margin[1].max(0) as f32;
        let bw = (max_opt_w + px * 2.0).clamp(16.0, max_box_w);
        let bh = (cursor_row_y + py * 2.0).clamp(16.0, (vh_f - 8.0).max(24.0));
        (px, py, 0.0, bw, bh)
    } else {
        let px = (font_f * 0.55).clamp(5.0, 14.0);
        let py = (font_f * 0.4).clamp(4.0, 10.0);
        let (min_box_w, extra_w) = if params.show_window_box {
            (
                (font_f * 6.0).clamp(64.0, 220.0).min(max_box_w),
                (font_f * 0.5).clamp(4.0, 12.0),
            )
        } else {
            ((font_f * 2.0).clamp(24.0, 48.0).min(max_box_w), 0.0)
        };
        let bw = (max_opt_w + px * 2.0 + extra_w).clamp(min_box_w, max_box_w);
        let bh = (cursor_row_y + py * 2.0).min((vh_f - 16.0).max(24.0));
        (px, py, extra_w, bw, bh)
    };

    ChoiceBoxMetrics {
        row_ys,
        row_heights,
        max_opt_w,
        pad_x,
        pad_y,
        inner_extra_w,
        box_w,
        box_h,
    }
}

fn compute_choice_box_origin(
    box_metrics: &ChoiceBoxMetrics,
    params: &ChoiceOverlayParams<'_>,
) -> Option<[f32; 2]> {
    let [vw, vh] = params.viewport;
    let vw_f = vw as f32;
    let vh_f = vh as f32;
    let sys_pos = params.sys_pos;
    let default_sys_pos = params.default_sys_pos;

    // Official WOLF `Sys[3]`/`Sys[4]` semantics (`fe2.exe` `0x4bae40..0x4baf12`).
    let is_custom_x = sys_pos[0] != 0 && sys_pos[0] != -1 && sys_pos[0] != default_sys_pos[0];
    let is_custom_y = sys_pos[1] != 0 && sys_pos[1] != -1 && sys_pos[1] != default_sys_pos[1];
    let intentionally_offscreen = (is_custom_x && (sys_pos[0] < -1 || sys_pos[0] >= vw as i32))
        || (is_custom_y && (sys_pos[1] < -1 || sys_pos[1] >= vh as i32));
    if intentionally_offscreen {
        return None;
    }

    let anchor_x = if sys_pos[0] == 0 || sys_pos[0] == -1 {
        if default_sys_pos[0] > 0 && default_sys_pos[0] < vw as i32 {
            default_sys_pos[0]
        } else {
            (vw / 2) as i32
        }
    } else if sys_pos[0] == default_sys_pos[0] && sys_pos[0] >= vw as i32 {
        (vw / 2) as i32
    } else {
        sys_pos[0]
    };
    let raw_box_x = anchor_x as f32 - box_metrics.box_w * 0.5;
    let raw_box_y = if is_custom_y {
        sys_pos[1] as f32
    } else if params.has_message {
        (params.msg_y - box_metrics.box_h - 8.0).max(8.0)
    } else {
        ((vh_f - box_metrics.box_h) * 0.5).max(8.0)
    };
    Some([
        raw_box_x.clamp(0.0, (vw_f - box_metrics.box_w).max(0.0)),
        raw_box_y.clamp(0.0, (vh_f - box_metrics.box_h).max(0.0)),
    ])
}

fn emit_choice_option_quads(
    scene: &mut RenderScene,
    laid_out: Vec<LaidOutChoice>,
    box_metrics: &ChoiceBoxMetrics,
    box_origin: [f32; 2],
    row_hit: [f32; 3],
    params: &ChoiceOverlayParams<'_>,
    use_sys26_margins: bool,
) -> Vec<[f32; 4]> {
    let [box_x, box_y] = box_origin;
    let [row_hit_x, row_hit_w, row_hit_pad_y] = row_hit;
    let vw_f = params.viewport[0] as f32;
    let vh_f = params.viewport[1] as f32;
    let text_inset_x = if params.show_window_box {
        box_metrics.pad_x + (box_metrics.inner_extra_w * 0.35).floor()
    } else {
        box_metrics.pad_x
    };
    let inner_max_w = (box_metrics.box_w - text_inset_x * 2.0).max(8.0);
    let mut row_hit_rects = Vec::with_capacity(laid_out.len());
    for (i, opt) in laid_out.into_iter().enumerate() {
        let pic_id = CHOICE_OVERLAY_PICTURE_ID_BASE - i as i32;
        let row_y = box_y + box_metrics.pad_y + box_metrics.row_ys[i];
        let row_h = box_metrics.row_heights[i];
        row_hit_rects.push([
            row_hit_x,
            row_y - row_hit_pad_y,
            row_hit_w,
            row_h + row_hit_pad_y * 2.0,
        ]);
        let (opt_x, opt_y, opt_w, opt_h) = if use_sys26_margins {
            let cw = (opt.canvas_size[0] as f32).min(vw_f).max(1.0);
            let ch = (opt.canvas_size[1] as f32).min(vh_f).max(1.0);
            let align_shift = ((box_metrics.max_opt_w - opt.logical_size[0] as f32).max(0.0)
                * f32::from(opt.row_align as u8)
                * 0.5)
                .floor();
            let ox = box_x + box_metrics.pad_x + align_shift - opt.pad[0] as f32;
            let oy = row_y - opt.pad[1] as f32;
            (ox, oy, cw, ch)
        } else {
            let ow = (opt.canvas_size[0] as f32).min(inner_max_w).max(1.0);
            let oh = (opt.canvas_size[1] as f32).min(row_h).max(1.0);
            let ox = if params.show_window_box {
                box_x + text_inset_x
            } else {
                box_x + ((box_metrics.box_w - ow) * 0.5).max(box_metrics.pad_x * 0.5)
            };
            let oy = row_y + (row_h - oh) * 0.5;
            (ox, oy, ow, oh)
        };
        let rect = snap_text_overlay_rect([opt_x, opt_y, opt_w, opt_h], params.snap_integer_coords);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(900_110 + i as i32),
            texture: TextureRef::DynamicText {
                picture_id: pic_id,
                revision: params.revision,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: rect[0],
                y: rect[1],
                width: rect[2],
                height: rect[3],
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene.text_overlays.push(DynamicTextOverlay {
            picture_id: pic_id,
            revision: params.revision,
            text: opt.plain_text,
            rect,
            canvas_size: opt.canvas_size,
            font_size: opt.font_size,
            color: [255, 255, 255, 255],
            runs: opt.runs,
        });
    }
    row_hit_rects
}
