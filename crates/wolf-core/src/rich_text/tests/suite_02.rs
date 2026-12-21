use super::*;

struct Wave13Metrics;

impl TextMetricsProvider for Wave13Metrics {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        let w = text
            .chars()
            .map(|ch| {
                if ch.is_ascii() {
                    (style.font_size / 2).max(1)
                } else {
                    style.font_size
                }
            })
            .sum::<u32>();
        Ok(GlyphMetrics {
            width: w,
            height: style.font_size,
            advance: w as i32,
            line_height: style.font_size,
        })
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        match path {
            "BasicData/icon206.png" => Ok([24, 24]),
            "BasicData/icon207.png" => Ok([40, 20]),
            "Checkbox1.png" | "Checkbox2.png" => Ok([20, 20]),
            other => Err(HostError::NotFound(other.into())),
        }
    }
}

fn assert_wave13_parse_and_saved_packets() {
    // 1. Strict parser + variable expansion + saved-text decode for `\iS[N]`, `\cS[N]`, `\cR[N]`, `\sh+`, `\sh-`.
    let parsed =
        parse_rich_text(r"\f[16]\iS[206]\isize[50]\iS[207]\cS[1]\sh+Hi\cS[-1]\cR[29]\sh-Lo")
            .unwrap();
    assert_eq!(
        parsed,
        vec![
            RichTextToken::FontSize(16),
            RichTextToken::IconScaled(206),
            RichTextToken::ImageScalePercent(50),
            RichTextToken::IconScaled(207),
            RichTextToken::ShadowColor(1),
            RichTextToken::Shadow(true),
            RichTextToken::Text("Hi".into()),
            RichTextToken::ShadowColor(-1),
            RichTextToken::RubyColor(29),
            RichTextToken::Shadow(false),
            RichTextToken::Text("Lo".into()),
        ]
    );
    // Clamping on `\cS` & `\cR` matches `\cE` (-1..=9999).
    assert_eq!(
        parse_rich_text(r"\cS[-5]\cS[20000]\cR[-2]\cR[99999]").unwrap(),
        vec![
            RichTextToken::ShadowColor(-1),
            RichTextToken::ShadowColor(9999),
            RichTextToken::RubyColor(-1),
            RichTextToken::RubyColor(9999),
        ]
    );
    let expanded = expand_variables(r"\iS[206]\cS[0]\cR[29]\v[1]", None, 1024, |_| {
        Ok(ExpandedValue::Number(2))
    })
    .unwrap();
    assert_eq!(expanded, r"\iS[206]\cS[0]\cR[29]2");

    // Saved-text packet decoding for `0x24` (\cS), `0x28` (\sh+), `0x29` (\sh-), `0x2b` (\cR).
    let saved = [
        1, 5, 0x24, 14, 14, 16, // \cS[1] (value = 2 - 1 = 1)
        1, 2, 0x28, // \sh+
        b'A', 1, 2, 0x29, // \sh-
        1, 5, 0x2b, 14, 14, 44, // \cR[29] (value = 30 - 1 = 29)
        b'B',
    ];
    assert_eq!(
        decode_saved_text(&saved).unwrap(),
        r"\cS[1]\sh+A\sh-\cR[29]B"
    );
}

