use super::*;

#[test]
fn host_bridge_mounts_overlays_decodes_media_renders_and_mixes_audio() {
    let base_png = encode_png(&RgbaImage::new(2, 2, [0, 0, 255, 255].repeat(4)).unwrap()).unwrap();
    let patch_png = encode_png(&RgbaImage::new(2, 2, [0, 255, 0, 255].repeat(4)).unwrap()).unwrap();
    let se_wav = make_wav_bytes(8000, &[16384; 32]);

    let mut bridge = WebHostBridge::new("scope:demo", 8000).unwrap();
    let summary = bridge
        .mount_sources(
            vec![
                (
                    "Data/Picture/hero.png".into(),
                    Arc::new(MemorySource::new(base_png)),
                ),
                (
                    "Data/SE/click.wav".into(),
                    Arc::new(MemorySource::new(se_wav)),
                ),
                (
                    ".retrom/manifest.json".into(),
                    Arc::new(MemorySource::new(b"{}".to_vec())),
                ),
                (
                    "patch_zh/Data/Picture/hero.png".into(),
                    Arc::new(MemorySource::new(patch_png)),
                ),
            ],
            &["patch_zh".into()],
        )
        .unwrap();
    assert_eq!(summary.mounted_files, 2);
    assert_eq!(summary.overlay_files, 1);
    assert!(!bridge.exists(".retrom/manifest.json"));
    assert_eq!(bridge.image_dimensions("Picture/hero.png").unwrap(), [2, 2]);

    let mut scene = RenderScene::new(4, 4);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_000),
        texture: TextureRef::ImagePath("Picture/hero.png".into()),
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
    bridge.render_scene(scene).unwrap();
    assert_eq!(bridge.frames(), 1);
    let shot_png = bridge.screenshot_png().unwrap();
    let decoded_shot = decode_image(&shot_png).unwrap();
    assert_eq!(decoded_shot.pixel(1, 1), Some([0, 255, 0, 255]));

    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 42,
            bus: AudioBus::Se,
            path: "SE/click.wav".into(),
            gain: 256,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: false,
        })
        .unwrap();
    let mut pcm = [0.0f32; 8];
    bridge.render_audio_f32(&mut pcm);
    assert!((pcm[0] - 0.5).abs() < 0.01);

    bridge.set_key(0x2C, true);
    assert_eq!(bridge.input_state().logical.buttons & 1, 1);
    bridge.set_paused(true);
    assert_eq!(bridge.input_state().logical.buttons, 0);
    bridge.render_audio_f32(&mut pcm);
    assert_eq!(pcm, [0.0f32; 8]);
}

#[test]
fn gamepad_and_keyboard_merge_without_clobbering_pointer() {
    let mut bridge = WebHostBridge::new("scope:input", 44100).unwrap();
    bridge.set_pointer(123.5, 45.0, 1, 0, true);
    bridge.set_gamepad(true, 0x01 | 0x08, 1u32 << (301 - 297));

    let st = bridge.input_state();
    assert_eq!(st.pointer.position, [123.5, 45.0]);
    assert_eq!(st.pointer.buttons, 1);
    assert_eq!(st.logical.directions[1], 9);
    assert_eq!(st.logical.directions[2], 8); // selector 3 = Up
    assert_eq!(st.logical.directions[3], 0); // selector 4 = Down
    assert_eq!(st.logical.directions[4], 0); // selector 5 = Left
    assert_eq!(st.logical.directions[5], 6); // selector 6 = Right
    assert_eq!(st.logical.buttons & 1, 1);
    assert!(st.is_pad_button_down(301));
}

#[test]
fn logical_directions_match_native_wolf_selectors_3_to_6_up_down_left_right() {
    let mut bridge = WebHostBridge::new("scope:dir-selectors", 44100).unwrap();

    // DIK ArrowUp (0xC8) -> selector 3 (`directions[2] = 8`)
    bridge.set_key(0xC8, true);
    assert_eq!(bridge.input_state().logical.directions[2..=5], [8, 0, 0, 0]);
    bridge.set_key(0xC8, false);
    bridge.end_input_tick();

    // DIK ArrowDown (0xD0) -> selector 4 (`directions[3] = 2`)
    bridge.set_key(0xD0, true);
    assert_eq!(bridge.input_state().logical.directions[2..=5], [0, 2, 0, 0]);
    bridge.set_key(0xD0, false);
    bridge.end_input_tick();

    // DIK ArrowLeft (0xCB) -> selector 5 (`directions[4] = 4`)
    bridge.set_key(0xCB, true);
    assert_eq!(bridge.input_state().logical.directions[2..=5], [0, 0, 4, 0]);
    bridge.set_key(0xCB, false);
    bridge.end_input_tick();

    // DIK ArrowRight (0xCD) -> selector 6 (`directions[5] = 6`)
    bridge.set_key(0xCD, true);
    assert_eq!(bridge.input_state().logical.directions[2..=5], [0, 0, 0, 6]);
    bridge.set_key(0xCD, false);
    bridge.end_input_tick();
}

