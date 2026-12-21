//! Built-in `101` Message window overlay, pause cursor, and 9-slice UI frame rendering for
//! [`WolfEngine`].

use super::choice_overlay::{ChoiceOverlayParams, emit_choice_overlay};
use super::{MESSAGE_OVERLAY_PICTURE_ID, WolfEngine};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::host::{AssetHost, TextMetricsProvider};
use crate::render_scene::{
    BlendMode, DrawQuad, DynamicTextOverlay, DynamicTextRun, NineSliceSpec, QuadGeometry,
    RenderLayer, RenderScene, TextureRef, UvRect,
};
use crate::rich_text::{
    LayoutOptions, layout_rich_text_lenient, layout_to_overlay_runs_padded,
    merge_visible_overlay_runs_with_shadows, resolve_rich_text_cursor_scale,
    snap_text_overlay_rect,
};
use crate::vm::{
    AssetBackedTextMetrics, ChoiceState, MessageState, resolve_default_text_font_size,
};

struct MessageOverlayContext<'a> {
    palette: &'a [[u8; 3]],
    skin: Option<(&'a str, [u32; 2])>,
    has_active_choice: bool,
    margin: f32,
    msg_h: f32,
    msg_y: f32,
    default_msg_font: u32,
    show_window_box: bool,
}

impl WolfEngine {
    pub(super) fn emit_builtin_ui_overlays(
        &mut self,
        scene: &mut RenderScene,
        assets: &mut dyn AssetHost,
        mut text_metrics: Option<&mut dyn TextMetricsProvider>,
    ) {
        let active_msg = self.vm.active_message().cloned();
        let active_choice = self.vm.active_choice().cloned();
        if active_msg.is_none() && active_choice.is_none() {
            return;
        }

        let skin = self.resolve_window_skin(assets);
        let palette = self.world.text_color_palette();
        let [_, vh] = self.viewport;
        let vh_f = vh as f32;
        let margin = 10.0_f32;
        let msg_h = (vh_f * 0.28)
            .clamp(56.0, 180.0)
            .min((vh_f - margin * 2.0).max(24.0));
        let msg_y = (vh_f - msg_h - margin).max(margin);
        let show_window_box = self.world.systems.number(14) != 0;
        let default_msg_font = resolve_default_text_font_size(self.world.systems.number(8), vh);

        let ctx = MessageOverlayContext {
            palette: &palette,
            skin: skin.as_ref().map(|(p, s)| (p.as_str(), *s)),
            has_active_choice: active_choice.is_some(),
            margin,
            msg_h,
            msg_y,
            default_msg_font,
            show_window_box,
        };

        if let Some(msg) = active_msg {
            self.emit_message_overlay(
                scene,
                &msg,
                &ctx,
                assets,
                match text_metrics {
                    Some(ref mut m) => Some(&mut **m),
                    None => None,
                },
            );
        }

        if let Some(choice) = active_choice {
            self.emit_choice_section(scene, &choice, &ctx, assets, text_metrics);
        } else {
            self.vm.set_choice_row_rects(Vec::new());
        }
    }

