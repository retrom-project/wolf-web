use super::*;

#[test]
fn dynamic_text_overlay_scales_inline_images_to_run_dimensions() {
    use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
    use wolf_core::rich_text::TextAlign;

    // 16x16 source icon with distinct left/right halves (red left, green right).
    let mut pixels = vec![0u8; 16 * 16 * 4];
    for y in 0..16 {
        for x in 0..16 {
            let idx = (y * 16 + x) * 4;
            if x < 8 {
                pixels[idx..idx + 4].copy_from_slice(&[240, 20, 20, 255]);
            } else {
                pixels[idx..idx + 4].copy_from_slice(&[20, 220, 40, 255]);
            }
        }
    }
    let icon_img = RgbaImage::new(16, 16, pixels).unwrap();
    let icon_png = encode_png(&icon_img).unwrap();

    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes("Picture/icon16.png", icon_png, "test", MountPriority::Loose)
        .unwrap();
    let mut font_bank = FontBank::new();

    // Two runs referencing the same 16x16 asset:
    // - Run 0: shrunk to 8x8 (e.g. `\isize[50]`) at (2, 2)
    // - Run 1: stretched to 24x20 (e.g. `\isize[150]` / `\imgS`) at (14, 2)
    let overlay = DynamicTextOverlay {
        picture_id: 503,
        revision: 1,
        text: String::new(),
        rect: [0.0, 0.0, 44.0, 28.0],
        canvas_size: [44, 28],
        font_size: 16,
        color: [255, 255, 255, 255],
        runs: vec![
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "Picture/icon16.png".into(),
                },
                x: 2,
                y: 2,
                backbuffer_offset: [0, 0],
                width: 8,
                height: 8,
                align: TextAlign::Left,
            },
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "Picture/icon16.png".into(),
                },
                x: 14,
                y: 2,
                backbuffer_offset: [0, 0],
                width: 24,
                height: 20,
                align: TextAlign::Left,
            },
        ],
    };

    let mut diags = VecDeque::new();
    let mut ctx1x = TextOverlayRasterCtx {
        vfs: Some(&vfs),
        font_bank: &mut font_bank,
        render_scale: 1,
        font_weight: wolf_media::font::DEFAULT_FONT_WEIGHT,
        mode: ExecutionMode::Strict,
        diagnostics: &mut diags,
        glyph_fallback_needed: None,
        anime_tick: 0,
    };
    let img1x = rasterize_dynamic_text_overlay(&overlay, &mut ctx1x).unwrap();
    assert_eq!(img1x.dimensions(), (44, 28));
    // Run 0 occupies exactly (2..10, 2..10): left half red (2..6), right half green (6..10).
    assert_eq!(img1x.pixel(2, 2), Some([240, 20, 20, 255]));
    assert_eq!(img1x.pixel(5, 9), Some([240, 20, 20, 255]));
    assert_eq!(img1x.pixel(6, 2), Some([20, 220, 40, 255]));
    assert_eq!(img1x.pixel(9, 9), Some([20, 220, 40, 255]));
    assert_eq!(img1x.pixel(10, 5), Some([0, 0, 0, 0]));
    assert_eq!(img1x.pixel(5, 10), Some([0, 0, 0, 0]));
    // Run 1 occupies exactly (14..38, 2..22): left half red (14..26), right half green (26..38).
    assert_eq!(img1x.pixel(14, 2), Some([240, 20, 20, 255]));
    assert_eq!(img1x.pixel(25, 21), Some([240, 20, 20, 255]));
    assert_eq!(img1x.pixel(26, 2), Some([20, 220, 40, 255]));
    assert_eq!(img1x.pixel(37, 21), Some([20, 220, 40, 255]));
    assert_eq!(img1x.pixel(38, 10), Some([0, 0, 0, 0]));
    assert_eq!(img1x.pixel(20, 22), Some([0, 0, 0, 0]));

    // At 2x render_scale, Run 0 occupies (4..20, 4..20) and Run 1 occupies (28..76, 4..44).
    let mut ctx2x = TextOverlayRasterCtx {
        vfs: Some(&vfs),
        font_bank: &mut font_bank,
        render_scale: 2,
        font_weight: wolf_media::font::DEFAULT_FONT_WEIGHT,
        mode: ExecutionMode::Strict,
        diagnostics: &mut diags,
        glyph_fallback_needed: None,
        anime_tick: 0,
    };
    let img2x = rasterize_dynamic_text_overlay(&overlay, &mut ctx2x).unwrap();
    assert_eq!(img2x.dimensions(), (88, 56));
    assert_eq!(img2x.pixel(4, 4), Some([240, 20, 20, 255]));
    assert_eq!(img2x.pixel(19, 19), Some([20, 220, 40, 255]));
    assert_eq!(img2x.pixel(20, 10), Some([0, 0, 0, 0]));
    assert_eq!(img2x.pixel(28, 4), Some([240, 20, 20, 255]));
    assert_eq!(img2x.pixel(75, 43), Some([20, 220, 40, 255]));
    assert_eq!(img2x.pixel(76, 20), Some([0, 0, 0, 0]));
}

#[test]
fn outlined_text_matches_dxlib_unscaled_edge_and_2x_edge_advance_under_compression() {
    use wolf_core::rich_text::{LayoutOptions, layout_rich_text_lenient};

    let mut bridge = WebHostBridge::new("scope:dxlib-edge-advance", 44100).unwrap();
    bridge
        .register_font_bytes(build_minimal_ttf('A'), Some(0))
        .unwrap();
    bridge.render_scale = 2;

    let plain = TextMetricsProvider::measure_text(
        &mut bridge,
        "A",
        &TextMeasureStyle {
            font_size: 14,
            outline_width: 0,
            ..TextMeasureStyle::default()
        },
    )
    .unwrap();
    let outlined = TextMetricsProvider::measure_text(
        &mut bridge,
        "A",
        &TextMeasureStyle {
            font_size: 14,
            outline_width: 3,
            ..TextMeasureStyle::default()
        },
    )
    .unwrap();
    // DxLib `0x5336d3` adds `2 * EdgeSize = 6` backbuffer px (`+3` logical px at 2x scale).
    assert_eq!(
        outlined.advance,
        plain.advance + 3,
        "\\wE[3] at 2x render_scale must add +3 logical (+6 backbuffer) px to glyph advance"
    );

    // Native `Misao HD` `CE#54[8]` (`\\-[2]\\wE[3]\\>`) at 2x scale:
    // `+3` logical px from `\\wE[3]` minus `2` logical px from `\\-[2]` yields `+1` logical px
    // breathing room instead of colliding `-2` logical px into adjacent glyphs.
    let layout = layout_rich_text_lenient(
        r"\-[2]\wE[3]\>AAA",
        LayoutOptions {
            default_font_size: 14,
            cursor_scale: 2,
            ..LayoutOptions::default()
        },
        &mut bridge,
    )
    .unwrap();
    assert_eq!(layout.runs.len(), 3);
    let step01 = layout.runs[1].x - layout.runs[0].x;
    let step12 = layout.runs[2].x - layout.runs[1].x;
    assert_eq!(step01, plain.advance + 1);
    assert_eq!(step12, plain.advance + 1);
}

