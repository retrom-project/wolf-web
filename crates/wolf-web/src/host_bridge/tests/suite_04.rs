use super::*;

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

#[test]
fn undecoded_video_overlay_uses_transparent_placeholder_until_first_frame_arrives() {
    // Regression: decorative overlay MP4s (e.g. water shimmer drawn above the title screen) that
    // fail `<video>` decode or have not produced frame 0 yet must upload transparent `[0, 0, 0, 0]`
    // rather than opaque black `[0, 0, 0, 255]`, so background art remains visible across Normal,
    // Add, and Multiply blends until a real decoded frame arrives.
    for blend in [BlendMode::Normal, BlendMode::Add, BlendMode::Multiply] {
        let mut bridge = WebHostBridge::new("scope:undecoded-video-transparent", 44100).unwrap();
        let bg_color = [40u8, 120, 240, 255];
        let mut scene = RenderScene::new(16, 16);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::SolidWhite,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 16.0,
            },
            uv: UvRect::FULL,
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [
                i16::from(bg_color[0]) - 255,
                i16::from(bg_color[1]) - 255,
                i16::from(bg_color[2]) - 255,
            ],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(801),
            texture: TextureRef::Video {
                picture_id: 801,
                frame_index: 0,
            },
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
            blend,
            masked: false,
        });

        bridge.render_scene(scene.clone()).unwrap();
        assert_eq!(
            bridge.screen_pixel_rgb(8, 8),
            Some([bg_color[0], bg_color[1], bg_color[2]]),
            "undecoded video overlay with {blend:?} must stay transparent in pixel readout"
        );
        let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
        assert_eq!(
            shot.pixel(8, 8),
            Some(bg_color),
            "undecoded video overlay with {blend:?} must stay transparent and never black out scene"
        );

        // Once a real video frame is uploaded (Normal blend), it replaces the transparent placeholder.
        if blend == BlendMode::Normal {
            let green = [20u8, 220, 40, 255];
            bridge
                .renderer
                .upload_rgba_texture(
                    TextureRef::Video {
                        picture_id: 801,
                        frame_index: 1,
                    },
                    1,
                    1,
                    &green,
                )
                .unwrap();
            scene.quads[1].texture = TextureRef::Video {
                picture_id: 801,
                frame_index: 1,
            };
            bridge.render_scene(scene).unwrap();
            let shot2 = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
            assert_eq!(
                shot2.pixel(8, 8),
                Some(green),
                "decoded video frame must render once uploaded"
            );
        }
    }
}

#[test]
fn report_video_error_evicts_pre_error_opaque_black_frame_and_restores_transparent_fallback() {
    // Regression (ANGLE EGL): Chromium `<video>` may fire `loadeddata` with a solid opaque-black
    // `[0, 0, 0, 255]` frame before `onerror` (`PIPELINE_ERROR_DECODE`). `report_video_error` must
    // evict the stale texture from both the renderer and `gpu_video_textures` so the next render
    // pass restores the transparent `[0, 0, 0, 0]` placeholder and background artwork stays visible.
    let mut bridge = WebHostBridge::new("scope:video-error-evict", 44100).unwrap();
    let bg_color = [40u8, 120, 240, 255];
    let opaque_black = [0u8, 0, 0, 255];
    let mut scene = RenderScene::new(16, 16);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::SolidWhite,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [
            i16::from(bg_color[0]) - 255,
            i16::from(bg_color[1]) - 255,
            i16::from(bg_color[2]) - 255,
        ],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(801),
        texture: TextureRef::Video {
            picture_id: 801,
            frame_index: 1,
        },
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

    // Simulate Chromium uploading a solid opaque black frame on `loadeddata` before `onerror`.
    bridge
        .seed_video_texture_for_test(801, 1, 1, 1, &opaque_black)
        .unwrap();
    bridge.render_scene(scene.clone()).unwrap();
    assert_eq!(bridge.screen_pixel_rgb(8, 8), Some([0, 0, 0]));

    // Non-decode audio routing warning keeps existing video texture intact.
    bridge.report_video_error(801, "VIDEO_AUDIO_ROUTE_ERROR", "audio route failed");
    bridge.render_scene(scene.clone()).unwrap();
    assert_eq!(bridge.screen_pixel_rgb(8, 8), Some([0, 0, 0]));

    // Decode failure evicts the stale black frame so transparent placeholder restores background!
    bridge.report_video_error(801, "UNSUPPORTED_VIDEO_CODEC", "PIPELINE_ERROR_DECODE");
    assert!(!bridge.gpu_video_textures.contains_key(&801));
    bridge.render_scene(scene).unwrap();
    assert_eq!(
        bridge.screen_pixel_rgb(8, 8),
        Some([bg_color[0], bg_color[1], bg_color[2]]),
        "pixel readout must show restored background after video decode error eviction"
    );
    let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(
        shot.pixel(8, 8),
        Some(bg_color),
        "screenshot must show restored background after video decode error eviction"
    );
}

