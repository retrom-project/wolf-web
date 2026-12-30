//! Comprehensive wire & `EngineSnapshot` bidirectional roundtrip tests for M5 (`key_assigns`
//! <-> `Sys[52..=57]`/`SysS[1..=6]`), M6 (Section 3 `SysS[]` strings + parallax/fog overrides),
//! M7 (`Chara` extended effects/overlays/shadow/attachments, `Pic` `shape_meta`, `<XY_IMAGE>`,
//! `Swing cur_x/cur_y`, `tile_flags` prefix + diagnostics), and C4 (`v137` HSB/blur filters,
//! `v141` `InputPolicy`, `v142` `Sys[146]`, `v147` audio pan & `Sys[99]`).

use super::import_tests::{TestAssets, setup_two_map_engine};
use super::types::{pad_mask_to_sys_code, sys_code_to_pad_mask};
use super::*;
use crate::audio::AudioSpec;
use crate::engine::WolfEngine;
use crate::host::{AssetHost, AudioBus, InputPolicy};
use crate::picture::{
    NativeDynamicRgbaPicRestore, NativeGeneratedPicRestore, NativeImagePicRestore, NativePicCommon,
    NativePicEffectsRestore, PictureSource, ShapeKind, SwingState,
};
use crate::render_scene::BlendMode;
use crate::save::EngineSnapshot;
use crate::scene::{ActorAutoFlash, ActorFlash, ScalarTween};
use crate::vm::VmConfig;
use crate::world::DatabaseBank;
use wolf_data::{ParseOptions, TextEncoding, parse_game, parse_tilesets};

fn make_engine_and_assets() -> (WolfEngine, TestAssets) {
    let mut assets = TestAssets::new();
    let (engine, _) = setup_two_map_engine(&mut assets);
    (engine, assets)
}

fn import_roundtrip(raw: &[u8], engine: &WolfEngine, assets: &mut TestAssets) -> EngineSnapshot {
    let parse_opts = ParseOptions::default();
    let game_config = parse_game(
        &assets.read_bytes("BasicData/Game.dat").unwrap(),
        &parse_opts,
    )
    .unwrap();
    let tilesets = parse_tilesets(
        &assets.read_bytes("BasicData/TileSetData.dat").unwrap(),
        &parse_opts,
    )
    .unwrap();
    let ctx = NativeSavImportCtx {
        game_identity: &engine.game_identity,
        parse_opts: &parse_opts,
        game_config: &game_config,
        tilesets: &tilesets,
        viewport: engine.viewport,
        base_screen_scale: 1,
        boot_static_databases: &engine.world.databases,
        vm_config: VmConfig::default(),
        text_encoding: TextEncoding::Auto,
        text_hook: None,
    };
    match import_native_sav_to_snapshot(raw, &ctx, assets).expect("import should not hard-error") {
        NativeSavImportOutcome::Imported(snap) => *snap,
        NativeSavImportOutcome::VariableOnly(_) => panic!("expected playable map snapshot"),
        NativeSavImportOutcome::CorruptCdb(diags) => {
            panic!("unexpected corrupt CDB diagnostics: {diags:?}")
        }
        NativeSavImportOutcome::NotNativeOrInvalid => panic!("expected valid native sav"),
    }
}

#[test]
fn sec3_key_assigns_sync_sys52_to_57_and_binding_labels_bidirectionally() {
    // 1. Direct DxLib pad bitmask <-> WOLF Sys[55..=57] (`301..=320`) conversion bounds.
    for code in 301..=320 {
        let mask = sys_code_to_pad_mask(code, 16);
        assert_eq!(pad_mask_to_sys_code(mask), Some(code));
    }
    assert_eq!(pad_mask_to_sys_code(0), None);
    assert_eq!(pad_mask_to_sys_code(8), None);
    assert_eq!(pad_mask_to_sys_code(0x30), None); // non-power-of-two
    assert_eq!(sys_code_to_pad_mask(0, 32), 32);
    assert_eq!(sys_code_to_pad_mask(321, 64), 64);

    // 2. Full EngineSnapshot -> native .sav -> decode + import roundtrip with custom bindings.
    let (mut engine, mut assets) = make_engine_and_assets();
    engine.world.systems.set_number(52, 130); // DIK 30 ('A')
    engine.world.systems.set_number(53, 131); // DIK 31 ('S')
    engine.world.systems.set_number(54, 132); // DIK 32 ('D')
    engine.world.systems.set_number(55, 304); // Pad button 4 -> 16 << 3 = 128
    engine.world.systems.set_number(56, 305); // Pad button 5 -> 16 << 4 = 256
    engine.world.systems.set_number(57, 320); // Pad button 20 -> 16 << 19
    let snap = engine.create_snapshot();

    let raw = export_snapshot_to_native_sav(&snap, &NativeSavExportOptions::default()).unwrap();
    let (_, payload) = decrypt_native_sav(&raw).unwrap();
    let expected_keys = [130, 128, 131, 256, 132, 16 << 19];
    let needle: Vec<u8> = expected_keys
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect();
    assert!(
        payload.windows(needle.len()).any(|w| w == needle),
        "exported Sec 3 wire payload must carry exact custom key_assigns"
    );

    let decoded = decode_native_sav(&raw, &DatabaseBank::default()).unwrap();
    assert_eq!(decoded.media.key_assigns, expected_keys);
    assert_eq!(decoded.world.systems.number(52), 130);
    assert_eq!(decoded.world.systems.number(53), 131);
    assert_eq!(decoded.world.systems.number(54), 132);
    assert_eq!(decoded.world.systems.number(55), 304);
    assert_eq!(decoded.world.systems.number(56), 305);
    assert_eq!(decoded.world.systems.number(57), 320);
    assert_eq!(decoded.world.systems.string(1), "A");
    assert_eq!(decoded.world.systems.string(2), "S");
    assert_eq!(decoded.world.systems.string(3), "D");
    assert_eq!(decoded.world.systems.string(4), "ボタン4");
    assert_eq!(decoded.world.systems.string(5), "ボタン5");
    assert_eq!(decoded.world.systems.string(6), "ボタン20");

    let restored = import_roundtrip(&raw, &engine, &mut assets);
    for (slot, expected) in [
        (52, 130),
        (53, 131),
        (54, 132),
        (55, 304),
        (56, 305),
        (57, 320),
    ] {
        assert_eq!(restored.world.systems.number(slot), expected);
    }
    assert_eq!(restored.world.systems.string(1), "A");
    assert_eq!(restored.world.systems.string(6), "ボタン20");

    // 3. Unset/zero `Sys[52..=57]` falls back cleanly to DEFAULT_NATIVE_KEY_ASSIGNS (`144/16/145/32/146/64`).
    let mut default_snap = snap;
    for slot in 52..=57 {
        default_snap.world.systems.numbers.remove(&slot);
    }
    let raw_def =
        export_snapshot_to_native_sav(&default_snap, &NativeSavExportOptions::default()).unwrap();
    let dec_def = decode_native_sav(&raw_def, &DatabaseBank::default()).unwrap();
    assert_eq!(dec_def.media.key_assigns, DEFAULT_NATIVE_KEY_ASSIGNS);
    assert_eq!(dec_def.world.systems.number(52), 144);
    assert_eq!(dec_def.world.systems.number(55), 301);
    assert_eq!(dec_def.world.systems.number(57), 303);
}