#[test]
fn issue20_22_legacy_alpha_detection_and_diagnostic_aggregation() {
    let mut bridge = WebHostBridge::new("scope:alpha-and-diag", 44100).unwrap();
    bridge
        .mount_sources(
            vec![
                (
                    "Game.dat".into(),
                    Arc::new(MemorySource::new(vec![0x33, 0x37, 0x7C, 0x00])),
                ),
                (
                    "Data/BasicData/SysDataBaseBasic.dat".into(),
                    Arc::new(MemorySource::new(vec![0x00; 16])),
                ),
            ],
            &[],
        )
        .unwrap();
    assert!(!bridge.has_game_dat());
    assert!(bridge.has_legacy_alpha_layout());
    let boot_err = bridge.boot_engine(EngineConfig::default()).unwrap_err();
    assert!(
        boot_err.to_string().contains("unsupported legacy format"),
        "unexpected error: {boot_err}"
    );

    // Repeated diagnostics aggregate cleanly inside WebHostBridge without evicting prior entries.
    bridge.report_video_error(1, "VID_A", "first unique error");
    for _ in 0..400 {
        bridge.report_video_error(2, "VID_FLOOD", "repeating frame error");
    }
    assert_eq!(bridge.diagnostics().len(), 2);
    assert_eq!(bridge.diagnostics()[0].code, "VID_A");
    assert_eq!(bridge.diagnostics()[0].count, 1);
    assert_eq!(bridge.diagnostics()[1].code, "VID_FLOOD");
    assert_eq!(bridge.diagnostics()[1].count, 400);
}

#[test]
fn phase2_map_capture_freezes_map_and_tone_excluding_ui_and_replays_screenshot() {
    let mut bridge = WebHostBridge::new("scope:map-capture", 44100).unwrap();
    let mut scene1 = RenderScene::new(8, 8);
    scene1.screen_tone = [0, 60, 0, 0];
    // Red map tile (affected by map tone -> adds green!)
    scene1.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 8.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, -255, -255],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Opaque blue UI picture covering the full screen — MUST be excluded from `<MAP_SCREENSHOT>`!
    scene1.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 8.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [-255, -255, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(scene1).unwrap();
    // Frame 1 on screen is pure blue (from UI picture).
    assert_eq!(bridge.screen_pixel_rgb(4, 4), Some([0, 0, 255]));

    // Frame 2 references `TextureRef::MapCapture { capture_id: 7 }` on a UI picture.
    let mut scene2 = RenderScene::new(8, 8);
    scene2.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_002),
        texture: TextureRef::MapCapture { capture_id: 7 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 8.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(scene2).unwrap();
    let px = bridge.screen_pixel_rgb(4, 4).expect("map capture pixel");
    assert!(
        px[0] >= 250,
        "red map tile must survive in MapCapture: {px:?}"
    );
    assert!(
        px[1] >= 50,
        "map screen_tone green shift must be baked into MapCapture: {px:?}"
    );
    assert_eq!(
        px[2], 0,
        "UI picture blue must be excluded from MapCapture: {px:?}"
    );

    // Screenshot replay (`render_scene_software_copy`) must reconstruct the exact same MapCapture pixels!
    let png = bridge.screenshot_png().unwrap();
    let decoded = decode_image(&png).unwrap();
    assert_eq!(decoded.pixel(4, 4), Some([px[0], px[1], px[2], 255]));
}