#[test]
fn cursor_visible_tracks_render_scene_sys74() {
    let mut bridge = WebHostBridge::new("scope:cursor", 44100).unwrap();
    assert!(bridge.cursor_visible());

    let mut hidden_scene = RenderScene::new(640, 480);
    hidden_scene.cursor_visible = false;
    bridge.render_scene(hidden_scene).unwrap();
    assert!(!bridge.cursor_visible());

    let mut shown_scene = RenderScene::new(640, 480);
    shown_scene.cursor_visible = true;
    bridge.render_scene(shown_scene).unwrap();
    assert!(bridge.cursor_visible());
}

#[test]
fn text_input_dialog_and_save_lifecycle() {
    let mut bridge = WebHostBridge::new("scope:save", 44100).unwrap();
    let req = bridge.request_text_input("Hero name", "Wolf", Some(12), false, false);
    assert!(!req.can_cancel);
    assert_eq!(bridge.take_pending_text_input(), Some(req.clone()));
    assert_eq!(bridge.take_pending_text_input(), None);
    let json = serde_json::to_string(&req).unwrap();
    assert!(
        json.contains("\"canCancel\":false"),
        "unexpected json: {json}"
    );
    bridge.submit_text_input(req.id, Some("Aria".into()));
    assert_eq!(
        bridge.poll_text_input_answer(),
        Some(TextInputAnswer {
            id: req.id,
            text: Some("Aria".into()),
        })
    );

    bridge
        .save_store_mut()
        .write_slot(1, b"save-bytes")
        .unwrap();
    let exported = bridge.export_save().unwrap();
    bridge.acknowledge_save(&exported.revision);
    assert!(!bridge.save_status().changed);
    assert!(bridge.save_status().progress);
}

#[test]
fn software_copy_screenshot_includes_dynamic_text_and_mask_transition() {
    use wolf_core::render_scene::{DynamicTextOverlay, TransitionKind, TransitionState};

    let mask_png =
        encode_png(&RgbaImage::new(32, 32, [128, 128, 128, 255].repeat(32 * 32)).unwrap()).unwrap();
    let captured_png =
        encode_png(&RgbaImage::new(32, 32, [20, 40, 200, 255].repeat(32 * 32)).unwrap()).unwrap();

    let mut bridge = WebHostBridge::new("scope:shot", 44100).unwrap();
    bridge
        .mount_sources(
            vec![
                (
                    "Data/Picture/mask.png".into(),
                    Arc::new(MemorySource::new(mask_png)),
                ),
                (
                    "Data/Picture/old_scene.png".into(),
                    Arc::new(MemorySource::new(captured_png)),
                ),
            ],
            &[],
        )
        .unwrap();
    bridge
        .register_font_bytes(build_minimal_ttf('A'), Some(0))
        .unwrap();

    let mut scene = RenderScene::new(32, 32);
    scene.text_overlays.push(DynamicTextOverlay::plain(
        100_050,
        7,
        "A",
        [4.0, 4.0, 24.0, 24.0],
        20,
        [255, 255, 0, 255],
    ));
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_050),
        texture: TextureRef::DynamicText {
            picture_id: 100_050,
            revision: 7,
        },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 4.0,
            y: 4.0,
            width: 24.0,
            height: 24.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.transition = Some(TransitionState::from_timers(
        TransitionKind::Mask {
            texture: TextureRef::ImagePath("Picture/mask.png".into()),
        },
        TextureRef::ImagePath("Picture/old_scene.png".into()),
        15,
        30,
        false,
    ));

    bridge.last_scene = scene;
    let surface = bridge.render_scene_software_copy().unwrap();
    assert_eq!((surface.width, surface.height), (32, 32));
    let png = WebRenderer::encode_surface_png(&surface).unwrap();
    let decoded = decode_image(&png).unwrap();
    assert_eq!(decoded.dimensions(), (32, 32));
    let has_text_ink = decoded
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[0] > 100 && px[1] > 100);
    assert!(
        has_text_ink,
        "expected dynamic text overlay ink in software-copy screenshot"
    );
}

