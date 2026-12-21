//! Pure-data WOLF rich-text layout engine (`973B30` / `975D10` / `975AC3`).

use super::{
    LONG_WAIT_FRAMES, LayoutOptions, LayoutRunKind, PositionedRun, RevealSpeedChange, RevealWait,
    RichTextError, RichTextLayout, RichTextLayoutCarry, RichTextToken, SHORT_WAIT_FRAMES,
    TextAlign, parse_inline_image_spec, parse_rich_text, parse_rich_text_lenient,
    snap_native_font_size,
};
use crate::host::{TextMeasureStyle, TextMetricsProvider};
use std::collections::VecDeque;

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
    let mut state = LayoutState::new(options, carry);
    let mut pending = VecDeque::from(tokens);
    while let Some(item) = pending.pop_front() {
        state.step_token(item, &mut pending, metrics)?;
    }
    state.finish(carry)
}

struct MeasuredItem {
    is_text: bool,
    kind: LayoutRunKind,
    advance: i32,
    width: u32,
    height: u32,
    line_height: u32,
}

struct LayoutState {
    options: LayoutOptions,
    cursor_scale: i32,
    char_squeeze: i32,
    style: TextMeasureStyle,
    line_spacing: i32,
    alignment: TextAlign,
    // Track cursor coordinates in native `cursor_scale` backbuffer sub-units so consecutive
    // odd `\mx[]`/`\my[]` deltas accumulate without per-tag integer truncation loss
    // (`GamePro.exe` `0x45f246` / `0x45f313..0x45f3a9`).
    x_scaled: i32,
    y_scaled: i32,
    width: i32,
    // 973B30 initializes the first row height to zero so an initial \f[22] does not
    // inherit a larger default font height before any glyph is emitted.
    line_height: u32,
    runs: Vec<PositionedRun>,
    run_rows: Vec<(usize, TextAlign)>,
    // Binary-verified `Game.exe` (`sub_4A1530` + `0x49f6c9..0x49f967` + `sub_4A7710`):
    // tracks per-row `(width, y, h)` vectors so `\n\ay[0]` overwrites the current row's Y/H
    // instead of inflating total height, and `\n` spacing checks `row_hs[row] != 0`.
    row_widths: Vec<i32>,
    row_ys: Vec<i32>,
    row_hs: Vec<u32>,
    row_has_content: Vec<bool>,
    current_row: usize,
    compression: i32,
    icon_scale_pct: u32,
    shadow_color: i32,
    ruby_color: Option<i32>,
    shadow_override: Option<bool>,
    reveal_units: u32,
    instant_ranges: Vec<[u32; 2]>,
    instant_start: Option<u32>,
    wait_points: Vec<RevealWait>,
    speed_changes: Vec<RevealSpeedChange>,
}

impl LayoutState {
    fn new(options: LayoutOptions, carry: &RichTextLayoutCarry) -> Self {
        Self {
            options,
            cursor_scale: options.cursor_scale.max(1),
            char_squeeze: options.char_spacing_squeeze.clamp(-100, 100),
            style: carry.style,
            line_spacing: carry.line_spacing,
            alignment: carry.alignment,
            x_scaled: 0,
            y_scaled: 0,
            width: 0,
            line_height: 0,
            runs: Vec::new(),
            run_rows: Vec::new(),
            row_widths: vec![0],
            row_ys: vec![0],
            row_hs: vec![0],
            row_has_content: vec![false],
            current_row: 0,
            compression: carry.compression,
            icon_scale_pct: carry.icon_scale_pct,
            shadow_color: carry.shadow_color,
            ruby_color: carry.ruby_color,
            shadow_override: carry.shadow_override,
            reveal_units: 0,
            instant_ranges: Vec::new(),
            instant_start: None,
            wait_points: Vec::new(),
            speed_changes: Vec::new(),
        }
    }