    fn emit_message_overlay(
        &mut self,
        scene: &mut RenderScene,
        msg: &MessageState,
        ctx: &MessageOverlayContext<'_>,
        assets: &mut dyn AssetHost,
        text_metrics: Option<&mut dyn TextMetricsProvider>,
    ) {
        let visible = msg.visible_text();
        if visible != self.last_message_visible {
            self.last_message_visible.clone_from(&visible);
            self.ui_text_revision = self.ui_text_revision.saturating_add(1);
        }
        let rev = self.ui_text_revision;
        let [vw, vh] = self.viewport;
        let vw_f = vw as f32;
        let vh_f = vh as f32;
        let sys1 = self.world.systems.number(1);
        let sys2 = self.world.systems.number(2);
        let def_sys1 = self.world.default_ui_coord(1);
        let def_sys2 = self.world.default_ui_coord(2);
        let custom_x = sys1 != 0 && sys1 != def_sys1;
        let custom_y = sys2 != 0 && sys2 != def_sys2;
        let has_custom_pos = custom_x || custom_y;
        let offscreen = (custom_x && (sys1 < 0 || sys1 >= vw as i32))
            || (custom_y && (sys2 < 0 || sys2 >= vh as i32));
        // GamePro.exe `0x97578d..0x9757af`: hide built-in `101` window & text while `Sys[10]`
        // opening wait ticks remain (`msg.opening_wait_ticks > 0`).
        if offscreen || msg.opening_wait_ticks != 0 {
            return;
        }

        let pad = 12.0_f32;
        let box_rect = [
            ctx.margin,
            ctx.msg_y,
            (vw_f - ctx.margin * 2.0).max(32.0),
            ctx.msg_h,
        ];
        if !has_custom_pos && ctx.show_window_box {
            emit_ui_window_box(&mut scene.quads, 900_000, box_rect, ctx.skin);
        }

        // For custom-positioned windows (`Sys[1]`/`Sys[2]`), omit empty text quads while
        // 0 characters are revealed (e.g. frame 0 or leading `\w[]`/`\|`/`\.` waits).
        if !has_custom_pos || !visible.is_empty() {
            let (text_x, text_y, max_w, max_h) = if has_custom_pos {
                let tx = if sys1 != 0 {
                    sys1 as f32
                } else {
                    ctx.margin + pad
                };
                let ty = if sys2 != 0 {
                    sys2 as f32
                } else {
                    ctx.msg_y + pad
                };
                (
                    tx,
                    ty,
                    (vw_f - tx - 8.0).max(16.0),
                    (vh_f - ty - 4.0).max(16.0),
                )
            } else {
                (
                    box_rect[0] + pad,
                    box_rect[1] + pad,
                    (box_rect[2] - pad * 2.0).max(8.0),
                    (box_rect[3] - pad * 2.0).max(8.0),
                )
            };
            let snap_integer_coords = self.pictures.snap_text_coords();
            let (runs, canvas_size, font_size, text_pad) = self.layout_message_runs(
                msg,
                ctx.palette,
                ctx.default_msg_font,
                has_custom_pos,
                [max_w, max_h],
                assets,
                text_metrics,
            );
            let rect_max_w = (max_w + text_pad[0] as f32).max(1.0);
            let rect_max_h = (max_h + text_pad[1] as f32).max(1.0);
            let text_rect = snap_text_overlay_rect(
                [
                    text_x - text_pad[0] as f32,
                    text_y - text_pad[1] as f32,
                    (canvas_size[0] as f32).min(rect_max_w).max(1.0),
                    (canvas_size[1] as f32).min(rect_max_h).max(1.0),
                ],
                snap_integer_coords,
            );
            let overlay_canvas = [
                text_rect[2].round().max(1.0) as u32,
                text_rect[3].round().max(1.0) as u32,
            ];
            scene.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(900_010),
                texture: TextureRef::DynamicText {
                    picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                    revision: rev,
                },
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: text_rect[0],
                    y: text_rect[1],
                    width: text_rect[2],
                    height: text_rect[3],
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            });
            scene.text_overlays.push(DynamicTextOverlay {
                picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                revision: rev,
                text: visible,
                rect: text_rect,
                canvas_size: overlay_canvas,
                font_size,
                color: [255, 255, 255, 255],
                runs,
            });
        }

        if !ctx.has_active_choice && (msg.is_fully_revealed() || msg.waiting_for_confirm) {
            self.emit_pause_cursor(scene, sys2, has_custom_pos, box_rect, assets);
        }
    }

    fn layout_message_runs(
        &self,
        msg: &MessageState,
        palette: &[[u8; 3]],
        default_msg_font: u32,
        has_custom_pos: bool,
        max_extent: [f32; 2],
        assets: &mut dyn AssetHost,
        text_metrics: Option<&mut dyn TextMetricsProvider>,
    ) -> (Vec<DynamicTextRun>, [u32; 2], u32, [i32; 2]) {
        let [max_w, max_h] = max_extent;
        let progressive = !msg.is_fully_revealed();
        let eff_ver = self.world.effective_behavior_version();
        let reset_line_height_on_ay = eff_ver == 0 || eff_ver >= 220;
        let skip_leading_newline = eff_ver > 0 && eff_ver <= 202;
        let mut metrics = AssetBackedTextMetrics {
            assets: Some(assets),
            text_metrics,
            icon_table: Some(&self.world.icon_table),
        };
        metrics.sync_font_slot_overrides(self.world.font_slot_overrides_all());
        let shadow_offset = self.world.systems.number(21).clamp(-8, 8);
        let ruby_font_size = self.world.systems.number(23).clamp(0, 999) as u32;
        let snap_integer_coords = self.pictures.snap_text_coords();
        let Ok(layout) = layout_rich_text_lenient(
            &msg.expanded_text,
            LayoutOptions {
                default_font_size: default_msg_font,
                ruby_font_size,
                default_line_spacing: self.world.default_line_spacing,
                spacing_scale: self.world.spacing_scale,
                progressive,
                reset_line_height_on_ay,
                cursor_scale: resolve_rich_text_cursor_scale(
                    self.viewport,
                    self.pictures.base_screen_scale(),
                ),
                char_spacing_squeeze: self.world.default_char_spacing_squeeze,
                snap_integer_coords,
                skip_leading_newline,
            },
            &mut metrics,
        ) else {
            return (
                Vec::new(),
                [max_w.round().max(1.0) as u32, max_h.round().max(1.0) as u32],
                default_msg_font,
                [0, 0],
            );
        };
        let laid = layout_to_overlay_runs_padded(&layout, palette, 0, shadow_offset);
        let visible_limit = progressive.then(|| msg.visible_run_count());
        let (shadowed, _, primary_fs) = merge_visible_overlay_runs_with_shadows(
            &laid.runs,
            &laid.run_shadows,
            visible_limit,
            default_msg_font,
            shadow_offset,
        );
        let raw_size = laid.canvas_size;
        let limit_w = (max_w + laid.pad[0] as f32).round().max(1.0) as u32;
        let limit_h = (max_h + laid.pad[1] as f32).round().max(1.0) as u32;
        let (cw, ch) = if has_custom_pos {
            (
                raw_size[0].min(limit_w).clamp(1, 4096),
                raw_size[1].min(limit_h).clamp(1, 4096),
            )
        } else {
            (
                raw_size[0].max(max_w.round() as u32).min(4096),
                raw_size[1].max(max_h.round() as u32).min(4096),
            )
        };
        (shadowed, [cw, ch], primary_fs, laid.pad)
    }

    fn emit_pause_cursor(
        &self,
        scene: &mut RenderScene,
        sys2: i32,
        has_custom_pos: bool,
        box_rect: [f32; 4],
        assets: &mut dyn AssetHost,
    ) {
        // Animated `op=101` message pause cursor from `SysDB[10][0]` (`Text_Pause.png`,
        // IDA `sub_9619C0`/`sub_961FA0`), falling back to a subtle blinking caret inside
        // the default fallback window only when no `SysDB[10][0]` asset resolves.
        let [vw, vh] = self.viewport;
        if let Some((pause_path, dims, v_divs)) = self.resolve_pause_cursor_skin(assets) {
            let v_divs = v_divs.max(1);
            let frame_idx = ((self.tick_count / 5) % u64::from(v_divs)) as u32;
            let frame_w = dims[0] as f32;
            let frame_h = (dims[1] / v_divs).max(1) as f32;
            let sys5 = self.world.systems.number(5);
            let sys6 = self.world.systems.number(6);
            let on_screen =
                sys5 >= -(frame_w as i32) && sys5 < (vw as i32).saturating_add(frame_w as i32);
            if on_screen {
                let px = sys5 as f32 - (frame_w * 0.5).floor();
                let tile_f = self.world.systems.number(118).max(1) as f32;
                // Native WOLF (`Game.exe` `sub_4C2F90`): clamps `Sys[2] + Sys[6]` against
                // `floor(physical_vh * 14.5 / 15.0)` where `physical_vh = vh * native_draw_scale`
                // (`dword_84B234` = `vh * dword_84B248`), NOT `vh - frame_h/2`. On `320x240`,
                // `native_draw_scale` is `2` even when `base_screen_scale == 1`, so `max_py = 464`
                // and `Sys[2]+Sys[6] = 239` draws at `y = 239` (478px physical) and clips naturally.
                let draw_scale = resolve_rich_text_cursor_scale(
                    self.viewport,
                    self.pictures.base_screen_scale(),
                )
                .max(1) as u32;
                let physical_vh = vh.saturating_mul(draw_scale);
                let max_py = ((f64::from(physical_vh) * 14.5) / 15.0).floor() as i32;
                let py = if sys2 == -1 {
                    (tile_f * 14.2).floor()
                } else {
                    (sys2 + sys6).clamp(0, max_py.max(0)) as f32
                };
                let v_min = frame_idx as f32 / v_divs as f32;
                let v_max = (frame_idx + 1) as f32 / v_divs as f32;
                scene.quads.push(DrawQuad {
                    layer: RenderLayer::UiPicture(900_015),
                    texture: TextureRef::ImagePath(pause_path),
                    uv: UvRect {
                        u_min: 0.0,
                        v_min,
                        u_max: 1.0,
                        v_max,
                    },
                    geometry: QuadGeometry::Rect {
                        x: px,
                        y: py,
                        width: frame_w,
                        height: frame_h,
                    },
                    rotation: 0.0,
                    opacity: 255,
                    rgb_tint: [0, 0, 0],
                    blend: BlendMode::Normal,
                    masked: false,
                });
            }
        } else if !has_custom_pos && (self.tick_count / 20).is_multiple_of(2) {
            scene.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(900_015),
                texture: TextureRef::SolidWhite,
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: box_rect[0] + box_rect[2] - 18.0,
                    y: box_rect[1] + box_rect[3] - 14.0,
                    width: 8.0,
                    height: 6.0,
                },
                rotation: 0.0,
                opacity: 230,
                rgb_tint: [0, 0, -40],
                blend: BlendMode::Normal,
                masked: false,
            });
        }
    }

    fn emit_choice_section(
        &mut self,
        scene: &mut RenderScene,
        choice: &ChoiceState,
        ctx: &MessageOverlayContext<'_>,
        assets: &mut dyn AssetHost,
        text_metrics: Option<&mut dyn TextMetricsProvider>,
    ) {
        if choice.options != self.last_choice_signature {
            self.last_choice_signature.clone_from(&choice.options);
            self.ui_text_revision = self.ui_text_revision.saturating_add(1);
        }
        let rev = self.ui_text_revision;
        let eff_ver = self.world.effective_behavior_version();
        let cursor_skin = self.resolve_cursor_skin(assets);
        let mut metrics = AssetBackedTextMetrics {
            assets: Some(assets),
            text_metrics,
            icon_table: Some(&self.world.icon_table),
        };
        metrics.sync_font_slot_overrides(self.world.font_slot_overrides_all());
        let params = ChoiceOverlayParams {
            revision: rev,
            viewport: self.viewport,
            has_message: self.vm.active_message().is_some(),
            msg_y: ctx.msg_y,
            sys_pos: choice
                .latched_sys_pos
                .unwrap_or([self.world.systems.number(3), self.world.systems.number(4)]),
            default_sys_pos: [
                self.world.default_ui_coord(3),
                self.world.default_ui_coord(4),
            ],
            default_choice_font: ctx.default_msg_font,
            ruby_font_size: self.world.systems.number(23).clamp(0, 999) as u32,
            show_window_box: ctx.show_window_box,
            skin: ctx.skin,
            cursor_skin: cursor_skin.as_ref().map(|(p, s)| (p.as_str(), *s)),
            palette: ctx.palette,
            spacing_scale: self.world.spacing_scale,
            reset_line_height_on_ay: eff_ver == 0 || eff_ver >= 220,
            skip_leading_newline: eff_ver > 0 && eff_ver <= 202,
            shadow_offset: self.world.systems.number(21).clamp(-8, 8),
            base_screen_scale: self.pictures.base_screen_scale(),
            choice_line_spacing: i32::from(
                self.game_config.configuration.get(12).copied().unwrap_or(9),
            ),
            choice_cursor_blend: decode_system_blend_mode(self.world.systems.number(22)),
            char_spacing_squeeze: self.world.default_char_spacing_squeeze,
            snap_integer_coords: self.pictures.snap_text_coords(),
            eff_ver,
            sys_choice_margin: [self.world.systems.number(26), self.world.systems.number(27)],
        };
        let choice_rects = emit_choice_overlay(scene, choice, &params, &mut metrics);
        self.vm.set_choice_row_rects(choice_rects);
    }

    fn resolve_window_skin(&self, assets: &mut dyn AssetHost) -> Option<(String, [u32; 2])> {
        if let Some(path) = self.config.window_skin_path.as_deref()
            && let Some(resolved) = resolve_asset_skin_path(assets, path)
        {
            return Some(resolved);
        }
        // Native WOLF default window skin: `SysDB[10][1]` field 0 (`SystemFile/WindowBase.png`).
        if let Ok(db_path) = self.world.databases.read_text(DatabaseAddress {
            kind: DatabaseKind::System,
            type_id: 10,
            row: 1,
            field: 0,
        }) && let Some(resolved) = resolve_asset_skin_path(assets, &db_path)
        {
            return Some(resolved);
        }
        None
    }

    fn resolve_pause_cursor_skin(
        &self,
        assets: &mut dyn AssetHost,
    ) -> Option<(String, [u32; 2], u32)> {
        // Native WOLF message pause cursor (`SysDB[10][0]`: field 0 = path, field 1 = vertical
        // animation frame count; IDA `sub_9619C0`/`sub_961FA0`).
        let db_path = self
            .world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 10,
                row: 0,
                field: 0,
            })
            .ok()?;
        let (path, dims) = resolve_asset_skin_path(assets, &db_path)?;
        let v_divs = self
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 10,
                row: 0,
                field: 1,
            })
            .ok()
            .filter(|&v| v >= 1)
            .unwrap_or(1) as u32;
        Some((path, dims, v_divs))
    }

    pub(super) fn resolve_cursor_skin(
        &self,
        assets: &mut dyn AssetHost,
    ) -> Option<(String, [u32; 2])> {
        // Native WOLF choice cursor 9-slice skin: `SysDB[10][2]` field 0 (`SystemFile/CursorBase.png`).
        if let Ok(db_path) = self.world.databases.read_text(DatabaseAddress {
            kind: DatabaseKind::System,
            type_id: 10,
            row: 2,
            field: 0,
        }) && let Some(resolved) = resolve_asset_skin_path(assets, &db_path)
        {
            return Some(resolved);
        }
        None
    }
}