#[test]
fn host_bridge_set_text_encoding_parses_aliases_rejects_invalid_and_applies_to_boot() {
    use wolf_data::TextEncoding;

    let mut bridge = WebHostBridge::new("scope:text-encoding", 22_050).unwrap();
    assert_eq!(bridge.text_encoding(), TextEncoding::Auto);

    for (raw, expected) in [
        ("", TextEncoding::Auto),
        ("auto", TextEncoding::Auto),
        ("UTF8", TextEncoding::Utf8),
        ("utf-8", TextEncoding::Utf8),
        ("cp932", TextEncoding::Cp932),
        ("SJIS", TextEncoding::Cp932),
        ("shift-jis", TextEncoding::Cp932),
        ("shift_jis", TextEncoding::Cp932),
        ("gbk", TextEncoding::Gbk),
        ("Big5", TextEncoding::Big5),
        ("cp1252", TextEncoding::Cp1252),
        ("windows-1252", TextEncoding::Cp1252),
    ] {
        bridge.set_text_encoding(raw).expect(raw);
        assert_eq!(bridge.text_encoding(), expected, "raw={raw}");
    }
    let err = bridge.set_text_encoding("latin9").unwrap_err();
    assert!(matches!(err, WebHostError::InvalidConfig(_)), "err={err:?}");

    // Patch synthetic Game.dat to non-UTF-8 (`0x00`) with ambiguous CJK bytes `0xBA 0xBA 0xD7 0xD6`
    // (GBK "汉字" vs CP932 "ｺｺﾗﾖ") and verify set_text_encoding survives mount_sources() into boot.
    let make_legacy_package = || {
        let mut game_dat = suite_02::build_runtime_font_game_dat();
        game_dat[9] = 0x00;
        let pos = game_dat
            .windows(4)
            .position(|w| w == b"Runt")
            .expect("locate title prefix");
        game_dat[pos..pos + 4].copy_from_slice(&[0xBA, 0xBA, 0xD7, 0xD6]);
        let mut pkg = suite_02::build_runtime_font_override_package();
        for (path, src) in &mut pkg {
            if path == "Data/BasicData/Game.dat" {
                *src = Arc::new(MemorySource::new(game_dat.clone()));
            }
        }
        pkg
    };

    let mut bridge_gbk = WebHostBridge::new("scope:enc-gbk", 22_050).unwrap();
    bridge_gbk.set_text_encoding("gbk").unwrap();
    bridge_gbk
        .mount_sources(make_legacy_package(), &[])
        .unwrap();
    let boot_gbk = bridge_gbk.boot_engine(EngineConfig::default()).unwrap();
    assert_eq!(boot_gbk.title, "汉字imeFontTest");
    let snap_gbk = bridge_gbk.telemetry_snapshot();
    assert_eq!(
        snap_gbk
            .game_metadata
            .as_ref()
            .map(|m| m.inferred_encoding.as_str()),
        Some("gbk")
    );

    let mut bridge_cp932 = WebHostBridge::new("scope:enc-cp932", 22_050).unwrap();
    bridge_cp932.set_text_encoding("cp932").unwrap();
    bridge_cp932
        .mount_sources(make_legacy_package(), &[])
        .unwrap();
    let boot_cp932 = bridge_cp932.boot_engine(EngineConfig::default()).unwrap();
    assert_eq!(boot_cp932.title, "ｺｺﾗﾖimeFontTest");
    let snap_cp932 = bridge_cp932.telemetry_snapshot();
    assert_eq!(
        snap_cp932
            .game_metadata
            .as_ref()
            .map(|m| m.inferred_encoding.as_str()),
        Some("cp932")
    );
}