    fn step_token(
        &mut self,
        item: RichTextToken,
        pending: &mut VecDeque<RichTextToken>,
        metrics: &mut impl TextMetricsProvider,
    ) -> Result<(), RichTextError> {
        let Some(drawable) = self.apply_control_token(item)? else {
            return Ok(());
        };
        let measured = match drawable {
            RichTextToken::Image(path) | RichTextToken::ImageScaled(path) => {
                // Both `\img[path]` (`0x17`) and sharp `\imgS[path]` (`0x22`) measure the underlying
                // asset path and size the run from the sliced cell scaled ONLY by `\isize[n] / 100`.
                let Some(item) = self.measure_inline_image(path, metrics) else {
                    return Ok(());
                };
                item
            }
            RichTextToken::Icon(icon_id) | RichTextToken::IconScaled(icon_id) => {
                let Ok(icon_u32) = u32::try_from(icon_id) else {
                    return Ok(());
                };
                let Some(path) = metrics.resolve_icon_path(icon_u32) else {
                    return Ok(());
                };
                let Some(item) = self.measure_inline_image(path, metrics) else {
                    return Ok(());
                };
                item
            }
            RichTextToken::Ruby { base, ruby } => {
                return self.layout_ruby(base, ruby, metrics);
            }
            RichTextToken::Text(text) => self.measure_text_segment(text, pending, metrics)?,
            _ => return Ok(()),
        };
        self.place_measured_item(measured)
    }

    fn apply_control_token(
        &mut self,
        item: RichTextToken,
    ) -> Result<Option<RichTextToken>, RichTextError> {
        match item {
            RichTextToken::CharacterCompression(v) => self.compression = v,
            RichTextToken::FontSize(size) => {
                let effective = if size == 0 {
                    self.options.default_font_size.max(2)
                } else {
                    size
                };
                let snapped = snap_native_font_size(effective, self.cursor_scale);
                self.style.font_size = snapped;
                self.line_height = self.line_height.max(snapped);
            }
            RichTextToken::FontSizeDelta(delta) => {
                // IDA `sub_95B460 case 38`: `\f+[n]` adjusts current font size by signed `n`,
                // clamping to `2..=999` and snapping to native draw-scale multiples.
                let target = (self.style.font_size as i32)
                    .saturating_add(delta)
                    .clamp(2, 999) as u32;
                let snapped = snap_native_font_size(target, self.cursor_scale);
                self.style.font_size = snapped;
                self.line_height = self.line_height.max(snapped);
            }
            RichTextToken::FontFace(face) => self.style.font_face = face,
            RichTextToken::Color(c) => self.style.color = c,
            RichTextToken::OutlineColor(c) => self.style.outline_color = c,
            RichTextToken::OutlineWidth(w) => self.style.outline_width = w,
            RichTextToken::Edge(on) => {
                self.style.outline_width = if on {
                    self.style.outline_width.max(1)
                } else {
                    0
                };
            }
            RichTextToken::Antialias(on) => self.style.antialias = on,
            RichTextToken::LineHeight(h) => {
                // Binary-verified `Game.exe` `0x49b266` (`case 3`): `\m[n]` unconditionally sets
                // the current row's baseline/maximum line height (`v557 = n`; `0` resets to 0).
                if h == 0 {
                    self.line_height = 0;
                } else {
                    self.line_height = snap_native_font_size(h, self.cursor_scale);
                    self.row_ys[self.current_row] = self.y_scaled / self.cursor_scale;
                    self.row_hs[self.current_row] =
                        self.row_hs[self.current_row].max(self.line_height);
                }
            }
            RichTextToken::LineSpacing(s) => self.line_spacing = s,
            RichTextToken::Align(a) => self.alignment = a,
            RichTextToken::AbsoluteX(val) => {
                self.x_scaled = val;
                self.record_cursor_row(true);
            }
            RichTextToken::AbsoluteY(val) => {
                self.y_scaled = val;
                if self.options.reset_line_height_on_ay {
                    self.line_height = 0;
                }
                self.record_cursor_row(false);
            }
            RichTextToken::OffsetX(delta) => {
                self.x_scaled = self
                    .x_scaled
                    .checked_add(delta)
                    .ok_or_else(|| RichTextError::LayoutLimit("text x overflow".into()))?;
                self.record_cursor_row(true);
            }
            RichTextToken::OffsetY(delta) => {
                self.y_scaled = self
                    .y_scaled
                    .checked_add(delta)
                    .ok_or_else(|| RichTextError::LayoutLimit("text y overflow".into()))?;
                self.record_cursor_row(false);
            }
            RichTextToken::NewLine => self.advance_newline()?,
            RichTextToken::InstantStart => {
                self.instant_start.get_or_insert(self.reveal_units + 1);
            }
            RichTextToken::InstantEnd => {
                if let Some(start) = self.instant_start.take()
                    && start <= self.reveal_units
                {
                    self.instant_ranges.push([start, self.reveal_units]);
                }
            }
            RichTextToken::WaitFrames(frames) => {
                if frames > 0 {
                    self.wait_points.push(RevealWait {
                        at_unit: self.reveal_units,
                        frames,
                    });
                }
            }
            RichTextToken::WaitLong => self.wait_points.push(RevealWait {
                at_unit: self.reveal_units,
                frames: LONG_WAIT_FRAMES,
            }),
            RichTextToken::WaitShort => self.wait_points.push(RevealWait {
                at_unit: self.reveal_units,
                frames: SHORT_WAIT_FRAMES,
            }),
            RichTextToken::TextSpeed(rate) => self.speed_changes.push(RevealSpeedChange {
                at_unit: self.reveal_units,
                rate,
            }),
            RichTextToken::ImageScalePercent(pct) => self.icon_scale_pct = pct.clamp(1, 1000),
            RichTextToken::ShadowColor(c) => self.shadow_color = c,
            RichTextToken::RubyColor(c) => {
                self.ruby_color = if c < 0 { None } else { Some(c) };
            }
            RichTextToken::Shadow(on) => self.shadow_override = Some(on),
            RichTextToken::WaitConfirm | RichTextToken::AutoClose => {}
            drawable => return Ok(Some(drawable)),
        }
        Ok(None)
    }

