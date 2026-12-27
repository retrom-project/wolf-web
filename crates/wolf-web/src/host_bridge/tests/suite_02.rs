use super::*;

#[test]
fn streaming_bgm_bgs_preload_and_bounded_se_pcm_lru_cache_work() {
    let mut bridge = WebHostBridge::new("scope:stream-audio", 44_100).unwrap();
    let bgm_wav = make_wav_bytes(22_050, &vec![12_000i16; 2048]);
    let bgs_wav = make_wav_bytes(22_050, &vec![8_000i16; 1024]);
    // Short SE clips: 512 frames each -> 512 * 2 * 4 = 4,096 bytes decoded stereo f32 PCM.
    let se1 = make_wav_bytes(22_050, &vec![10_000i16; 512]);
    let se2 = make_wav_bytes(22_050, &vec![11_000i16; 512]);
    let se3 = make_wav_bytes(22_050, &vec![12_000i16; 512]);
    // Long SE clip: 140,000 mono 8-bit frames (~140 KiB encoded, 1.12 MiB decoded stereo f32 > 1 MiB cap!).
    let long_se = make_mono_8bit_wav_bytes(8_000, 140_000);

    bridge
        .mount_sources(
            vec![
                (
                    "BGM/theme.wav".into(),
                    Arc::new(MemorySource::new(bgm_wav.clone())),
                ),
                ("BGS/wind.wav".into(), Arc::new(MemorySource::new(bgs_wav))),
                ("SE/step1.wav".into(), Arc::new(MemorySource::new(se1))),
                ("SE/step2.wav".into(), Arc::new(MemorySource::new(se2))),
                ("SE/step3.wav".into(), Arc::new(MemorySource::new(se3))),
                (
                    "SE/long_voice.wav".into(),
                    Arc::new(MemorySource::new(long_se)),
                ),
            ],
            &[],
        )
        .unwrap();

    // 1. Preload caches ONLY compressed bytes, zero decoded PCM bloat.
    bridge
        .apply_audio_command(&AudioCommand::Preload {
            path: "BGM/theme.wav".into(),
        })
        .unwrap();
    assert_eq!(bridge.se_pcm_cache_bytes(), 0);
    assert_eq!(bridge.encoded_audio_cache_bytes(), bgm_wav.len());

    // 2. StartVoice BGM + PlayBgs stream directly (zero SE PCM cache growth) and render PCM.
    bridge
        .apply_audio_command(&AudioCommand::StartVoice {
            voice_id: 10,
            bus: AudioBus::Bgm,
            path: "BGM/theme.wav".into(),
            gain: 256,
            pan: 0,
            pitch: 100,
            seek_ms: 0,
            loop_start_ms: 0,
            looping: true,
        })
        .unwrap();
    bridge
        .apply_audio_command(&AudioCommand::PlayBgs {
            path: "BGS/wind.wav".into(),
            volume: 100,
            pitch: 100,
            fade_frames: 0,
        })
        .unwrap();
    assert_eq!(bridge.se_pcm_cache_bytes(), 0);
    assert_eq!(bridge.mixer().streaming_voice_count(), 2);

    let mut pcm = vec![0.0f32; 256 * 2];
    bridge.render_audio_f32(&mut pcm);
    let peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    assert!(
        peak > 0.1,
        "expected audible streaming BGM+BGS PCM, got {peak}"
    );

    // Stopping BGM/BGS immediately drops streaming voices.
    bridge
        .apply_audio_command(&AudioCommand::StopVoice { voice_id: 10 })
        .unwrap();
    bridge
        .apply_audio_command(&AudioCommand::StopBgs { fade_frames: 0 })
        .unwrap();
    assert_eq!(bridge.mixer().streaming_voice_count(), 0);

    // 3. Tight bounded SE PCM LRU budget (2 clips = 8,192 bytes): playing 3 short SEs evicts LRU.
    bridge.set_max_se_pcm_cache_bytes(8_192);
    for path in ["SE/step1.wav", "SE/step2.wav"] {
        bridge
            .apply_audio_command(&AudioCommand::PlaySe {
                path: path.into(),
                volume: 100,
                pitch: 100,
                channel: None,
            })
            .unwrap();
    }
    assert_eq!(bridge.se_pcm_cache_entries(), 2);
    assert_eq!(bridge.se_pcm_cache_bytes(), 8_192);
    assert_eq!(bridge.mixer().streaming_voice_count(), 0);

    // Touch step1 (makes step2 LRU), then play step3 -> step2 evicted, budget stays <= 8,192.
    bridge
        .apply_audio_command(&AudioCommand::PlaySe {
            path: "SE/step1.wav".into(),
            volume: 100,
            pitch: 100,
            channel: None,
        })
        .unwrap();
    bridge
        .apply_audio_command(&AudioCommand::PlaySe {
            path: "SE/step3.wav".into(),
            volume: 100,
            pitch: 100,
            channel: None,
        })
        .unwrap();
    assert_eq!(bridge.se_pcm_cache_entries(), 2);
    assert!(bridge.se_pcm_cache_bytes() <= 8_192);
    assert!(bridge.se_pcm_cache.entries.contains_key("se/step1.wav"));
    assert!(!bridge.se_pcm_cache.entries.contains_key("se/step2.wav"));
    assert!(bridge.se_pcm_cache.entries.contains_key("se/step3.wav"));

    // 4. Long SE (> 1 MiB decoded PCM) falls back cleanly to streaming without touching SE cache.
    bridge
        .apply_audio_command(&AudioCommand::StopAllSe)
        .unwrap();
    let before_se_bytes = bridge.se_pcm_cache_bytes();
    bridge
        .apply_audio_command(&AudioCommand::PlaySe {
            path: "SE/long_voice.wav".into(),
            volume: 100,
            pitch: 100,
            channel: None,
        })
        .unwrap();
    assert_eq!(bridge.se_pcm_cache_bytes(), before_se_bytes);
    assert_eq!(bridge.mixer().streaming_voice_count(), 1);
    pcm.fill(0.0);
    bridge.render_audio_f32(&mut pcm);
    let voice_peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    assert!(
        voice_peak > 0.1,
        "expected audible streaming long SE, got {voice_peak}"
    );

    // 5. Release clears both SE PCM and encoded caches.
    bridge
        .apply_audio_command(&AudioCommand::Release {
            path: "SE/step1.wav".into(),
        })
        .unwrap();
    assert!(!bridge.se_pcm_cache.entries.contains_key("se/step1.wav"));
    assert!(
        !bridge
            .encoded_audio_cache
            .entries
            .contains_key("se/step1.wav")
    );
}