#[test]
fn image_dimensions_stages_raw_bytes_for_single_pass_scene_texture_upload() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wolf_core::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, UvRect};
    use wolf_vfs::{RandomAccessSource, Result as VfsResult};

    struct CountingMemorySource {
        bytes: Vec<u8>,
        read_calls: Arc<AtomicUsize>,
    }

    impl RandomAccessSource for CountingMemorySource {
        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
            self.read_calls.fetch_add(1, Ordering::Relaxed);
            let start = usize::try_from(offset).unwrap_or(self.bytes.len());
            if start >= self.bytes.len() {
                return Ok(0);
            }
            let n = buf.len().min(self.bytes.len() - start);
            buf[..n].copy_from_slice(&self.bytes[start..start + n]);
            Ok(n)
        }
    }

    let mut img = RgbaImage::blank(4, 3).unwrap();
    img.set_pixel(0, 0, [255, 64, 32, 255]);
    img.set_pixel(3, 2, [32, 128, 255, 255]);
    let png = encode_png(&img).unwrap();

    let read_calls = Arc::new(AtomicUsize::new(0));
    let counting: Arc<dyn RandomAccessSource> = Arc::new(CountingMemorySource {
        bytes: png,
        read_calls: Arc::clone(&read_calls),
    });

    let mut bridge = WebHostBridge::new("scope:single-pass-img", 22_050).unwrap();
    bridge
        .mount_sources(
            vec![("Data/Picture/portrait.png".to_owned(), counting)],
            &[],
        )
        .unwrap();

    // 1. Probing dimensions reads the VFS member once and stages the compressed PNG bytes.
    assert_eq!(
        bridge.image_dimensions("Picture/portrait.png").unwrap(),
        [4, 3]
    );
    let reads_after_dim = read_calls.load(Ordering::Relaxed);
    assert!(reads_after_dim >= 1);
    assert_eq!(bridge.assets.staged_raw_images.len(), 1);

    // 2. Same-frame scene texture upload consumes staged raw bytes without re-reading VFS.
    let mut scene = RenderScene::new(16, 16);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::for_picture_id(1),
        texture: TextureRef::ImagePath("Picture/portrait.png".to_owned()),
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 3.0,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        blend: BlendMode::Normal,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        masked: false,
    });
    bridge.prepare_scene_textures(&scene).unwrap();
    assert_eq!(
        read_calls.load(Ordering::Relaxed),
        reads_after_dim,
        "prepare_scene_textures must consume staged raw bytes instead of re-reading VFS"
    );
    assert_eq!(
        bridge.assets.staged_raw_images.len(),
        0,
        "staged bytes must be freed immediately after texture upload"
    );
    bridge.render_scene(scene).unwrap();
    let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot.pixel(0, 0), Some([255, 64, 32, 255]));
}

fn make_solid_png_bytes(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut img = RgbaImage::blank(w, h).unwrap();
    for y in 0..h {
        for x in 0..w {
            img.set_pixel(x, y, rgba);
        }
    }
    encode_png(&img).unwrap()
}

fn make_portrait_test_scene(w: f32, h: f32, invert: bool) -> RenderScene {
    use wolf_core::render_scene::{
        BlendMode, ConversionFilterOp, DrawQuad, PictureFilter, QuadGeometry, RenderLayer, UvRect,
    };

    let mut scene = RenderScene::new(16, 16);
    if invert {
        let mut pf = PictureFilter::new();
        pf.push(ConversionFilterOp::Invert);
        scene.picture_conversion_filters.insert(1, pf);
    }
    scene.quads.push(DrawQuad {
        layer: RenderLayer::for_picture_id(1),
        texture: TextureRef::ImagePath("Picture/portrait.png".to_owned()),
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        blend: BlendMode::Normal,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        masked: false,
    });
    scene
}