#[test]
fn sec3_syss_strings_parallax_fog_window_title_and_fonts_roundtrip() {
    let (mut engine, mut assets) = make_engine_and_assets();
    assets.insert_image("Picture/SkyBg.png", [128, 128]);
    assets.insert_image("Picture/MistFog.png", [64, 64]);

    engine
        .world
        .systems
        .set_string(26, "\\c[3]".to_owned())
        .unwrap();
    engine
        .world
        .systems
        .set_string(27, "\\c[0]".to_owned())
        .unwrap();
    engine.world.systems.set_number(66, -2);
    engine.world.systems.set_number(67, 5);
    engine.world.systems.set_number(68, -3);
    engine
        .world
        .systems
        .set_string(30, "Picture/SkyBg.png".to_owned())
        .unwrap();
    engine.world.systems.set_number(61, -2);
    engine.world.systems.set_number(62, 4);
    engine.world.systems.set_number(63, 2);
    engine.world.systems.set_number(64, 1);
    engine.world.systems.set_number(65, 180);
    engine
        .world
        .systems
        .set_string(31, "Picture/MistFog.png".to_owned())
        .unwrap();
    engine
        .world
        .systems
        .set_string(60, "カスタムウィンドウ題名".to_owned())
        .unwrap();
    for (slot, name) in [
        (62, "FontMain"),
        (63, "FontSerif"),
        (64, "FontMono"),
        (65, "FontPixel"),
        (67, "FontAlt"),
    ] {
        engine
            .world
            .systems
            .set_string(slot, name.to_owned())
            .unwrap();
    }

    let snap = engine.create_snapshot();
    for opts in [
        NativeSavExportOptions::default(),
        NativeSavExportOptions {
            save_version: 140,
            encryption_mode: 0x02,
            is_utf8: false,
            text_encoding: TextEncoding::Cp932,
            ..NativeSavExportOptions::default()
        },
    ] {
        let raw = export_snapshot_to_native_sav(&snap, &opts).unwrap();
        let restored = import_roundtrip(&raw, &engine, &mut assets);
        assert_eq!(restored.world.systems.string(26), "\\c[3]");
        assert_eq!(restored.world.systems.string(27), "\\c[0]");
        assert_eq!(restored.world.systems.string(30), "Picture/SkyBg.png");
        assert_eq!(restored.world.systems.string(31), "Picture/MistFog.png");
        assert_eq!(restored.world.systems.string(60), "カスタムウィンドウ題名");
        assert_eq!(restored.world.systems.string(62), "FontMain");
        assert_eq!(restored.world.systems.string(63), "FontSerif");
        assert_eq!(restored.world.systems.string(64), "FontMono");
        assert_eq!(restored.world.systems.string(65), "FontPixel");
        assert_eq!(restored.world.systems.string(67), "FontAlt");

        let sc = restored.scene.as_ref().expect("scene present");
        assert_eq!(sc.parallax.path, "Picture/SkyBg.png");
        assert_eq!(sc.parallax.parallax_id, -2);
        assert_eq!((sc.parallax.scroll_x, sc.parallax.scroll_y), (5, -3));
        assert_eq!(sc.parallax.image_size, [128, 128]);
        assert_eq!(sc.fog.path, "Picture/MistFog.png");
        assert_eq!(sc.fog.fog_id, -2);
        assert_eq!((sc.fog.scroll_x, sc.fog.scroll_y), (4, 2));
        assert_eq!(sc.fog.blend_mode, 1);
        assert_eq!(sc.fog.opacity, 180);
        assert_eq!(sc.fog.image_size, [64, 64]);
    }
}