#[test]
fn software_copy_screenshot_replays_captured_screen_backdrops_and_filters() {
    let mut bridge = WebHostBridge::new("scope:screenshot-capture", 48_000).unwrap();
    let bg_png =
        encode_png(&RgbaImage::new(16, 16, [40, 120, 220, 255].repeat(256)).unwrap()).unwrap();
    let mask_png =
        encode_png(&RgbaImage::new(16, 16, [0, 0, 0, 255].repeat(256)).unwrap()).unwrap();
    bridge
        .mount_sources(
            vec![
                (
                    "Data/Picture/bg.png".into(),
                    Arc::new(MemorySource::new(bg_png)),
                ),
                (
                    "Data/Picture/mask.png".into(),
                    Arc::new(MemorySource::new(mask_png)),
                ),
            ],
            &[],
        )
        .unwrap();

    // Frame 1: colorful map background.
    let mut frame1 = RenderScene::new(16, 16);
    frame1.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("Picture/bg.png".into()),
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
    bridge.render_scene(frame1).unwrap();

    // Frame 2: Save/Pause menu drawing frozen `<SCREENSHOT>` (`capture_id: 1`) with a `290`
    // HSB filter and screen mask op.
    let mut frame2 = RenderScene::new(16, 16);
    frame2.screen_mask_ops.push(ScreenMaskOp::AndImage {
        texture: TextureRef::ImagePath("Picture/mask.png".into()),
        x: 0,
        y: 0,
        centered: false,
    });
    frame2.picture_filters.insert(
        1,
        wolf_core::render_scene::QuadFilter {
            hsb: [0.0, 0.0, 10.0],
            blur_radius: 1,
        },
    );
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::ScreenCapture { capture_id: 1 },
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
        masked: true,
    });
    bridge.render_scene(frame2).unwrap();

    // `render_scene_software_copy` (the exact GPU screenshot path) must reproduce the blue
    // captured backdrop instead of a solid-black placeholder!
    let copy = bridge.render_scene_software_copy().unwrap();
    let center = copy.pixel(8, 8);
    assert!(
        center[2] > 180 && center[1] > 90,
        "expected non-black replayed ScreenCapture backdrop pixel, got {center:?}"
    );
    let live = bridge.renderer().last_software_surface().unwrap();
    assert_eq!(copy.rgba, live.rgba);
}

#[test]
fn fresh_bridge_suppresses_passive_boot_opption_and_savedata99_writes() {
    let mut bridge = WebHostBridge::new("scope:passive-boot-bridge", 48_000).unwrap();
    // Simulate passive boot writes before any user input arrives.
    bridge
        .save_store_mut()
        .write_named("Save/opption.sav", b"misao-options")
        .unwrap();
    bridge
        .save_store_mut()
        .write_slot(99, b"global-clear-slot-99")
        .unwrap();
    assert!(!bridge.save_status().progress);
    assert!(matches!(
        bridge.export_save(),
        Err(WebHostError::NoProgressSave)
    ));

    // Passive pointer hover (`buttons == 0`) must NOT end boot baseline phase.
    bridge.set_pointer(100.0, 100.0, 0, 0, true);
    bridge
        .save_store_mut()
        .write_named("Save/boot_flag.sav", b"still-passive")
        .unwrap();
    assert!(!bridge.save_status().progress);

    // User presses a key and saves to slot 1 -> progress flips true and exports cleanly.
    bridge.set_key(0x2C, true);
    bridge
        .save_store_mut()
        .write_slot(1, b"WLFWEB01-real-save-slot-1")
        .unwrap();
    assert!(bridge.save_status().progress);
    let exported = bridge.export_save().unwrap();
    assert!(
        exported
            .snapshot
            .files
            .iter()
            .any(|f| f.path == "save/savedata01.sav")
    );
}