fn resolve_asset_skin_path(assets: &mut dyn AssetHost, raw: &str) -> Option<(String, [u32; 2])> {
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty()
        || normalized.starts_with('/')
        || normalized.contains(':')
        || normalized.contains('\0')
        || normalized.split('/').any(|p| p == "..")
    {
        return None;
    }
    if let Ok(dims) = assets.image_dimensions(&normalized)
        && dims[0] > 0
        && dims[1] > 0
    {
        return Some((normalized, dims));
    }
    if normalized
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
    {
        let stripped = normalized[5..].to_owned();
        if let Ok(dims) = assets.image_dimensions(&stripped)
            && dims[0] > 0
            && dims[1] > 0
        {
            return Some((stripped, dims));
        }
    }
    None
}

pub(super) fn decode_system_blend_mode(raw: i32) -> BlendMode {
    match raw {
        1 => BlendMode::Add,
        2 => BlendMode::Sub,
        3 => BlendMode::Multiply,
        _ => BlendMode::Normal,
    }
}

pub(super) fn emit_ui_cursor_box(
    quads: &mut Vec<DrawQuad>,
    layer_id: i32,
    rect: [f32; 4],
    cursor_skin: Option<(&str, [u32; 2])>,
    blend: BlendMode,
) {
    let [x, y, w, h] = rect;
    if let Some((path, skin_size)) = cursor_skin
        && let Ok(spec) = NineSliceSpec::new(path, skin_size, w as i32, h as i32)
    {
        emit_nine_slice_quads(quads, layer_id, false, rect, &spec, 255, blend);
        return;
    }

    quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(layer_id),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 165,
        rgb_tint: [-110, -70, 0],
        blend,
        masked: false,
    });
}