#[test]
fn sec3_v137_screen_filters_v141_input_policy_v142_sys146_and_v147_audio_pan_roundtrip() {
    let (mut engine, mut assets) = make_engine_and_assets();

    // C4a: Section 3 v137 Sys[139] + in-flight map & screen HSB/blur filters (relative & hue-lock).
    engine.world.systems.set_number(139, 1);
    let expected_filters = NativeScreenFilters {
        enabled: true,
        map_hsb: NativeHsbTween {
            from: [-45, 20, -10],
            to: [90, -120, 60],
            duration: 40,
            remaining: 15,
            hue_lock: false,
        },
        map_blur: NativeBlurTween {
            from: 2,
            to: 10,
            duration: 24,
            remaining: 9,
        },
        screen_hsb: NativeHsbTween {
            from: [120, 0, 0],
            to: [240, 80, -30],
            duration: 30,
            remaining: 12,
            hue_lock: true,
        },
        screen_blur: NativeBlurTween {
            from: 0,
            to: 6,
            duration: 18,
            remaining: 7,
        },
    };
    engine.pictures.set_native_screen_filters(expected_filters);

    // C4b: Section 3 v141 InputPolicy (logical/player buttons, raw keys, mouse, pad).
    let mut policy = InputPolicy::default();
    policy.update(0x200 | 0x02); // disable Cancel logical + player
    policy.update(0x100 | 0x01); // disable Decide player only (logical stays enabled)
    policy.update_with_arg(0x1000_0100, Some(130)); // disable raw key DIK 30
    policy.update_with_arg(0x1000_0100, Some(355)); // disable raw key DIK 255
    policy.update_with_arg(0x1000_0101, None); // disable mouse
    engine.vm.input_policy = policy;

    // C4c: Section 3 v142 Sys[146] = 0 & v147 Sys[99] = 2 + BGM/BGS stereo pan.
    engine.world.systems.set_number(146, 0);
    engine.world.systems.set_number(99, 2);
    engine
        .audio
        .apply_spec(
            AudioSpec {
                bus: AudioBus::Bgm,
                row: -2,
                path: Some("BGM/pan_theme.ogg".into()),
                volume: 88,
                duration: 0,
                group: 0,
                action: 0,
                seek_ms: 0,
                pan: -180,
                pitch: 105,
                loop_start_ms: 1234,
            },
            false,
        )
        .unwrap();
    engine
        .audio
        .apply_spec(
            AudioSpec {
                bus: AudioBus::Bgs,
                row: -2,
                path: Some("BGS/wind_right.ogg".into()),
                volume: 64,
                duration: 0,
                group: 2,
                action: 0,
                seek_ms: 0,
                pan: 210,
                pitch: 95,
                loop_start_ms: 500,
            },
            false,
        )
        .unwrap();

    let snap = engine.create_snapshot();
    let raw = export_snapshot_to_native_sav(&snap, &NativeSavExportOptions::default()).unwrap();
    let decoded = decode_native_sav(&raw, &DatabaseBank::default()).unwrap();
    assert_eq!(decoded.world.systems.number(139), 1);
    assert_eq!(decoded.world.systems.number(146), 0);
    assert_eq!(decoded.world.systems.number(99), 2);
    assert_eq!(decoded.media.screen_filters, expected_filters);
    assert_eq!(decoded.media.input_policy, Some(policy));
    assert_eq!(decoded.media.bgm.as_ref().unwrap().pan, -180);
    assert_eq!(decoded.media.bgs[0].channel, 2);
    assert_eq!(decoded.media.bgs[0].pan, 210);

    let restored = import_roundtrip(&raw, &engine, &mut assets);
    assert_eq!(
        restored.pictures.export_native_screen_filters(),
        expected_filters
    );
    assert_eq!(restored.vm.input_policy, policy);
    assert_eq!(restored.world.systems.number(139), 1);
    assert_eq!(restored.world.systems.number(146), 0);
    assert_eq!(restored.world.systems.number(99), 2);
    assert_eq!(restored.world.systems.number(93), -180);
    assert_eq!(restored.world.systems.number(94), 210);
    assert_eq!(restored.world.systems.string(33), "BGM/pan_theme.ogg");
    assert_eq!(restored.world.systems.string(34), "BGS/wind_right.ogg");
    assert_eq!(restored.audio.active_bgm_pan(), -180);
    assert_eq!(restored.audio.active_bgs_pan(2), 210);

    // Also verify default `InputPolicy::default()` writes all-`0x01` (not zero lockout!) at `sver=158`.
    let (default_engine, _) = make_engine_and_assets();
    let def_raw = export_snapshot_to_native_sav(
        &default_engine.create_snapshot(),
        &NativeSavExportOptions::default(),
    )
    .unwrap();
    let def_dec = decode_native_sav(&def_raw, &DatabaseBank::default()).unwrap();
    assert_eq!(def_dec.media.input_policy, Some(InputPolicy::default()));
    assert_eq!(def_dec.world.systems.number(146), 1);
}

fn assert_restored_extended_chara_state(restored: &EngineSnapshot) {
    let sc = restored.scene.as_ref().unwrap();
    assert_eq!(
        sc.player.auto_flash,
        Some(ActorAutoFlash {
            channels: [80, -40, 25],
            period: 20,
            phase: 7,
            sawtooth: true,
        })
    );
    assert_eq!(
        sc.player.opacity_offset_tween,
        Some(ScalarTween {
            from: 0,
            to: -80,
            duration: 30,
            remaining: 12,
        })
    );
    assert_eq!(
        sc.player.overlay_graphics.get(&-1).map(String::as_str),
        Some("CharaChip/Cape.png")
    );
    assert_eq!(
        sc.player.overlay_graphics.get(&2).map(String::as_str),
        Some("CharaChip/Hat.png")
    );
    assert_eq!(sc.player.forced_cell, Some(7));
    assert!(sc.player.masked);
    assert_eq!((sc.player.offset_x, sc.player.offset_y), (-14, 9));
    assert!(sc.player.force_walk_anim);
    assert_eq!(
        sc.player.flash,
        Some(ActorFlash {
            channels: [100, 50, -25],
            duration: 24,
            remaining: 11,
        })
    );
    assert_eq!(
        sc.player.shake,
        Some(SwingState {
            x: 6,
            y: -4,
            count: 5,
            leg: 8,
            remaining: 13,
        })
    );

    let ev0 = &sc.events[&0].actor;
    assert_eq!(
        ev0.auto_flash,
        Some(ActorAutoFlash {
            channels: [-30, 60, 10],
            period: 16,
            phase: 21,
            sawtooth: false,
        })
    );
    assert_eq!(ev0.opacity_offset, -35);
    assert_eq!(ev0.opacity_offset_tween, None);
    assert_eq!(
        ev0.overlay_graphics.get(&1).map(String::as_str),
        Some("CharaChip/Exclaim.png")
    );
    assert_eq!(ev0.forced_cell, Some(3));
    assert!(ev0.masked);
    assert_eq!((ev0.offset_x, ev0.offset_y), (5, -7));
    assert!(ev0.force_walk_anim);
    assert_eq!(ev0.shadow_graphic, 4);
    assert_eq!(
        ev0.flash,
        Some(ActorFlash {
            channels: [-50, -50, 90],
            duration: 15,
            remaining: 6,
        })
    );

    let attached = restored.pictures.export_native_attached_pictures();
    assert_eq!(
        attached.get(&-2).map(Vec::as_slice),
        Some(
            &[NativeAttachedPicture {
                pic_id: 10,
                relative_layer: -1,
                ignore_map_zoom: true,
            }][..]
        )
    );
    assert_eq!(
        attached.get(&0).map(Vec::as_slice),
        Some(
            &[NativeAttachedPicture {
                pic_id: 11,
                relative_layer: 2,
                ignore_map_zoom: false,
            }][..]
        )
    );
}