#[test]
fn midi_voice_lifecycle_preload_update_stop_and_play_bgm_exclusivity() {
    let mut bridge = WebHostBridge::new("scope:midi", 22050).unwrap();
    let spy_state = Arc::new(std::sync::Mutex::new(MidiSpyState::default()));
    bridge
        .mixer_mut()
        .set_midi_synth(Some(Box::new(RecordingMidiSynth {
            state: Arc::clone(&spy_state),
        })));

    let smf = make_minimal_smf();
    let wav = make_wav_bytes(22050, &[16384; 64]);
    bridge
        .mount_sources(
            vec![
                (
                    "Data/BGM/theme.mid".into(),
                    Arc::new(MemorySource::new(smf)),
                ),
                (
                    "Data/BGM/theme.wav".into(),
                    Arc::new(MemorySource::new(wav)),
                ),
            ],
            &[],
        )
        .unwrap();

    // Preload on a MIDI file must succeed without failing with MidiRequiresSynth.
    bridge
        .apply_audio_command(&AudioCommand::Preload {
            path: "BGM/theme.mid".into(),
        })
        .unwrap();

    // StartVoice tracks active_midi_voice_id and sets gain/pan/tempo.
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 7,
            bus: AudioBus::Bgm,
            path: "BGM/theme.mid".into(),
            gain: 192,
            pan: -64,
            pitch: 120,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    {
        let st = spy_state.lock().unwrap();
        assert!(st.playing);
        assert!(st.looping);
        assert_eq!(st.load_count, 1);
        assert!((st.gain - wolf_media::wolf_gain_to_linear(192)).abs() < 0.005);
        assert_eq!(st.pan, -64);
        assert!((st.tempo_scale - 1.2).abs() < 0.01);
    }

    // UpdateVoice with matching voice_id updates MIDI parameters.
    bridge
        .apply_audio_command(&AudioCommand::UpdateVoice {
            voice_id: 7,
            gain: 64,
            pan: 80,
            pitch: 90,
        })
        .unwrap();
    {
        let st = spy_state.lock().unwrap();
        assert!((st.gain - wolf_media::wolf_gain_to_linear(64)).abs() < 0.005);
        assert_eq!(st.pan, 80);
        assert!((st.tempo_scale - 0.9).abs() < 0.01);
    }

    // UpdateVoice / StopVoice for an unrelated voice_id must NOT disturb MIDI voice 7.
    bridge
        .apply_audio_command(&AudioCommand::UpdateVoice {
            voice_id: 999,
            gain: 0,
            pan: 0,
            pitch: 100,
        })
        .unwrap();
    bridge
        .apply_audio_command(&AudioCommand::StopVoice { voice_id: 999 })
        .unwrap();
    {
        let st = spy_state.lock().unwrap();
        assert!(st.playing);
        assert!((st.gain - wolf_media::wolf_gain_to_linear(64)).abs() < 0.005);
    }

    // StopVoice with matching voice_id stops MIDI.
    bridge
        .apply_audio_command(&AudioCommand::StopVoice { voice_id: 7 })
        .unwrap();
    {
        let st = spy_state.lock().unwrap();
        assert!(!st.playing);
        assert_eq!(st.stop_count, 1);
    }

    // Switching from a MIDI voice to a non-MIDI PlayBgm must stop MIDI first.
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 8,
            bus: AudioBus::Bgm,
            path: "BGM/theme.mid".into(),
            gain: 256,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    assert!(spy_state.lock().unwrap().playing);

    bridge
        .apply_audio_command(&AudioCommand::PlayBgm {
            path: "BGM/theme.wav".into(),
            volume: 100,
            pitch: 100,
            fade_frames: 0,
            loop_start_ms: None,
        })
        .unwrap();
    assert!(!spy_state.lock().unwrap().playing);
    assert_eq!(bridge.mixer().active_voice_count(), 1);
}