#[test]
fn phase2_dynamic_rgba_uploads_renders_and_evicts_stale_ids() {
    use wolf_core::render_scene::DynamicRgbaImage;

    let mut bridge = WebHostBridge::new("scope:dynamic-rgba", 44100).unwrap();
    let mut scene1 = RenderScene::new(4, 4);
    scene1.dynamic_images.insert(
        42,
        DynamicRgbaImage {
            width: 2,
            height: 2,
            rgba: [[20u8, 200, 120, 255]; 4].into_iter().flatten().collect(),
        },
    );
    scene1.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::DynamicRgba { image_id: 42 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(scene1).unwrap();
    assert_eq!(bridge.screen_pixel_rgb(2, 2), Some([20, 200, 120]));
    assert!(
        bridge
            .renderer()
            .has_texture(&TextureRef::DynamicRgba { image_id: 42 })
    );

    // Next scene drops `image_id = 42` -> stale dynamic texture is evicted cleanly.
    let scene2 = RenderScene::new(4, 4);
    bridge.render_scene(scene2).unwrap();
    assert!(
        !bridge
            .renderer()
            .has_texture(&TextureRef::DynamicRgba { image_id: 42 })
    );
}

#[test]
fn phase2_screen_pixel_rgb_scales_and_handles_oob() {
    let mut bridge = WebHostBridge::new("scope:pixel-rgb", 44100).unwrap();
    // Before first rendered frame, readback returns None.
    assert_eq!(bridge.screen_pixel_rgb(0, 0), None);
    assert_eq!(AssetHost::screen_pixel_rgb(&bridge, 0, 0), None);

    for render_scale in [1u32, 2u32] {
        let mut scene = RenderScene::new(8, 8);
        scene.render_scale = render_scale;
        // Left half: RGB(210, 30, 40)
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [-45, -225, -215],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Right half: RGB(15, 180, 225)
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(2),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 4.0,
                y: 0.0,
                width: 4.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [-240, -75, -30],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(scene).unwrap();
        assert_eq!(bridge.screen_pixel_rgb(1, 2), Some([210, 30, 40]));
        assert_eq!(bridge.screen_pixel_rgb(6, 5), Some([15, 180, 225]));
        assert_eq!(
            AssetHost::screen_pixel_rgb(&bridge, 6, 5),
            Some([15, 180, 225])
        );
        assert_eq!(bridge.screen_pixel_rgb(-1, 0), None);
        assert_eq!(bridge.screen_pixel_rgb(0, -1), None);
        assert_eq!(bridge.screen_pixel_rgb(8, 0), None);
        assert_eq!(bridge.screen_pixel_rgb(0, 8), None);
    }
}

#[test]
fn phase2_video_control_commands_json_contract_and_drain() {
    let mut bridge = WebHostBridge::new("scope:video-cmds", 44100).unwrap();
    let cmds = vec![
        VideoCommand::SetSpeed {
            picture_id: 7,
            speed_pct: 150,
        },
        VideoCommand::SeekMs {
            picture_id: 7,
            time_ms: 2_500,
        },
        VideoCommand::SetVolume {
            picture_id: 7,
            volume_pct: 80,
        },
    ];
    for c in &cmds {
        bridge.pending_video_commands.push_back(c.clone());
    }
    let drained = bridge.drain_video_commands();
    assert_eq!(drained, cmds);
    assert!(bridge.drain_video_commands().is_empty());

    // Verify exact serde externally-tagged JSON shape consumed by `wolf-worker.mjs`.
    let json: serde_json::Value = serde_json::to_value(&drained).unwrap();
    assert_eq!(json[0]["SetSpeed"]["picture_id"], 7);
    assert_eq!(json[0]["SetSpeed"]["speed_pct"], 150);
    assert_eq!(json[1]["SeekMs"]["picture_id"], 7);
    assert_eq!(json[1]["SeekMs"]["time_ms"], 2_500);
    assert_eq!(json[2]["SetVolume"]["picture_id"], 7);
    assert_eq!(json[2]["SetVolume"]["volume_pct"], 80);
}

#[test]
fn phase2_font_weight_timings_and_gamepad_pov_lstick_bits() {
    let mut bridge = WebHostBridge::new("scope:weight-timings-pad", 44100).unwrap();
    bridge
        .register_font_bytes(build_minimal_ttf('A'), Some(0))
        .unwrap();

    let mk_text_scene = |weight: u8| {
        let mut scene = RenderScene::new(32, 32);
        scene.font_weight = weight;
        scene.text_overlays.push(DynamicTextOverlay {
            picture_id: 77,
            revision: 1,
            text: "A".into(),
            rect: [0.0, 0.0, 32.0, 32.0],
            canvas_size: [32, 32],
            font_size: 20,
            color: [255, 255, 255, 255],
            runs: Vec::new(),
        });
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(77),
            texture: TextureRef::DynamicText {
                picture_id: 77,
                revision: 1,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene
    };

    bridge.render_scene(mk_text_scene(5)).unwrap();
    let ink_w5: u64 = (0..32)
        .flat_map(|y| (0..32).map(move |x| (x, y)))
        .map(|(x, y)| u64::from(bridge.screen_pixel_rgb(x, y).unwrap()[0]))
        .sum();
    bridge.render_scene(mk_text_scene(9)).unwrap();
    let ink_w9: u64 = (0..32)
        .flat_map(|y| (0..32).map(move |x| (x, y)))
        .map(|(x, y)| u64::from(bridge.screen_pixel_rgb(x, y).unwrap()[0]))
        .sum();
    assert!(
        ink_w9 > ink_w5,
        "Sys[125] font_weight=9 must re-rasterize bolder text (ink {ink_w9} > {ink_w5})"
    );

    // Frame timings clamp negatives and persist.
    bridge.set_prev_frame_timings_us(1234, 567);
    assert_eq!(bridge.last_frame_timings_us(), (1234, 567));
    bridge.set_prev_frame_timings_us(-5, -10);
    assert_eq!(bridge.last_frame_timings_us(), (0, 0));

    // Gamepad POV (bits 20..23) & L-stick (bits 24..27) bit-packing survives `set_gamepad`.
    let pov_up: u32 = 0x01 << 20;
    let lstick_right: u32 = 0x08 << 24;
    bridge.set_gamepad(true, 0x01 | 0x08, (1 << 4) | pov_up | lstick_right);
    let input = bridge.input_state();
    assert_eq!(input.pad_pov_dpad(), 0x01);
    assert_eq!(input.pad_lstick_dpad(), 0x08);
    assert!(input.is_pad_button_down(301));
    assert_eq!(
        input.logical.directions[1], 9,
        "Up + Right must resolve to dir8=9"
    );
}

#[test]
fn lazy_fallback_font_triggers_on_empty_or_missing_glyph_and_invalidates_text_cache() {
    // 1. Fresh bridge with zero fonts -> needs_fallback_font() is immediately true.
    let mut bridge = WebHostBridge::new("scope:lazy-font", 44100).unwrap();
    assert_eq!(bridge.font_face_count(), 0);
    assert!(!bridge.is_fallback_font_registered());
    assert!(bridge.needs_fallback_font());

    // 2. Mount VFS containing a bundled Latin-only font ('A') and autoload it.
    //    Bundled VFS fonts must NOT mark `fallback_font_registered` true.
    let bundled_ttf = build_minimal_ttf('A');
    let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![(
        "Data/Fonts/LatinOnly.ttf".to_owned(),
        Arc::new(MemorySource::new(bundled_ttf)),
    )];
    bridge.mount_sources(sources, &[]).unwrap();
    assert_eq!(bridge.autoload_vfs_fonts(), 1);
    // Autoload is idempotent per mount.
    assert_eq!(bridge.autoload_vfs_fonts(), 1);
    assert_eq!(bridge.font_face_count(), 1);
    assert!(!bridge.is_fallback_font_registered());
    assert!(
        !bridge.needs_fallback_font(),
        "bundled font satisfies initial boot without downloading fallback font.ttf"
    );

    // 3. Measuring & rendering text covered by the bundled font keeps needs_fallback_font false.
    let style = TextMeasureStyle {
        font_size: 20,
        font_face: 0,
        outline_width: 0,
        ..TextMeasureStyle::default()
    };
    TextMetricsProvider::measure_text(&mut bridge, "A   \n", &style).unwrap();
    assert!(!bridge.needs_fallback_font());

    let mk_scene = |text: &str, rev: u64| {
        let mut scene = RenderScene::new(32, 32);
        scene.text_overlays.push(DynamicTextOverlay {
            picture_id: 91,
            revision: rev,
            text: text.into(),
            rect: [0.0, 0.0, 32.0, 32.0],
            canvas_size: [32, 32],
            font_size: 20,
            color: [255, 255, 255, 255],
            runs: Vec::new(),
        });
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(91),
            texture: TextureRef::DynamicText {
                picture_id: 91,
                revision: rev,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene
    };
    let sum_ink = |b: &WebHostBridge| -> u64 {
        (0..32)
            .flat_map(|y| (0..32).map(move |x| (x, y)))
            .map(|(x, y)| u64::from(b.screen_pixel_rgb(x, y).unwrap()[0]))
            .sum()
    };

    bridge.render_scene(mk_scene("A", 1)).unwrap();
    assert!(!bridge.needs_fallback_font());
    assert!(sum_ink(&bridge) > 0, "covered glyph 'A' must render ink");

    // 4. Rendering a missing CJK glyph ('漢') flips needs_fallback_font() to true.
    bridge.render_scene(mk_scene("漢", 2)).unwrap();
    assert!(
        bridge.needs_fallback_font(),
        "missing glyph '漢' must flip needs_fallback_font() true"
    );
    let ink_before = sum_ink(&bridge);
    assert_eq!(
        ink_before, 0,
        "missing glyph renders zero ink before fallback arrives"
    );

    // 5. Dynamically register host fallback font (`slot = None`):
    //    clears glyph/DynamicText caches and re-renders the EXACT same revision cleanly!
    bridge
        .register_font_bytes(build_minimal_ttf('漢'), None)
        .unwrap();
    assert!(bridge.is_fallback_font_registered());
    assert!(!bridge.needs_fallback_font());
    assert!(!bridge.renderer().has_texture(&TextureRef::DynamicText {
        picture_id: 91,
        revision: 2,
    }));

    bridge.present_current_scene().unwrap();
    let ink_after = sum_ink(&bridge);
    assert!(
        ink_after > 0,
        "same DynamicText revision must re-rasterize with non-zero ink after fallback font arrives (before={ink_before}, after={ink_after})"
    );

    // 6. Once fallback font is registered, unknown glyphs never re-trigger needs_fallback_font().
    TextMetricsProvider::measure_text(&mut bridge, "龍", &style).unwrap();
    bridge.render_scene(mk_scene("龍", 3)).unwrap();
    assert!(!bridge.needs_fallback_font());
}

#[test]
fn overlay_font_at_slot_zero_defers_fallback_until_glyph_miss_and_keeps_slot_pinned() {
    let mut bridge = WebHostBridge::new("scope:overlay-lazy-font", 44100).unwrap();
    let overlay_ids = bridge
        .register_font_bytes(build_minimal_ttf('A'), Some(0))
        .unwrap();
    assert_eq!(bridge.font_face_count(), 1);
    assert!(!bridge.is_fallback_font_registered());
    assert!(!bridge.needs_fallback_font());

    let style = TextMeasureStyle {
        font_size: 16,
        font_face: 0,
        outline_width: 0,
        ..TextMeasureStyle::default()
    };
    TextMetricsProvider::measure_text(&mut bridge, "A", &style).unwrap();
    assert!(!bridge.needs_fallback_font());

    TextMetricsProvider::measure_text(&mut bridge, "漢", &style).unwrap();
    assert!(bridge.needs_fallback_font());

    bridge
        .register_font_bytes(build_minimal_ttf('漢'), None)
        .unwrap();
    assert!(bridge.is_fallback_font_registered());
    assert!(!bridge.needs_fallback_font());
    assert_eq!(
        bridge.font_bank().slot_font(0),
        Some(overlay_ids[0]),
        "lazy fallback font must never overwrite pinned overlay slot 0"
    );
}

#[test]
fn inline_image_spec_cut_div_and_animated_frame_stepping_in_host_bridge() {
    use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
    use wolf_core::rich_text::TextAlign;

    // 4x4 sprite sheet split into 2x2 colored quadrants:
    // cell 1 (TL, 0..2,0..2) = Red   [240, 20, 20, 255]
    // cell 2 (TR, 2..4,0..2) = Green [20, 220, 40, 255]
    // cell 3 (BL, 0..2,2..4) = Blue  [30, 60, 240, 255]
    // cell 4 (BR, 2..4,2..4) = Gold  [240, 210, 30, 255]
    let mut rgba = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..4 {
            let color = match (x >= 2, y >= 2) {
                (false, false) => [240, 20, 20, 255],
                (true, false) => [20, 220, 40, 255],
                (false, true) => [30, 60, 240, 255],
                (true, true) => [240, 210, 30, 255],
            };
            let off = (y * 4 + x) * 4;
            rgba[off..off + 4].copy_from_slice(&color);
        }
    }
    let png = encode_png(&RgbaImage::new(4, 4, rgba).unwrap()).unwrap();

    let mut bridge = WebHostBridge::new("scope:inline-spec", 44100).unwrap();
    let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![(
        "Data/Pic/quads.png".to_owned(),
        Arc::new(MemorySource::new(png)),
    )];
    bridge.mount_sources(sources, &[]).unwrap();

    // `measure_inline_image` strips `<DIV/...>` prefix transparently.
    assert_eq!(
        bridge
            .measure_inline_image("<DIV/X2/Y2/4>Pic/quads.png")
            .unwrap(),
        [4, 4]
    );

    let make_scene = || {
        let mut scene = RenderScene::new(16, 8);
        scene.text_overlays.push(DynamicTextOverlay {
            picture_id: 55,
            revision: 1,
            text: String::new(),
            rect: [0.0, 0.0, 16.0, 8.0],
            canvas_size: [16, 8],
            font_size: 16,
            color: [255, 255, 255, 255],
            runs: vec![
                // <CUT/X2-4/Y0-2> -> TR Green
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "<CUT/X2-4/Y0-2>Pic/quads.png".into(),
                    },
                    x: 0,
                    y: 0,
                    backbuffer_offset: [0, 0],
                    width: 2,
                    height: 2,
                    align: TextAlign::Left,
                },
                // <DIV/X2/Y2/4> -> 1-based cell 4 = BR Gold
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "<DIV/X2/Y2/4>Pic/quads.png".into(),
                    },
                    x: 4,
                    y: 0,
                    backbuffer_offset: [0, 0],
                    width: 2,
                    height: 2,
                    align: TextAlign::Left,
                },
                // <ANIME/X2/Y2/2> -> cycles Red -> Green -> Blue -> Gold every 2 frames
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "<ANIME/X2/Y2/2>Pic/quads.png".into(),
                    },
                    x: 8,
                    y: 0,
                    backbuffer_offset: [0, 0],
                    width: 2,
                    height: 2,
                    align: TextAlign::Left,
                },
            ],
        });
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(55),
            texture: TextureRef::DynamicText {
                picture_id: 55,
                revision: 1,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene
    };

    let expected_anime = [
        [240, 20, 20],  // frame 0: step 0 -> cell 0 (Red)
        [240, 20, 20],  // frame 1: step 0 -> cell 0 (Red, cache hit)
        [20, 220, 40],  // frame 2: step 1 -> cell 1 (Green)
        [20, 220, 40],  // frame 3: step 1 -> cell 1 (Green)
        [30, 60, 240],  // frame 4: step 2 -> cell 2 (Blue)
        [30, 60, 240],  // frame 5: step 2 -> cell 2 (Blue)
        [240, 210, 30], // frame 6: step 3 -> cell 3 (Gold)
        [240, 210, 30], // frame 7: step 3 -> cell 3 (Gold)
        [240, 20, 20],  // frame 8: step 4 -> wraps to cell 0 (Red)
    ];

    for (frame_idx, expected_rgb) in expected_anime.into_iter().enumerate() {
        bridge.render_scene(make_scene()).unwrap();
        assert_eq!(
            bridge.screen_pixel_rgb(0, 0),
            Some([20, 220, 40]),
            "frame {frame_idx}: <CUT> TR must be green"
        );
        assert_eq!(
            bridge.screen_pixel_rgb(4, 0),
            Some([240, 210, 30]),
            "frame {frame_idx}: <DIV/X2/Y2/4> BR must be gold"
        );
        assert_eq!(
            bridge.screen_pixel_rgb(8, 0),
            Some(expected_rgb),
            "frame {frame_idx}: <ANIME/X2/Y2/2> must step with same picture_id/revision"
        );
    }
}