#[test]
fn issue_142_same_session_remount_invalidates_image_texture_baked_filter_and_overlay_caches() {
    use wolf_vfs::MemorySource;

    let red_4x3 = make_solid_png_bytes(4, 3, [255, 0, 0, 255]);
    let blue_2x2 = make_solid_png_bytes(2, 2, [0, 0, 255, 255]);

    let mut bridge = WebHostBridge::new("scope:issue-142-img", 22_050).unwrap();

    // Mount 1: red 4x3 image + baked Invert filter cache entry.
    bridge
        .mount_sources(
            vec![(
                "Data/Picture/portrait.png".to_owned(),
                Arc::new(MemorySource::new(red_4x3.clone())),
            )],
            &[],
        )
        .unwrap();
    assert_eq!(
        bridge.image_dimensions("Picture/portrait.png").unwrap(),
        [4, 3]
    );
    bridge
        .render_scene(make_portrait_test_scene(4.0, 3.0, false))
        .unwrap();
    let shot1 = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot1.pixel(0, 0), Some([255, 0, 0, 255]));
    assert_eq!(shot1.pixel(3, 2), Some([255, 0, 0, 255]));

    bridge
        .render_scene(make_portrait_test_scene(4.0, 3.0, true))
        .unwrap();
    let shot1_inv = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot1_inv.pixel(0, 0), Some([0, 255, 255, 255]));

    // Mount 2 (same session): replace same path with blue 2x2 -> dims AND pixels must update.
    bridge
        .mount_sources(
            vec![(
                "Data/Picture/portrait.png".to_owned(),
                Arc::new(MemorySource::new(blue_2x2.clone())),
            )],
            &[],
        )
        .unwrap();
    assert_eq!(
        bridge.image_dimensions("Picture/portrait.png").unwrap(),
        [2, 2]
    );
    bridge
        .render_scene(make_portrait_test_scene(2.0, 2.0, false))
        .unwrap();
    let shot2 = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot2.pixel(0, 0), Some([0, 0, 255, 255]));
    assert_eq!(shot2.pixel(1, 1), Some([0, 0, 255, 255]));

    // Inverted filter must re-bake from the new blue 2x2 image -> yellow [255, 255, 0, 255].
    bridge
        .render_scene(make_portrait_test_scene(2.0, 2.0, true))
        .unwrap();
    let shot2_inv = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot2_inv.pixel(0, 0), Some([255, 255, 0, 255]));

    // Mount 3 & 4 (patch overlay toggle): base red + patch blue -> blue, then base only -> red.
    let base_and_patch = || {
        vec![
            (
                "Data/Picture/portrait.png".to_owned(),
                Arc::new(MemorySource::new(red_4x3.clone())) as Arc<dyn RandomAccessSource>,
            ),
            (
                "patch_cn/Data/Picture/portrait.png".to_owned(),
                Arc::new(MemorySource::new(blue_2x2.clone())) as Arc<dyn RandomAccessSource>,
            ),
        ]
    };
    bridge
        .mount_sources(base_and_patch(), &["patch_cn".to_owned()])
        .unwrap();
    assert_eq!(
        bridge.image_dimensions("Picture/portrait.png").unwrap(),
        [2, 2]
    );
    bridge
        .render_scene(make_portrait_test_scene(2.0, 2.0, false))
        .unwrap();
    assert_eq!(
        decode_image(&bridge.screenshot_png().unwrap())
            .unwrap()
            .pixel(0, 0),
        Some([0, 0, 255, 255])
    );

    bridge.mount_sources(base_and_patch(), &[]).unwrap();
    assert_eq!(
        bridge.image_dimensions("Picture/portrait.png").unwrap(),
        [4, 3]
    );
    bridge
        .render_scene(make_portrait_test_scene(4.0, 3.0, false))
        .unwrap();
    assert_eq!(
        decode_image(&bridge.screenshot_png().unwrap())
            .unwrap()
            .pixel(0, 0),
        Some([255, 0, 0, 255])
    );
}