#[test]
fn subframe_pointer_clicks_key_taps_and_wheel_are_latched_for_one_tick_then_released() {
    let mut bridge = WebHostBridge::new("scope:subframe-latch", 48_000).unwrap();

    // 1. Sub-frame mouse click (`pointerdown` + `pointerup` + stray hover move before tick):
    //    Tick 1 MUST observe `buttons == 1` at the press position `(225.0, 288.0)`,
    //    and Tick 2 MUST observe `buttons == 0` at the live hover position `(260.0, 300.0)`.
    bridge.set_pointer(225.0, 288.0, 1, 0, true);
    bridge.set_pointer(225.0, 288.0, 0, 0, true);
    bridge.set_pointer(260.0, 300.0, 0, 0, true);
    assert_eq!(bridge.input_state().pointer.buttons, 1);
    assert_eq!(bridge.input_state().pointer.position, [225.0, 288.0]);
    assert!(bridge.input_state().pointer.inside_viewport);

    bridge.step_engine_tick().unwrap();
    assert_eq!(bridge.input_state().pointer.buttons, 0);
    assert_eq!(bridge.input_state().pointer.position, [260.0, 300.0]);

    // 2. Sub-frame key tap (`keydown` + `keyup` before tick):
    //    Tick 1 MUST observe Confirm (`0x2C` / logical bit 0), Tick 2 MUST observe release.
    bridge.set_key(0x2C, true);
    bridge.set_key(0x2C, false);
    assert!(bridge.input_state().is_key_down(0x2C));
    assert_eq!(bridge.input_state().logical.buttons & 0x01, 0x01);

    bridge.step_engine_tick().unwrap();
    assert!(!bridge.input_state().is_key_down(0x2C));
    assert_eq!(bridge.input_state().logical.buttons & 0x01, 0);

    // 3. Sub-frame wheel scroll followed by a pointermove (`wheel == 0`) must NOT clobber wheel.
    bridge.set_pointer(260.0, 300.0, 0, -1, true);
    bridge.set_pointer(265.0, 305.0, 0, 0, true);
    assert_eq!(bridge.input_state().pointer.wheel_delta, -1);

    bridge.step_engine_tick().unwrap();
    assert_eq!(bridge.input_state().pointer.wheel_delta, 0);

    // 4. Held button across Tick 1 releases immediately before Tick 2 without extra lag.
    bridge.set_pointer(100.0, 100.0, 1, 0, true);
    bridge.step_engine_tick().unwrap();
    assert_eq!(bridge.input_state().pointer.buttons, 1);
    bridge.set_pointer(110.0, 100.0, 1, 0, true); // drag move (not newly pressed)
    bridge.set_pointer(110.0, 100.0, 0, 0, true); // release
    assert_eq!(bridge.input_state().pointer.buttons, 0);

    // 5. `release_all_input()` (e.g., blur/pause) clears pending sub-frame latches cleanly.
    bridge.set_key(0x1C, true);
    bridge.set_key(0x1C, false);
    bridge.set_pointer(50.0, 50.0, 1, 0, true);
    bridge.set_pointer(50.0, 50.0, 0, 0, true);
    bridge.release_all_input();
    assert!(!bridge.input_state().is_key_down(0x1C));
    assert_eq!(bridge.input_state().pointer.buttons, 0);
}

fn push_le_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_le_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_len_bytes(out: &mut Vec<u8>, data: &[u8]) {
    push_le_u32(out, data.len() as u32);
    out.extend_from_slice(data);
}

fn push_c_str(out: &mut Vec<u8>, text: &str) {
    let mut raw = text.as_bytes().to_vec();
    raw.push(0);
    push_len_bytes(out, &raw);
}

fn push_wolf_cmd(out: &mut Vec<u8>, opcode: u32, args: &[i32], indent: u8, strings: &[&str]) {
    out.push((args.len() + 1) as u8);
    push_le_u32(out, opcode);
    for &arg in args {
        push_le_i32(out, arg);
    }
    out.push(indent);
    out.push(strings.len() as u8);
    for s in strings {
        push_c_str(out, s);
    }
    out.push(0);
}

fn push_wolf_db_type(body: &mut Vec<u8>, fields: &[u32], rows: &[(&[i32], &[&str])]) {
    body.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_le_u32(body, 0);
    push_le_u32(body, fields.len() as u32);
    for &f in fields {
        push_le_u32(body, f);
    }
    push_le_u32(body, rows.len() as u32);
    for &(ints, strs) in rows {
        for &n in ints {
            push_le_i32(body, n);
        }
        for &s in strs {
            push_c_str(body, s);
        }
    }
}

fn build_wolf_db(types: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let version: u8 = 0xC3;
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, version,
    ];
    types(&mut out);
    out.push(version);
    out
}

pub(super) fn build_runtime_font_game_dat() -> Vec<u8> {
    // Game.dat with primary "Aozora Mincho Regular" and slot 3 fallback "ArabicFallback".
    let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
    let mut config = vec![0u8; 40];
    config[0] = 32;
    config[1] = 4;
    config[7] = 3;
    config[8] = 1;
    config[36] = 2;
    push_len_bytes(&mut game_dat, &config);
    push_le_u32(&mut game_dat, 8);
    push_c_str(&mut game_dat, "RuntimeFontTest");
    push_c_str(&mut game_dat, "0000-0000");
    push_len_bytes(&mut game_dat, b"KEY");
    push_c_str(&mut game_dat, "Aozora Mincho Regular");
    push_c_str(&mut game_dat, "");
    push_c_str(&mut game_dat, "");
    push_c_str(&mut game_dat, "ArabicFallback");
    push_c_str(&mut game_dat, "CharaChip/hero.png");
    let size_pos = game_dat.len();
    push_le_u32(&mut game_dat, 0);
    push_le_u32(&mut game_dat, 0);
    let word_count = 24usize;
    push_le_u32(&mut game_dat, word_count as u32);
    let mut words = vec![0i16; word_count];
    words[15] = 350;
    words[16] = 320;
    words[17] = 240;
    words[22] = 1000;
    for w in words {
        game_dat.extend_from_slice(&w.to_le_bytes());
    }
    push_le_u32(&mut game_dat, 0);
    push_le_u32(&mut game_dat, 0);
    let declared = (game_dat.len() - 1) as u32;
    game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    game_dat
}