#[test]
fn chara_extended_effects_overlays_shadow_and_attached_pictures_roundtrip() {
    let (mut engine, mut assets) = make_engine_and_assets();
    let parse_opts = ParseOptions::default();
    let tilesets = parse_tilesets(
        &assets.read_bytes("BasicData/TileSetData.dat").unwrap(),
        &parse_opts,
    )
    .unwrap();
    let map1_bytes = assets.read_bytes("MapData/Map001.mps").unwrap();
    let parsed_map1 = wolf_data::parse_map(&map1_bytes, &parse_opts).unwrap();
    engine.scene = Some(
        crate::scene::MapScene::load(
            1,
            &parsed_map1.value,
            tilesets.tilesets[0].clone(),
            None,
            [5, 4],
            &engine.world,
        )
        .unwrap(),
    );
    assets.insert_image("Picture/Aura.png", [32, 32]);
    assets.insert_image("Picture/Badge.png", [16, 16]);

    {
        let sc = engine.scene.as_mut().unwrap();
        sc.player.auto_flash = Some(ActorAutoFlash {
            channels: [80, -40, 25],
            period: 20,
            phase: 7,
            sawtooth: true,
        });
        sc.player.opacity_offset = -50;
        sc.player.opacity_offset_tween = Some(ScalarTween {
            from: 0,
            to: -80,
            duration: 30,
            remaining: 12,
        });
        sc.player
            .overlay_graphics
            .insert(-1, "CharaChip/Cape.png".to_owned());
        sc.player
            .overlay_graphics
            .insert(2, "CharaChip/Hat.png".to_owned());
        sc.player.forced_cell = Some(7);
        sc.player.masked = true;
        sc.player.offset_x = -14;
        sc.player.offset_y = 9;
        sc.player.force_walk_anim = true;
        sc.player.flash = Some(ActorFlash {
            channels: [100, 50, -25],
            duration: 24,
            remaining: 11,
        });
        sc.player.shake = Some(SwingState {
            x: 6,
            y: -4,
            count: 5,
            leg: 8,
            remaining: 13,
        });

        let ev0 = &mut sc.events.get_mut(&0).unwrap().actor;
        ev0.auto_flash = Some(ActorAutoFlash {
            channels: [-30, 60, 10],
            period: 16,
            phase: 21,
            sawtooth: false,
        });
        ev0.opacity_offset = -35;
        ev0.overlay_graphics
            .insert(1, "CharaChip/Exclaim.png".to_owned());
        ev0.forced_cell = Some(3);
        ev0.masked = true;
        ev0.offset_x = 5;
        ev0.offset_y = -7;
        ev0.force_walk_anim = true;
        ev0.shadow_graphic = 4;
        ev0.flash = Some(ActorFlash {
            channels: [-50, -50, 90],
            duration: 15,
            remaining: 6,
        });
    }

    // Create two pictures and attach them to player (-2, layer=-1, ignore_zoom=true) and event 0 (layer=2, ignore_zoom=false).
    for (pic_id, path, actor_id, layer, ignore_zoom) in [
        (10, "Picture/Aura.png", -2, -1, true),
        (11, "Picture/Badge.png", 0, 2, false),
    ] {
        engine
            .pictures
            .restore_native_image_picture(NativeImagePicRestore {
                id: pic_id,
                path: path.to_owned(),
                sheet_size: [32, 32],
                crop: None,
                div: [1, 1],
                pattern: 1,
                common: NativePicCommon {
                    anchor: 1,
                    blend: BlendMode::Normal,
                    pos: [4, -8],
                    opacity: 255,
                    scale: [100, 100],
                    rotation: 0,
                    color: [100, 100, 100],
                    map_relative: false,
                    masked: false,
                },
            });
        engine
            .pictures
            .restore_native_attached_actor(pic_id, actor_id, layer, ignore_zoom);
    }

    let snap = engine.create_snapshot();
    let raw = export_snapshot_to_native_sav(&snap, &NativeSavExportOptions::default()).unwrap();
    let restored = import_roundtrip(&raw, &engine, &mut assets);
    assert_restored_extended_chara_state(&restored);

    // Also check pre-147 (`sver=138`) overlay serialization assigns 1-based layer keys cleanly.
    let raw_138 = export_snapshot_to_native_sav(
        &snap,
        &NativeSavExportOptions {
            save_version: 138,
            encryption_mode: 0x02,
            ..NativeSavExportOptions::default()
        },
    )
    .unwrap();
    let dec_138 = decode_native_sav(&raw_138, &DatabaseBank::default()).unwrap();
    assert_eq!(dec_138.hero.hero.overlay_graphics.len(), 2);
    assert_eq!(dec_138.hero.hero.overlay_graphics[0].0, 1);
    assert_eq!(dec_138.hero.hero.overlay_graphics[1].0, 2);
}