#[test]
fn issue_142_same_session_remount_invalidates_sab_video_dialog_and_vfs_font_caches() {
    use wolf_vfs::MemorySource;

    let red_4x3 = make_solid_png_bytes(4, 3, [255, 0, 0, 255]);
    let blue_2x2 = make_solid_png_bytes(2, 2, [0, 0, 255, 255]);
    let make_sab_source = |bytes: Vec<u8>, cache: Arc<SharedBlockCache>| {
        let shared = Arc::new(bytes);
        Arc::new(crate::SabRandomAccessSource::with_shared_cache(
            0,
            shared.len() as u64,
            Arc::new(crate::FnRangeReader(move |offset: u64, out: &mut [u8]| {
                let start = usize::try_from(offset).unwrap_or(shared.len());
                if start >= shared.len() {
                    return Ok(0);
                }
                let n = out.len().min(shared.len() - start);
                out[..n].copy_from_slice(&shared[start..start + n]);
                Ok(n)
            })),
            cache,
        )) as Arc<dyn RandomAccessSource>
    };

    let mut bridge = WebHostBridge::new("scope:issue-142-aux", 22_050).unwrap();
    let host_font = suite_02::build_named_minimal_ttf_with_advance("HostFallbackOnly", 'H', 500);
    bridge.register_font_bytes(host_font, None).unwrap();
    assert_eq!(bridge.font_face_count(), 1);

    let sab_cache = Arc::clone(bridge.sab_cache());
    let vfs_font_a = suite_02::build_named_minimal_ttf_with_advance("VfsMountFontA", 'A', 500);
    bridge
        .mount_sources(
            vec![
                (
                    "Data/Picture/portrait.png".to_owned(),
                    make_sab_source(red_4x3, Arc::clone(&sab_cache)),
                ),
                (
                    "Data/Font/GameFont.ttf".to_owned(),
                    Arc::new(MemorySource::new(vfs_font_a)),
                ),
                (
                    "Data/Video/intro.ogv".to_owned(),
                    Arc::new(MemorySource::new(b"OggS1234".to_vec())),
                ),
            ],
            &[],
        )
        .unwrap();

    assert_eq!(bridge.autoload_vfs_fonts(), 1);
    assert_eq!(bridge.font_face_count(), 2);
    assert_eq!(
        bridge.image_dimensions("Picture/portrait.png").unwrap(),
        [4, 3]
    );
    assert!(bridge.sab_cache().stats().blocks > 0);
    bridge.open_video_stream(7, "Video/intro.ogv").unwrap();
    assert_eq!(bridge.video_streams.len(), 1);
    let _ = bridge.request_text_input("Name", "", Some(8), false, true);

    // Mount 2 reuses `file_id = 0` on the shared SAB block cache and replaces the VFS font.
    let vfs_font_b = suite_02::build_named_minimal_ttf_with_advance("VfsMountFontB", 'B', 700);
    bridge
        .mount_sources(
            vec![
                (
                    "Data/Picture/portrait.png".to_owned(),
                    make_sab_source(blue_2x2, Arc::clone(&sab_cache)),
                ),
                (
                    "Data/Font/GameFont.ttf".to_owned(),
                    Arc::new(MemorySource::new(vfs_font_b)),
                ),
            ],
            &[],
        )
        .unwrap();

    assert_eq!(bridge.sab_cache().stats().blocks, 0);
    assert_eq!(bridge.video_streams.len(), 0);
    assert!(bridge.take_pending_text_input().is_none());
    assert_eq!(bridge.font_face_count(), 1);
    assert!(bridge.font_bank.find_family("VfsMountFontA").is_none());
    assert!(bridge.font_bank.find_family("HostFallbackOnly").is_some());

    assert_eq!(bridge.autoload_vfs_fonts(), 1);
    assert_eq!(bridge.font_face_count(), 2);
    assert!(bridge.font_bank.find_family("VfsMountFontB").is_some());
    assert_eq!(
        bridge.image_dimensions("Picture/portrait.png").unwrap(),
        [2, 2]
    );
    bridge
        .render_scene(make_portrait_test_scene(2.0, 2.0, false))
        .unwrap();
    assert_eq!(
        decode_image(&bridge.screenshot_png().unwrap())
            .unwrap()
            .pixel(0, 0),
        Some([0, 0, 255, 255])
    );
}