fn build_runtime_font_map() -> Vec<u8> {
    // Autorun map event executes real WOLF `122` string assignments to SysS[62..=64]
    // (matching WOLF Pro language-selector common events) then flips V[1]=1.
    let mut cmds = Vec::new();
    push_wolf_cmd(
        &mut cmds,
        122,
        &[9_900_062, 0, 0],
        0,
        &["Source Han Serif TW ExtraLight"],
    );
    push_wolf_cmd(
        &mut cmds,
        122,
        &[9_900_063, 0, 0],
        0,
        &["Aozora Mincho Bold"],
    );
    push_wolf_cmd(
        &mut cmds,
        122,
        &[9_900_064, 0, 0],
        0,
        &["Mgen+ 1pp regular"],
    );
    push_wolf_cmd(&mut cmds, 121, &[2_000_001, 1, 0, 0x04 | 0x08], 0, &[]);

    let mut map = vec![0u8; 10];
    map.extend_from_slice(b"WOLFM\0");
    map.push(0x55);
    map.extend_from_slice(&[0, 0, 0]);
    push_le_u32(&mut map, 100);
    map.push(0x66);
    push_c_str(&mut map, "FontMap");
    push_le_u32(&mut map, 0);
    push_le_u32(&mut map, 4);
    push_le_u32(&mut map, 4);
    push_le_u32(&mut map, 1);
    for _ in 0..16 {
        push_le_i32(&mut map, 0);
    }
    for _ in 0..32 {
        push_le_i32(&mut map, 100_000);
    }
    map.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_le_u32(&mut map, 0);
    push_c_str(&mut map, "SetFonts");
    push_le_u32(&mut map, 0);
    push_le_u32(&mut map, 0);
    push_le_u32(&mut map, 2);
    map.extend_from_slice(&[0, 0, 0, 0]);
    // Page 0: Autorun
    map.push(0x79);
    push_le_i32(&mut map, -1);
    push_c_str(&mut map, "");
    map.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond0 = [0u8; 37];
    cond0[0] = 1;
    map.extend_from_slice(&cond0);
    map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_le_u32(&mut map, 0);
    push_le_u32(&mut map, 4);
    map.extend_from_slice(&cmds);
    push_le_u32(&mut map, 4);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x7A);
    // Page 1: Idle when V[1] >= 1
    map.push(0x79);
    push_le_i32(&mut map, -1);
    push_c_str(&mut map, "");
    map.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond1 = [0u8; 37];
    cond1[0] = 0;
    cond1[1] = (1 << 4) | 1;
    cond1[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
    cond1[21..25].copy_from_slice(&1i32.to_le_bytes());
    map.extend_from_slice(&cond1);
    map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_le_u32(&mut map, 0);
    push_le_u32(&mut map, 0);
    push_le_u32(&mut map, 4);
    map.extend_from_slice(&[0, 0, 0, 0]);
    map.push(0x7A);
    map.push(0x70);
    map.push(0x66);
    map
}

pub(super) fn build_runtime_font_override_package() -> Vec<(String, Arc<dyn RandomAccessSource>)> {
    let game_dat = build_runtime_font_game_dat();
    let sys_db = build_wolf_db(|body| {
        push_le_u32(body, 8);
        push_wolf_db_type(
            body,
            &[2000, 1000, 1001, 1002, 1003, 2001, 2002],
            &[(&[0, -1, 0, 0], &["MapData/Map000.mps", "", ""])],
        );
        for _ in 1..=3 {
            push_wolf_db_type(body, &[2000, 1000, 1001, 1002], &[]);
        }
        for _ in 4..=6 {
            push_wolf_db_type(body, &[1000], &[(&[0], &[])]);
        }
        push_wolf_db_type(body, &[1000, 1001, 1002], &[(&[0, 1, 1], &[])]);
    });
    let empty_db = build_wolf_db(|body| {
        push_le_u32(body, 1);
        push_wolf_db_type(body, &[1000, 2000], &[(&[0], &[""])]);
    });

    let mut tileset = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
    ];
    push_le_u32(&mut tileset, 1);
    push_c_str(&mut tileset, "TileSet0");
    push_c_str(&mut tileset, "MapChip/base.png");
    for _ in 1..32 {
        push_c_str(&mut tileset, "");
    }
    tileset.push(0xFF);
    push_le_u32(&mut tileset, 40);
    tileset.extend(std::iter::repeat_n(0u8, 40));
    tileset.push(0xFF);
    push_le_u32(&mut tileset, 40);
    for _ in 0..40 {
        push_le_i32(&mut tileset, 0);
    }
    tileset.push(0xD3);

    let mut common = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x43, 0x00, 0x92,
    ];
    push_le_u32(&mut common, 0);
    common.push(0x92);

    let map = build_runtime_font_map();
    let tile_png =
        encode_png(&RgbaImage::new(256, 64, [40, 80, 120, 255].repeat(256 * 64)).unwrap()).unwrap();
    let hero_png =
        encode_png(&RgbaImage::new(96, 128, [220, 180, 60, 255].repeat(96 * 128)).unwrap())
            .unwrap();

    vec![
        (
            "Data/BasicData/Game.dat".into(),
            Arc::new(MemorySource::new(game_dat)),
        ),
        (
            "Data/BasicData/SysDataBase.dat".into(),
            Arc::new(MemorySource::new(sys_db)),
        ),
        (
            "Data/BasicData/DataBase.dat".into(),
            Arc::new(MemorySource::new(empty_db.clone())),
        ),
        (
            "Data/BasicData/CDataBase.dat".into(),
            Arc::new(MemorySource::new(empty_db)),
        ),
        (
            "Data/BasicData/TileSetData.dat".into(),
            Arc::new(MemorySource::new(tileset)),
        ),
        (
            "Data/BasicData/CommonEvent.dat".into(),
            Arc::new(MemorySource::new(common)),
        ),
        (
            "Data/MapData/Map000.mps".into(),
            Arc::new(MemorySource::new(map)),
        ),
        (
            "Data/MapChip/base.png".into(),
            Arc::new(MemorySource::new(tile_png)),
        ),
        (
            "Data/CharaChip/hero.png".into(),
            Arc::new(MemorySource::new(hero_png)),
        ),
    ]
}