pub(super) fn emit_ui_window_box(
    quads: &mut Vec<DrawQuad>,
    layer_base: i32,
    rect: [f32; 4],
    skin: Option<(&str, [u32; 2])>,
) {
    let [x, y, w, h] = rect;
    if let Some((path, skin_size)) = skin
        && let Ok(spec) = NineSliceSpec::new(path, skin_size, w as i32, h as i32)
    {
        emit_nine_slice_quads(quads, layer_base, true, rect, &spec, 235, BlendMode::Normal);
        return;
    }

    // Fallback translucent dark-navy window box + crisp 2px border
    quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(layer_base),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 216,
        rgb_tint: [-225, -210, -175],
        blend: BlendMode::Normal,
        masked: false,
    });
    let b = 2.0_f32;
    let borders = [
        [x, y, w, b],
        [x, y + h - b, w, b],
        [x, y + b, b, (h - b * 2.0).max(0.0)],
        [x + w - b, y + b, b, (h - b * 2.0).max(0.0)],
    ];
    for (idx, br) in borders.into_iter().enumerate() {
        quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(layer_base + 1 + idx as i32),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: br[0],
                y: br[1],
                width: br[2],
                height: br[3],
            },
            rotation: 0.0,
            opacity: 235,
            rgb_tint: [-25, -20, -10],
            blend: BlendMode::Normal,
            masked: false,
        });
    }
}