fn seed_xy_image_arrays(world: &mut WorldState) {
    for x in 0..2u32 {
        for y in 0..2u32 {
            world
                .xy_arrays_num
                .entry(1)
                .or_default()
                .entry(x)
                .or_default()
                .insert(y, 200);
            world
                .xy_arrays_num
                .entry(2)
                .or_default()
                .entry(x)
                .or_default()
                .insert(y, 50);
            world
                .xy_arrays_str
                .entry("red".to_owned())
                .or_default()
                .entry(x)
                .or_default()
                .insert(y, 128);
            world
                .xy_arrays_str
                .entry("alpha".to_owned())
                .or_default()
                .entry(x)
                .or_default()
                .insert(y, 220);
        }
    }
}

#[test]
fn pic_shape_meta_xy_image_swing_cur_offset_tile_flags_prefix_and_import_diagnostics() {
    let (mut engine, mut assets) = make_engine_and_assets();
    assets.insert_image("Picture/HeroIcon.png", [32, 32]);

    // 1. Seed XY arrays for `<XY_IMAGE>` and cropped `<XYN_IMAGE>` dynamic RGBA pictures.
    seed_xy_image_arrays(&mut engine.world);

    let xy_spec = "<XY_IMAGE/XSIZE=2/YSIZE=2/R=1/G=2>";
    let xy_img = engine.world.build_xy_image_rgba(xy_spec).unwrap();
    let xyn_spec = "<CUT/X0-1/Y0-2><XYN_IMAGE/XSIZE=2/YSIZE=2/R=red/A=alpha>";
    let xyn_img = engine.world.build_xy_image_rgba(xyn_spec).unwrap();

    let common = NativePicCommon {
        anchor: 0,
        blend: BlendMode::Normal,
        pos: [10, 20],
        opacity: 255,
        scale: [100, 100],
        rotation: 0,
        color: [100, 100, 100],
        map_relative: false,
        masked: false,
    };
    engine
        .pictures
        .restore_native_dynamic_rgba_picture(NativeDynamicRgbaPicRestore {
            id: 1,
            path: xy_spec.to_owned(),
            image: xy_img.clone(),
            crop: None,
            div: [1, 1],
            pattern: 1,
            common: NativePicCommon { ..common },
        });
    engine
        .pictures
        .restore_native_dynamic_rgba_picture(NativeDynamicRgbaPicRestore {
            id: 2,
            path: xyn_spec.to_owned(),
            image: xyn_img.clone(),
            crop: Some([0, 0, 1, 2]),
            div: [1, 1],
            pattern: 1,
            common: NativePicCommon { ..common },
        });

    // 2. Procedural shapes across all shape categories (`v118` `shape_meta`).
    let shape_cases = [
        (3, ShapeKind::Square, [0, -1, 1]),
        (4, ShapeKind::SquareFrame, [0, -1, 0]),
        (5, ShapeKind::Line, [1, -1, 1]),
        (6, ShapeKind::Circle, [2, -1, 1]),
        (7, ShapeKind::CircleFrame, [2, -1, 0]),
        (8, ShapeKind::TriUp, [3, 1, 1]),
        (9, ShapeKind::TriDownFrame, [3, 2, 0]),
        (10, ShapeKind::TriLeft, [3, 3, 1]),
        (11, ShapeKind::TriRightFrame, [3, 4, 0]),
    ];
    for &(id, kind, _) in &shape_cases {
        engine
            .pictures
            .restore_native_generated_picture(NativeGeneratedPicRestore {
                id,
                path: String::new(),
                source: PictureSource::Shape {
                    kind,
                    width: 40,
                    height: 30,
                    thickness: if kind == ShapeKind::Line { 3 } else { 1 },
                    signed_delta: (kind == ShapeKind::Line).then_some([40, -15]),
                },
                common: NativePicCommon { ..common },
            });
    }

    // 3. Picture with active `SwingState` -> verify `cur_x`/`cur_y == sw.offset()` (non-zero!).
    let sw = SwingState {
        x: 20,
        y: -12,
        count: 3,
        leg: 10,
        remaining: 15,
    };
    let expected_sw_off = sw.offset();
    assert_ne!(expected_sw_off, (0, 0));
    engine
        .pictures
        .restore_native_image_picture(NativeImagePicRestore {
            id: 12,
            path: "Picture/HeroIcon.png".to_owned(),
            sheet_size: [32, 32],
            crop: None,
            div: [1, 1],
            pattern: 1,
            common: NativePicCommon { ..common },
        });
    engine.pictures.apply_native_picture_effects(
        12,
        NativePicEffectsRestore {
            swing: Some(NativeSwing {
                x: sw.x,
                y: sw.y,
                cur_x: expected_sw_off.0,
                cur_y: expected_sw_off.1,
                count: sw.count,
                leg: sw.leg,
                remaining: sw.remaining,
            }),
            ..NativePicEffectsRestore::default()
        },
    );

    let snap = engine.create_snapshot();
    let raw = export_snapshot_to_native_sav(&snap, &NativeSavExportOptions::default()).unwrap();
    let decoded = decode_native_sav(&raw, &DatabaseBank::default()).unwrap();

    // Verify `v118` shape_meta, `v137` special_source_kind == 3, and `Swing` cur_x/cur_y.
    let find_pic = |id: i32| decoded.pictures.iter().find(|p| p.id == id).unwrap();
    assert_eq!(find_pic(1).special_source_kind, 3);
    assert_eq!(find_pic(2).special_source_kind, 3);
    for &(id, _, expected_meta) in &shape_cases {
        assert_eq!(find_pic(id).shape_meta, expected_meta, "shape id {id}");
    }
    let exported_sw = find_pic(12).swing.expect("swing exported");
    assert_eq!(
        (exported_sw.cur_x, exported_sw.cur_y),
        expected_sw_off,
        "Swing export must compute exact cur_x/cur_y via SwingState::offset()"
    );

    // Import back and verify `<XY_IMAGE>`/`<XYN_IMAGE>` synthesized pixels survived losslessly!
    let restored = import_roundtrip(&raw, &engine, &mut assets);
    assert!(restored.world.pending_compat_diagnostics.is_empty());
    let scene_out = restored.pictures.emit_render_scene(Vec::new()).unwrap();
    assert!(
        scene_out.dynamic_images.len() >= 2,
        "restored XY_IMAGE and XYN_IMAGE must appear in RenderScene::dynamic_images"
    );
    let restored_pixels: Vec<&[u8]> = scene_out
        .dynamic_images
        .values()
        .map(|img| img.rgba.as_slice())
        .collect();
    assert!(restored_pixels.contains(&xy_img.rgba.as_slice()));
    assert!(restored_pixels.contains(&xyn_img.rgba.as_slice()));

    // 4. Verify `tile_flags` shorter prefix copy + structured diagnostics on missing/invalid/unsupported pictures.
    let template_pic = find_pic(12).clone();
    assert_tile_flags_prefix_and_pic_diagnostics(decoded, template_pic, &engine, &mut assets);
}