#[test]
fn set_viewport_layout_updates_backing_scale_syncs_engine_and_encodes_jpeg_at_new_size() {
    let mut bridge = WebHostBridge::new("scope:viewport-layout", 48_000).unwrap();
    assert_eq!(bridge.viewport(), [640, 480]);
    assert_eq!(bridge.render_scale(), 1);
    assert_eq!(bridge.backing_viewport(), [640, 480]);

    // 1. Pre-boot 640x480 -> 1280x960 @ effective_dpr=2 upgrades render_scale to 2 immediately.
    assert_eq!(bridge.set_viewport_layout(1280, 960, 2.0), [1280, 960]);
    assert_eq!(bridge.render_scale(), 2);
    assert_eq!(bridge.backing_viewport(), [1280, 960]);
    assert!((bridge.host_effective_dpr() - 2.0).abs() < 1e-6);

    // Screenshot PNG & JPEG reflect the updated 1280x960 backing size even before the next tick.
    let png_1280 = bridge.screenshot_png().unwrap();
    let decoded_png = decode_image(&png_1280).unwrap();
    assert_eq!([decoded_png.width, decoded_png.height], [1280, 960]);

    let jpeg_1280 = bridge.screenshot_jpeg(85).unwrap();
    assert!(
        jpeg_1280.len() > 2 && jpeg_1280[0] == 0xFF && jpeg_1280[1] == 0xD8,
        "expected valid JPEG SOI magic bytes"
    );
    let decoded_jpeg = decode_image(&jpeg_1280).unwrap();
    assert_eq!([decoded_jpeg.width, decoded_jpeg.height], [1280, 960]);

    // 2. Fractional 1.5x budget (960x720 for 640x480) stays within requested backing cap (scale=1).
    assert_eq!(bridge.set_viewport_layout(960, 720, 1.5), [640, 480]);
    assert_eq!(bridge.render_scale(), 1);

    // 3. Invalid zero dimensions and non-finite DPR are safely ignored / guarded.
    assert_eq!(bridge.set_viewport_layout(0, 480, f32::NAN), [640, 480]);
    assert_eq!(bridge.set_viewport_layout(640, 0, -1.0), [640, 480]);
    assert!((bridge.host_effective_dpr() - 1.5).abs() < 1e-6);

    // 4. Oversized 4K+ backing requests stay bounded <= 2560px per axis.
    bridge.viewport = [1280, 720];
    assert_eq!(bridge.set_viewport_layout(5120, 2880, 2.0), [2560, 1440]);
    assert_eq!(bridge.render_scale(), 2);

    // 5. Booted 320x240 engine (default render_scale=2 -> 640x480) honors host downgrade to 1x
    //    and preserves it across subsequent `step_engine_tick()` frames.
    let mut booted = WebHostBridge::new("scope:viewport-layout-booted", 48_000).unwrap();
    let files = suite_02::build_runtime_font_override_package();
    booted.mount_sources(files, &[]).unwrap();
    booted.boot_engine(EngineConfig::default()).unwrap();
    let [vw, vh] = booted.viewport();
    booted.set_viewport_layout(vw * 2, vh * 2, 2.0);
    assert_eq!(booted.render_scale(), 2);
    assert_eq!(booted.backing_viewport(), [vw * 2, vh * 2]);
    booted.step_engine_tick().unwrap();
    assert_eq!(
        decode_image(&booted.screenshot_png().unwrap())
            .unwrap()
            .width,
        vw * 2
    );

    assert_eq!(booted.set_viewport_layout(vw, vh, 1.0), [vw, vh]);
    assert_eq!(booted.render_scale(), 1);
    assert_eq!(booted.engine().unwrap().render_scale, 1);

    // Immediate screenshot before next tick must NOT reuse stale 2x software surface.
    let immediate_jpeg = booted.screenshot_jpeg(80).unwrap();
    assert_eq!(&immediate_jpeg[..2], &[0xFF, 0xD8]);
    let immediate_decoded = decode_image(&immediate_jpeg).unwrap();
    assert_eq!(
        [immediate_decoded.width, immediate_decoded.height],
        [vw, vh]
    );

    // Subsequent engine ticks must keep render_scale=1 rather than snapping back to 2.
    booted.step_engine_tick().unwrap();
    assert_eq!(booted.render_scale(), 1);
    assert_eq!(booted.backing_viewport(), [vw, vh]);
}