    fn record_cursor_row(&mut self, update_max_width: bool) {
        let x = self.x_scaled / self.cursor_scale;
        let y = self.y_scaled / self.cursor_scale;
        if update_max_width {
            self.width = self.width.max(x);
        }
        self.row_widths[self.current_row] = self.row_widths[self.current_row].max(x);
        self.row_ys[self.current_row] = y;
        self.row_hs[self.current_row] = self.line_height;
    }

    fn advance_newline(&mut self) -> Result<(), RichTextError> {
        self.reveal_units += 1;
        let cur_row_h = self.row_hs[self.current_row];
        // Binary-verified `Game.exe` 2.02 (`0x49f640..0x49f967`) and WOLF 3.68
        // (`sub_96AD50` `0x96b4a8..0x96b7f5`):
        // - In WOLF `<= 2.02` (`skip_leading_newline`), a leading `\n` on a zero-height
        //   initial row (`cur_row_h == 0`) skips BOTH `line_height` and `line_spacing`.
        // - In WOLF `> 2.02`, an empty initial row (`cur_row_h == 0`) advances Y by
        //   `line_height` (falling back to `style.font_size` when `line_height == 0`,
        //   `0x96b4bb`), while `line_spacing` STILL requires `cur_row_h != 0`
        //   (`0x96b502`/`0x96b525`/`0x96b651`), preventing `\f[small]\space[large]\n`
        //   from adding an extra `line_spacing` before Row 1.
        // - Every subsequent row created by `\n` gets `row_hs[next] = style.font_size`
        //   (`0x49f967`/`0x96b7f2`), so empty lines after `\n` DO add `line_spacing`.
        let skip_advance = self.options.skip_leading_newline && cur_row_h == 0;
        if !skip_advance {
            let row_advance_h = if self.line_height == 0 {
                self.style.font_size
            } else {
                self.line_height
            };
            let spacing_add = if cur_row_h != 0 {
                self.line_spacing * self.options.spacing_scale / 32
            } else {
                0
            };
            let line_step = row_advance_h as i32 + spacing_add;
            let scaled_step = line_step
                .checked_mul(self.cursor_scale)
                .ok_or_else(|| RichTextError::LayoutLimit("text newline overflow".into()))?;
            self.y_scaled = self
                .y_scaled
                .checked_add(scaled_step)
                .ok_or_else(|| RichTextError::LayoutLimit("text newline overflow".into()))?;
        }
        self.x_scaled = 0;
        self.line_height = self.style.font_size;
        self.current_row += 1;
        self.row_widths.push(0);
        self.row_ys.push(self.y_scaled / self.cursor_scale);
        self.row_hs.push(self.line_height);
        self.row_has_content.push(false);
        Ok(())
    }