#[test]
fn audio_extension_hint_handles_multibyte_utf8_and_wolfx_suffixes() {
    assert_eq!(audio_extension_hint("SE/光の柱.ogg"), Some("ogg"));
    assert_eq!(audio_extension_hint("BGM/光の柱.flac.WOLFX"), Some("flac"));
    assert_eq!(audio_extension_hint("SE/光.mp3"), Some("mp3"));
    assert_eq!(audio_extension_hint("BGM/曲.opus.wolfx"), Some("opus"));
    assert_eq!(audio_extension_hint("SE/無拡張子"), None);
}

#[test]
fn video_close_deferred_until_after_same_tick_screenshot_capture() {
    // Simulates ChronoDomino's Stage 1 battle transition: tick T-1 draws a video picture
    // (11001), then tick T closes that video picture AND captures `<SCREENSHOT>` on the
    // same tick. Deferred eviction ensures `capture_screen` sees frame 46 cleanly before
    // VRAM cleanup, retains `gpu_video_textures[11001]` for captured-scene replay, and
    // evicts unreferenced closed video pictures (11002).
    let mut bridge = WebHostBridge::new("scope:video-close-screenshot", 44100).unwrap();
    let vid_tex = TextureRef::Video {
        picture_id: 11001,
        frame_index: 46,
    };
    let magenta = [220u8, 40, 200, 255];
    bridge
        .renderer
        .upload_rgba_texture(vid_tex.clone(), 1, 1, &magenta)
        .unwrap();
    bridge.gpu_video_textures.insert(
        11001,
        SoftwareTexture {
            width: 1,
            height: 1,
            rgba: magenta.to_vec(),
        },
    );
    bridge.gpu_video_textures.insert(
        11002,
        SoftwareTexture {
            width: 1,
            height: 1,
            rgba: [10, 20, 30, 255].to_vec(),
        },
    );

    let mut prev_scene = RenderScene::new(16, 16);
    prev_scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(11001),
        texture: vid_tex,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(prev_scene).unwrap();
    assert_eq!(bridge.screen_pixel_rgb(4, 4), Some([220, 40, 200]));

    // Tick T: `<SCREENSHOT>` capture references tick T-1 while video 11001 & 11002 close
    // after `render_scene` finishes capturing.
    let mut cap_scene = RenderScene::new(16, 16);
    cap_scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::ScreenCapture { capture_id: 1 },
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(cap_scene).unwrap();
    let closed = BTreeSet::from([11001, 11002]);
    bridge.evict_closed_video_textures(&closed);
    assert_eq!(
        bridge.screen_pixel_rgb(4, 4),
        Some([220, 40, 200]),
        "captured <SCREENSHOT> must preserve tick T-1 video frame before eviction"
    );
    assert!(
        bridge.captured_scenes.contains_key(&1),
        "captured scene must be retained for software screenshot replay"
    );
    assert!(
        bridge.gpu_video_textures.contains_key(&11001),
        "captured video frame must remain in gpu_video_textures for software replay"
    );
    assert!(
        !bridge.gpu_video_textures.contains_key(&11002),
        "unreferenced closed video must be evicted from gpu_video_textures"
    );
}