fn assert_tile_flags_prefix_and_pic_diagnostics(
    mut crafted: DecodedNativeSav,
    template_pic: NativePicture,
    engine: &WolfEngine,
    assets: &mut TestAssets,
) {
    assert!(crafted.map.tile_flags.len() >= 2);
    crafted.map.tile_flags = vec![0x1F]; // shorter than tileset -> prefix copy + warning
    let make_stub_pic = |id: i32, pic_type: u8, special_flag: u8, ssk: i32, text: &str| {
        let mut base = template_pic.clone();
        base.id = id;
        base.pic_type = pic_type;
        base.special_flag = special_flag;
        base.special_source_kind = ssk;
        base.content = NativeSavPath {
            raw: text.as_bytes().to_vec(),
            is_utf8: true,
        };
        base.swing = None;
        base
    };
    crafted
        .pictures
        .push(make_stub_pic(20, 0, 0, 0, "Picture/DoesNotExist.png"));
    crafted
        .pictures
        .push(make_stub_pic(21, 0, 1, 0, "<GRADX-BAD>"));
    crafted
        .pictures
        .push(make_stub_pic(22, 9, 0, 0, "Picture/HeroIcon.png"));
    crafted
        .pictures
        .push(make_stub_pic(23, 0, 0, 1, "<SCREENSHOT>")); // deleted natively, no warning
    crafted
        .pictures
        .push(make_stub_pic(24, 0, 0, 0, "<UNKNOWN_TAG>"));

    let crafted_raw = encode_native_sav(&crafted, &NativeSavExportOptions::default()).unwrap();
    let crafted_restored = import_roundtrip(&crafted_raw, engine, assets);
    assert_eq!(
        crafted_restored.scene.as_ref().unwrap().tileset.flags[0],
        0x1F,
        "shorter tile_flags must copy overlapping prefix instead of dropping all flags"
    );
    let diag_codes: Vec<&str> = crafted_restored
        .world
        .pending_compat_diagnostics
        .iter()
        .map(|d| d.code.as_str())
        .collect();
    assert!(diag_codes.contains(&"NATIVE_SAV_TILE_FLAGS_LENGTH_MISMATCH"));
    assert!(diag_codes.contains(&"NATIVE_SAV_MISSING_PICTURE_ASSET"));
    assert_eq!(
        diag_codes
            .iter()
            .filter(|&&c| c == "NATIVE_SAV_INVALID_PICTURE_SPEC")
            .count(),
        2,
        "both malformed generated spec (<GRADX-BAD>) and unrecognized special tag (<UNKNOWN_TAG>) must warn"
    );
    assert!(diag_codes.contains(&"NATIVE_SAV_UNSUPPORTED_PICTURE_TYPE"));
    assert_eq!(
        diag_codes.len(),
        5,
        "expected exactly 5 warnings (no spurious warning for native-deleted <SCREENSHOT>): {diag_codes:?}"
    );
}