#[test]
fn voice_commands_do_not_double_attenuate_after_set_master_volume() {
    let mut bridge = WebHostBridge::new("scope:vol", 8000).unwrap();
    let wav = make_wav_bytes(8000, &[16384; 64]); // 0.5 constant amplitude
    bridge
        .mount_sources(
            vec![("Data/BGM/tone.wav".into(), Arc::new(MemorySource::new(wav)))],
            &[],
        )
        .unwrap();

    // wolf-core emits SetMasterVolume(50) AND premultiplies 50% into StartVoice.gain (= 128).
    bridge
        .apply_audio_command(&AudioCommand::SetMasterVolume {
            bgm: 50,
            bgs: 50,
            se: 50,
        })
        .unwrap();
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 1,
            bus: AudioBus::Bgm,
            path: "BGM/tone.wav".into(),
            gain: 128,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();

    let mut pcm = [0.0f32; 8];
    bridge.render_audio_f32(&mut pcm);
    // 0.5 sample * wolf_gain_to_linear(128) without double attenuation (#95: ~(vol/100)^2.5 curve).
    let expected_128 = 0.5 * wolf_media::wolf_gain_to_linear(128);
    assert!(
        (pcm[0] - expected_128).abs() < 0.005,
        "expected ~{expected_128} without double attenuation, got {}",
        pcm[0]
    );

    bridge
        .apply_audio_command(&AudioCommand::UpdateVoice {
            voice_id: 1,
            gain: 64,
            pan: 0,
            pitch: 100,
        })
        .unwrap();
    bridge.render_audio_f32(&mut pcm);
    // 0.5 sample * wolf_gain_to_linear(64) on UpdateVoice (#95).
    let expected_64 = 0.5 * wolf_media::wolf_gain_to_linear(64);
    assert!(
        (pcm[0] - expected_64).abs() < 0.005,
        "expected ~{expected_64} on UpdateVoice, got {}",
        pcm[0]
    );

    bridge
        .apply_audio_command(&AudioCommand::StopVoice { voice_id: 1 })
        .unwrap();

    // Legacy PlayBgm still respects SetMasterVolume(bgm=50) -> 0.5 * 1.0 * 0.5 = 0.25.
    bridge
        .apply_audio_command(&AudioCommand::PlayBgm {
            path: "BGM/tone.wav".into(),
            volume: 100,
            pitch: 100,
            fade_frames: 0,
            loop_start_ms: None,
        })
        .unwrap();
    bridge.render_audio_f32(&mut pcm);
    assert!(
        (pcm[0] - 0.25).abs() < 0.01,
        "expected legacy PlayBgm to apply SetMasterVolume=50 (~0.25), got {}",
        pcm[0]
    );
}

#[test]
fn structured_dynamic_text_overlay_renders_styled_runs_and_inline_images() {
    use wolf_core::render_scene::DynamicTextRun;
    use wolf_core::rich_text::TextAlign;

    let icon_png =
        encode_png(&RgbaImage::new(8, 8, [0, 220, 255, 255].repeat(64)).unwrap()).unwrap();
    let mut bridge = WebHostBridge::new("scope:richtext", 44100).unwrap();
    bridge
        .mount_sources(
            vec![(
                "Data/Picture/icon.png".into(),
                Arc::new(MemorySource::new(icon_png)),
            )],
            &[],
        )
        .unwrap();
    bridge
        .register_font_bytes(build_minimal_ttf('A'), Some(0))
        .unwrap();

    let overlay = DynamicTextOverlay {
        picture_id: 500,
        revision: 12,
        text: "A".into(),
        rect: [0.0, 0.0, 48.0, 32.0],
        canvas_size: [48, 32],
        font_size: 20,
        color: [255, 255, 255, 255],
        runs: vec![
            DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: "A".into(),
                    font_size: 20,
                    font_slot: 0,
                    color_rgb: [255, 80, 40],
                    outline_width: 2,
                    outline_color_rgb: [10, 20, 200],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 2,
                y: 2,
                backbuffer_offset: [0, 0],
                width: 18,
                height: 24,
                align: TextAlign::Left,
            },
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "Picture/icon.png".into(),
                },
                x: 24,
                y: 8,
                backbuffer_offset: [0, 0],
                width: 8,
                height: 8,
                align: TextAlign::Left,
            },
        ],
    };

    let mut scene = RenderScene::new(48, 32);
    scene.text_overlays.push(overlay);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(500),
        texture: TextureRef::DynamicText {
            picture_id: 500,
            revision: 12,
        },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 48.0,
            height: 32.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(scene).unwrap();
    let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    // Verify styled fill color, outline color, and inline icon pixels all rendered inside 48x32!
    let has_fill = shot
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[0] > 200 && p[1] < 120 && p[2] < 80);
    let has_outline = shot
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[0] < 40 && p[2] > 140);
    let icon_px = shot.pixel(28, 12);
    assert!(has_fill, "expected orange-red styled fill pixels");
    assert!(has_outline, "expected blue outline pixels");
    assert_eq!(
        icon_px,
        Some([0, 220, 255, 255]),
        "expected cyan inline image pixel"
    );
}