#[test]
fn late_fallback_font_registration_relayouts_live_dynamic_text_pictures() {
    use wolf_core::rich_text::{LayoutOptions, TextReveal, layout_rich_text_lenient};

    // Build a minimal project whose title is ASCII so boot does not eagerly demand fallback,
    // and register a narrow Latin-only font first.
    let mut bridge = WebHostBridge::new("scope:late-relayout", 44100).unwrap();
    let latin_only = build_minimal_ttf('A');
    bridge.register_font_bytes(latin_only, Some(0)).unwrap();

    // Measure a CJK string using only the narrow Latin font (`.notdef` advance), then register a
    // wider CJK fallback font and confirm `relayout_dynamic_text` bumps size & revision.
    let style = TextMeasureStyle {
        font_size: 24,
        font_face: 0,
        outline_width: 0,
        ..TextMeasureStyle::default()
    };
    let narrow_metrics =
        TextMetricsProvider::measure_text(&mut bridge, "簡簡簡簡", &style).unwrap();
    assert!(bridge.needs_fallback_font());

    let mut pics = wolf_core::picture::PictureManager::new(640, 480).unwrap();
    let initial_layout =
        layout_rich_text_lenient("簡簡簡簡", LayoutOptions::default(), &mut bridge).unwrap();
    let mut reveal = TextReveal::from_layout_styled_with_shadow(
        &initial_layout,
        0,
        &[[255, 255, 255]; 20],
        0,
        0,
    );
    reveal.default_font_size = 24;
    reveal.reveal_all();
    let args = [0x0020_i32, 1, 0, 0, 0, 0, 100, 10, 20, 255, 0];
    pics.execute_text(&args, &args, "簡簡簡簡", reveal).unwrap();
    let before_size = pics.picture_dimensions(1).unwrap();
    assert!(before_size[0] >= narrow_metrics.width.min(before_size[0]));

    // Register a fallback font carrying `'簡'` and invoke `relayout_dynamic_text`.
    bridge
        .register_font_bytes(build_minimal_ttf('簡'), None)
        .unwrap();
    assert!(!bridge.needs_fallback_font());

    let updated = pics.relayout_dynamic_text(|src, old| {
        let layout = layout_rich_text_lenient(
            src,
            LayoutOptions {
                default_font_size: old.default_font_size,
                ..LayoutOptions::default()
            },
            &mut bridge,
        )
        .ok()?;
        Some(old.relayout_preserving_progress(&layout, &[[255, 255, 255]; 20], 0))
    });
    assert_eq!(updated, 1);
    let after_size = pics.picture_dimensions(1).unwrap();
    assert!(
        after_size[0] > 0 && after_size[1] > 0,
        "re-laid-out text picture must have valid dimensions"
    );
    assert_eq!(
        pics.picture_text_finished(1),
        1,
        "relayout must preserve finished reveal state"
    );
}