    fn measure_inline_image(
        &self,
        path: String,
        metrics: &mut impl TextMetricsProvider,
    ) -> Option<MeasuredItem> {
        let spec = parse_inline_image_spec(&path);
        let sheet_size = metrics.measure_inline_image(&spec.path).ok()?;
        let [_, _, slice_w, slice_h] = spec.resolve_rect(sheet_size, 0);
        if slice_w == 0 || slice_h == 0 {
            return None;
        }
        let w = ((u64::from(slice_w) * u64::from(self.icon_scale_pct) + 50) / 100).clamp(1, 4096)
            as u32;
        let h = ((u64::from(slice_h) * u64::from(self.icon_scale_pct) + 50) / 100).clamp(1, 4096)
            as u32;
        Some(MeasuredItem {
            is_text: false,
            kind: LayoutRunKind::Image { path },
            advance: w as i32,
            width: w,
            height: h,
            line_height: h,
        })
    }

    fn measure_text_segment(
        &mut self,
        text: String,
        pending: &mut VecDeque<RichTextToken>,
        metrics: &mut impl TextMetricsProvider,
    ) -> Result<MeasuredItem, RichTextError> {
        let split_per_char =
            self.options.progressive || self.compression != 0 || self.char_squeeze != 0;
        let segment = if split_per_char
            && let mut chars = text.chars()
            && let Some(first) = chars.next()
            && chars.clone().next().is_some()
        {
            for ch in chars.rev() {
                pending.push_front(RichTextToken::Text(ch.to_string()));
            }
            first.to_string()
        } else {
            text
        };
        self.reveal_units += segment
            .chars()
            .map(|c| c.len_utf8().min(2) as u32)
            .sum::<u32>();
        let m = metrics.measure_text(&segment, &self.style)?;
        Ok(MeasuredItem {
            is_text: true,
            kind: LayoutRunKind::Text {
                text: segment,
                style: self.style,
            },
            advance: m.advance,
            width: m.width,
            height: m.height,
            line_height: m.line_height,
        })
    }