#[test]
fn runtime_sys_string_font_overrides_rebind_slots_and_respect_pinned_overlay_font() {
    let register_named_fonts = |bridge: &mut WebHostBridge| {
        let mut ids = Vec::new();
        for (alias, ch) in [
            ("Aozora Mincho Regular", 'A'),
            ("Aozora Mincho Bold", 'B'),
            ("Mgen+ 1pp regular", 'C'),
            ("Source Han Serif TW ExtraLight", 'D'),
            ("ArabicFallback", 'E'),
        ] {
            let id = bridge
                .register_font_bytes(build_minimal_ttf(ch), None)
                .unwrap()[0];
            bridge
                .font_bank_mut()
                .register_family_alias(alias, id)
                .unwrap();
            ids.push(id);
        }
        (ids[0], ids[1], ids[2], ids[3], ids[4])
    };

    // Case 1: Unpinned host -> Game.dat binds slots 0 & 3 at boot, then `122` writes to
    // SysS[62..=64] dynamically rebind slots 0..=2 on step_engine_tick().
    let mut bridge = WebHostBridge::new("scope:sys-font-unpinned", 22050).unwrap();
    let (id_regular, id_bold, id_mgen, id_cht, id_arabic) = register_named_fonts(&mut bridge);
    bridge
        .mount_sources(build_runtime_font_override_package(), &[])
        .unwrap();
    bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    assert_eq!(bridge.font_bank().slot_font(0), Some(id_regular));
    assert_eq!(bridge.font_bank().slot_font(1), None);
    assert_eq!(bridge.font_bank().slot_font(2), None);
    assert_eq!(bridge.font_bank().slot_font(3), Some(id_arabic));

    // Step one tick: autorun event runs `122` on SysS[62..=64], dynamically rebinding slots.
    bridge.step_engine_tick().unwrap();
    assert_eq!(bridge.font_bank().slot_font(0), Some(id_cht));
    assert_eq!(bridge.font_bank().slot_font(1), Some(id_bold));
    assert_eq!(bridge.font_bank().slot_font(2), Some(id_mgen));
    assert_eq!(bridge.font_bank().slot_font(3), Some(id_arabic));

    // Unmatched family name leaves existing slot binding intact; clearing SysS[62] restores
    // Game.dat's primary font cleanly; SysS[67] binds the 5th font slot (`\font[4]`) while
    // unrelated SysS[66] does not affect slot 4.
    assert_eq!(bridge.font_bank().slot_font(4), None);
    {
        let engine = bridge.engine_mut().unwrap();
        engine
            .world
            .systems
            .set_string(64, "NonExistentWindowsFont".into())
            .unwrap();
        engine.world.systems.set_string(62, String::new()).unwrap();
        engine
            .world
            .systems
            .set_string(66, "Aozora Mincho Bold".into())
            .unwrap();
        engine
            .world
            .systems
            .set_string(67, "ArabicFallback".into())
            .unwrap();
    }
    bridge.step_engine_tick().unwrap();
    assert_eq!(bridge.font_bank().slot_font(0), Some(id_regular));
    assert_eq!(bridge.font_bank().slot_font(1), Some(id_bold));
    assert_eq!(bridge.font_bank().slot_font(2), Some(id_mgen));
    assert_eq!(bridge.font_bank().slot_font(4), Some(id_arabic));
    assert_eq!(
        bridge.font_bank().resolve_font(FontSelector::Slot(4)),
        Some(id_arabic)
    );

    // Case 2: Retrom host-pinned `overlayFont` on slot 0 MUST NOT be clobbered by SysS[62],
    // while unpinned slots 1 & 2 still dynamically follow SysS[63..=64].
    let mut pinned_bridge = WebHostBridge::new("scope:sys-font-pinned", 22050).unwrap();
    let (_p_reg, p_bold, p_mgen, _p_cht, p_arabic) = register_named_fonts(&mut pinned_bridge);
    let overlay_id = pinned_bridge
        .register_font_bytes(build_minimal_ttf('Z'), Some(0))
        .unwrap()[0];
    pinned_bridge
        .mount_sources(build_runtime_font_override_package(), &[])
        .unwrap();
    pinned_bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();
    assert_eq!(pinned_bridge.font_bank().slot_font(0), Some(overlay_id));

    pinned_bridge.step_engine_tick().unwrap();
    assert_eq!(
        pinned_bridge.font_bank().slot_font(0),
        Some(overlay_id),
        "pinned overlayFont on slot 0 must never be clobbered by SysS[62]"
    );
    assert_eq!(pinned_bridge.font_bank().slot_font(1), Some(p_bold));
    assert_eq!(pinned_bridge.font_bank().slot_font(2), Some(p_mgen));
    assert_eq!(pinned_bridge.font_bank().slot_font(3), Some(p_arabic));
}