#[test]
fn logical_input_hold_repeat_pulses_on_cadence_not_every_tick() {
    let mut bridge = WebHostBridge::new("scope:repeat", 44100).unwrap();
    // Hold Confirm (DIK_Z = 0x2C) and Down (DIK_DOWN = 0xD0).
    bridge.set_key(0x2C, true);
    bridge.set_key(0xD0, true);
    assert_eq!(bridge.input_state().logical.button_repeat, 0);
    assert_eq!(bridge.input_state().logical.waiting_directions, [0; 8]);

    let mut btn_pulses = Vec::new();
    let mut dir_pulses = Vec::new();
    for tick in 1..=36u32 {
        bridge.prepare_input_repeat_for_tick();
        let logical = bridge.input_state().logical;
        assert_eq!(logical.buttons & 0x01, 0x01);
        assert_eq!(logical.directions[0], 2);
        if (logical.button_repeat & 0x01) != 0 {
            btn_pulses.push(tick);
        }
        if logical.waiting_directions[0] == 2 {
            dir_pulses.push(tick);
        }
        bridge.end_input_tick();
    }
    // Must NEVER fire every tick; repeats strictly at 24, 30, 36 (initial 24, interval 6).
    assert_eq!(btn_pulses, vec![24, 30, 36]);
    assert_eq!(dir_pulses, vec![24, 30, 36]);

    // Releasing resets hold timers cleanly.
    bridge.set_key(0x2C, false);
    bridge.set_key(0xD0, false);
    bridge.prepare_input_repeat_for_tick();
    assert_eq!(bridge.input_state().logical.button_repeat, 0);
    assert_eq!(bridge.input_state().logical.waiting_directions, [0; 8]);
}

#[test]
fn lazy_soundfont_triggers_only_on_midi_and_replays_pending_track() {
    let mut bridge = WebHostBridge::new("scope:lazy-sf2", 22050).unwrap();
    let wav = make_wav_bytes(22050, &[8192; 64]);
    let smf = build_note_smf();
    bridge
        .mount_sources(
            vec![
                (
                    "Data/BGM/non_midi.wav".into(),
                    Arc::new(MemorySource::new(wav)),
                ),
                (
                    "Data/BGM/theme.mid".into(),
                    Arc::new(MemorySource::new(smf)),
                ),
            ],
            &[],
        )
        .unwrap();

    // Non-MIDI playback must NEVER request SoundFont loading.
    assert!(!bridge.needs_soundfont());
    assert!(!bridge.is_soundfont_loaded());
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 1,
            bus: AudioBus::Bgm,
            path: "BGM/non_midi.wav".into(),
            gain: 256,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    assert!(!bridge.needs_soundfont());
    bridge
        .apply_audio_command(&AudioCommand::StopVoice { voice_id: 1 })
        .unwrap();

    // First MIDI playback queues pending track and flips needs_soundfont() == true.
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 2,
            bus: AudioBus::Bgm,
            path: "BGM/theme.mid".into(),
            gain: 192,
            pan: -32,
            pitch: 105,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    assert!(bridge.needs_soundfont());

    // Stopping MIDI before SF2 arrives clears pending_midi so it won't resurrect.
    bridge
        .apply_audio_command(&AudioCommand::StopVoice { voice_id: 2 })
        .unwrap();
    assert!(!bridge.needs_soundfont());

    // Restart MIDI, update gain, then lazily load SF2 -> replays immediately with live PCM!
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 3,
            bus: AudioBus::Bgm,
            path: "BGM/theme.mid".into(),
            gain: 128,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    bridge
        .apply_audio_command(&AudioCommand::UpdateVoice {
            voice_id: 3,
            gain: 256,
            pan: 0,
            pitch: 100,
        })
        .unwrap();
    assert!(bridge.needs_soundfont());

    let sf2 = build_synthetic_sf2();
    bridge.configure_soundfont(Some(&sf2)).unwrap();
    assert!(!bridge.needs_soundfont());
    assert!(bridge.is_soundfont_loaded());

    let mut pcm = vec![0.0f32; 1024 * 2];
    bridge.render_audio_f32(&mut pcm);
    let peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    assert!(
        peak > 0.05,
        "expected lazy-loaded SF2 to synthesize pending MIDI, got peak {peak}"
    );
}