#[test]
fn sec7_cdb_fallback_records_warning_and_propagates_unrecoverable_load_error() {
    use crate::arithmetic::{DatabaseAddress, DatabaseKind};
    use crate::host::DiagnosticSeverity;
    use crate::world::{DatabaseValue, WorldError};
    use wolf_data::{Database, DatabaseRow, DatabaseType, Span, WolfString};

    let sample_cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 120_000,
            extra: None,
            fields: vec![1000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![42],
                strings: Vec::new(),
            }],
        }],
        terminator: 0xC4,
    };
    let template = DatabaseBank::default();

    // 1. Overlay fails, raw fallback succeeds -> Warning diagnostic recorded and raw CDB loaded.
    let mut world_ok = WorldState::new();
    let res_ok = apply_native_sav_cdb_with(
        &mut world_ok,
        &sample_cdb,
        &template,
        |_, _, _| Err(WorldError::DatabaseLimit("template schema mismatch".into())),
        |bank, db| bank.load(DatabaseKind::Mutable, db, None),
    );
    assert!(res_ok.is_ok(), "raw fallback load should succeed");
    assert_eq!(world_ok.pending_compat_diagnostics.len(), 1);
    let warn = &world_ok.pending_compat_diagnostics[0];
    assert_eq!(warn.severity, DiagnosticSeverity::Warning);
    assert_eq!(warn.code, "NATIVE_SAV_CDB_OVERLAY_FALLBACK");
    assert!(warn.message.contains("template schema mismatch"));
    assert_eq!(warn.source_context.as_deref(), Some("native_sav/sec7_cdb"));
    assert_eq!(
        world_ok
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        42
    );

    // 2. Both overlay and raw fallback fail -> records Warning + Error diagnostics and returns Err.
    let mut world_err = WorldState::new();
    let res_err = apply_native_sav_cdb_with(
        &mut world_err,
        &sample_cdb,
        &template,
        |_, _, _| Err(WorldError::DatabaseLimit("overlay failure".into())),
        |_, _| Err(WorldError::DatabaseLimit("corrupt mutable table".into())),
    );
    assert!(
        matches!(res_err, Err(WorldError::DatabaseLimit(ref msg)) if msg == "corrupt mutable table"),
        "unrecoverable fallback error must propagate cleanly: {res_err:?}"
    );
    assert_eq!(world_err.pending_compat_diagnostics.len(), 2);
    assert_eq!(
        world_err.pending_compat_diagnostics[0].code,
        "NATIVE_SAV_CDB_OVERLAY_FALLBACK"
    );
    let err_diag = &world_err.pending_compat_diagnostics[1];
    assert_eq!(err_diag.severity, DiagnosticSeverity::Error);
    assert_eq!(err_diag.code, "NATIVE_SAV_CDB_LOAD_FAILED");
    assert!(err_diag.message.contains("corrupt mutable table"));
    assert_eq!(
        err_diag.source_context.as_deref(),
        Some("native_sav/sec7_cdb")
    );

    // 3. Empty CDB seeds clean default mutable tables without spurious diagnostics.
    let empty_cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: Vec::new(),
        terminator: 0xC4,
    };
    let mut tpl_with_defaults = DatabaseBank::new();
    let seed_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 120_000,
            extra: None,
            fields: vec![2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: Vec::new(),
                strings: vec![WolfString::from_raw(
                    b"default_row".to_vec(),
                    Span::new(0, 0),
                    TextEncoding::Utf8,
                    true,
                )],
            }],
        }],
        terminator: 0xC4,
    };
    tpl_with_defaults
        .load(DatabaseKind::Mutable, &seed_db, None)
        .unwrap();
    let mut world_empty = WorldState::new();
    apply_native_sav_cdb_with(
        &mut world_empty,
        &empty_cdb,
        &tpl_with_defaults,
        |_, _, _| unreachable!("empty CDB must not invoke overlay loader"),
        |_, _| unreachable!("empty CDB must not invoke raw loader"),
    )
    .unwrap();
    assert!(world_empty.pending_compat_diagnostics.is_empty());
    assert_eq!(
        world_empty
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        DatabaseValue::Text("default_row".to_owned())
    );
}

fn make_vm_cmd(opcode: u32, args: Vec<i32>, texts: &[&str]) -> wolf_data::RawCommand {
    wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        indent: 0,
        args,
        strings: texts
            .iter()
            .map(|t| {
                wolf_data::WolfString::from_raw(
                    t.as_bytes().to_vec(),
                    wolf_data::Span::new(0, 0),
                    TextEncoding::Utf8,
                    true,
                )
            })
            .collect(),
        extension: None,
        movement: None,
        terminator: 0,
    }
}

#[test]
fn mid_event_stack_detection_idle_and_op220_trigger_are_non_lossy() {
    use crate::host::{InMemorySaveStore, InputState};
    use crate::save::{SaveRequest, SaveSlotRef, load_snapshot};
    use crate::vm::{FiberKind, ProgramId, VmSubsystems};
    use crate::world::VarContext;

    let (mut engine, mut assets) = make_engine_and_assets();
    let opts = NativeSavExportOptions::default();

    // 1. Idle map with no active fibers -> non-lossy.
    let idle_snap = engine.create_snapshot();
    assert!(!idle_snap.has_active_mid_event_stack());
    let idle_export = export_snapshot_to_native_sav_with_metadata(&idle_snap, &opts).unwrap();
    assert!(!idle_export.mid_event_lossy_warning);
    assert!(decode_native_sav(&idle_export.bytes, &DatabaseBank::default()).is_some());

    // 2. Idle map with background ParallelCommon waiting on `op=180` (`Ticks`) -> non-lossy.
    engine.library.register_program(
        ProgramId::Common(90),
        "ParallelHud",
        vec![make_vm_cmd(180, vec![10], &[])],
    );
    engine
        .vm
        .spawn(
            FiberKind::ParallelCommon { common_id: 90 },
            ProgramId::Common(90),
            VarContext {
                map_id: Some(0),
                event_id: None,
                common_event: Some(90),
            },
            &engine.library,
        )
        .unwrap();
    let mut saves = InMemorySaveStore::new();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        !engine.create_snapshot().has_active_mid_event_stack(),
        "background ParallelCommon wait must not trigger mid-event lossy warning"
    );

    // 3. Native `op=220` Save trigger inside nested Save-Menu CE (both pending and committed) -> non-lossy.
    engine.library.register_program(
        ProgramId::Common(10),
        "SaveMenuRoot",
        vec![make_vm_cmd(210, vec![500_011, 0], &[])],
    );
    engine.library.register_program(
        ProgramId::Common(11),
        "SaveMenuCommit",
        vec![make_vm_cmd(220, vec![0, 1], &[])],
    );
    engine
        .vm
        .spawn_main_if_idle(
            ProgramId::Common(10),
            VarContext {
                map_id: Some(0),
                event_id: None,
                common_event: Some(10),
            },
            &engine.library,
        )
        .unwrap();
    // 3a. Step VM directly so `pending_save_request == Some(SaveRequest::Save { .. })`.
    let mut subs = VmSubsystems {
        scene: engine.scene.as_mut(),
        pictures: Some(&mut engine.pictures),
        audio: Some(&mut engine.audio),
        save_store: Some(&mut saves),
        save_read_cache: None,
        assets: Some(&mut assets),
        text_metrics: None,
        game_identity: &engine.game_identity,
        native_sav_import_ctx: None,
    };
    engine
        .vm
        .tick(
            &engine.library,
            &mut engine.world,
            &InputState::default(),
            &mut subs,
        )
        .unwrap();
    assert!(matches!(
        engine.vm.pending_save_request,
        Some(SaveRequest::Save {
            target: SaveSlotRef::Numbered(1)
        })
    ));
    let pending_220_snap = engine.create_snapshot();
    assert!(!pending_220_snap.has_active_mid_event_stack());
    let pending_export =
        export_snapshot_to_native_sav_with_metadata(&pending_220_snap, &opts).unwrap();
    assert!(!pending_export.mid_event_lossy_warning);

    // 3b. Commit via full `WolfEngine::step_tick` into `SaveData01.sav` and decode back -> still non-lossy.
    engine.vm.clear_for_game_load();
    engine
        .vm
        .spawn_main_if_idle(
            ProgramId::Common(10),
            VarContext {
                map_id: Some(0),
                event_id: None,
                common_event: Some(10),
            },
            &engine.library,
        )
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    let saved_slot1 = load_snapshot(&saves, &SaveSlotRef::Numbered(1), &engine.game_identity)
        .unwrap()
        .expect("op=220 should commit SaveData01.sav");
    assert!(
        saved_slot1
            .vm
            .fibers()
            .iter()
            .any(|f| f.kind == FiberKind::Main && !f.stack.is_empty()),
        "committed op=220 snapshot carries residual save-menu Main stack yielded on Retry"
    );
    assert!(!saved_slot1.has_active_mid_event_stack());
    let committed_export =
        export_snapshot_to_native_sav_with_metadata(&saved_slot1, &opts).unwrap();
    assert!(!committed_export.mid_event_lossy_warning);
}