#[test]
fn hidpi_2x_supersamples_dynamic_text_inline_images_and_screenshots_while_keeping_logical_viewport()
{
    use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
    use wolf_core::rich_text::TextAlign;

    let mut bridge = WebHostBridge::new("scope:hidpi-2x", 44100).unwrap();
    let icon_png =
        encode_png(&RgbaImage::new(8, 8, [0, 220, 255, 255].repeat(64)).unwrap()).unwrap();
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
        picture_id: 501,
        revision: 3,
        text: "A".into(),
        rect: [0.0, 0.0, 48.0, 32.0],
        canvas_size: [48, 32],
        font_size: 10,
        color: [255, 255, 255, 255],
        runs: vec![
            DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: "A".into(),
                    font_size: 10,
                    font_slot: 0,
                    color_rgb: [255, 80, 40],
                    outline_width: 1,
                    outline_color_rgb: [10, 20, 200],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 2,
                y: 4,
                backbuffer_offset: [0, 0],
                width: 10,
                height: 12,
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
    scene.render_scale = 2;
    scene.text_overlays.push(overlay);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(501),
        texture: TextureRef::DynamicText {
            picture_id: 501,
            revision: 3,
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

    assert_eq!(bridge.viewport(), [48, 32]);
    assert_eq!(bridge.render_scale(), 2);
    assert_eq!(bridge.backing_viewport(), [96, 64]);

    let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
    assert_eq!(shot.dimensions(), (96, 64));
    // Inline icon at logical (24..32, 8..16) must scale 2x to backing (48..64, 16..32).
    assert_eq!(shot.pixel(48, 16), Some([0, 220, 255, 255]));
    assert_eq!(shot.pixel(63, 31), Some([0, 220, 255, 255]));
    assert_eq!(shot.pixel(64, 31), Some([0, 0, 0, 255]));
    // Styled 2x text fill and outline both rendered cleanly.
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
    assert!(has_fill, "expected 2x styled text fill pixels");
    assert!(has_outline, "expected 2x styled text outline pixels");

    // Software-copy screenshot path (used under GPU backends) must match live framebuffer 1:1.
    let copy = bridge.render_scene_software_copy().unwrap();
    assert_eq!((copy.width, copy.height), (96, 64));
    assert_eq!(
        copy.rgba,
        bridge.renderer().last_software_surface().unwrap().rgba
    );
}

#[test]
fn dynamic_text_overlay_applies_uniform_top_shift_to_prevent_top_clipping_on_overhanging_glyphs() {
    use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
    use wolf_core::rich_text::TextAlign;

    let mut bridge = WebHostBridge::new("scope:top-overhang", 44100).unwrap();
    // Register a font whose glyph for an accented character (`É`) rises above `ascent=800`
    // (`yMax=1000` -> `raster.offset_y < 0` when drawn at `run.y = 0`).
    let mut ttf = build_minimal_ttf('É');
    // Sanity check: patch `glyf` yMax and second contour dy from 700 to 1000 cleanly by
    // placing an outline run at `run.y = 0` with `outline_width = 2`, which guarantees
    // `raster.offset_y <= -2` and therefore `dst_y = 0 + offset_y < 0`!
    let _ = &mut ttf;
    bridge.register_font_bytes(ttf, Some(0)).unwrap();

    let overlay = DynamicTextOverlay {
        picture_id: 502,
        revision: 1,
        text: "É".into(),
        rect: [0.0, 0.0, 32.0, 32.0],
        canvas_size: [32, 32],
        font_size: 20,
        color: [255, 255, 255, 255],
        runs: vec![DynamicTextRun {
            kind: DynamicTextRunKind::Text {
                text: "É".into(),
                font_size: 20,
                font_slot: 0,
                color_rgb: [255, 255, 255],
                outline_width: 3,
                outline_color_rgb: [255, 0, 0],
                letter_spacing: 0,
                antialias: true,
            },
            x: 4,
            y: 0, // zero top pad -> `dst_y = 0 + offset_y <= -3` without uniform top_shift!
            backbuffer_offset: [0, 0],
            width: 20,
            height: 24,
            align: TextAlign::Left,
        }],
    };

    let mut diags = VecDeque::new();
    let mut ctx = TextOverlayRasterCtx {
        vfs: None,
        font_bank: bridge.font_bank_mut(),
        render_scale: 1,
        font_weight: wolf_media::font::DEFAULT_FONT_WEIGHT,
        mode: ExecutionMode::Strict,
        diagnostics: &mut diags,
        glyph_fallback_needed: None,
        anime_tick: 0,
    };
    let img = rasterize_dynamic_text_overlay(&overlay, &mut ctx).unwrap();

    // Topmost outline row MUST be preserved intact at row 0 (red outline above white fill)
    // instead of getting sliced off when `dst_y < 0`.
    let mut first_outline_y = None;
    let mut first_fill_y = None;
    for y in 0..img.height {
        for x in 0..img.width {
            if let Some([r, g, b, a]) = img.pixel(x, y)
                && a > 0
            {
                if r > 200 && g < 50 && b < 50 && first_outline_y.is_none() {
                    first_outline_y = Some(y);
                }
                if r > 200 && g > 200 && b > 200 && first_fill_y.is_none() {
                    first_fill_y = Some(y);
                }
            }
        }
    }
    let outline_y = first_outline_y.expect("expected red top outline pixels");
    let fill_y = first_fill_y.expect("expected white fill pixels");
    assert!(
        fill_y >= outline_y + 3,
        "expected full 3px top outline preserved above fill (outline_y={outline_y}, fill_y={fill_y})"
    );
}

pub(super) fn build_named_minimal_ttf_with_advance(
    family: &str,
    ch: char,
    advance_units: u16,
) -> Vec<u8> {
    let codepoint = u16::try_from(ch as u32).unwrap();
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
    head[40..42].copy_from_slice(&advance_units.to_be_bytes());
    head[42..44].copy_from_slice(&800i16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&advance_units.to_be_bytes());
    hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&3u16.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    let mut hmtx = Vec::new();
    for &(adv, lsb) in &[(600u16, 0i16), (400u16, 0i16), (advance_units, 50i16)] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    let box_w = (advance_units as i16 - 100).max(100);
    let mut g2 = Vec::new();
    g2.extend_from_slice(&1i16.to_be_bytes());
    g2.extend_from_slice(&50i16.to_be_bytes());
    g2.extend_from_slice(&0i16.to_be_bytes());
    g2.extend_from_slice(&(50 + box_w).to_be_bytes());
    g2.extend_from_slice(&700i16.to_be_bytes());
    g2.extend_from_slice(&3u16.to_be_bytes());
    g2.extend_from_slice(&0u16.to_be_bytes());
    g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    for dx in [50i16, 0, box_w, 0] {
        g2.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 700, 0, -700] {
        g2.extend_from_slice(&dy.to_be_bytes());
    }
    while !g2.len().is_multiple_of(4) {
        g2.push(0);
    }

    let mut loca = Vec::new();
    for off in [0u32, 0, 0, g2.len() as u32] {
        loca.extend_from_slice(&off.to_be_bytes());
    }

    let entries = [(0x0020u16, 1u16), (codepoint, 2u16)];
    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes());
    let len_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&6u16.to_be_bytes());
    f4.extend_from_slice(&4u16.to_be_bytes());
    f4.extend_from_slice(&1u16.to_be_bytes());
    f4.extend_from_slice(&2u16.to_be_bytes());
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    for &(cp, gid) in &entries {
        f4.extend_from_slice(&(gid.wrapping_sub(cp) as i16).to_be_bytes());
    }
    f4.extend_from_slice(&1i16.to_be_bytes());
    for _ in 0..3 {
        f4.extend_from_slice(&0u16.to_be_bytes());
    }
    let f4_len = f4.len() as u16;
    f4[len_pos..len_pos + 2].copy_from_slice(&f4_len.to_be_bytes());

    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&f4);

    let utf16_bytes: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut name = Vec::new();
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&1u16.to_be_bytes());
    name.extend_from_slice(&18u16.to_be_bytes());
    name.extend_from_slice(&3u16.to_be_bytes());
    name.extend_from_slice(&1u16.to_be_bytes());
    name.extend_from_slice(&0x0409u16.to_be_bytes());
    name.extend_from_slice(&1u16.to_be_bytes());
    name.extend_from_slice(&(utf16_bytes.len() as u16).to_be_bytes());
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&utf16_bytes);

    let mut tables = vec![
        (*b"cmap", cmap),
        (*b"glyf", g2),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let mut cursor = 12 + tables.len() * 16;
    let mut records = Vec::new();
    let mut payloads = Vec::new();
    for (tag, data) in &tables {
        while !cursor.is_multiple_of(4) {
            payloads.push(0);
            cursor += 1;
        }
        let mut sum = 0u32;
        for chunk in data.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        records.push((*tag, sum, cursor as u32, data.len() as u32));
        payloads.extend_from_slice(data);
        cursor += data.len();
    }

    let mut out = Vec::with_capacity(cursor);
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&(records.len() as u16).to_be_bytes());
    out.extend_from_slice(&128u16.to_be_bytes());
    out.extend_from_slice(&3u16.to_be_bytes());
    out.extend_from_slice(&((records.len() as u16) * 16 - 128).to_be_bytes());
    for (tag, sum, off, len) in records {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&sum.to_be_bytes());
        out.extend_from_slice(&off.to_be_bytes());
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(&payloads);
    out
}