fn make_8x8_quad_scene(layer: i32, texture: TextureRef, rgb_tint: [i16; 3]) -> RenderScene {
    let mut scene = RenderScene::new(8, 8);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(layer),
        texture,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 8.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint,
        blend: BlendMode::Normal,
        masked: false,
    });
    scene
}

#[test]
fn screen_capture_freezes_prior_framebuffer_in_quads_and_transitions_and_resets_on_remount() {
    use wolf_core::render_scene::{TransitionKind, TransitionState};

    let mut bridge = WebHostBridge::new("capture-test", 48_000).unwrap();

    // 1. Capture before any frame has rendered uses safe opaque black fallback (zero error).
    bridge
        .render_scene(make_8x8_quad_scene(
            1,
            TextureRef::ScreenCapture { capture_id: 1 },
            [0, 0, 0],
        ))
        .unwrap();
    assert_eq!(
        bridge
            .renderer()
            .last_software_surface()
            .unwrap()
            .pixel(4, 4),
        [0, 0, 0, 255]
    );

    // 2. Render a solid red frame (simulating Title screen prior to map transition).
    bridge
        .render_scene(make_8x8_quad_scene(
            2,
            TextureRef::SolidWhite,
            [0, -255, -255],
        ))
        .unwrap();
    assert_eq!(
        bridge
            .renderer()
            .last_software_surface()
            .unwrap()
            .pixel(4, 4),
        [255, 0, 0, 255]
    );

    // 3. First tick referencing capture_id=2 in BOTH a quad and transition.captured freezes
    //    the prior red framebuffer while the new live scene underneath is solid blue.
    let mut transition_scene = make_8x8_quad_scene(3, TextureRef::SolidWhite, [-255, -255, 0]);
    transition_scene.transition = Some(TransitionState::from_timers(
        TransitionKind::Fade,
        TextureRef::ScreenCapture { capture_id: 2 },
        10,
        10,
        false,
    ));
    // Full weight on captured frame (remaining == total): must show frozen RED!
    bridge.render_scene(transition_scene).unwrap();
    assert_eq!(
        bridge
            .renderer()
            .last_software_surface()
            .unwrap()
            .pixel(4, 4),
        [255, 0, 0, 255]
    );

    // 4. Render a green live frame (no transition), then reference capture_id=2 in a quad:
    //    capture_id=2 MUST remain frozen RED (never overwritten by intermediate ticks!).
    bridge
        .render_scene(make_8x8_quad_scene(
            4,
            TextureRef::SolidWhite,
            [-255, 0, -255],
        ))
        .unwrap();
    assert_eq!(
        bridge
            .renderer()
            .last_software_surface()
            .unwrap()
            .pixel(4, 4),
        [0, 255, 0, 255]
    );

    let reuse_capture_quad =
        make_8x8_quad_scene(5, TextureRef::ScreenCapture { capture_id: 2 }, [0, 0, 0]);
    bridge.render_scene(reuse_capture_quad.clone()).unwrap();
    assert_eq!(
        bridge
            .renderer()
            .last_software_surface()
            .unwrap()
            .pixel(4, 4),
        [255, 0, 0, 255],
        "capture_id=2 must stay frozen to original red frame across subsequent ticks"
    );

    // 5. Remounting clears tracked captures so reusing capture_id=2 uses fresh fallback/capture.
    bridge.mount_sources(Vec::new(), &[]).unwrap();
    bridge.render_scene(reuse_capture_quad).unwrap();
    assert_eq!(
        bridge
            .renderer()
            .last_software_surface()
            .unwrap()
            .pixel(4, 4),
        [0, 0, 0, 255],
        "mount_sources must reset tracked ScreenCapture IDs"
    );
}

