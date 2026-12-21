use super::*;

#[test]
fn parse_controls_covers_all_wolf_markup_and_clamps() {
    let parsed = parse_rich_text(
        r"\>\f[22]\my[4]\img[BasicData\icon90.png]\my[-4]\mx[10]OK\<\w[12]\|\.<C>Hi",
    )
    .unwrap();
    assert_eq!(
        parsed,
        vec![
            RichTextToken::InstantStart,
            RichTextToken::FontSize(22),
            RichTextToken::OffsetY(4),
            RichTextToken::Image(r"BasicData\icon90.png".into()),
            RichTextToken::OffsetY(-4),
            RichTextToken::OffsetX(10),
            RichTextToken::Text("OK".into()),
            RichTextToken::InstantEnd,
            RichTextToken::WaitFrames(12),
            RichTextToken::WaitLong,
            RichTextToken::WaitShort,
            RichTextToken::Align(TextAlign::Center),
            RichTextToken::Text("Hi".into()),
        ]
    );
    assert_eq!(
        parse_rich_text(
            r"\f[-2]\f[0]\f[1000]\mx[-9999]\my[9999]\wE[0]\wE[99]\cE[-8]\font[9]\-[200]"
        )
        .unwrap(),
        vec![
            RichTextToken::FontSize(2),
            RichTextToken::FontSize(0),
            RichTextToken::FontSize(999),
            RichTextToken::OffsetX(-5000),
            RichTextToken::OffsetY(5000),
            RichTextToken::OutlineWidth(1),
            RichTextToken::OutlineWidth(5),
            RichTextToken::OutlineColor(-1),
            RichTextToken::FontFace(4),
            RichTextToken::CharacterCompression(100),
        ]
    );
    // `\f[0]` resets back to `options.default_font_size` during layout (#47 RIMWING).
    let reset_layout = layout_rich_text(
        r"\f[32]Big\f[0]Base",
        LayoutOptions {
            default_font_size: 20,
            ..LayoutOptions::default()
        },
        &mut FixedTextMetrics::default(),
    )
    .unwrap();
    let font_sizes: Vec<u32> = reset_layout
        .runs
        .iter()
        .filter_map(|r| match &r.kind {
            LayoutRunKind::Text { style, .. } => Some(style.font_size),
            _ => None,
        })
        .collect();
    assert_eq!(font_sizes, vec![32, 20]);
    assert!(parse_rich_text(r"\img[unfinished").is_err());
    assert!(parse_rich_text(r"\F[22]").is_err());
}

#[test]
fn variable_expansion_matches_native_order_and_preserves_controls() {
    let mut reads = Vec::new();
    let path = expand_variables(r"Picture/title_m\cself[15].png", Some(23), 1024, |addr| {
        reads.push(addr);
        Ok(ExpandedValue::Number(3))
    })
    .unwrap();
    assert_eq!(path, "Picture/title_m3.png");
    assert_eq!(reads, [15_002_315]);

    let mut reads = Vec::new();
    let nested = expand_variables(r"\cself[5]/\v[3]", Some(17), 1024, |addr| {
        reads.push(addr);
        Ok(match addr {
            15_001_705 => ExpandedValue::Text(r"\s[2]".into()),
            3_000_002 => ExpandedValue::Text("日本語".into()),
            _ => ExpandedValue::Number(10),
        })
    })
    .unwrap();
    assert_eq!(nested, "日本語/10");
    assert_eq!(reads, [2_000_003, 15_001_705, 3_000_002]);

    let preserved = expand_variables(r"\img[icon.png]\c[10]\w[5]\v[3]", Some(10), 1024, |addr| {
        assert_eq!(addr, 2_000_003);
        Ok(ExpandedValue::Number(7))
    })
    .unwrap();
    assert_eq!(preserved, r"\img[icon.png]\c[10]\w[5]7");

    // Self-referential infinite loop fails safely
    assert!(
        expand_variables(r"\s[0]", None, 1024, |_| Ok(ExpandedValue::Text(
            r"\s[0]".into()
        )))
        .is_err()
    );
}