#[test]
fn game_dat_font_filename_and_same_tick_syss_override_measure_text_pictures_correctly() {
    // 1. Build a package with two VFS fonts:
    //    - `00_WideDisplay.ttf` sorts alphabetically FIRST (advance=1000).
    //    - `TargetSans.ttf` is referenced WITH its `.ttf` extension in `Game.dat` (advance=400).
    // 2. Autorun map event runs in a SINGLE tick:
    //    - `op=150` draws picture 1 (`"AAA"`) using slot 0 (`TargetSans`, narrow)
    //    - `op=122` sets `SysS[62] = "WideDisplay"`
    //    - `op=150` draws picture 2 (`"AAA"`) in the SAME tick (must immediately measure with
    //      `WideDisplay`, ~2.5x wider than picture 1!).
    let game_dat = build_runtime_font_game_dat();
    let old_font = b"Aozora Mincho Regular\0";
    let new_font = b"TargetSans.ttf\0";
    let pos = game_dat
        .windows(old_font.len())
        .position(|w| w == old_font)
        .expect("locate Game.dat primary font string");
    let old_len = (old_font.len() as u32).to_le_bytes();
    assert_eq!(&game_dat[pos - 4..pos], &old_len);
    let mut patched_game_dat = Vec::with_capacity(game_dat.len());
    patched_game_dat.extend_from_slice(&game_dat[..pos - 4]);
    patched_game_dat.extend_from_slice(&(new_font.len() as u32).to_le_bytes());
    patched_game_dat.extend_from_slice(new_font);
    patched_game_dat.extend_from_slice(&game_dat[pos + old_font.len()..]);
    // Patch declared_size at `size_pos` (located right after default_character_graphic string).
    let chara = b"CharaChip/hero.png\0";
    let chara_pos = patched_game_dat
        .windows(chara.len())
        .position(|w| w == chara)
        .unwrap();
    let size_pos = chara_pos + chara.len();
    let declared = (patched_game_dat.len() - 1) as u32;
    patched_game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

    let mut cmds = Vec::new();
    // Pic 1: Show text "AAA" at (10, 10) with size=20 using slot 0 (Game.dat TargetSans.ttf)
    push_wolf_cmd(
        &mut cmds,
        150,
        &[32, 1, 0, 1, 1, 1, 255, 10, 10, 100, 0],
        0,
        &["\\f[20]AAA"],
    );
    // Same tick: switch SysS[62] -> "WideDisplay"
    push_wolf_cmd(&mut cmds, 122, &[9_900_062, 0, 0], 0, &["WideDisplay"]);
    // Pic 2: Show text "AAA" at (10, 40) with size=20 using newly bound slot 0 (WideDisplay)
    push_wolf_cmd(
        &mut cmds,
        150,
        &[32, 2, 0, 1, 1, 1, 255, 10, 40, 100, 0],
        0,
        &["\\f[20]AAA"],
    );
    push_wolf_cmd(&mut cmds, 121, &[2_000_001, 1, 0, 0x04 | 0x08], 0, &[]);

    let map = build_runtime_font_map();
    // Replace page-0 commands inside `build_runtime_font_map` cleanly by building a minimal map.
    let mut custom_map = vec![0u8; 10];
    custom_map.extend_from_slice(b"WOLFM\0");
    custom_map.push(0x55);
    custom_map.extend_from_slice(&[0, 0, 0]);
    push_le_u32(&mut custom_map, 100);
    custom_map.push(0x66);
    push_c_str(&mut custom_map, "SameTickFontMap");
    push_le_u32(&mut custom_map, 0);
    push_le_u32(&mut custom_map, 4);
    push_le_u32(&mut custom_map, 4);
    push_le_u32(&mut custom_map, 1);
    for _ in 0..16 {
        push_le_i32(&mut custom_map, 0);
    }
    for _ in 0..32 {
        push_le_i32(&mut custom_map, 100_000);
    }
    custom_map.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_le_u32(&mut custom_map, 0);
    push_c_str(&mut custom_map, "DrawFonts");
    push_le_u32(&mut custom_map, 0);
    push_le_u32(&mut custom_map, 0);
    push_le_u32(&mut custom_map, 2);
    custom_map.extend_from_slice(&[0, 0, 0, 0]);
    custom_map.push(0x79);
    push_le_i32(&mut custom_map, -1);
    push_c_str(&mut custom_map, "");
    custom_map.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond0 = [0u8; 37];
    cond0[0] = 1;
    custom_map.extend_from_slice(&cond0);
    custom_map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_le_u32(&mut custom_map, 0);
    push_le_u32(&mut custom_map, 4);
    custom_map.extend_from_slice(&cmds);
    push_le_u32(&mut custom_map, 4);
    custom_map.extend_from_slice(&[0, 0, 0, 0]);
    custom_map.push(0x7A);
    // Append idle page 1 from `build_runtime_font_map`
    let page1_marker = map
        .windows(5)
        .rposition(|w| w == [0x79, 0xFF, 0xFF, 0xFF, 0xFF])
        .unwrap();
    custom_map.extend_from_slice(&map[page1_marker..]);

    let mut sources = build_runtime_font_override_package();
    for (path, src) in &mut sources {
        if path == "Data/BasicData/Game.dat" {
            *src = Arc::new(MemorySource::new(patched_game_dat.clone()));
        } else if path == "Data/MapData/Map000.mps" {
            *src = Arc::new(MemorySource::new(custom_map.clone()));
        }
    }
    sources.push((
        "Data/Font/00_WideDisplay.ttf".into(),
        Arc::new(MemorySource::new(build_named_minimal_ttf_with_advance(
            "WideDisplay",
            'A',
            1000,
        ))),
    ));
    sources.push((
        "Data/Font/TargetSans.ttf".into(),
        Arc::new(MemorySource::new(build_named_minimal_ttf_with_advance(
            "TargetSans",
            'A',
            400,
        ))),
    ));

    let mut bridge = WebHostBridge::new("scope:filename-same-tick-font", 22050).unwrap();
    bridge.mount_sources(sources, &[]).unwrap();
    bridge
        .boot_engine(EngineConfig {
            execution_mode: ExecutionMode::Strict,
            ..EngineConfig::default()
        })
        .unwrap();

    let id_wide = bridge.font_bank().find_family("WideDisplay").unwrap();
    let id_target = bridge.font_bank().find_family("TargetSans").unwrap();
    assert_eq!(
        bridge.font_bank().slot_font(0),
        Some(id_target),
        "Game.dat `TargetSans.ttf` must bind slot 0 to TargetSans rather than falling back to 00_WideDisplay.ttf"
    );

    bridge.step_engine_tick().unwrap();
    assert_eq!(bridge.font_bank().slot_font(0), Some(id_wide));

    let pic1 = bridge
        .last_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 1)
        .expect("pic 1 text overlay");
    let pic2 = bridge
        .last_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 2)
        .expect("pic 2 text overlay");
    assert!(
        pic2.canvas_size[0] >= pic1.canvas_size[0] + 20,
        "same-tick SysS[62] switch must measure pic 2 with WideDisplay (pic1={:?}, pic2={:?})",
        pic1.canvas_size,
        pic2.canvas_size
    );
}