    fn layout_ruby(
        &mut self,
        base: String,
        ruby: String,
        metrics: &mut impl TextMetricsProvider,
    ) -> Result<(), RichTextError> {
        self.reveal_units += base
            .chars()
            .map(|c| c.len_utf8().min(2) as u32)
            .sum::<u32>();
        let m = metrics.measure_text(&base, &self.style)?;
        let base_x = self.x_scaled / self.cursor_scale;
        self.line_height = self.line_height.max(m.line_height);
        let baseline_delta = ((self.line_height - m.line_height) as i32)
            .checked_mul(self.cursor_scale)
            .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?;
        let base_y = self
            .y_scaled
            .checked_add(baseline_delta)
            .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?
            / self.cursor_scale;

        self.runs.push(PositionedRun {
            kind: LayoutRunKind::Text {
                text: base,
                style: self.style,
            },
            x: base_x,
            y: base_y,
            width: m.width,
            height: m.height,
            reveal_at: self.reveal_units,
            align: self.alignment,
            letter_spacing: 0,
            shadow_color: self.shadow_color,
            shadow_override: self.shadow_override,
        });
        self.run_rows.push((self.current_row, self.alignment));

        let ruby_px = if self.options.ruby_font_size > 0 {
            self.options.ruby_font_size
        } else {
            (self.style.font_size / 2).max(4)
        };
        let ruby_style = TextMeasureStyle {
            font_size: snap_native_font_size(ruby_px, self.cursor_scale),
            font_face: self.style.font_face,
            color: self.ruby_color.unwrap_or(self.style.color),
            outline_width: self.style.outline_width.min(1),
            outline_color: self.style.outline_color,
            antialias: self.style.antialias,
        };
        let rm = metrics.measure_text(&ruby, &ruby_style)?;
        let ruby_x = (base_x + (m.width as i32 - rm.width as i32) / 2).max(0);
        // IDA `sub_95B460 case 8` (`0x95e8e2`): ruby renders directly above `base_y` at
        // `base_y - ruby_font_size` without shifting Line 0 downward (`layout_to_overlay_runs_padded`
        // expands the raster canvas upward via `pad_y` when `ruby_y < 0`).
        let ruby_y = base_y - ruby_style.font_size as i32;
        self.width = self.width.max(ruby_x + rm.width as i32);
        self.runs.push(PositionedRun {
            kind: LayoutRunKind::Text {
                text: ruby,
                style: ruby_style,
            },
            x: ruby_x,
            y: ruby_y,
            width: rm.width,
            height: rm.height,
            reveal_at: self.reveal_units,
            align: self.alignment,
            letter_spacing: 0,
            shadow_color: self.shadow_color,
            shadow_override: self.shadow_override,
        });
        self.run_rows.push((self.current_row, self.alignment));
        self.row_has_content[self.current_row] = true;

        let scaled_advance = m
            .advance
            .checked_mul(self.cursor_scale)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?
            .max(0);
        self.x_scaled = self
            .x_scaled
            .checked_add(scaled_advance)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        self.record_cursor_row(true);
        Ok(())
    }