#[test]
fn passive_boot_system_snapshot_promotes_only_after_user_input() {
    let mut bridge = WebHostBridge::new("scope:passive-sys", 48_000).unwrap();
    let mut boot1 = b"WLFWEB01".to_vec();
    boot1.extend_from_slice(&[b'a'; 80]);
    let mut boot2 = b"WLFWEB01".to_vec();
    boot2.extend_from_slice(&[b'b'; 80]);
    let mut play = b"WLFWEB01".to_vec();
    play.extend_from_slice(&[b'c'; 80]);

    // Multiple passive boot writes before any user input remain non-progress.
    bridge
        .save_store_mut()
        .write_named("Save/System.sav", &boot1)
        .unwrap();
    bridge
        .save_store_mut()
        .write_named("Save/System.sav", &boot2)
        .unwrap();
    assert!(!bridge.save_status().progress);

    // Pointer hover without button press does not end passive boot baseline.
    bridge.set_pointer(10.0, 20.0, 0, 0, true);
    bridge
        .save_store_mut()
        .write_named("Save/System.sav", &boot1)
        .unwrap();
    assert!(!bridge.save_status().progress);

    // Once the user presses a key, the next mutated `WLFWEB01` system write promotes progress.
    bridge.set_key(0x2C, true);
    bridge
        .save_store_mut()
        .write_named("Save/System.sav", &play)
        .unwrap();
    assert!(bridge.save_status().progress);
    assert!(bridge.export_save().is_ok());
}

#[test]
fn unbound_secondary_slot_raster_triggers_host_fallback_font_request() {
    use wolf_core::render_scene::{
        DynamicTextOverlay, DynamicTextRun, DynamicTextRunKind, RenderScene,
    };
    use wolf_core::rich_text::TextAlign;
    use wolf_media::{FontSelector, TextStyle};

    let mut bridge = WebHostBridge::new("scope:slot1-raster", 22050).unwrap();
    let slot0_id = bridge
        .register_font_bytes(build_minimal_ttf('A'), Some(0))
        .unwrap()[0];
    assert!(!bridge.needs_fallback_font());

    // 1. Direct `rasterize_text_texture` on unbound `Slot(1)` must trigger fallback request even
    //    when glyph `'A'` exists in slot 0.
    bridge
        .rasterize_text_texture(
            1,
            1,
            "A",
            FontSelector::Slot(1),
            TextStyle::new(16, [255, 255, 255]),
        )
        .unwrap();
    assert!(bridge.needs_fallback_font());

    // 2. Overlay render path (`prepare_overlay_run`) on unbound `font_slot: 1` also triggers it.
    let mut bridge2 = WebHostBridge::new("scope:slot1-overlay", 22050).unwrap();
    let _ = bridge2
        .register_font_bytes(build_minimal_ttf('A'), Some(0))
        .unwrap();
    assert!(!bridge2.needs_fallback_font());
    let mut scene = RenderScene::new(64, 64);
    scene.text_overlays.push(DynamicTextOverlay {
        picture_id: 2,
        revision: 1,
        text: "A".into(),
        rect: [0.0, 0.0, 32.0, 32.0],
        canvas_size: [32, 32],
        font_size: 16,
        color: [255, 255, 255, 255],
        runs: vec![DynamicTextRun {
            x: 0,
            y: 0,
            backbuffer_offset: [0, 0],
            width: 16,
            height: 16,
            align: TextAlign::Left,
            kind: DynamicTextRunKind::Text {
                text: "A".into(),
                font_size: 16,
                font_slot: 1,
                color_rgb: [255, 255, 255],
                outline_width: 0,
                outline_color_rgb: [0, 0, 0],
                letter_spacing: 0,
                antialias: true,
            },
        }],
    });
    bridge2.render_scene(scene).unwrap();
    assert!(bridge2.needs_fallback_font());

    // Once host fallback registers (`slot: None`), unbound `Slot(1)` resolves to it, not slot 0.
    let fb_id = bridge
        .register_font_bytes(build_minimal_ttf('A'), None)
        .unwrap()[0];
    assert!(!bridge.needs_fallback_font());
    assert_eq!(
        bridge.font_bank().resolve_font(FontSelector::Slot(0)),
        Some(slot0_id)
    );
    assert_eq!(
        bridge.font_bank().resolve_font(FontSelector::Slot(1)),
        Some(fb_id)
    );
}