fn emit_nine_slice_quads(
    quads: &mut Vec<DrawQuad>,
    layer_base: i32,
    increment_layer: bool,
    rect: [f32; 4],
    spec: &NineSliceSpec,
    opacity: u8,
    blend: BlendMode,
) {
    let [x, y, w, h] = rect;
    let [cw_u, ch_u] = spec.corner_size();
    let cw = (cw_u as f32).min(w * 0.5);
    let ch = (ch_u as f32).min(h * 0.5);
    let mid_w = (w - cw * 2.0).max(0.0);
    let mid_h = (h - ch * 2.0).max(0.0);
    let xs = [x, x + cw, x + cw + mid_w];
    let ys = [y, y + ch, y + ch + mid_h];
    let ws = [cw, mid_w, cw];
    let hs = [ch, mid_h, ch];
    let u_steps = spec.u_steps();
    let v_steps = spec.v_steps();
    let mut seq = 0i32;
    for row in 0..3 {
        for col in 0..3 {
            if ws[col] <= 0.0 || hs[row] <= 0.0 {
                continue;
            }
            let layer = if increment_layer {
                RenderLayer::UiPicture(layer_base + seq)
            } else {
                RenderLayer::UiPicture(layer_base)
            };
            quads.push(DrawQuad {
                layer,
                texture: TextureRef::ImagePath(spec.skin_path.clone()),
                uv: UvRect {
                    u_min: u_steps[col],
                    v_min: v_steps[row],
                    u_max: u_steps[col + 1],
                    v_max: v_steps[row + 1],
                },
                geometry: QuadGeometry::Rect {
                    x: xs[col],
                    y: ys[row],
                    width: ws[col],
                    height: hs[row],
                },
                rotation: 0.0,
                opacity,
                rgb_tint: [0, 0, 0],
                blend,
                masked: false,
            });
            seq += 1;
        }
    }
}