fn assert_wave13_scaled_icons_and_checkboxes(metrics: &mut Wave13Metrics) {
    // 2. `\iS[206]` and `\imgS[path]` use native raw dimensions scaled ONLY by `\isize[pct] / 100`.
    let icon_layout = layout_rich_text_lenient(
        r"\f[16]\iS[206] ２倍\isize[50]\iS[207]\iS[999]",
        LayoutOptions::default(),
        metrics,
    )
    .unwrap();
    let imgs: Vec<_> = icon_layout
        .runs
        .iter()
        .filter_map(|r| match &r.kind {
            LayoutRunKind::Image { path } => Some((path.as_str(), r.width, r.height)),
            _ => None,
        })
        .collect();
    assert_eq!(
        imgs,
        vec![
            ("BasicData/icon206.png", 24, 24),
            ("BasicData/icon207.png", 20, 10),
        ]
    );

    // 2b. `PEDESTAL Remake` `CE#36` To-Do List regression.
    let pedestal_todo =
        "\\imgS[Checkbox2.png]\\my[-10]\\f[10] Line1\n\\imgS[Checkbox1.png]\\my[-10]\\f[10] Line2";
    let todo_layout = layout_rich_text_lenient(
        pedestal_todo,
        LayoutOptions {
            default_font_size: 15,
            cursor_scale: 2,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(todo_layout.runs.len(), 4);
    assert_eq!(
        (
            todo_layout.runs[0].width,
            todo_layout.runs[0].height,
            todo_layout.runs[0].y
        ),
        (20, 20, 0)
    );
    assert_eq!(
        todo_layout.runs[1].y, 5,
        "Line 1 \\f[10] text must sit at y=5 centered on 20px checkbox"
    );
    assert_eq!(
        (
            todo_layout.runs[2].width,
            todo_layout.runs[2].height,
            todo_layout.runs[2].y
        ),
        (20, 20, 15)
    );
    assert!(
        todo_layout.runs[3].y >= 20,
        "Line 2 \\f[10] text must sit at y>=20 (got {}), never overlapping Line 1 (5..15)",
        todo_layout.runs[3].y
    );
    assert_eq!(todo_layout.runs[3].y, 20);
    let todo_spaced = layout_rich_text_lenient(
        pedestal_todo,
        LayoutOptions {
            default_font_size: 15,
            default_line_spacing: 3,
            cursor_scale: 2,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(todo_spaced.runs[1].y, 5);
    assert_eq!(todo_spaced.runs[2].y, 18);
    assert_eq!(todo_spaced.runs[3].y, 23);
}

fn assert_wave13_shadow_controls(metrics: &mut Wave13Metrics) {
    // 3. `\cS[N]` shadow color & `\sh+`/`\sh-` toggle (`GamePro.exe 0x45f753..0x45f778`, `0x45a020`).
    let palette = [[255, 255, 255], [220, 40, 60], [30, 80, 200]];
    let shadow_src = r"\f[16]\sh+\cS[1]RedSh\sh-NoSh\sh+\cS[-1]DefSh";
    let shadow_layout =
        layout_rich_text_lenient(shadow_src, LayoutOptions::default(), metrics).unwrap();
    let laid0 = layout_to_overlay_runs_padded(&shadow_layout, &palette, 0, 0);
    assert_eq!(
        laid0.run_shadows,
        vec![
            RunShadowStyle {
                offset: 1,
                color_rgb: [220, 40, 60],
            },
            RunShadowStyle {
                offset: 0,
                color_rgb: [220, 40, 60],
            },
            RunShadowStyle {
                offset: 1,
                color_rgb: [0, 0, 0],
            },
        ]
    );
    let (runs0, plain0, _) =
        merge_visible_overlay_runs_with_shadows(&laid0.runs, &laid0.run_shadows, None, 16, 0);
    assert_eq!(plain0, "RedShNoShDefSh");
    assert_eq!(runs0.len(), 5);
    assert!(matches!(
        &runs0[0].kind,
        DynamicTextRunKind::Text { text, color_rgb: [220, 40, 60], outline_width: 0, .. }
        if text == "RedSh"
    ));
    assert!(matches!(
        &runs0[1].kind,
        DynamicTextRunKind::Text { text, color_rgb: [0, 0, 0], outline_width: 0, .. }
        if text == "DefSh"
    ));
    assert_eq!(runs0[0].x, runs0[2].x);
    assert_eq!(runs0[0].y, runs0[2].y);
    assert_eq!(runs0[0].backbuffer_offset, [1, 1]);
    assert_eq!(runs0[2].backbuffer_offset, [0, 0]);

    let laid2 = layout_to_overlay_runs_padded(&shadow_layout, &palette, 0, 2);
    assert_eq!(laid2.run_shadows[0].offset, 2);
    assert_eq!(laid2.run_shadows[1].offset, 0);
    assert_eq!(laid2.run_shadows[2].offset, 2);

    let (legacy_runs, _, _) =
        merge_visible_overlay_runs_with_shadows(&laid0.runs, &[], None, 16, 1);
    assert_eq!(legacy_runs.len(), 2);
    assert!(matches!(
        &legacy_runs[0].kind,
        DynamicTextRunKind::Text {
            color_rgb: [0, 0, 0],
            ..
        }
    ));
}

fn assert_wave13_tracking_and_snap(metrics: &mut Wave13Metrics) {
    // 4. `cfg[10]` horizontal char tracking squeeze (`GamePro.exe 0x46090e..0x460952`).
    let cjk_base =
        layout_rich_text_lenient(r"\f[16]日本語", LayoutOptions::default(), metrics).unwrap();
    assert_eq!(cjk_base.width, 48);
    let cjk_squeezed = layout_rich_text_lenient(
        r"\f[16]日本語",
        LayoutOptions {
            char_spacing_squeeze: 1,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(cjk_squeezed.width, 45);
    assert_eq!(
        cjk_squeezed.runs.iter().map(|r| r.x).collect::<Vec<_>>(),
        vec![0, 15, 30]
    );
    let cjk_both = layout_rich_text_lenient(
        r"\f[16]\-[2]日本",
        LayoutOptions {
            char_spacing_squeeze: 1,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(cjk_both.width, 26);

    let ascii_1x = layout_rich_text_lenient(
        r"\f[16]AB",
        LayoutOptions {
            char_spacing_squeeze: 1,
            cursor_scale: 1,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(ascii_1x.width, 16);
    let ascii_2x = layout_rich_text_lenient(
        r"\f[16]AB",
        LayoutOptions {
            char_spacing_squeeze: 1,
            cursor_scale: 2,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(ascii_2x.runs[1].x, 7);
    assert_eq!(ascii_2x.width, 15);

    // 5. `cfg[14]` integer coordinate snap (`snap_integer_coords` + `snap_text_overlay_rect`)
    //    and `\font[4]` (5th font slot / `SysS[67]`).
    let snapped_layout = layout_rich_text_lenient(
        r"\font[4]Snap",
        LayoutOptions {
            snap_integer_coords: true,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert!(snapped_layout.snap_integer_coords);
    assert!(matches!(
        &snapped_layout.runs[0].kind,
        LayoutRunKind::Text { style, .. } if style.font_face == 4
    ));
    assert_eq!(
        snap_text_overlay_rect([10.4, 20.6, 50.5, 16.25], true),
        [10.0, 21.0, 50.5, 16.25]
    );
    assert_eq!(
        snap_text_overlay_rect([10.4, 20.6, 50.5, 16.25], false),
        [10.4, 20.6, 50.5, 16.25]
    );
}

#[test]
fn wave13_scaled_icon_shadow_controls_ruby_color_cfg10_tracking_and_cfg14_snap() {
    assert_wave13_parse_and_saved_packets();
    let mut metrics = Wave13Metrics;
    assert_wave13_scaled_icons_and_checkboxes(&mut metrics);
    assert_wave13_shadow_controls(&mut metrics);
    assert_wave13_tracking_and_snap(&mut metrics);
}

#[test]
fn wave13c_native_small_font_snapping_at_cursor_scale_ge_2() {
    // 1. Exact `GamePro.exe` `0x45a250..0x45a2bf` jump table `0x45a378` mapping at cursor_scale >= 2.
    for scale in [2, 3] {
        assert_eq!(snap_native_font_size(4, scale), 3);
        assert_eq!(snap_native_font_size(5, scale), 6);
        assert_eq!(snap_native_font_size(9, scale), 8);
        assert_eq!(snap_native_font_size(11, scale), 10);
        assert_eq!(snap_native_font_size(13, scale), 12);
        // Clamping bounds
        assert_eq!(snap_native_font_size(0, scale), 2);
        assert_eq!(snap_native_font_size(1, scale), 2);
        assert_eq!(snap_native_font_size(1200, scale), 999);
        // Untouched sizes stay identical
        for sz in [2, 3, 6, 7, 8, 10, 12, 14, 15, 16, 20] {
            assert_eq!(snap_native_font_size(sz, scale), sz);
        }
    }
    // Identity at cursor_scale == 1 (640x480+ layouts unaffected).
    for sz in [2, 3, 4, 5, 6, 8, 9, 10, 11, 12, 13, 16, 20] {
        assert_eq!(snap_native_font_size(sz, 1), sz);
    }

    // 2. Initial `default_font_size` snaps at cursor_scale == 2 even without `\f[n]`.
    let mut metrics = FixedTextMetrics::default();
    let init_snap = layout_rich_text_lenient(
        "DefaultNine",
        LayoutOptions {
            default_font_size: 9,
            cursor_scale: 2,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert!(matches!(
        &init_snap.runs[0].kind,
        LayoutRunKind::Text { style, .. } if style.font_size == 8
    ));

    // 3. `The Boogie Man` 320x240 `\f[9]` multiline warning (`CE#214[80]`):
    //    `default_line_spacing = 6`, `spacing_scale = 16`, `cursor_scale = 2` ->
    //    `\f[9]` snaps to `8px`, logical row pitch = `8 + (6 * 16 / 32) = 11` (`22` display px).
    let boogie = layout_rich_text_lenient(
        "\\font[0]\\f[9]Line1\nLine2\nLine3",
        LayoutOptions {
            default_font_size: 10,
            default_line_spacing: 6,
            spacing_scale: 16,
            cursor_scale: 2,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(boogie.runs.len(), 3);
    for run in &boogie.runs {
        assert!(matches!(
            &run.kind,
            LayoutRunKind::Text { style, .. } if style.font_size == 8
        ));
    }
    assert_eq!(
        boogie.runs.iter().map(|r| r.y).collect::<Vec<_>>(),
        vec![0, 11, 22],
        "320x240 \\f[9] with spacing=6, scale=16 must step by 11 logical px (22 display px)"
    );

    // Contrast cursor_scale == 1: `\f[9]` stays 9px, pitch = 9 + 3 = 12.
    let unscaled = layout_rich_text_lenient(
        "\\font[0]\\f[9]Line1\nLine2\nLine3",
        LayoutOptions {
            default_font_size: 10,
            default_line_spacing: 6,
            spacing_scale: 16,
            cursor_scale: 1,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert!(matches!(
        &unscaled.runs[0].kind,
        LayoutRunKind::Text { style, .. } if style.font_size == 9
    ));
    assert_eq!(
        unscaled.runs.iter().map(|r| r.y).collect::<Vec<_>>(),
        vec![0, 12, 24]
    );
}

#[test]
fn ruby_annotation_renders_centered_above_base_with_color_and_headroom() {
    let mut metrics = FixedTextMetrics::default();
    let layout = layout_rich_text_lenient(
        r"\f[16]\c[0]\cR[4]\r[夕一,ゆういち]",
        LayoutOptions {
            default_font_size: 16,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(layout.runs.len(), 2);
    let base_run = &layout.runs[0];
    let ruby_run = &layout.runs[1];
    assert!(matches!(
        &base_run.kind,
        LayoutRunKind::Text { text, style } if text == "夕一" && style.font_size == 16 && style.color == 0
    ));
    assert!(matches!(
        &ruby_run.kind,
        LayoutRunKind::Text { text, style } if text == "ゆういち" && style.font_size == 8 && style.color == 4
    ));
    // IDA `sub_95B460 case 8`: ruby sits at `base_y - ruby_font_size` without shifting
    // Line 0 down; `layout_to_overlay_runs_padded` expands the raster canvas upward via `pad[1]`.
    assert_eq!(base_run.y, 0);
    assert_eq!(ruby_run.y, -8);
    assert!(ruby_run.x >= 0);
    assert_eq!(layout.height, base_run.height);
    let padded = layout_to_overlay_runs_padded(&layout, &[], 0, 0);
    assert!(padded.pad[1] >= 8);
    assert!(padded.runs.iter().all(|r| r.y >= 0));
}

#[test]
fn issue21_sp_text_speed_controls_progressive_reveal_and_instant_switch() {
    let mut metrics = FixedTextMetrics::default();
    // Start at 30 units/30 ticks (1 unit/tick), switch to slow 10 units/30 ticks after "AB",
    // then switch to instant (`\sp[0]`) after "CD".
    let layout = layout_rich_text_lenient(
        r"AB\sp[10]CD\sp[0]EFGH",
        LayoutOptions {
            progressive: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(
        layout.speed_changes,
        vec![
            RevealSpeedChange {
                at_unit: 2,
                rate: 10
            },
            RevealSpeedChange {
                at_unit: 4,
                rate: 0
            },
        ]
    );
    let mut reveal = TextReveal::from_layout(&layout, 30);
    assert!(reveal.valid());
    // Tick 1: advances 1 unit -> "A"
    reveal.tick(1);
    assert_eq!(reveal.visible, 1);
    assert_eq!(reveal.rate, 30);
    // Tick 2: reaches unit 2 ("AB"), crosses `\sp[10]` -> rate drops to 10 (1/3 unit/tick)
    reveal.tick(1);
    assert_eq!(reveal.visible, 2);
    assert_eq!(reveal.rate, 10);
    // Ticks 3..=4: 2/3 unit total -> still 2 visible ("AB"), slower than 30!
    reveal.tick(1);
    reveal.tick(1);
    assert_eq!(reveal.visible, 2);
    // Tick 5: reaches unit 3 ("ABC")
    reveal.tick(1);
    assert_eq!(reveal.visible, 3);
    // Ticks 6..=8: reaches unit 4 ("ABCD"), triggers `\sp[0]` -> instantaneously reveals "EFGH"!
    reveal.tick(3);
    assert_eq!(reveal.visible, 8);
    assert!(reveal.rate >= 1_000_000);
    assert!(reveal.valid());
}

#[test]
fn issue25_line_height_antialias_leading_newline_and_sys23_ruby_size() {
    let mut metrics = FixedTextMetrics::default();

    // `\m[n]` sets explicit line height unconditionally (`\m[0]` resets to auto);
    // `\A-`/`\A+` toggles antialias on emitted runs without merging across changes.
    let layout = layout_rich_text_lenient(
        "\\m[30]\\A-Row1\\A+Row1b\n\\m[0]Row2\nRow3",
        LayoutOptions {
            default_font_size: 16,
            default_line_spacing: 4,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(layout.runs.len(), 4);
    assert!(matches!(
        &layout.runs[0].kind,
        LayoutRunKind::Text { text, style } if text == "Row1" && !style.antialias
    ));
    assert!(matches!(
        &layout.runs[1].kind,
        LayoutRunKind::Text { text, style } if text == "Row1b" && style.antialias
    ));
    assert_eq!(layout.runs[0].y, 14); // 16px text bottom-aligned within 30px `\m[30]` line height
    assert_eq!(layout.runs[2].y, 34); // 30 + line_spacing 4
    assert_eq!(layout.runs[3].y, 34 + 16 + 4); // auto font height 16 + line_spacing 4

    // WOLF <= 2.02 (`skip_leading_newline = true`): leading `\n` before any visible item
    // advances Y by 0 (matches OneWayHeroics 2.02 Game.exe 0x49f640).
    let legacy = layout_rich_text_lenient(
        "\nTopLine\nSecondLine",
        LayoutOptions {
            default_font_size: 16,
            default_line_spacing: 4,
            skip_leading_newline: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(legacy.runs[0].y, 0);
    assert_eq!(legacy.runs[1].y, 20);

    // Sys[23] overrides ruby font size when > 0.
    let ruby = layout_rich_text_lenient(
        r"\f[16]\r[勇者,ゆうしゃ]",
        LayoutOptions {
            default_font_size: 16,
            ruby_font_size: 11,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert!(matches!(
        &ruby.runs[1].kind,
        LayoutRunKind::Text { text, style } if text == "ゆうしゃ" && style.font_size == 11
    ));
}

#[test]
fn owh_ay0_row_height_empty_line_spacing_and_outlined_drop_shadow() {
    let mut metrics = FixedTextMetrics::default();

    // 1. OWH `CE#314 [0433]` options/carousel menu row: `\n\ay[0]<R>\n\ay[0]\ax[260]`
    //    under WOLF 2.02 (`reset_line_height_on_ay: false`, `skip_leading_newline: true`).
    //    Per-row `(row_ys, row_hs)` tracking overwrites rows 1..2 with `y=0`, so total logical
    //    height remains `16` (not `32`) and center-anchored text aligns flush with the bar.
    let menu = layout_rich_text_lenient(
        "通信コメントを変更\n\\ay[0]<R>\n\\ay[0]\\ax[260]",
        LayoutOptions {
            default_font_size: 16,
            reset_line_height_on_ay: false,
            skip_leading_newline: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(menu.width, 260);
    assert_eq!(
        menu.height, 16,
        "\\n\\ay[0] must not double logical box height"
    );

    // 2. OWH `CE#372` two-column Bottom-anchored message log (`\space[2]\font[2]\A-\f[12]\n`):
    //    empty narration speaker lines after the leading `\n` still advance `12 + 2 = 14px`
    //    because `row_hs[row] == 12 != 0`, keeping speaker names pixel-aligned with body lines!
    let opts_log = LayoutOptions {
        default_font_size: 16,
        reset_line_height_on_ay: false,
        skip_leading_newline: true,
        ..Default::default()
    };
    let body = layout_rich_text_lenient(
        "\\space[2]\\font[2]\\A-\\f[12]\n\\c[0]盾で防御した！\n\\my[8]\\c[0]\\ax[13]お気をつけください！\n\\my[8]\n\u{3000}",
        opts_log,
        &mut metrics,
    )
    .unwrap();
    let speaker = layout_rich_text_lenient(
        "\\space[2]\\font[2]\\A-\\f[12]<R>\n\\c[0]\n\\my[8]\\c[0]兵士D\n\\my[8]\n\u{3000}",
        opts_log,
        &mut metrics,
    )
    .unwrap();
    assert_eq!(
        speaker.height, body.height,
        "speaker and body columns must have identical total height"
    );
    let body_dlg = body
        .runs
        .iter()
        .find(
            |r| matches!(&r.kind, LayoutRunKind::Text { text, .. } if text.contains("お気をつけ")),
        )
        .unwrap();
    let spk_dlg = speaker
        .runs
        .iter()
        .find(|r| matches!(&r.kind, LayoutRunKind::Text { text, .. } if text == "兵士D"))
        .unwrap();
    assert_eq!(
        spk_dlg.y, body_dlg.y,
        "speaker name must align vertically with its dialogue row"
    );

    // 3. Outlined (`\E`) text drop shadow preserves `outline_width` matching foreground so
    //    DxLib's `2 * EdgeSize` advance does not drift horizontally vs foreground.
    let edged = layout_rich_text_lenient(
        r"\f[16]\Eダウンロード失敗",
        LayoutOptions::default(),
        &mut metrics,
    )
    .unwrap();
    let laid = layout_to_overlay_runs_padded(&edged, &[], 0, 1);
    let (merged, _, _) =
        merge_visible_overlay_runs_with_shadows(&laid.runs, &laid.run_shadows, None, 16, 1);
    assert_eq!(merged.len(), 2);
    assert!(matches!(
        &merged[0].kind,
        DynamicTextRunKind::Text {
            outline_width: 1,
            color_rgb: [0, 0, 0],
            outline_color_rgb: [0, 0, 0],
            ..
        }
    ));
    assert!(matches!(
        &merged[1].kind,
        DynamicTextRunKind::Text {
            outline_width: 1,
            ..
        }
    ));
    // Fallback `apply_text_drop_shadow` path also preserves `outline_width`.
    let (fallback, _, _) = merge_visible_overlay_runs_with_shadows(&laid.runs, &[], None, 16, 1);
    assert!(matches!(
        &fallback[0].kind,
        DynamicTextRunKind::Text {
            outline_width: 1,
            color_rgb: [0, 0, 0],
            outline_color_rgb: [0, 0, 0],
            ..
        }
    ));
}

fn assert_inline_image_cut_and_div() {
    // Official WOLF 3.739 `<CUT/X123-150/Y200-300>Pic/Test.jpg` (`sub_95B460` `0x95F363`)
    let cut = parse_inline_image_spec("<CUT/X123-150/Y200-300>Pic/Test.jpg");
    assert_eq!(cut.path, "Pic/Test.jpg");
    assert_eq!(
        cut.kind,
        InlineImageSlice::Cut {
            x0: 123,
            x1: 150,
            y0: 200,
            y1: 300,
        }
    );
    assert!(!cut.is_animated());
    assert_eq!(cut.resolve_rect([512, 512], 0), [123, 200, 27, 100]);
    assert_eq!(cut.resolve_rect([140, 250], 0), [123, 200, 17, 50]);
    let cut_neg = parse_inline_image_spec("<CUT/X-10-20/Y-5-15>Pic/Test.jpg");
    assert_eq!(cut_neg.resolve_rect([100, 100], 0), [0, 0, 30, 20]);
    assert_eq!(cut.resolve_rect([0, 100], 0), [0, 0, 0, 0]);

    // Official WOLF 3.739 `<DIV/X3/Y4/5>Pic/Test.jpg` (`sub_95B460` `0x95F7B6`)
    let div = parse_inline_image_spec("<DIV/X3/Y4/5>Pic/Test.jpg");
    assert_eq!(div.path, "Pic/Test.jpg");
    assert_eq!(
        div.kind,
        InlineImageSlice::Div {
            cols: 3,
            rows: 4,
            cell: 5,
        }
    );
    assert!(!div.is_animated());
    assert_eq!(div.resolve_rect([96, 128], 0), [32, 32, 32, 32]);
    let div_zero = parse_inline_image_spec("<DIV/X3/Y4/0>Pic/Test.jpg");
    assert_eq!(
        div_zero.kind,
        InlineImageSlice::Div {
            cols: 3,
            rows: 4,
            cell: 1,
        }
    );
    assert_eq!(div_zero.resolve_rect([96, 128], 0), [0, 0, 32, 32]);
    let div_over = parse_inline_image_spec("<DIV/X3/Y4/99>Pic/Test.jpg");
    assert_eq!(div_over.resolve_rect([96, 128], 0), [64, 96, 32, 32]);
}

fn assert_inline_image_anime_and_malformed() {
    // Official WOLF 3.739 `<ANIME/X3/Y5/12>Pic/Test.jpg` (`sub_95B460` `0x95F548`)
    let anime = parse_inline_image_spec("<ANIME/X3/Y5/12>Pic/Test.jpg");
    assert_eq!(anime.path, "Pic/Test.jpg");
    assert_eq!(
        anime.kind,
        InlineImageSlice::Anime {
            cols: 3,
            rows: 5,
            speed_frames: 12,
        }
    );
    assert!(anime.is_animated());
    assert_eq!(anime.animation_step(0), Some(0));
    assert_eq!(anime.animation_step(11), Some(0));
    assert_eq!(anime.animation_step(12), Some(1));
    assert_eq!(anime.resolve_rect([96, 160], 0), [0, 0, 32, 32]);
    assert_eq!(anime.resolve_rect([96, 160], 11), [0, 0, 32, 32]);
    assert_eq!(anime.resolve_rect([96, 160], 12), [32, 0, 32, 32]);
    assert_eq!(anime.resolve_rect([96, 160], 36), [0, 32, 32, 32]);
    assert_eq!(anime.resolve_rect([96, 160], 12 * 14), [64, 128, 32, 32]);
    assert_eq!(anime.resolve_rect([96, 160], 12 * 15), [0, 0, 32, 32]);
    let anime_clamp = parse_inline_image_spec("<ANIME/X0/Y-2/0>Pic/Test.jpg");
    assert_eq!(
        anime_clamp.kind,
        InlineImageSlice::Anime {
            cols: 1,
            rows: 1,
            speed_frames: 1,
        }
    );

    for bad in [
        "<CUT/X10-50/Y20-80",
        "<DIV/X3/5>Pic/a.png",
        "<DIV/X3/Y4>Pic/a.png",
        "<ANIME/X3/Y5/S12>Pic/a.png",
        "<UNKNOWN/X1>Pic/a.png",
    ] {
        let parsed = parse_inline_image_spec(bad);
        assert_eq!(parsed.kind, InlineImageSlice::Full, "bad={bad}");
        assert_eq!(parsed.path, bad, "bad={bad}");
    }
}

#[test]
fn inline_image_spec_cut_div_anime_binary_verified_semantics() {
    let plain = parse_inline_image_spec("Picture/icon.png");
    assert_eq!(plain.path, "Picture/icon.png");
    assert_eq!(plain.kind, InlineImageSlice::Full);
    assert!(!plain.is_animated());
    assert_eq!(plain.animation_step(123), None);
    assert_eq!(plain.resolve_rect([64, 32], 0), [0, 0, 64, 32]);

    assert_inline_image_cut_and_div();
    assert_inline_image_anime_and_malformed();
}

#[test]
fn layout_measures_stripped_path_and_uses_sliced_dimensions_with_isize() {
    struct RecordingMetrics {
        measured_paths: Vec<String>,
        sizes: std::collections::BTreeMap<String, [u32; 2]>,
        icon_paths: std::collections::BTreeMap<u32, String>,
    }
    impl TextMetricsProvider for RecordingMetrics {
        fn measure_text(
            &mut self,
            text: &str,
            style: &TextMeasureStyle,
        ) -> Result<GlyphMetrics, HostError> {
            let w = (text.chars().count() as u32) * (style.font_size / 2);
            Ok(GlyphMetrics {
                width: w,
                height: style.font_size,
                advance: w as i32,
                line_height: style.font_size,
            })
        }
        fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            self.measured_paths.push(path.to_owned());
            self.sizes
                .get(path)
                .copied()
                .ok_or_else(|| HostError::NotFound(path.to_owned()))
        }
        fn resolve_icon_path(&mut self, icon_id: u32) -> Option<String> {
            self.icon_paths.get(&icon_id).cloned()
        }
    }

    let mut metrics = RecordingMetrics {
        measured_paths: Vec::new(),
        sizes: [
            ("Pic/sheet.png".to_owned(), [96, 128]),
            ("Pic/atlas.png".to_owned(), [256, 256]),
            ("Pic/anim.png".to_owned(), [120, 80]),
        ]
        .into_iter()
        .collect(),
        icon_paths: [(7, "<DIV/X3/Y4/2>Pic/sheet.png".to_owned())]
            .into_iter()
            .collect(),
    };

    let markup = concat!(
        r"\img[<DIV/X3/Y4/5>Pic/sheet.png]",
        r"\isize[200]\imgS[<CUT/X10-30/Y20-50>Pic/atlas.png]",
        r"\isize[50]\img[<ANIME/X4/Y2/8>Pic/anim.png]",
        r"\isize[100]\i[7]",
    );
    let layout = layout_rich_text(markup, LayoutOptions::default(), &mut metrics).unwrap();

    // Underlying asset paths (stripped of `<...>` prefixes) were passed to measure_inline_image!
    assert_eq!(
        metrics.measured_paths,
        vec![
            "Pic/sheet.png",
            "Pic/atlas.png",
            "Pic/anim.png",
            "Pic/sheet.png",
        ]
    );
    assert_eq!(layout.runs.len(), 4);

    // Run 0: DIV 3x4 of 96x128 => 32x32 @ 100%
    assert_eq!(layout.runs[0].width, 32);
    assert_eq!(layout.runs[0].height, 32);
    assert_eq!(
        layout.runs[0].kind,
        LayoutRunKind::Image {
            path: "<DIV/X3/Y4/5>Pic/sheet.png".to_owned()
        }
    );

    // Run 1: CUT (10..30, 20..50) => 20x30 @ 200% => 40x60
    assert_eq!(layout.runs[1].x, 32);
    assert_eq!(layout.runs[1].width, 40);
    assert_eq!(layout.runs[1].height, 60);
    assert_eq!(
        layout.runs[1].kind,
        LayoutRunKind::Image {
            path: "<CUT/X10-30/Y20-50>Pic/atlas.png".to_owned()
        }
    );

    // Run 2: ANIME 4x2 of 120x80 => 30x40 @ 50% => 15x20
    assert_eq!(layout.runs[2].x, 72);
    assert_eq!(layout.runs[2].width, 15);
    assert_eq!(layout.runs[2].height, 20);
    assert_eq!(
        layout.runs[2].kind,
        LayoutRunKind::Image {
            path: "<ANIME/X4/Y2/8>Pic/anim.png".to_owned()
        }
    );

    // Run 3: `\i[7]` resolved to `<DIV/X3/Y4/2>Pic/sheet.png` => 32x32 @ 100%
    assert_eq!(layout.runs[3].x, 87);
    assert_eq!(layout.runs[3].width, 32);
    assert_eq!(layout.runs[3].height, 32);

    // Total layout box uses sliced dimensions (119x60), NOT whole sheets (96+256+120+96)!
    assert_eq!(layout.width, 119);
    assert_eq!(layout.height, 60);
}

#[test]
fn cmp3x_commit5a_font_size_delta_trailing_newline_height_and_native_ruby() {
    let mut metrics = FixedTextMetrics::default();

    // 1. `\f+[n]` relative font size delta (positive and negative).
    let delta = layout_rich_text_lenient(
        r"\f[20]A\f+[+6]B\f+[-10]C",
        LayoutOptions {
            default_font_size: 20,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let sizes: Vec<u32> = delta
        .runs
        .iter()
        .filter_map(|r| match &r.kind {
            LayoutRunKind::Text { style, .. } => Some(style.font_size),
            _ => None,
        })
        .collect();
    assert_eq!(sizes, vec![20, 26, 16]);
    assert_eq!(
        extract_visible_text(r"\f+[4]Hi", None, 20),
        ("Hi".into(), 24)
    );

    // 2. Trailing empty `\n` / `\r\n` rows do not inflate logical box height (`sub_958E30`).
    let no_nl = layout_rich_text_lenient(
        r"\f[20]デッキ",
        LayoutOptions {
            default_font_size: 20,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let with_crlf = layout_rich_text_lenient(
        "\\f[20]デッキ\r\n",
        LayoutOptions {
            default_font_size: 20,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(with_crlf.height, no_nl.height);

    let enemy_hp_no_trail = layout_rich_text_lenient(
        "\\E\\f[28]\n\\f[22]<L>HP\u{3000}<R>20 / 20\u{3000}",
        LayoutOptions {
            default_font_size: 22,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let enemy_hp_trail = layout_rich_text_lenient(
        "\\E\\f[28]\n\\f[22]<L>HP\u{3000}<R>20 / 20\u{3000}\n",
        LayoutOptions {
            default_font_size: 22,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(enemy_hp_trail.height, enemy_hp_no_trail.height);
}

#[test]
fn leading_newline_on_empty_row_zero_skips_extra_line_spacing_in_modern_wolf() {
    let mut metrics = FixedTextMetrics::default();

    // WOLF 3.68 `sub_96AD50` (`0x96b4a8..0x96b7f5`):
    // 1. `\E\f[18]\space[36]\r\nText\r\n` has an empty initial row (`row_hs[0] == 0`) with
    //    `line_height == 18`, so `\r\n` advances Y by `18` ONLY (skipping `line_spacing = 36`
    //    instead of jumping 54px into overlapping UI below).
    let prompt = layout_rich_text_lenient(
        "\\E\\f[18]\\space[36]\r\nPrompt\r\n",
        LayoutOptions {
            default_font_size: 36,
            default_line_spacing: 6,
            spacing_scale: 32,
            skip_leading_newline: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(prompt.runs.len(), 1);
    assert_eq!(prompt.runs[0].y, 18);

    // 2. `\space[40]\space[36]\r\nRow1\r\nRow2\r\n` has `line_height == 0` and `row_hs[0] == 0`
    //    on Row 0, so `\r\n` falls back to `style.font_size` (36) + `0` spacing (`y = 36`),
    //    while Row 1 -> Row 2 adds `36 + 36 = 72` (`y = 108`).
    let grid = layout_rich_text_lenient(
        "\\space[40]\\space[36]\r\nRow1\r\nRow2\r\n",
        LayoutOptions {
            default_font_size: 36,
            default_line_spacing: 6,
            spacing_scale: 32,
            skip_leading_newline: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(grid.runs.len(), 2);
    assert_eq!(grid.runs[0].y, 36);
    assert_eq!(grid.runs[1].y, 108);

    // 3. A second consecutive empty line (`\n\n`) DOES add `line_spacing`, because the first
    //    `\n` initialized `row_hs[1] = style.font_size != 0`.
    let double_nl = layout_rich_text_lenient(
        "\\f[20]\\space[10]\n\nRow2",
        LayoutOptions {
            default_font_size: 20,
            default_line_spacing: 6,
            spacing_scale: 32,
            skip_leading_newline: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(double_nl.runs.len(), 1);
    assert_eq!(double_nl.runs[0].y, 20 + (20 + 10));
}

#[test]
fn outlined_font10_honors_compression_at_2x_cursor_scale_but_protects_1x() {
    let mut metrics = Wave13Metrics;
    let markup = r"\f[10]\-[1]\E钓鱼者LV 1";

    // At 1x scale (10px physical outlined), positive compression is protected (zeroed).
    let at_1x = layout_rich_text_lenient(
        markup,
        LayoutOptions {
            cursor_scale: 1,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    // At 2x scale (20px physical outlined, e.g. 320x240 upscaled to 640x480), `\-[1]` is honored.
    let at_2x = layout_rich_text_lenient(
        markup,
        LayoutOptions {
            cursor_scale: 2,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert!(
        at_2x.width < at_1x.width,
        "2x physical 20px outlined text must honor \\-[1] compression (2x={} < 1x={})",
        at_2x.width,
        at_1x.width
    );
}