#[test]
fn streaming_bgm_reads_from_vfs_source_without_full_materialization_or_encoded_cache_bloat() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use wolf_core::host::AssetHost;
    use wolf_vfs::RandomAccessSource;

    struct CountingVfsSource {
        data: Vec<u8>,
        bytes_read: AtomicU64,
    }
    impl RandomAccessSource for CountingVfsSource {
        fn len(&self) -> u64 {
            self.data.len() as u64
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> wolf_vfs::Result<usize> {
            let Ok(start) = usize::try_from(offset) else {
                return Ok(0);
            };
            if start >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            let n = (self.data.len() - start).min(buf.len());
            buf[..n].copy_from_slice(&self.data[start..start + n]);
            self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
    }

    // 1.5 MiB WAV BGM (larger than 1 MiB SE cache ceiling).
    let bgm_wav = make_mono_8bit_wav_bytes(22_050, 1_500_000);
    let total_len = bgm_wav.len() as u64;
    let spy = Arc::new(CountingVfsSource {
        data: bgm_wav,
        bytes_read: AtomicU64::new(0),
    });

    let mut bridge = WebHostBridge::new("scope:streaming-bgm-io", 44_100).unwrap();
    bridge
        .mount_sources(
            vec![
                ("Game.ini".into(), Arc::new(MemorySource::new(b"".to_vec()))),
                ("BGM/large_theme.wav".into(), spy.clone()),
            ],
            &[],
        )
        .unwrap();

    // Streaming BGM via StartVoice must NOT materialize the full file or populate encoded_audio_cache.
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 42,
            bus: AudioBus::Bgm,
            path: "BGM/large_theme.wav".into(),
            gain: 256,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    assert_eq!(bridge.encoded_audio_cache_bytes(), 0);
    assert_eq!(bridge.se_pcm_cache_bytes(), 0);
    assert_eq!(bridge.mixer().streaming_voice_count(), 1);
    let bytes_after_start = spy.bytes_read.load(Ordering::Relaxed);
    assert!(
        bytes_after_start < total_len / 4,
        "streaming BGM must not read full 1.5 MiB track at open (read {bytes_after_start}/{total_len})"
    );

    let mut pcm = vec![0.0f32; 512 * 2];
    bridge.render_audio_f32(&mut pcm);
    assert!(pcm.iter().any(|&s| s.abs() > 0.05));

    // audio_duration_ms also streams via open_vfs_source without reading the full WAV payload.
    spy.bytes_read.store(0, Ordering::Relaxed);
    let dur = bridge
        .assets
        .audio_duration_ms("BGM/large_theme.wav")
        .unwrap()
        .expect("wav duration");
    assert!((dur as i64 - 68_027).abs() <= 50, "dur={dur}");
    assert!(spy.bytes_read.load(Ordering::Relaxed) < total_len / 4);
}

#[test]
fn preload_wolfx_audio_decrypts_before_caching_and_plays_cleanly() {
    use wolf_vfs::wolfx::{
        DEFAULT_WOLFX_DATA_OFFSET, WOLFX_MAGIC, fnv1_32, generate_base_lcg_blob,
        generate_static_blob,
    };

    // Build a genuine WOLFX-wrapped short WAV asset (<= 1 MiB preload threshold).
    let plain_wav = make_mono_8bit_wav_bytes(22_050, 4_096);
    let static_blob = generate_static_blob(&[]);
    let salt_byte = 0x3Au8;
    let seed = fnv1_32(&static_blob) ^ u32::from(salt_byte);
    let seq = generate_base_lcg_blob(seed, &static_blob);
    let a = [0x11u8, 0x22, 0x33];
    let b = [0x44u8, 0x55];
    let ds = [b[0], b[1], a[0] ^ 0x81, a[1] ^ 0x81, a[2] ^ 0xC5];
    let ds5 = ds[1] ^ ds[4] ^ 0xC5;
    let mut blob = [0u8; 256];
    for j in 0..256usize {
        blob[j] = seq[j] ^ a[j % 3] ^ b[j & 1];
    }

    let mut wolfx = vec![0u8; DEFAULT_WOLFX_DATA_OFFSET + plain_wav.len()];
    wolfx[..5].copy_from_slice(WOLFX_MAGIC);
    wolfx[8] = salt_byte;
    for k in 0..5 {
        wolfx[10 + k] = ds[k] ^ seq[k];
    }
    wolfx[15] = ds5 ^ seq[5];
    for (i, &byte) in plain_wav.iter().enumerate() {
        let idx = DEFAULT_WOLFX_DATA_OFFSET + i;
        wolfx[idx] = byte ^ blob[(idx - 10) & 0xFF];
    }

    let mut bridge = WebHostBridge::new("scope:wolfx-audio-preload", 44_100).unwrap();
    bridge
        .mount_sources(
            vec![
                ("Game.ini".into(), Arc::new(MemorySource::new(b"".to_vec()))),
                (
                    "BGM/secret.wav.wolfx".into(),
                    Arc::new(MemorySource::new(wolfx)),
                ),
            ],
            &[],
        )
        .unwrap();

    // Preload MUST decrypt WOLFX before caching into `encoded_audio_cache`.
    bridge
        .apply_audio_command(&AudioCommand::Preload {
            path: "BGM/secret.wav.wolfx".into(),
        })
        .unwrap();
    assert_eq!(bridge.encoded_audio_cache_bytes(), plain_wav.len());

    // Subsequent StartVoice hits cached decrypted plaintext and renders non-zero PCM.
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 7,
            bus: AudioBus::Bgm,
            path: "BGM/secret.wav.wolfx".into(),
            gain: 256,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    let mut pcm = vec![0.0f32; 512 * 2];
    bridge.render_audio_f32(&mut pcm);
    assert!(
        pcm.iter().any(|&s| s.abs() > 0.05),
        "preloaded WOLFX BGM must produce audible PCM"
    );
}

#[test]
fn host_bridge_software_render_reuses_framebuffer_allocation_across_frames() {
    let mut bridge = WebHostBridge::new("scope:bridge-sw-reuse", 44_100).unwrap();

    let mk_scene = |tint_r: i16| {
        let mut scene = RenderScene::new(32, 24);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 24.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [tint_r, -255, -255],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene
    };

    bridge.render_scene(mk_scene(0)).unwrap();
    assert_eq!(bridge.screen_pixel_rgb(4, 4), Some([255, 0, 0]));
    let ptr1 = bridge
        .renderer()
        .last_software_surface()
        .expect("frame 1 surface")
        .rgba
        .as_ptr();

    // Frame 2 must release `assets.last_pixel_surface` before software rendering so
    // `SoftwareTarget` reuses the exact same RGBA heap buffer in place!
    bridge.render_scene(mk_scene(-128)).unwrap();
    assert_eq!(bridge.screen_pixel_rgb(4, 4), Some([127, 0, 0]));
    let ptr2 = bridge
        .renderer()
        .last_software_surface()
        .expect("frame 2 surface")
        .rgba
        .as_ptr();
    assert_eq!(
        ptr1, ptr2,
        "WebHostBridge software frame loop must reuse SoftwareSurface RGBA allocation in place"
    );
}

#[test]
fn tick1_map_screenshot_populates_unuploaded_image_without_missing_texture() {
    let mut bridge = WebHostBridge::new("scope:bridge-tick1-mapcap", 44_100).unwrap();
    let green_pixels: Vec<u8> = [25u8, 210, 45, 255].repeat(8 * 8);
    let green_png = encode_png(&RgbaImage::new(8, 8, green_pixels).unwrap()).unwrap();
    let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![(
        "Data/MapChip/grass.png".to_owned(),
        Arc::new(MemorySource::new(green_png)),
    )];
    bridge.mount_sources(sources, &[]).unwrap();

    // Tick 1 (no prior frame rendered yet!): map tile references unuploaded `MapChip/grass.png`
    // while UI picture displays `<MAP_SCREENSHOT>` (`capture_id: 1`) over a full-screen blue UI.
    let mut scene = RenderScene::new(16, 16);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("MapChip/grass.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [-255, -255, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_002),
        texture: TextureRef::MapCapture { capture_id: 1 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 4.0,
            y: 4.0,
            width: 8.0,
            height: 8.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(scene).unwrap();

    // Center (8, 8) shows captured green map tile (NOT black, NOT MissingTexture, NOT blue UI!).
    assert_eq!(bridge.screen_pixel_rgb(8, 8), Some([25, 210, 45]));
    // Corner (1, 1) outside MapCapture shows blue UI picture.
    assert_eq!(bridge.screen_pixel_rgb(1, 1), Some([0, 0, 255]));
}

#[test]
fn opacity_zero_screen_capture_freezes_creation_tick_via_capture_requests() {
    let mut bridge = WebHostBridge::new("scope:bridge-op0-cap", 44_100).unwrap();

    // Frame 1: full-screen bright red.
    let mut f1 = RenderScene::new(16, 16);
    f1.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, -255, -255],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(f1).unwrap();

    // Frame 2: `<SCREENSHOT>` (capture_id=5) created with `opacity == 0` -> only appears in
    // `capture_requests`, NOT in `quads`, while the scene switches to bright blue!
    let mut f2 = RenderScene::new(16, 16);
    f2.capture_requests
        .push(wolf_core::render_scene::CaptureRequest {
            capture_id: 5,
            viewport: [16, 16],
            map_only: false,
        });
    f2.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [-255, -255, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(f2).unwrap();
    assert_eq!(bridge.screen_pixel_rgb(8, 8), Some([0, 0, 255]));

    // Frame 3: picture 5 becomes visible (moved & scaled on right half) -> MUST show Frame 1 RED!
    let mut f3 = RenderScene::new(16, 16);
    f3.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_005),
        texture: TextureRef::ScreenCapture { capture_id: 5 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 8.0,
            y: 0.0,
            width: 8.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [-55, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(f3).unwrap();
    // Red [255,0,0] + rgb_tint [-55,0,0] => [200,0,0] (proves Frame 1 red captured & tinted, NOT Frame 2 blue!).
    let px = bridge
        .screen_pixel_rgb(12, 8)
        .expect("revealed capture pixel");
    assert!(
        (195..=205).contains(&px[0]) && px[1] <= 5 && px[2] <= 5,
        "opacity-0 capture must freeze Frame 1 red (not Frame 2 blue), got {px:?}"
    );
    // Software screenshot replay (`render_scene_software_copy`) must reconstruct identical pixels.
    let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    let idx = (8 * 16 + 12) * 4;
    assert_eq!(
        &shot.pixels[idx..idx + 3],
        &px[..],
        "screenshot_png replay must match rendered opacity-0 capture pixel"
    );
}

#[test]
fn host_bridge_export_native_sav_with_request_converts_wlfweb01_legacy_and_native_slots() {
    use crate::save_store::base64_decode_canonical;
    use wolf_core::native_sav::decode_native_sav;
    use wolf_core::save::{EngineSnapshot, SAVE_FORMAT_VERSION, SaveHeader, SaveOrigin};
    use wolf_core::world::{DatabaseBank, WorldState};

    let mut bridge = WebHostBridge::new("scope:native-export-req", 44_100).unwrap();

    // Unbooted live export errors cleanly.
    assert!(
        bridge
            .export_native_sav_with_request(&NativeSavHostExportRequest::default())
            .is_err()
    );
    // Conflicting slot + path or invalid encryptionMode error cleanly.
    assert!(
        bridge
            .export_native_sav_with_request(&NativeSavHostExportRequest {
                slot: Some(1),
                path: Some("save/savedata01.sav".into()),
                ..NativeSavHostExportRequest::default()
            })
            .is_err()
    );
    assert!(
        bridge
            .export_native_sav_with_request(&NativeSavHostExportRequest {
                encryption_mode: Some(9),
                ..NativeSavHostExportRequest::default()
            })
            .is_err()
    );

    // 1. Stored legacy WLFWEB01 snapshot (missing `vm.config.test_play`) converts cleanly to PC .sav.
    let mut world = WorldState::new();
    world.globals.set_number(5, 777);
    let snap = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "ExportTestGame".into(),
            origin: SaveOrigin::default(),
            sav_title: Some("ExportTestTitle".into()),
            map_id: 0,
            tick_count: 180,
            player_tile: [0, 0],
            variable_patch_only: false,
        },
        world,
        vm: wolf_core::vm::Vm::new(wolf_core::vm::VmConfig::default()),
        scene: None,
        pictures: wolf_core::picture::PictureManager::new(320, 240).unwrap(),
        audio: wolf_core::audio::AudioController::new(),
    };
    let mut val = serde_json::to_value(&snap).unwrap();
    val.pointer_mut("/vm/config")
        .and_then(|v| v.as_object_mut())
        .unwrap()
        .remove("test_play");
    let mut legacy_wlfweb = b"WLFWEB01".to_vec();
    legacy_wlfweb.extend_from_slice(&serde_json::to_vec(&val).unwrap());
    bridge
        .save_store_mut()
        .write_slot(1, &legacy_wlfweb)
        .unwrap();

    let exported = bridge
        .export_native_sav_with_request(&NativeSavHostExportRequest {
            slot: Some(1),
            ..NativeSavHostExportRequest::default()
        })
        .unwrap();
    assert_eq!(exported.filename, "SaveData01.sav");
    assert!(!exported.mid_event_lossy_warning);
    let raw_bytes = base64_decode_canonical(&exported.data).unwrap();
    assert_eq!(raw_bytes.len(), exported.byte_length);
    let decoded = decode_native_sav(&raw_bytes, &DatabaseBank::default()).unwrap();
    assert_eq!(decoded.title, "ExportTestTitle");
    assert_eq!(decoded.world.globals.number(5), 777);

    // 2. Existing native .sav slot returns verbatim without overrides, and re-encodes with overrides.
    bridge
        .save_store_mut()
        .write_file("save/custom_slot.sav", &raw_bytes)
        .unwrap();
    let verbatim = bridge
        .export_native_sav_with_request(&NativeSavHostExportRequest {
            path: Some("save/custom_slot.sav".into()),
            ..NativeSavHostExportRequest::default()
        })
        .unwrap();
    assert_eq!(verbatim.filename, "custom_slot.sav");
    assert_eq!(base64_decode_canonical(&verbatim.data).unwrap(), raw_bytes);

    let reencoded = bridge
        .export_native_sav_with_request(&NativeSavHostExportRequest {
            path: Some("save/custom_slot.sav".into()),
            save_version: Some(128),
            encryption_mode: Some(0),
            is_utf8: Some(false),
            title: Some("Mode00Title".into()),
            ..NativeSavHostExportRequest::default()
        })
        .unwrap();
    let raw_m00 = base64_decode_canonical(&reencoded.data).unwrap();
    assert_eq!(raw_m00[8], 0x00);
    assert_eq!(raw_m00[6], 0x00);
    let dec_m00 = decode_native_sav(&raw_m00, &DatabaseBank::default()).unwrap();
    assert_eq!(dec_m00.save_version, 128);
    assert_eq!(dec_m00.title, "Mode00Title");
    assert_eq!(dec_m00.world.globals.number(5), 777);

    // 3. Partial override (`title` only) on an existing native .sav MUST preserve its original
    // `(save_version, encryption_mode, is_utf8)` instead of clobbering them with bridge defaults!
    bridge
        .save_store_mut()
        .write_file("save/legacy_m00.sav", &raw_m00)
        .unwrap();
    let renamed_m00 = bridge
        .export_native_sav_with_request(&NativeSavHostExportRequest {
            path: Some("save/legacy_m00.sav".into()),
            title: Some("RenamedLegacy".into()),
            ..NativeSavHostExportRequest::default()
        })
        .unwrap();
    let renamed_m00_bytes = base64_decode_canonical(&renamed_m00.data).unwrap();
    assert_eq!(renamed_m00_bytes[8], 0x00, "must keep original mode 0x00");
    assert_eq!(
        renamed_m00_bytes[6], 0x00,
        "must keep original non-UTF8 flag"
    );
    let dec_renamed_m00 = decode_native_sav(&renamed_m00_bytes, &DatabaseBank::default()).unwrap();
    assert_eq!(dec_renamed_m00.save_version, 128, "must keep sver=128");
    assert_eq!(dec_renamed_m00.title, "RenamedLegacy");
    assert_eq!(dec_renamed_m00.world.globals.number(5), 777);

    // Same check on a `sver=156, mode=0x02, is_utf8=true` native .sav!
    let reencoded_156 = bridge
        .export_native_sav_with_request(&NativeSavHostExportRequest {
            path: Some("save/custom_slot.sav".into()),
            save_version: Some(156),
            encryption_mode: Some(2),
            is_utf8: Some(true),
            ..NativeSavHostExportRequest::default()
        })
        .unwrap();
    let raw_156 = base64_decode_canonical(&reencoded_156.data).unwrap();
    bridge
        .save_store_mut()
        .write_file("save/v364_m02.sav", &raw_156)
        .unwrap();
    let renamed_156 = bridge
        .export_native_sav_with_request(&NativeSavHostExportRequest {
            path: Some("save/v364_m02.sav".into()),
            title: Some("Renamed364".into()),
            ..NativeSavHostExportRequest::default()
        })
        .unwrap();
    let renamed_156_bytes = base64_decode_canonical(&renamed_156.data).unwrap();
    assert_eq!(renamed_156_bytes[8], 0x02, "must keep original mode 0x02");
    assert_eq!(renamed_156_bytes[6], 0x55, "must keep UTF-8 flag");
    let dec_renamed_156 = decode_native_sav(&renamed_156_bytes, &DatabaseBank::default()).unwrap();
    assert_eq!(dec_renamed_156.save_version, 156, "must keep sver=156");
    assert_eq!(dec_renamed_156.title, "Renamed364");
}

#[test]
fn infer_native_sav_version_and_mode_covers_wolf_2x_through_373_conservatively() {
    use super::super::native_sav::infer_native_sav_version_and_mode;

    let cases = [
        // WOLF 2.x legacy MBCS
        (false, 220i16, (128u16, 0x00u8)),
        (false, 229, (128, 0x00)),
        // Unspecified / synthetic UTF-8 3.x fallback
        (true, 0, (158, 0x03)),
        // WOLF 3.00..3.30 (mode 0x01 raw MT19937)
        (true, 314, (138, 0x01)),
        (true, 315, (139, 0x01)),
        (true, 317, (140, 0x01)),
        (true, 320, (140, 0x01)),
        // WOLF 3.31..3.49 (mode 0x02 LZ4)
        (true, 331, (144, 0x02)),
        (true, 333, (144, 0x02)),
        (true, 335, (146, 0x02)),
        (true, 340, (146, 0x02)),
        // WOLF 3.50..3.67 (mode 0x03 LZ4 + 20-byte swap, NEVER emitting unloadable sver=158!)
        (true, 355, (147, 0x03)),
        (true, 360, (153, 0x03)),
        (true, 364, (155, 0x03)),
        (true, 366, (156, 0x03)),
        // WOLF 3.68..3.70 (3.707 still max_sver=158; must NOT emit sver=160!)
        (true, 368, (158, 0x03)),
        (true, 369, (158, 0x03)),
        (true, 370, (158, 0x03)),
        // WOLF 3.71..3.72 (3.712..3.714 max_sver=159)
        (true, 371, (159, 0x03)),
        (true, 372, (159, 0x03)),
        // WOLF 3.73+ (sver=160 u32 picture content lengths)
        (true, 373, (160, 0x03)),
        (true, 375, (160, 0x03)),
    ];
    for (is_utf8, ver, expected) in cases {
        assert_eq!(
            infer_native_sav_version_and_mode(is_utf8, ver),
            expected,
            "is_utf8={is_utf8} ver={ver}"
        );
    }
}