#[test]
fn mid_event_stack_detection_flags_message_and_choice() {
    use crate::host::{InMemorySaveStore, InputState};
    use crate::vm::ProgramId;
    use crate::world::VarContext;

    let opts = NativeSavExportOptions::default();

    // 1. Mid-Message (`op=101`) -> lossy warning = true.
    let (mut engine, mut assets) = make_engine_and_assets();
    let mut saves = InMemorySaveStore::new();
    engine.library.register_program(
        ProgramId::Common(20),
        "MidMessage",
        vec![make_vm_cmd(101, vec![], &["Hello mid-event!"])],
    );
    engine
        .vm
        .spawn_main_if_idle(
            ProgramId::Common(20),
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(engine.vm.active_message().is_some());
    let msg_snap = engine.create_snapshot();
    assert!(msg_snap.has_active_mid_event_stack());
    let msg_export = export_snapshot_to_native_sav_with_metadata(&msg_snap, &opts).unwrap();
    assert!(msg_export.mid_event_lossy_warning);
    assert!(decode_native_sav(&msg_export.bytes, &DatabaseBank::default()).is_some());

    // 2. Mid-Choice (`op=102`) -> lossy warning = true.
    let (mut engine, mut assets) = make_engine_and_assets();
    let mut saves = InMemorySaveStore::new();
    engine.library.register_program(
        ProgramId::Common(21),
        "MidChoice",
        vec![
            make_vm_cmd(102, vec![0x12], &["Yes", "No"]),
            make_vm_cmd(401, vec![0], &[]),
            make_vm_cmd(401, vec![1], &[]),
            make_vm_cmd(499, vec![], &[]),
        ],
    );
    engine
        .vm
        .spawn_main_if_idle(
            ProgramId::Common(21),
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(engine.vm.active_choice().is_some());
    let choice_snap = engine.create_snapshot();
    assert!(choice_snap.has_active_mid_event_stack());
    assert!(
        export_snapshot_to_native_sav_with_metadata(&choice_snap, &opts)
            .unwrap()
            .mid_event_lossy_warning
    );
}

#[test]
fn mid_event_stack_detection_flags_move_route_and_nested_ce() {
    use crate::host::{InMemorySaveStore, InputState};
    use crate::vm::{FiberKind, FiberWait, ProgramId};
    use crate::world::VarContext;
    use wolf_data::{MoveData, RouteCommand, Span};

    let opts = NativeSavExportOptions::default();

    // 1. Mid-MoveRoute wait (`op=201` + `op=202`) -> lossy warning = true.
    let (mut engine, mut assets) = make_engine_and_assets();
    let mut saves = InMemorySaveStore::new();
    let mut move_cmd = make_vm_cmd(201, vec![-2, 0], &[]);
    move_cmd.movement = Some(Box::new(MoveData {
        unknown: [0; 5],
        flags: 0,
        routes: vec![
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 45, // Wait 20 frames so route stays active across tick 1
                args: vec![20],
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 0, // step down
                args: Vec::new(),
            },
        ],
    }));
    engine.library.register_program(
        ProgramId::Common(22),
        "MidMoveRoute",
        vec![move_cmd, make_vm_cmd(202, vec![], &[])],
    );
    engine
        .vm
        .spawn_main_if_idle(
            ProgramId::Common(22),
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        engine
            .vm
            .fibers()
            .iter()
            .any(|f| matches!(f.wait, FiberWait::MoveRoute))
    );
    let move_snap = engine.create_snapshot();
    assert!(move_snap.has_active_mid_event_stack());
    assert!(
        export_snapshot_to_native_sav_with_metadata(&move_snap, &opts)
            .unwrap()
            .mid_event_lossy_warning
    );

    // 4. Nested Common Event call stack (`Common(30) -> Common(31) -> op=180 Wait`) -> lossy warning = true.
    let (mut engine, mut assets) = make_engine_and_assets();
    let mut saves = InMemorySaveStore::new();
    engine.library.register_program(
        ProgramId::Common(30),
        "OuterCutscene",
        vec![make_vm_cmd(210, vec![500_031, 0], &[])],
    );
    engine.library.register_program(
        ProgramId::Common(31),
        "InnerWait",
        vec![make_vm_cmd(180, vec![30], &[])],
    );
    engine
        .vm
        .spawn_main_if_idle(
            ProgramId::Common(30),
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        engine
            .vm
            .fibers()
            .iter()
            .any(|f| f.kind == FiberKind::Main && f.stack.len() == 2)
    );
    let nested_snap = engine.create_snapshot();
    assert!(nested_snap.has_active_mid_event_stack());
    assert!(
        export_snapshot_to_native_sav_with_metadata(&nested_snap, &opts)
            .unwrap()
            .mid_event_lossy_warning
    );
}