    fn place_measured_item(&mut self, item: MeasuredItem) -> Result<(), RichTextError> {
        let is_whitespace = matches!(
            &item.kind,
            LayoutRunKind::Text { text, .. } if text.chars().all(char::is_whitespace)
        );
        // Positive `\-[n]` / `cfg[10]` compression must never crush whitespace word gaps or
        // collapse narrow glyphs at genuinely tiny physical font sizes (`<= 9px` or `<= 10px`
        // outlined). Multiply by `cursor_scale` so 2x-upscaled `320x240` titles rendering
        // logical `\f[10]\-[1]\E` at `20px` physical honor explicit `\-[n]` compression.
        let physical_font_size = self
            .style
            .font_size
            .saturating_mul(self.cursor_scale.max(1) as u32);
        let protect_positive_squeeze = is_whitespace
            || (item.is_text
                && (self.style.font_size <= 9
                    || (physical_font_size <= 10 && self.style.outline_width > 0)));
        let eff_compression = if self.compression > 0 && protect_positive_squeeze {
            0
        } else {
            self.compression
        };
        let eff_cfg10 = if !item.is_text || (self.char_squeeze > 0 && protect_positive_squeeze) {
            0
        } else {
            self.char_squeeze
        };
        let width_class = match &item.kind {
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
            .and_then(|v| v.checked_mul(self.cursor_scale))
            .map(|v| v / 2)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        let scaled_comp = eff_compression
            .checked_mul(self.cursor_scale)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        let mut scaled_advance = item
            .advance
            .checked_mul(self.cursor_scale)
            .and_then(|v| v.checked_sub(scaled_comp))
            .and_then(|v| v.checked_sub(scaled_cfg10_squeeze))
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        if item.is_text {
            scaled_advance = scaled_advance.max(0);
        }
        let effective_letter_spacing = if scaled_cfg10_squeeze == 0 {
            eff_compression
        } else {
            let cfg10_logical = scaled_cfg10_squeeze / self.cursor_scale;
            let cfg10_marker = if cfg10_logical != 0 {
                cfg10_logical
            } else {
                scaled_cfg10_squeeze.signum()
            };
            eff_compression.saturating_add(cfg10_marker)
        };
        self.line_height = self.line_height.max(item.line_height);
        let x = self.x_scaled / self.cursor_scale;
        let baseline_delta = ((self.line_height - item.line_height) as i32)
            .checked_mul(self.cursor_scale)
            .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?;
        let placed_y = self
            .y_scaled
            .checked_add(baseline_delta)
            .ok_or_else(|| RichTextError::LayoutLimit("text baseline overflow".into()))?
            / self.cursor_scale;
        self.runs.push(PositionedRun {
            kind: item.kind,
            x,
            y: placed_y,
            width: item.width,
            height: item.height,
            reveal_at: self.reveal_units,
            align: self.alignment,
            letter_spacing: effective_letter_spacing,
            shadow_color: self.shadow_color,
            shadow_override: self.shadow_override,
        });
        self.run_rows.push((self.current_row, self.alignment));
        self.row_has_content[self.current_row] = true;
        self.x_scaled = self
            .x_scaled
            .checked_add(scaled_advance)
            .ok_or_else(|| RichTextError::LayoutLimit("text advance overflow".into()))?;
        self.record_cursor_row(true);
        let next_x = self.x_scaled / self.cursor_scale;
        let y = self.y_scaled / self.cursor_scale;
        let row_bottom = y.saturating_add(self.line_height as i32);
        if next_x.abs() > 32_768 || y.abs() > 32_768 || self.width > 32_768 || row_bottom > 32_768 {
            return Err(RichTextError::LayoutLimit("rich text extent limit".into()));
        }
        Ok(())
    }

    fn finish(mut self, carry: &mut RichTextLayoutCarry) -> Result<RichTextLayout, RichTextError> {
        if let Some(start) = self.instant_start {
            self.instant_ranges.push([start, self.reveal_units]);
        }
        for (run, (row, align)) in self.runs.iter_mut().zip(self.run_rows) {
            run.x += (self.width - self.row_widths[row]) * i32::from(align as u8) / 2;
        }
        // Native `Game.exe` `sub_958E30` (`0x958ea7..0x958ee2`): bounding height iterates only over
        // rows that produced drawn content, so trailing empty rows after a final `\n` / `\r\n`
        // never inflate box height or shift center/bottom-anchored text pictures upward.
        let mut height = 0_i32;
        for ((&ry, &rh), &has_content) in self
            .row_ys
            .iter()
            .zip(self.row_hs.iter())
            .zip(self.row_has_content.iter())
        {
            if has_content {
                height = height.max(ry.saturating_add(rh as i32));
            }
        }
        if height == 0 {
            for (&ry, &rh) in self.row_ys.iter().zip(self.row_hs.iter()) {
                height = height.max(ry.saturating_add(rh as i32));
            }
        }
        let width = self.width.max(1) as u32;
        let height = height.max(1) as u32;
        if u64::from(width) * u64::from(height) > 16_000_000 {
            return Err(RichTextError::LayoutLimit("rich text pixel budget".into()));
        }
        carry.style = self.style;
        carry.line_spacing = self.line_spacing;
        carry.alignment = self.alignment;
        carry.compression = self.compression;
        carry.icon_scale_pct = self.icon_scale_pct;
        carry.shadow_color = self.shadow_color;
        carry.ruby_color = self.ruby_color;
        carry.shadow_override = self.shadow_override;
        Ok(RichTextLayout {
            width,
            height,
            runs: self.runs,
            reveal_units: self.reveal_units,
            instant_ranges: self.instant_ranges,
            wait_points: self.wait_points,
            speed_changes: self.speed_changes,
            snap_integer_coords: self.options.snap_integer_coords,
        })
    }
}