#[test]
fn saved_text_packets_decode_accurately() {
    let mut source = vec![1, 5, 3, 14, 36, 1, 1, 6, 2, 14, 14, 14, 1];
    source.extend_from_slice("逃げないといけない気がする。".as_bytes());
    assert_eq!(
        decode_saved_text(&source).unwrap(),
        "\\f[22]\\c[0]逃げないといけない気がする。"
    );
    let cleared = [
        1, 3, 7, 124, 32, 1, 2, 32, 1, 5, 35, 14, 17, 1, 1, 5, 33, 14, 14, 22, 1, 5, 3, 14, 29, 1,
        1, 6, 2, 14, 14, 14, 1,
    ];
    assert_eq!(decode_saved_text(&cleared).unwrap(), "");
    let absolute = [1, 5, 0x1d, 92, 22, 1, b'X'];
    assert_eq!(decode_saved_text(&absolute).unwrap(), "\\ax[0]X");
    let compression = [1, 3, 7, 122, b'X'];
    assert_eq!(decode_saved_text(&compression).unwrap(), "\\-[2]X");
}

#[test]
fn layout_matches_wolf_alignment_compression_and_inline_image_baseline() {
    struct CustomMetrics;
    impl TextMetricsProvider for CustomMetrics {
        fn measure_text(
            &mut self,
            text: &str,
            style: &TextMeasureStyle,
        ) -> Result<GlyphMetrics, HostError> {
            let w = text.len() as u32 * 5;
            Ok(GlyphMetrics {
                width: w,
                height: style.font_size,
                advance: w as i32,
                line_height: style.font_size,
            })
        }
        fn measure_inline_image(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
            Ok([8, 8])
        }
    }
    let mut metrics = CustomMetrics;
    let layout = layout_rich_text(
        "\\space[12]<C>\\font[2]\\f[10]\\c[3]LONG\r\nOK",
        LayoutOptions {
            default_font_size: 28,
            default_line_spacing: 0,
            spacing_scale: 32,
            progressive: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!((layout.width, layout.height), (20, 32));
    assert_eq!((layout.runs[0].x, layout.runs[0].y), (0, 0));
    assert_eq!((layout.runs[1].x, layout.runs[1].y), (5, 22));

    let compressed = layout_rich_text(
        r"\-[2]ABC",
        LayoutOptions {
            default_font_size: 10,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(compressed.runs.len(), 3);
    assert_eq!(compressed.width, 9);
}

#[test]
fn text_reveal_advances_at_step_times_rate_div_30_with_instant_and_waits() {
    let mut metrics = FixedTextMetrics::default();
    // Progressive layout: "AB" (2 units), instant "CD" (units 3..=4), wait 2 frames, "E" (unit 5)
    let layout = layout_rich_text(
        r"AB\>CD\<\w[2]E",
        LayoutOptions {
            progressive: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(layout.runs.len(), 5);
    assert_eq!(layout.reveal_units, 5);
    assert_eq!(layout.instant_ranges, vec![[3, 4]]);
    assert_eq!(
        layout.wait_points,
        vec![RevealWait {
            at_unit: 4,
            frames: 2
        }]
    );

    let mut reveal = TextReveal::from_layout(&layout, 30); // 1 unit per tick
    assert!(reveal.valid());
    assert!(!reveal.finished());
    assert!(reveal.tick(1)); // acc=1 -> 'A'
    assert_eq!(reveal.visible, 1);
    assert!(reveal.tick(1)); // acc=2 -> 'B'
    assert_eq!(reveal.visible, 2);
    assert!(reveal.tick(1)); // acc=3 -> instant jump to 4 -> 'C', 'D'
    assert_eq!(reveal.visible, 4);
    // Next tick hits wait point at unit 4 (2 frames)
    assert!(!reveal.tick(1));
    assert_eq!(reveal.visible, 4);
    assert!(!reveal.tick(1)); // wait_remaining drains
    assert_eq!(reveal.visible, 4);
    // Now resumes to unit 5 -> 'E'
    assert!(reveal.tick(1));
    assert_eq!(reveal.visible, 5);
    assert!(reveal.finished());
    assert!(!reveal.tick(1)); // no new visible runs

    // Verify previous-step finish boundary at rate=60 (2 units/tick):
    // At acc=5, 5 - 2 + 1 = 4 < 5 (not yet finished); next tick acc=7 -> 7 - 2 + 1 = 6 >= 5.
    let fast_layout = layout_rich_text(
        "ABCDE",
        LayoutOptions {
            progressive: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let mut fast = TextReveal::from_layout(&fast_layout, 60);
    fast.tick(1); // acc=2
    fast.tick(1); // acc=4
    fast.tick(1); // acc=6 -> visible=5, 6 - 2 + 1 = 5 >= 5 -> finished
    assert_eq!(fast.visible, 5);
    assert!(fast.finished());
    let mut fast_step = TextReveal::from_layout(&fast_layout, 150); // 5 units/tick
    fast_step.tick(1); // acc=5 -> visible=5, but 5 - 5 + 1 = 1 < 5 -> not yet finished!
    assert_eq!(fast_step.visible, 5);
    assert!(!fast_step.finished());
    fast_step.tick(1); // acc=10 -> 10 - 5 + 1 = 6 >= 5 -> finished!
    assert!(fast_step.finished());
}

#[test]
fn lenient_parser_handles_edge_ay_ruby_and_extract_visible_text() {
    let mut metrics = FixedTextMetrics::default();
    let src = r"\c[2]\E\f[14]Hi\e\ay[10]\r[漢字,かんじ]\!\^\X";
    let layout = layout_rich_text_lenient(
        src,
        LayoutOptions {
            default_font_size: 18,
            progressive: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    // Visible runs: 'H', 'i', '漢', '字' (ruby reading ignored; \!, \^, \E, \e, \ay handled; unknown \X skipped)
    assert_eq!(layout.runs.len(), 4);
    match &layout.runs[0].kind {
        LayoutRunKind::Text { style, .. } => {
            assert_eq!(style.outline_width, 1);
            assert_eq!(style.font_size, 14);
        }
        other => panic!("expected text run, got {other:?}"),
    }
    match &layout.runs[2].kind {
        LayoutRunKind::Text { style, .. } => assert_eq!(style.outline_width, 0),
        other => panic!("expected text run, got {other:?}"),
    }
    assert_eq!(layout.runs[2].y, 10);

    let (full, full_size) = extract_visible_text(src, None, 18);
    assert_eq!(full, "Hi漢字");
    assert_eq!(full_size, 14);
    let (partial, _) = extract_visible_text(src, Some(3), 18);
    assert_eq!(partial, "Hi漢");

    // Strict parser still rejects unknown `\X`
    assert!(parse_rich_text(r"\X").is_err());
}

#[test]
fn overlay_runs_resolve_palette_pad_outline_and_merge_contiguous_spans() {
    use crate::host::ProportionalTextMetrics;
    let mut metrics = ProportionalTextMetrics;
    let palette = [[255, 255, 255], [220, 40, 60], [30, 80, 200]];
    let layout = layout_rich_text_lenient(
        r"\c[1]\wE[2]\cE[2]\f[24]新游戏\mx[12]\c[0]\f[16]OK",
        LayoutOptions {
            default_font_size: 18,
            progressive: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let (runs, canvas) = layout_to_overlay_runs(&layout, &palette, 0);
    // Canvas must exceed raw layout dimensions by outline + safety margins
    assert!(canvas[0] >= layout.width + 6);
    assert!(canvas[1] >= layout.height + 6);
    assert_eq!(runs.len(), 5);
    // Every run must be shifted >= outline width (2) so left/top outlines never clip
    assert!(runs.iter().all(|r| r.x >= 2 && r.y >= 2));

    // Merge all revealed runs: "新游戏" merges into 1 span, "\mx[12]" + color change keeps "OK" separate
    let (merged, plain, primary_fs) = merge_visible_overlay_runs(&runs, None, 18);
    assert_eq!(plain, "新游戏OK");
    assert_eq!(primary_fs, 24);
    assert_eq!(merged.len(), 2);
    assert!(matches!(
        &merged[0].kind,
        DynamicTextRunKind::Text {
            text,
            font_size: 24,
            color_rgb: [220, 40, 60],
            outline_width: 2,
            outline_color_rgb: [30, 80, 200],
            ..
        } if text == "新游戏"
    ));
    assert!(matches!(
        &merged[1].kind,
        DynamicTextRunKind::Text {
            text,
            font_size: 16,
            color_rgb: [255, 255, 255],
            ..
        } if text == "OK"
    ));

    // Progressive slice to 2 visible runs reveals only "新游"
    let (partial_runs, partial_text, _) = merge_visible_overlay_runs(&runs, Some(2), 18);
    assert_eq!(partial_text, "新游");
    assert_eq!(partial_runs.len(), 1);
}

#[test]
fn wave2_rich_text_icons_scaled_images_isize_literal_newline_and_controls() {
    struct IconMetrics;
    impl TextMetricsProvider for IconMetrics {
        fn measure_text(
            &mut self,
            text: &str,
            style: &TextMeasureStyle,
        ) -> Result<GlyphMetrics, HostError> {
            let w = (text.chars().count() as u32) * (style.font_size / 2).max(1);
            Ok(GlyphMetrics {
                width: w,
                height: style.font_size,
                advance: w as i32,
                line_height: style.font_size,
            })
        }

        fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            match path {
                "BasicData/icon600.png" => Ok([16, 16]),
                "SystemFile/Arrow.png" => Ok([40, 20]),
                other => Err(HostError::NotFound(other.into())),
            }
        }
    }

    // Strict parser accepts \A-, \A+, \m[13], \sp[2], \N, LF newline, \isize[50], \imgS[...], \i[600]
    let src = "\\A-\\m[13]\\sp[2]\\f[10]\\EHello\\N\n\\imgS[SystemFile/Arrow.png]\\isize[50]\\i[600]\\i[999]\\A+";
    let tokens = parse_rich_text(src).unwrap();
    assert!(tokens.contains(&RichTextToken::NewLine));
    assert!(tokens.contains(&RichTextToken::Edge(false)));
    assert!(tokens.contains(&RichTextToken::Icon(600)));
    assert!(tokens.contains(&RichTextToken::ImageScalePercent(50)));
    assert!(tokens.contains(&RichTextToken::ImageScaled("SystemFile/Arrow.png".into())));

    let mut metrics = IconMetrics;
    let layout = layout_rich_text_tokens(tokens, LayoutOptions::default(), &mut metrics).unwrap();
    let (runs, _) = layout_to_overlay_runs(&layout, &[], 0);
    let images: Vec<_> = runs
        .iter()
        .filter_map(|r| match &r.kind {
            DynamicTextRunKind::InlineImage { path } => Some((path.as_str(), r.width, r.height)),
            _ => None,
        })
        .collect();
    // `\imgS[SystemFile/Arrow.png]` (`S` = sharp `DX_DRAWMODE_NEAREST`, `GamePro.exe 0x45df0c`)
    // preserves native raw dimensions 40x20 (scaled ONLY by `\isize[pct]`, NOT font_size);
    // `\isize[50]\i[600]` (16x16) scales to 8x8; missing `\i[999]` skips cleanly!
    assert_eq!(
        images,
        vec![
            ("SystemFile/Arrow.png", 40, 20),
            ("BasicData/icon600.png", 8, 8),
        ]
    );
}

#[test]
fn wave3_tiny_font_and_whitespace_compression_protection() {
    struct NarrowLatinMetrics;
    impl TextMetricsProvider for NarrowLatinMetrics {
        fn measure_text(
            &mut self,
            text: &str,
            style: &TextMeasureStyle,
        ) -> Result<GlyphMetrics, HostError> {
            let mut total = 0u32;
            for ch in text.chars() {
                total += match ch {
                    ' ' | 'i' | 'l' => 2,
                    'r' | 't' => 3,
                    _ => (style.font_size / 2).max(4),
                };
            }
            Ok(GlyphMetrics {
                width: total,
                height: style.font_size,
                advance: total as i32,
                line_height: style.font_size,
            })
        }

        fn measure_inline_image(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
            Ok([8, 8])
        }
    }

    let mut metrics = NarrowLatinMetrics;
    // 1. PARANOIAC 8px outlined Latin hint with `\-[1]`: spaces and narrow glyphs must NOT collapse!
    let hint = r"\E\-[1]\font[1]\f[8]\c[5]Press Shift to change the language";
    let layout = layout_rich_text_lenient(hint, LayoutOptions::default(), &mut metrics).unwrap();
    let plain_expected = metrics
        .measure_text(
            "Press Shift to change the language",
            &TextMeasureStyle {
                font_size: 8,
                font_face: 1,
                outline_width: 1,
                ..TextMeasureStyle::default()
            },
        )
        .unwrap();
    assert_eq!(
        layout.width, plain_expected.width,
        "8px outlined text with \\-[1] must keep full natural advance without collapsing spaces/glyphs"
    );
    assert!(layout.runs.iter().all(|r| r.letter_spacing == 0));
    let (overlay_runs, _) = layout_to_overlay_runs(&layout, &[], 0);
    let (merged, plain, _) = merge_visible_overlay_runs(&overlay_runs, Some(overlay_runs.len()), 8);
    assert_eq!(plain, "Press Shift to change the language");
    assert_eq!(
        merged.len(),
        1,
        "zeroed tiny-font letter_spacing must coalesce into one smooth proportional text run"
    );

    // 2. Larger 18px text with `\-[2]`: letters compress by 2px, while whitespace preserves natural advance!
    let large =
        layout_rich_text(r"\-[2]\f[18]AB CD", LayoutOptions::default(), &mut metrics).unwrap();
    let space_run = large
        .runs
        .iter()
        .find(|r| matches!(&r.kind, LayoutRunKind::Text { text, .. } if text == " "))
        .expect("space run must exist");
    assert_eq!(
        space_run.letter_spacing, 0,
        "whitespace must never be compressed by \\-[n]"
    );
    // 'A'(9-2=7) + 'B'(9-2=7) + ' '(2) + 'C'(9-2=7) + 'D'(9-2=7) = 30
    assert_eq!(large.width, 30);

    // 3. Negative `\-[-2]` (positive spacing expansion) still expands even at 8px!
    let expanded =
        layout_rich_text(r"\-[-2]\f[8]AB", LayoutOptions::default(), &mut metrics).unwrap();
    // 'A'(4+2=6) + 'B'(4+2=6) = 12
    assert_eq!(expanded.width, 12);
}

#[test]
fn wave8_ay_resets_line_height_icon_resolver_missing_img_and_symmetric_vertical_pad() {
    struct UnpaddedIconMetrics;
    impl TextMetricsProvider for UnpaddedIconMetrics {
        fn measure_text(
            &mut self,
            text: &str,
            style: &TextMeasureStyle,
        ) -> Result<GlyphMetrics, HostError> {
            let w = (text.chars().count() as u32) * (style.font_size / 2).max(1);
            Ok(GlyphMetrics {
                width: w,
                height: style.font_size,
                advance: w as i32,
                line_height: style.font_size,
            })
        }

        fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            match path {
                "BasicData/icon0.png" => Ok([12, 12]),
                other => Err(HostError::NotFound(other.into())),
            }
        }

        fn resolve_icon_path(&mut self, icon_id: u32) -> Option<String> {
            (icon_id == 0).then(|| "BasicData/icon0.png".to_owned())
        }
    }

    let mut metrics = UnpaddedIconMetrics;
    // 1. `\ay[0]` resets `line_height = 0` when `reset_line_height_on_ay == true` (WOLF >= 220,
    //    `ぐれいてすとキャッピー` `CE[223]`), preventing `Sys[8]=24` from shifting Row 2 down +12px.
    let src_ay = "\\ax[136]\n<L>\\ay[0]\\f[12]Row1\nRow2";
    let layout_v220 = layout_rich_text_lenient(
        src_ay,
        LayoutOptions {
            default_font_size: 24,
            reset_line_height_on_ay: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(layout_v220.runs[0].y, 0);
    assert_eq!(layout_v220.runs[1].y, 12, "Row2 must sit at y=12, not y=24");

    // Pre-220 compatibility flag preserves previous line_height=24 across `\ay[0]`.
    let layout_old = layout_rich_text_lenient(
        src_ay,
        LayoutOptions {
            default_font_size: 24,
            reset_line_height_on_ay: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(layout_old.runs[1].y, 24);

    // 2. Custom `resolve_icon_path` resolves unpadded `icon0.png`, skips missing `\i[99]` and `\img[missing.png]`
    let layout_icons = layout_rich_text_lenient(
        r"\f[12]\i[0]\i[99]\img[missing.png]OK",
        LayoutOptions::default(),
        &mut metrics,
    )
    .unwrap();
    assert_eq!(layout_icons.runs.len(), 2);
    assert!(matches!(
        &layout_icons.runs[0].kind,
        LayoutRunKind::Image { path } if path == "BasicData/icon0.png"
    ));
    assert_eq!(
        layout_icons.runs[1].x, 12,
        "missing icons/images must advance 0px"
    );

    // 3. Symmetric vertical padding in `layout_to_overlay_runs` (equal top & bottom padding).
    let layout_sym =
        layout_rich_text_lenient(r"\f[18]開始遊戲", LayoutOptions::default(), &mut metrics)
            .unwrap();
    let (runs, canvas) = layout_to_overlay_runs(&layout_sym, &[], 1);
    let top_pad = runs[0].y;
    let bottom_pad = canvas[1] as i32 - (runs[0].y + runs[0].height as i32);
    assert_eq!(
        top_pad, bottom_pad,
        "vertical padding must be symmetric around text"
    );
}

#[test]
fn wave11_cursor_scale_halves_ax_ay_mx_my_on_320x240_battle_hud() {
    let mut metrics = FixedTextMetrics::default();
    // Exact SmokingWOLF BasicSystem / `ゴーストパーティー` CE#178 320x240 battle HUD markup:
    // doubles `\ax[42*2=84]` to compensate for WOLF's 2x internal text backbuffer.
    let hud = "\\f[6]\\EHP\\ax[84]\n<R>\\-[1]\\f[8]\\ay[0]\\my[-2]100\\my[2]";
    let layout_320 = layout_rich_text_lenient(
        hud,
        LayoutOptions {
            default_font_size: 12,
            cursor_scale: 2,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(
        layout_320.width, 42,
        "320x240 \\ax[84] must evaluate to 42px"
    );
    let last_run = layout_320.runs.last().unwrap();
    assert_eq!(
        last_run.y, -1,
        "320x240 \\ay[0]\\my[-2] must evaluate to y=-1"
    );
    assert!(
        last_run.x + last_run.width as i32 <= 42,
        "right-aligned HP digits must sit flush inside 42px gauge"
    );

    // Contrast 640x480 (`cursor_scale: 1`): exact 1:1 coordinates preserved.
    let layout_640 = layout_rich_text_lenient(
        hud,
        LayoutOptions {
            default_font_size: 12,
            cursor_scale: 1,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(layout_640.width, 84);
    assert_eq!(layout_640.runs.last().unwrap().y, -2);

    // `\mx` / `\ay` scaling check
    let offset_320 = layout_rich_text_lenient(
        r"\mx[20]\ay[14]A",
        LayoutOptions {
            cursor_scale: 2,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!((offset_320.runs[0].x, offset_320.runs[0].y), (10, 7));
}

struct MisaoMetrics;

impl TextMetricsProvider for MisaoMetrics {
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
            "BasicData/icon003.png" => Ok([24, 24]),
            "BasicData/icon600.png" | "BasicData/icon601.png" => Ok([11, 11]),
            other => Err(HostError::NotFound(other.into())),
        }
    }
}

fn assert_misao_ce3_item_pickup(metrics: &mut MisaoMetrics, misao_scale: i32) {
    // 2. Misao HD `CE#3[13]` item pickup:
    //    `"获得了\my[-9]\E\c[2]\i[003]\my[-9] 种子\N\c[0]"`, `font=15`, `icon003=24x24`, `cursor_scale=2`.
    //    Sub-unit accumulation keeps `(-9 + -9) / 2 == -9` instead of `-4 + -4 == -8`, so:
    //    `"获得了".y == 0`, `icon003.y == -4`, `" 种子".y == (-18 + (24 - 15) * 2) / 2 == 0`.
    let ce3_src = r"获得了\my[-9]\E\c[2]\i[003]\my[-9] 种子\N\c[0]";
    let ce3 = layout_rich_text_lenient(
        ce3_src,
        LayoutOptions {
            default_font_size: 15,
            cursor_scale: misao_scale,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(ce3.runs.len(), 3);
    assert!(matches!(&ce3.runs[0].kind, LayoutRunKind::Text { text, .. } if text == "获得了"));
    assert!(matches!(
        &ce3.runs[1].kind,
        LayoutRunKind::Image { path } if path == "BasicData/icon003.png"
    ));
    assert!(matches!(&ce3.runs[2].kind, LayoutRunKind::Text { text, .. } if text == " 种子"));
    assert_eq!(ce3.runs[0].y, 0, "\"获得了\" must sit at y=0");
    assert_eq!(
        ce3.runs[1].y, -4,
        "24x24 icon003 must sit at y=-4 (centered on 15px text)"
    );
    assert_eq!(
        ce3.runs[2].y, 0,
        "\" 种子\" must sit at y=0 (zero vertical drift vs \"获得了\")"
    );

    // Progressive mode (message reveal) produces identical vertical alignment per glyph.
    let ce3_prog = layout_rich_text_lenient(
        ce3_src,
        LayoutOptions {
            default_font_size: 15,
            progressive: true,
            cursor_scale: misao_scale,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    let prog_icon = ce3_prog
        .runs
        .iter()
        .find(|r| matches!(&r.kind, LayoutRunKind::Image { .. }))
        .unwrap();
    assert_eq!(prog_icon.y, -4);
    assert!(
        ce3_prog
            .runs
            .iter()
            .filter(|r| matches!(&r.kind, LayoutRunKind::Text { .. }))
            .all(|r| r.y == 0),
        "every progressive text glyph in CE#3[13] must align at y=0"
    );
}

fn assert_misao_ce7_confirm_cancel(metrics: &mut MisaoMetrics, misao_scale: i32) {
    // 3. Misao HD `CE#7[82]` confirm/cancel buttons:
    //    `"\E\f[10]\i[600]\my[-4] 确定\n\i[601]\my[-4] 返回"`, `icon=11x11`, `cursor_scale=2`.
    //    Line 1: `icon600.y == 0`, `" 确定".y == (-4 + (11 - 10) * 2) / 2 == -1`.
    //    Line 2: `icon601.y == (-4 + 11 * 2) / 2 == 9`, `" 返回".y == (14 + 2) / 2 == 8`
    //    (identical `-1` offset relative to its icon).
    let ce7_src = "\\E\\f[10]\\i[600]\\my[-4] 确定\n\\i[601]\\my[-4] 返回";
    let ce7 = layout_rich_text_lenient(
        ce7_src,
        LayoutOptions {
            default_font_size: 15,
            cursor_scale: misao_scale,
            ..Default::default()
        },
        metrics,
    )
    .unwrap();
    assert_eq!(ce7.runs.len(), 4);
    assert!(matches!(
        &ce7.runs[0].kind,
        LayoutRunKind::Image { path } if path == "BasicData/icon600.png"
    ));
    assert!(matches!(&ce7.runs[1].kind, LayoutRunKind::Text { text, .. } if text == " 确定"));
    assert!(matches!(
        &ce7.runs[2].kind,
        LayoutRunKind::Image { path } if path == "BasicData/icon601.png"
    ));
    assert!(matches!(&ce7.runs[3].kind, LayoutRunKind::Text { text, .. } if text == " 返回"));
    assert_eq!(ce7.runs[0].y, 0);
    assert_eq!(ce7.runs[1].y, -1, "\" 确定\" must sit at y=-1");
    assert_eq!(ce7.runs[2].y, 9, "line 2 icon601 must sit at y=9");
    assert_eq!(ce7.runs[3].y, 8, "line 2 \" 返回\" must sit at y=8");
    assert_eq!(
        ce7.runs[1].y - ce7.runs[0].y,
        ce7.runs[3].y - ce7.runs[2].y,
        "line 1 and line 2 icon-to-text vertical alignment must match"
    );
}

#[test]
fn wave12_cursor_scale_resolution_and_subunit_accumulation_fix_misao_hd_layout() {
    // 1. `resolve_rich_text_cursor_scale` matches GamePro `0x4c382d..0x4c3874`.
    assert_eq!(resolve_rich_text_cursor_scale([320, 240], 1), 2);
    assert_eq!(resolve_rich_text_cursor_scale([320, 240], 3), 2);
    assert_eq!(resolve_rich_text_cursor_scale([640, 360], 2), 2);
    assert_eq!(resolve_rich_text_cursor_scale([640, 480], 1), 1);
    assert_eq!(resolve_rich_text_cursor_scale([640, 480], 0), 1);
    assert_eq!(resolve_rich_text_cursor_scale([960, 720], 3), 3);
    assert_eq!(resolve_rich_text_cursor_scale([1280, 720], 4), 3);

    let mut metrics = MisaoMetrics;
    let misao_scale = resolve_rich_text_cursor_scale([640, 360], 2);
    assert_eq!(misao_scale, 2);

    assert_misao_ce3_item_pickup(&mut metrics, misao_scale);
    assert_misao_ce7_confirm_cancel(&mut metrics, misao_scale);

    // 4. Consecutive odd sub-unit deltas accumulate without per-tag truncation loss for both
    //    `\mx[]` (cursor_scale=2) and `\my[]` (cursor_scale=3).
    let odd_x = layout_rich_text_lenient(
        r"\mx[1]\mx[1]A",
        LayoutOptions {
            cursor_scale: 2,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(odd_x.runs[0].x, 1);

    let odd_y_3x = layout_rich_text_lenient(
        r"\my[-1]\my[-1]\my[-1]A",
        LayoutOptions {
            cursor_scale: 3,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    assert_eq!(odd_y_3x.runs[0].y, -1);
}

#[test]
fn issue_107_literal_backslash_n_stays_literal_while_lf_breaks_line() {
    // Two-character `\n` must remain literal text in both strict and lenient rich-text parsing
    // (used by `op=150` text pictures & `op=101` messages), while real LF `0x0A` creates NewLine.
    let strict_tokens = parse_rich_text(r"A\nB").unwrap();
    assert!(!strict_tokens.contains(&RichTextToken::NewLine));
    assert_eq!(
        strict_tokens,
        vec![
            RichTextToken::Text("A".into()),
            RichTextToken::Text(r"\n".into()),
            RichTextToken::Text("B".into()),
        ]
    );

    let lenient_tokens = parse_rich_text_lenient(r"A\nB").unwrap();
    assert_eq!(lenient_tokens, strict_tokens);

    let (visible, _) = extract_visible_text(r"A\nB", None, 16);
    assert_eq!(visible, r"A\nB");

    let lf_tokens = parse_rich_text("A\nB").unwrap();
    assert_eq!(
        lf_tokens,
        vec![
            RichTextToken::Text("A".into()),
            RichTextToken::NewLine,
            RichTextToken::Text("B".into()),
        ]
    );
}
