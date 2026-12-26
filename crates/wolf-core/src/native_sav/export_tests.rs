use super::crypto::encode_lz4_block;
use super::import_tests::{TestAssets, setup_two_map_engine};
use super::*;
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::audio::{AudioController, AudioSpec};
use crate::host::{AssetHost, AudioBus, InputState};
use crate::picture::{
    NativeGeneratedPicRestore, NativeImagePicRestore, NativePicCommon, NativePicEffectsRestore,
    NativeTextPicRestore, NativeVideoPicRestore, PictureManager, PictureSource, ShapeKind,
};
use crate::render_scene::{BlendMode, GradientAxis, GradientSpec, NineSliceSpec};
use crate::rich_text::TextReveal;
use crate::save::{EngineSnapshot, SAVE_FORMAT_VERSION, SaveHeader, SaveOrigin};
use crate::scene::ActiveRoute;
use crate::vm::{Vm, VmConfig};
use crate::world::{DatabaseBank, WorldState};
use std::collections::VecDeque;
use wolf_data::{
    Database, DatabaseProject, DatabaseProjectField, DatabaseProjectType, DatabaseRow,
    DatabaseType, RouteCommand, Span, TextEncoding, WolfString, decode_block,
};

fn ws(s: &str) -> WolfString {
    WolfString {
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
        span: Span::new(0, 0),
    }
}

fn build_sample_cdb() -> (Database, DatabaseProject) {
    let db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            DatabaseType {
                span: Span::new(0, 0),
                tag: 120_000,
                extra: None,
                fields: vec![1000, 1001, 2000],
                rows: vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![509, 1150],
                        strings: vec![ws("クルルス")],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![0, 0],
                        strings: vec![ws("")],
                    },
                ],
            },
            DatabaseType {
                span: Span::new(0, 0),
                tag: 120_001,
                extra: None,
                fields: vec![2000, 1000],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![42],
                    strings: vec![ws("ログエントリ")],
                }],
            },
        ],
        terminator: 0xC4,
    };
    let proj = DatabaseProject {
        types: vec![
            DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("基本システム用変数"),
                description: ws(""),
                fields: vec![
                    DatabaseProjectField {
                        name: ws("HP"),
                        field_type: 0,
                        memo: ws(""),
                        string_args: Vec::new(),
                        int_args: Vec::new(),
                        default_value: 100,
                    },
                    DatabaseProjectField {
                        name: ws("最大HP"),
                        field_type: 0,
                        memo: ws(""),
                        string_args: Vec::new(),
                        int_args: Vec::new(),
                        default_value: 100,
                    },
                    DatabaseProjectField {
                        name: ws("名前"),
                        field_type: 1,
                        memo: ws(""),
                        string_args: Vec::new(),
                        int_args: Vec::new(),
                        default_value: 0,
                    },
                ],
                row_names: vec![ws("主人公"), ws("空き")],
                raw_field_type_list_size: 3,
            },
            DatabaseProjectType {
                span: Span::new(0, 0),
                name: ws("ログ格納"),
                description: ws(""),
                fields: vec![
                    DatabaseProjectField {
                        name: ws("本文"),
                        field_type: 1,
                        memo: ws(""),
                        string_args: Vec::new(),
                        int_args: Vec::new(),
                        default_value: 0,
                    },
                    DatabaseProjectField {
                        name: ws("番号"),
                        field_type: 0,
                        memo: ws(""),
                        string_args: Vec::new(),
                        int_args: Vec::new(),
                        default_value: 0,
                    },
                ],
                row_names: vec![ws("最新")],
                raw_field_type_list_size: 2,
            },
        ],
    };
    (db, proj)
}

#[test]
fn lz4_block_compressor_roundtrips_empty_short_rle_incompressible_and_large_payloads() {
    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("1_byte", vec![0x19]),
        ("12_bytes", (0..12u8).collect()),
        ("15_bytes", (0..15u8).collect()),
        ("rle_5000", vec![0xAA; 5000]),
        ("rle_pattern_4", b"WOLF".repeat(2000)),
    ];

    // Pseudo-random incompressible 8 KiB payload.
    let mut rng = 0x1234_5678u32;
    let mut rand_buf = Vec::with_capacity(8192);
    for _ in 0..8192 {
        rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        rand_buf.push((rng >> 24) as u8);
    }
    cases.push(("incompressible_8k", rand_buf));

    // >64 KiB payload testing 65,535-byte backreference distance clamping.
    let mut large = Vec::with_capacity(80_000);
    large.extend_from_slice(b"HEADER_NEEDLE_0123456789");
    let mut x = 1u32;
    for _ in 0..70_000 {
        x = x.wrapping_mul(214_013).wrapping_add(2_531_011);
        large.push((x >> 16) as u8);
    }
    large.extend_from_slice(b"HEADER_NEEDLE_0123456789");
    large.extend_from_slice(&vec![0x55; 1024]);
    cases.push(("large_gt_64k", large));

    for (label, input) in cases {
        let compressed = encode_lz4_block(&input);
        if label == "rle_5000" {
            assert!(
                compressed.len() < 100,
                "RLE payload should compress tightly (got {} bytes)",
                compressed.len()
            );
        }
        let decompressed = decode_block(&compressed, input.len(), 1024 * 1024)
            .unwrap_or_else(|e| panic!("LZ4 decode failed for {label}: {e}"));
        assert_eq!(decompressed, input, "mismatch for {label}");
    }
}

#[test]
fn encrypt_native_sav_all_modes_checksum_branches_and_tamper_rejection() {
    let payload = tests::build_synthetic_sver146_payload(77, "暗号テスト", 9999);
    // Reject invalid mode / framing.
    assert!(encrypt_native_sav(&payload, 0x04, true, [0; 20]).is_none());
    assert!(encrypt_native_sav(&[0x00, 0x01, 0x02, 0x03, 0x04], 0x03, true, [0; 20]).is_none());

    // All 4 modes x all 3 checksum branches (`s % 3 in {0, 1, 2}`) + all-zero seed normalization.
    for mode in 0x00..=0x03u8 {
        for (s_byte, zero_seed) in [(33u8, true), (76u8, false), (101u8, false)] {
            let mut seed = [0u8; 20];
            if !zero_seed {
                seed[0] = 0x41;
                seed[1] = 0x7E;
                seed[3] = 0x19;
                seed[5] = 0xA3;
                seed[11] = 27;
                seed[14] = 35;
            }
            seed[9] = s_byte;
            let enc = encrypt_native_sav(&payload, mode, mode != 0x00, seed)
                .unwrap_or_else(|| panic!("encrypt failed mode={mode} s={s_byte}"));
            assert_eq!(enc[6], if mode != 0x00 { 0x55 } else { 0x00 });
            assert_eq!(enc[8], mode);

            let (is_utf8, dec) = decrypt_native_sav(&enc)
                .unwrap_or_else(|| panic!("decrypt failed mode={mode} s={s_byte}"));
            assert_eq!(is_utf8, mode != 0x00);
            assert_eq!(dec, payload, "payload mismatch mode={mode} s={s_byte}");

            if mode == 0x00 {
                let mut tampered_cksum = enc.clone();
                tampered_cksum[2] ^= 0x01;
                assert!(decrypt_native_sav(&tampered_cksum).is_none());
            } else {
                let mut tampered_cksum = enc.clone();
                tampered_cksum[7] ^= 0x01;
                assert!(decrypt_native_sav(&tampered_cksum).is_none());

                let mut tampered_body = enc.clone();
                let last = tampered_body.len() - 1;
                tampered_body[last] ^= 0x80;
                assert!(decrypt_native_sav(&tampered_body).is_none());
            }
        }
    }
}

#[test]
fn encode_and_decode_across_save_versions_128_136_140_146_158_160_and_encodings() {
    let base_payload = tests::build_synthetic_sver146_payload(123, "hello", 555);
    let base_raw = tests::encrypt_mode_01_or_03(&base_payload, 0x03, 76);
    let mut decoded = decode_native_sav(&base_raw, &DatabaseBank::default()).unwrap();
    decoded.world.systems.set_number(140, 2);
    decoded.world.systems.set_number(150, 9);
    decoded.world.systems.set_number(163, 4);
    decoded
        .world
        .xy_arrays_num
        .entry(7)
        .or_default()
        .entry(2)
        .or_default()
        .insert(3, -888);
    decoded
        .world
        .xy_arrays_str
        .entry("grid_a".into())
        .or_default()
        .entry(1)
        .or_default()
        .insert(0, 444);

    let matrix = [
        (128u16, 0x00u8, false, TextEncoding::Cp932, "日本語テスト"),
        (136, 0x00, false, TextEncoding::Gbk, "中文存档测试"),
        (140, 0x01, false, TextEncoding::Big5, "繁體存檔測試"),
        (146, 0x02, true, TextEncoding::Utf8, "UTF-8 テスト & 中文"),
        (158, 0x03, true, TextEncoding::Utf8, "WOLF 3.5+ セーブ"),
        (160, 0x03, true, TextEncoding::Utf8, "WOLF 3.7x sver160"),
        (140, 0x01, false, TextEncoding::Cp1252, "“Hello—World”"),
    ];

    for (sver, mode, is_utf8, enc, sample_text) in matrix {
        let mut src = decoded.clone();
        src.title = sample_text.to_owned();
        src.world
            .globals
            .set_string(0, sample_text.to_owned())
            .unwrap();
        let opts = NativeSavExportOptions {
            save_version: sver,
            encryption_mode: mode,
            is_utf8,
            text_encoding: enc,
            ..NativeSavExportOptions::default()
        };
        let bytes = encode_native_sav(&src, &opts)
            .unwrap_or_else(|e| panic!("encode failed sver={sver} mode={mode}: {e}"));
        let back = decode_native_sav_with_encoding(&bytes, &DatabaseBank::default(), enc)
            .unwrap_or_else(|| panic!("decode failed sver={sver} mode={mode} enc={enc:?}"));

        assert_eq!(back.save_version, sver);
        assert_eq!(back.is_utf8, is_utf8);
        assert_eq!(back.title, sample_text, "title sver={sver} enc={enc:?}");
        assert_eq!(back.map_id, 5);
        assert_eq!(back.world.globals.number(27), 123);
        assert_eq!(back.world.globals.number(100_001), 777);
        assert_eq!(back.world.globals.string(0), sample_text);
        assert_eq!(back.world.commons.number(3), 99);
        assert_eq!(back.world.commons.string(5), "cs5");
        assert_eq!(back.world.systems.number(24), 1);
        if sver >= 147 {
            assert_eq!(back.world.xy_arrays_num[&7][&2][&3], -888);
            assert_eq!(back.world.xy_arrays_str["grid_a"][&1][&0], 444);
            assert_eq!(back.world.systems.number(150), 9);
        }
        if sver >= 151 {
            assert_eq!(back.world.systems.number(140), 2);
        }
        if sver >= 159 {
            assert_eq!(back.world.systems.number(163), 4);
        }
    }
}

fn populate_rich_image_pic_effects(pictures: &mut PictureManager) {
    // 1. Image picture with in-flight op=150 base tween + ALL op=290 effects + filters + crop + free-deform.
    pictures.restore_native_image_picture(NativeImagePicRestore {
        id: 10,
        path: "Picture/sprite.png".into(),
        sheet_size: [256, 128],
        crop: Some([16, 8, 128, 64]),
        div: [4, 2],
        pattern: 3,
        common: NativePicCommon {
            anchor: 4,
            blend: BlendMode::Add,
            pos: [200, 120],
            opacity: 220,
            scale: [-150, 125],
            rotation: 450,
            color: [100, 100, 100],
            map_relative: true,
            masked: true,
        },
    });
    pictures.apply_native_picture_effects(
        10,
        NativePicEffectsRestore {
            from_pos: Some([80, 40]),
            from_opacity: Some(100),
            from_scale: Some([100, 100]),
            from_rotation: Some(0),
            base_color_to: [0, 0, 0],
            base_color_from: [0, 0, 0],
            duration: 30,
            remaining: 14,
            deleting: false,
            color_transition: NativeColorTransition {
                from_rgb: [120, 90, 100],
                to_rgb: [150, 60, 100],
                duration: 20,
                remaining: 11,
            },
            offset_effect: Some(NativeAxisTween {
                from: [0, 0],
                to: [24, -12],
                duration: 16,
                remaining: 9,
            }),
            zoom: Some(NativeZoomTween {
                from: [160, 120, 100],
                to: [180, 130, 140],
                duration: 24,
                remaining: 10,
            }),
            free_deform: Some(NativeFreeDeform {
                active: true,
                to_corners: [[10, 12], [110, 14], [115, 92], [8, 90]],
                from_corners: Some([[0, 0], [100, 0], [100, 80], [0, 80]]),
            }),
            color_effect: Some(NativeColorEffect {
                rgb: [130, 110, 90],
                duration: 12,
                phase: 5,
                sawtooth: true,
            }),
            scale_pulse: Some(NativeScalePulse {
                amount: [20, 15],
                duration: 18,
                remaining: 7,
                pause: 4,
            }),
            pattern_anim: Some(NativePatternAnim {
                first: 1,
                last: 6,
                duration: 8,
                remaining: 3,
                mode: 1,
                current: 4,
            }),
            rot_scale_offset: Some(NativeAxisTween {
                from: [2, 3],
                to: [10, 12],
                duration: 10,
                remaining: 4,
            }),
            scale_effect: Some(NativeAxisTween {
                from: [100, 100],
                to: [125, 90],
                duration: 20,
                remaining: 8,
            }),
            rotation_effect: Some(NativeScalarTween {
                from: 0,
                to: 900,
                duration: 15,
                remaining: 6,
            }),
            opacity_effect: Some(NativeScalarTween {
                from: 0,
                to: -40,
                duration: 10,
                remaining: 5,
            }),
            conversion_filters: vec![
                vec![21, 30, 15, -10, 0],
                vec![23, 3, 0, 0, 0],
                vec![24, 0, 0, 0, 0],
                vec![26, 10, 240, 20, 230],
            ],
            draw_priority: 7,
            sharp: true,
            color_overlay: Some(NativeColorFlash {
                rgb: [180, 120, 100],
                duration: 15,
                remaining: 6,
            }),
            color_flash: Some(NativeColorFlash {
                rgb: [100, 160, 200],
                duration: 12,
                remaining: 5,
            }),
            swing: Some(NativeSwing {
                x: 8,
                y: 4,
                cur_x: 0,
                cur_y: 0,
                count: 3,
                leg: 6,
                remaining: 9,
            }),
        },
    );
}

fn populate_rich_pictures(
    pictures: &mut PictureManager,
    world: &WorldState,
    assets: &mut TestAssets,
) {
    populate_rich_image_pic_effects(pictures);

    // 2. NineSlice window, Shape (SquareFrame thickness=3), Gradient, DynamicText, and Video.
    let ns = NineSliceSpec::new("Picture/ベースウィンドウ.png", [320, 240], 180, 96).unwrap();
    pictures.restore_native_generated_picture(NativeGeneratedPicRestore {
        id: 20,
        path: "Picture/ベースウィンドウ.png".into(),
        source: PictureSource::NineSlice(ns),
        common: NativePicCommon {
            anchor: 0,
            blend: BlendMode::Normal,
            pos: [12, 16],
            opacity: 255,
            scale: [100, 100],
            rotation: 0,
            color: [100, 100, 100],
            map_relative: false,
            masked: false,
        },
    });
    pictures.restore_native_generated_picture(NativeGeneratedPicRestore {
        id: 21,
        path: "<SQUARE>FRAME".into(),
        source: PictureSource::Shape {
            kind: ShapeKind::SquareFrame,
            width: 64,
            height: 32,
            thickness: 3,
            signed_delta: None,
        },
        common: NativePicCommon {
            anchor: 0,
            blend: BlendMode::Normal,
            pos: [30, 40],
            opacity: 200,
            scale: [100, 100],
            rotation: 0,
            color: [100, 100, 100],
            map_relative: false,
            masked: false,
        },
    });
    let grad = GradientSpec {
        axis: GradientAxis::Horizontal,
        start_rgb: [0, 58, 255],
        end_rgb: [255, 145, 0],
        width: 120,
        height: 24,
    };
    pictures.restore_native_generated_picture(NativeGeneratedPicRestore {
        id: 22,
        path: String::new(),
        source: PictureSource::Gradient(grad),
        common: NativePicCommon {
            anchor: 0,
            blend: BlendMode::Normal,
            pos: [50, 60],
            opacity: 255,
            scale: [100, 100],
            rotation: 0,
            color: [100, 100, 100],
            map_relative: false,
            masked: false,
        },
    });
    let rich_text = "<C>\\f[20]\\c[3]\\Eスコア 1234";
    let layout = crate::vm::picture_cmd::layout_picture_text(
        rich_text,
        16,
        false,
        pictures,
        world,
        Some(assets),
        None,
    )
    .unwrap();
    let mut reveal =
        TextReveal::from_layout_styled_with_shadow(&layout, 0, &world.text_color_palette(), 0, 1);
    reveal.default_font_size = 16;
    reveal.reveal_all();
    pictures.restore_native_text_picture(NativeTextPicRestore {
        id: 23,
        source_text: rich_text.into(),
        reveal,
        common: NativePicCommon {
            anchor: 1,
            blend: BlendMode::Normal,
            pos: [160, 20],
            opacity: 255,
            scale: [100, 100],
            rotation: 0,
            color: [100, 100, 100],
            map_relative: false,
            masked: false,
        },
    });
    pictures.restore_native_video_picture(NativeVideoPicRestore {
        id: 24,
        path: "Movie/op_loop.ogv".into(),
        size: [320, 240],
        video: Some(NativeVideoState {
            position_ms: 4321,
            playing: 1,
            looping: 1,
            volume_pct: 70,
            speed_pct: 150,
        }),
        common: NativePicCommon {
            anchor: 0,
            blend: BlendMode::Normal,
            pos: [0, 0],
            opacity: 255,
            scale: [100, 100],
            rotation: 0,
            color: [100, 100, 100],
            map_relative: false,
            masked: false,
        },
    });

    populate_rich_zoom_and_mask(pictures, assets);
}

fn populate_rich_zoom_and_mask(pictures: &mut PictureManager, assets: &TestAssets) {
    // 3. In-flight Map scene_zoom tween + ScreenMaskOp history.
    pictures.set_native_scene_zoom_tween(NativeZoomTween {
        from: [160, 120, 100],
        to: [200, 140, 145],
        duration: 40,
        remaining: 18,
    });
    pictures.restore_native_screen_mask_ops(
        &[
            NativeScreenMaskEntry {
                path: NativeSavPath::default(),
                x: -1,
                y: -1,
                mode: 1,
            },
            NativeScreenMaskEntry {
                path: NativeSavPath {
                    raw: b"Picture/mask.png".to_vec(),
                    is_utf8: true,
                },
                x: 80,
                y: 60,
                mode: 2,
            },
            NativeScreenMaskEntry {
                path: NativeSavPath {
                    raw: b"Picture/mask.png".to_vec(),
                    is_utf8: true,
                },
                x: 120,
                y: 90,
                mode: 1,
            },
        ],
        TextEncoding::Utf8,
        Some(assets),
    );
}

fn build_rich_roundtrip_scene(
    assets: &mut TestAssets,
    world: &WorldState,
    tilesets: &wolf_data::TileSetData,
) -> crate::scene::MapScene {
    let map1_bytes = assets.read_bytes("MapData/Map001.mps").unwrap();
    let parsed_map1 =
        wolf_data::parse_map(&map1_bytes, &wolf_data::ParseOptions::default()).unwrap();
    let mut scene = crate::scene::MapScene::load(
        1,
        &parsed_map1.value,
        tilesets.tilesets[0].clone(),
        None,
        [5, 4],
        world,
    )
    .unwrap();
    scene.tiles.as_mut().unwrap()[0] = 42;
    scene.camera.position = [48, 24];
    scene.player.position = [10, 8];
    scene.player.direction = 6;
    scene.player.frame = 2;
    scene.player.standing_frame = 2;
    scene.player.step_width = 1;
    scene.player.step_anim = true;
    scene.player.walk_anim = false;
    scene.player.above_player = true;
    scene.player.graphic = "CharaChip/hero.png".into();
    scene.player.route = Some(ActiveRoute {
        commands: vec![
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 3,
                args: Vec::new(),
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 45,
                args: vec![6],
            },
        ],
        cursor: 1,
        repeat: true,
        skip_blocked: false,
        wait_frames: 4,
        path_goal: None,
        path_nodes: VecDeque::new(),
        forced: false,
        path_avoid_events: true,
        path_allow_diagonal: false,
    });
    scene.caterpillar_enabled = true;
    scene.party_flag = true;
    scene.player_trail.push_back(([8, 8], 6));
    scene.player_trail.push_back(([6, 8], 6));
    scene.player_pixel_trail.push_back([2, 0]);
    scene.player_pixel_trail.push_back([2, -1]);

    // Configure Event 0 with BOTH a forced `op=201` route AND a displaced `saved_page_route`!
    let ev0 = &mut scene.events.get_mut(&0).unwrap().actor;
    ev0.position = [6, 4];
    ev0.direction = 8;
    ev0.opacity = 180;
    ev0.blend = BlendMode::Multiply;
    ev0.through = true;
    ev0.direction_fix = true;
    ev0.above_player = true;
    ev0.step_anim = true;
    ev0.walk_anim = false;
    ev0.step_width = 1;
    ev0.standing_frame = 2;
    ev0.graphic = "CharaChip/クルルス.png".into();
    ev0.route = Some(ActiveRoute {
        commands: vec![
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 0,
                args: Vec::new(),
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 45,
                args: vec![5],
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 2,
                args: Vec::new(),
            },
        ],
        cursor: 1,
        repeat: false,
        skip_blocked: true,
        wait_frames: 7,
        path_goal: None,
        path_nodes: VecDeque::new(),
        forced: true,
        path_avoid_events: true,
        path_allow_diagonal: false,
    });
    ev0.page_route = Some(ActiveRoute {
        commands: vec![
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 1,
                args: Vec::new(),
            },
            RouteCommand {
                span: Span::new(0, 0),
                opcode: 3,
                args: Vec::new(),
            },
        ],
        cursor: 1,
        repeat: true,
        skip_blocked: false,
        wait_frames: 0,
        path_goal: None,
        path_nodes: VecDeque::new(),
        forced: false,
        path_avoid_events: true,
        path_allow_diagonal: false,
    });
    scene
}

fn build_rich_roundtrip_world_and_audio(base_world: &WorldState) -> (WorldState, AudioController) {
    let mut world = base_world.clone();
    world.rng.set_state(777_123);
    world.globals.set_number(27, 9876);
    world.globals.set_number(100_005, -321);
    world.globals.set_string(2, "双方向セーブ".into()).unwrap();
    world.commons.set_number(204, 88);
    world.commons.set_string(106, "CE1_STR1".into()).unwrap();
    world
        .map_events
        .entry((1, 0))
        .or_default()
        .set_number(3, 555);
    world.systems.set_number(29, 321);
    world.systems.set_number(100, 85);
    world.systems.set_number(101, 75);
    world.systems.set_number(102, 95);
    world.systems.set_number(123, 1);
    world
        .xy_arrays_num
        .entry(3)
        .or_default()
        .entry(1)
        .or_default()
        .insert(2, 999);
    world
        .xy_arrays_str
        .entry("inv".into())
        .or_default()
        .entry(0)
        .or_default()
        .insert(4, -77);

    let mut audio = AudioController::new();
    audio
        .apply_spec(
            AudioSpec {
                bus: AudioBus::Bgm,
                row: -2,
                path: Some("BGM/theme.ogg".into()),
                volume: 82,
                duration: 0,
                group: 0,
                action: 0,
                seek_ms: 0,
                pan: 0,
                pitch: 112,
                loop_start_ms: 9248,
            },
            false,
        )
        .unwrap();
    audio
        .apply_spec(
            AudioSpec {
                bus: AudioBus::Bgs,
                row: -2,
                path: Some("BGS/rain.ogg".into()),
                volume: 60,
                duration: 0,
                group: 0,
                action: 0,
                seek_ms: 0,
                pan: 0,
                pitch: 100,
                loop_start_ms: 500,
            },
            false,
        )
        .unwrap();
    audio
        .apply_spec(
            AudioSpec {
                bus: AudioBus::Bgs,
                row: -2,
                path: Some("BGS/wind.ogg".into()),
                volume: 45,
                duration: 0,
                group: 2,
                action: 0,
                seek_ms: 0,
                pan: 0,
                pitch: 95,
                loop_start_ms: 0,
            },
            false,
        )
        .unwrap();
    (world, audio)
}

fn assert_reimported_event0_routes(sc2: &crate::scene::MapScene) {
    let ev0_r = &sc2.events[&0].actor;
    assert_eq!(ev0_r.position, [6, 4]);
    assert_eq!(ev0_r.direction, 8);
    assert_eq!(ev0_r.opacity, 180);
    assert_eq!(ev0_r.blend, BlendMode::Multiply);
    assert!(ev0_r.through && ev0_r.direction_fix && ev0_r.above_player && ev0_r.step_anim);
    assert!(!ev0_r.walk_anim);
    assert_eq!(ev0_r.step_width, 1);
    assert_eq!(ev0_r.standing_frame, 2);
    let ev0_route = ev0_r.route.as_ref().expect("event 0 forced route restored");
    assert!(ev0_route.forced);
    assert!(!ev0_route.repeat);
    assert!(ev0_route.skip_blocked);
    assert_eq!(ev0_route.cursor, 1);
    assert_eq!(ev0_route.wait_frames, 7);
    assert_eq!(ev0_route.commands.len(), 3);
    let ev0_saved = ev0_r
        .page_route
        .as_ref()
        .expect("event 0 displaced saved_page_route restored");
    assert!(!ev0_saved.forced);
    assert!(ev0_saved.repeat);
    assert_eq!(ev0_saved.cursor, 1);
    assert_eq!(ev0_saved.commands.len(), 2);
}

fn assert_reimported_scene_and_routes(reimported: &EngineSnapshot) {
    assert_eq!(reimported.world.rng.state(), 777_123);
    assert_eq!(reimported.world.globals.number(27), 9876);
    assert_eq!(reimported.world.globals.number(100_005), -321);
    assert_eq!(reimported.world.globals.string(2), "双方向セーブ");
    assert_eq!(reimported.world.commons.number(204), 88);
    assert_eq!(reimported.world.commons.string(106), "CE1_STR1");
    assert_eq!(reimported.world.map_events[&(1, 0)].number(3), 555);
    assert_eq!(reimported.world.xy_arrays_num[&3][&1][&2], 999);
    assert_eq!(reimported.world.xy_arrays_str["inv"][&0][&4], -77);

    let sc2 = reimported.scene.as_ref().unwrap();
    assert_eq!(sc2.map_id, 1);
    assert_eq!(sc2.tiles.as_ref().unwrap()[0], 42);
    assert_eq!(sc2.camera.position, [48, 24]);
    assert_eq!(sc2.player.position, [10, 8]);
    assert_eq!(sc2.player.standing_frame, 2);
    assert_eq!(sc2.player.step_width, 1);
    assert!(sc2.player.step_anim);
    assert!(!sc2.player.walk_anim);
    assert!(sc2.player.above_player);
    let p_route = sc2.player.route.as_ref().expect("hero route restored");
    assert!(!p_route.forced);
    assert!(p_route.repeat);
    assert_eq!(p_route.cursor, 1);
    assert_eq!(p_route.wait_frames, 4);
    assert_eq!(p_route.commands.len(), 2);
    assert_eq!(sc2.player_trail.len(), 2);
    assert_eq!(sc2.player_pixel_trail.len(), 2);
    assert_reimported_event0_routes(sc2);
}

fn assert_reexported_pic10_effects(p10: &NativePicture) {
    assert_eq!(p10.position, [200, 120]);
    assert_eq!(p10.from_position, Some([80, 40]));
    assert_eq!(p10.duration, 30);
    assert_eq!(p10.remaining, 14);
    assert_eq!(p10.color_transition.to_rgb, [150, 60, 100]);
    assert_eq!(p10.color_transition.from_rgb, [120, 90, 100]);
    assert_eq!(p10.color_transition.remaining, 11);
    assert_eq!(p10.offset_effect.to, [24, -12]);
    assert_eq!(p10.offset_effect.remaining, 9);
    assert_eq!(p10.zoom.to, [180, 130, 140]);
    assert_eq!(p10.zoom.remaining, 10);
    assert!(p10.free_deform.as_ref().unwrap().active);
    assert_eq!(
        p10.free_deform.as_ref().unwrap().from_corners,
        Some([[0, 0], [100, 0], [100, 80], [0, 80]])
    );
    assert_eq!(p10.color_effect.unwrap().phase, 5);
    assert!(p10.color_effect.unwrap().sawtooth);
    assert_eq!(p10.scale_pulse.unwrap().amount, [20, 15]);
    assert_eq!(p10.pattern_anim.unwrap().current, 4);
    assert_eq!(p10.rot_scale_offset.to, [10, 12]);
    assert_eq!(p10.scale_effect.to, [125, 90]);
    assert_eq!(p10.rotation_effect.to, 900);
    assert_eq!(p10.opacity_effect.to, -40);
    assert_eq!(p10.conversion_filters.len(), 4);
    assert_eq!(p10.crop_rect, Some([16, 8, 128, 64]));
    assert_eq!(p10.draw_priority, 7);
    assert!(p10.sharp && p10.masked && p10.map_relative);
    assert_eq!(p10.color_overlay.unwrap().remaining, 6);
    assert_eq!(p10.color_flash.unwrap().remaining, 5);
    assert_eq!(p10.swing.unwrap().count, 3);
}

fn assert_reexported_pictures_and_masks(
    reimported: &EngineSnapshot,
    opts: &NativeSavExportOptions,
) {
    assert_eq!(reimported.pictures.picture_count(), 6);
    let sz = reimported
        .pictures
        .export_native_scene_zoom()
        .expect("scene zoom tween restored");
    assert_eq!(sz.from, [160, 120, 100]);
    assert_eq!(sz.to, [200, 140, 145]);
    assert_eq!(sz.duration, 40);
    assert_eq!(sz.remaining, 18);

    let reexported_decoded = snapshot_to_decoded_native_sav(reimported, opts);
    assert_eq!(reexported_decoded.pictures.len(), 6);
    let p10 = reexported_decoded
        .pictures
        .iter()
        .find(|p| p.id == 10)
        .unwrap();
    assert_reexported_pic10_effects(p10);

    let p21 = reexported_decoded
        .pictures
        .iter()
        .find(|p| p.id == 21)
        .unwrap();
    assert_eq!(p21.line_thickness, 3);
    let p24 = reexported_decoded
        .pictures
        .iter()
        .find(|p| p.id == 24)
        .unwrap();
    let v24 = p24.video.expect("video state preserved");
    assert_eq!(v24.position_ms, 4321);
    assert_eq!(v24.playing, 1);
    assert_eq!(v24.looping, 1);
    assert_eq!(v24.volume_pct, 70);
    assert_eq!(v24.speed_pct, 150);

    assert_eq!(reexported_decoded.screen_mask_ops.len(), 3);
    assert!(reexported_decoded.screen_mask_ops[0].path.is_empty());
    assert_eq!(reexported_decoded.screen_mask_ops[0].mode, 1);
    assert_eq!(reexported_decoded.screen_mask_ops[1].x, 80);
    assert_eq!(reexported_decoded.screen_mask_ops[1].mode, 2);
    assert_eq!(reexported_decoded.screen_mask_ops[2].x, 120);
    assert_eq!(reexported_decoded.screen_mask_ops[2].mode, 1);
}

#[test]
fn full_engine_snapshot_roundtrip_preserves_inflight_tweens_filters_routes_xy_cdb_audio_and_replay()
{
    let mut assets = TestAssets::new();
    assets.insert_image("Picture/sprite.png", [256, 128]);
    assets.insert_image("Picture/mask.png", [64, 64]);
    assets.insert_image("Movie/op_loop.ogv", [320, 240]);
    assets.insert_file("BGM/theme.ogg", vec![0; 16]);
    assets.insert_file("BGS/rain.ogg", vec![0; 16]);
    assets.insert_file("BGS/wind.ogg", vec![0; 16]);

    let (mut engine, mut saves) = setup_two_map_engine(&mut assets);
    let (cdb, cdb_proj) = build_sample_cdb();
    engine
        .world
        .databases
        .load(DatabaseKind::Mutable, &cdb, Some(&cdb_proj))
        .unwrap();
    engine.world.databases.freeze_boot_static_baseline();
    let boot_baseline = engine.world.databases.boot_static_baseline();

    let ts_bytes = assets.read_bytes("BasicData/TileSetData.dat").unwrap();
    let tilesets =
        wolf_data::parse_tilesets(&ts_bytes, &wolf_data::ParseOptions::default()).unwrap();
    let game_dat_bytes = assets.read_bytes("BasicData/Game.dat").unwrap();
    let game_config =
        wolf_data::parse_game(&game_dat_bytes, &wolf_data::ParseOptions::default()).unwrap();

    let scene = build_rich_roundtrip_scene(&mut assets, &engine.world, &tilesets);
    let (world, audio) = build_rich_roundtrip_world_and_audio(&engine.world);
    let mut pictures = PictureManager::new(320, 240).unwrap();
    populate_rich_pictures(&mut pictures, &world, &mut assets);

    let snapshot = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "RoundtripTest".into(),
            origin: SaveOrigin::WolfWeb,
            sav_title: Some("RoundtripTitle".into()),
            map_id: 1,
            tick_count: 321 * 60,
            player_tile: [5, 4],
            variable_patch_only: false,
        },
        world,
        vm: Vm::new(VmConfig::default()),
        scene: Some(scene),
        pictures,
        audio,
    };

    let replay = NativeReplayStream {
        enabled: true,
        entries: vec![
            NativeReplayEntry::SeedLoad(777_123),
            NativeReplayEntry::Input {
                kind: 1,
                buttons: 0x35,
            },
            NativeReplayEntry::SeedCheck(777_123),
            NativeReplayEntry::Extended {
                tag: 0xFD,
                value: -42,
            },
        ],
    };

    let opts = NativeSavExportOptions {
        save_version: 158,
        encryption_mode: 0x03,
        is_utf8: true,
        text_encoding: TextEncoding::Utf8,
        replay: Some(replay.clone()),
        ..NativeSavExportOptions::default()
    };
    let sav_bytes = export_snapshot_to_native_sav(&snapshot, &opts).expect("export native sav");
    let hdr = inspect_native_sav_header(&sav_bytes).expect("inspect header");
    assert_eq!(hdr.origin, SaveOrigin::NativeSav);
    assert_eq!(hdr.sav_title.as_deref(), Some("RoundtripTitle"));
    assert_eq!(hdr.map_id, 1);
    assert_eq!(hdr.player_tile, [5, 4]);
    assert!(!hdr.variable_patch_only);

    let decoded = decode_native_sav_with_encoding(&sav_bytes, &boot_baseline, TextEncoding::Utf8)
        .expect("decode exported native sav");
    assert_eq!(decoded.replay, replay);
    assert_eq!(decoded.media.bgs.len(), 2);
    assert_eq!(
        decoded
            .world
            .databases
            .resolve_type_name(DatabaseKind::Mutable, "基本システム用変数")
            .unwrap(),
        0
    );
    assert_eq!(
        decoded
            .world
            .databases
            .resolve_type_name(DatabaseKind::Mutable, "ログ格納")
            .unwrap(),
        1
    );
    assert_eq!(
        decoded
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        509
    );

    let ctx = NativeSavImportCtx {
        game_identity: &engine.game_identity,
        parse_opts: &wolf_data::ParseOptions::default(),
        game_config: &game_config,
        tilesets: &tilesets,
        viewport: [320, 240],
        base_screen_scale: 1,
        boot_static_databases: &boot_baseline,
        vm_config: VmConfig::default(),
        text_encoding: TextEncoding::Utf8,
        text_hook: None,
    };
    let reimported = import_decoded_native_sav_to_snapshot(&decoded, &ctx, &mut assets)
        .expect("re-import decoded native sav");
    assert_reimported_scene_and_routes(&reimported);
    assert_reexported_pictures_and_masks(&reimported, &opts);

    engine
        .restore_snapshot_with_assets(reimported, Some(&mut assets))
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    let ev0_after = engine.scene.as_ref().unwrap().events[&0]
        .actor
        .route
        .as_ref()
        .unwrap();
    assert!(
        ev0_after.wait_frames < 7,
        "restored forced route wait_frames must tick down on step_tick"
    );
}

#[test]
fn mapless_system_sav_and_sys127_tile_omission_roundtrip() {
    let mut world = WorldState::new();
    world.globals.set_number(5, 31415);
    world.globals.set_string(0, "SystemSetting".into()).unwrap();
    world.systems.set_number(127, 1); // Sys[127] != 0 omits tile buffer on export.

    let snap = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "SysTest".into(),
            origin: SaveOrigin::WolfWeb,
            sav_title: Some("SystemSave".into()),
            map_id: 0,
            tick_count: 0,
            player_tile: [0, 0],
            variable_patch_only: true,
        },
        world,
        vm: Vm::default(),
        scene: None,
        pictures: PictureManager::new(320, 240).unwrap(),
        audio: AudioController::new(),
    };
    let opts = NativeSavExportOptions::default();
    let bytes = export_snapshot_to_native_sav(&snap, &opts).unwrap();
    let hdr = inspect_native_sav_header(&bytes).unwrap();
    assert!(hdr.variable_patch_only);
    assert_eq!(hdr.sav_title.as_deref(), Some("SystemSave"));

    let decoded = decode_native_sav(&bytes, &DatabaseBank::default()).unwrap();
    assert!(!decoded.has_playable_map());
    assert_eq!(decoded.map.map_id, -1);
    assert_eq!(decoded.world.globals.number(5), 31415);
    assert_eq!(decoded.world.globals.string(0), "SystemSetting");

    // Verify Sys[127] != 0 omits map tiles even when a playable map has tiles in memory!
    let mut assets = TestAssets::new();
    let (mut engine, _) = setup_two_map_engine(&mut assets);
    engine.world.systems.set_number(127, 1);
    let snap_with_map = engine.create_snapshot();
    assert!(snap_with_map.scene.as_ref().unwrap().tiles.is_none());
    let mut decoded_with_tiles = snapshot_to_decoded_native_sav(&snap_with_map, &opts);
    decoded_with_tiles.map.tiles = Some(vec![1; 3 * 10 * 8]);
    let raw_no_tiles = encode_native_sav(&decoded_with_tiles, &opts).unwrap();
    let decoded_back = decode_native_sav(&raw_no_tiles, &DatabaseBank::default()).unwrap();
    assert!(
        decoded_back.map.tiles.is_none(),
        "Sys[127] != 0 must write -1 tile sentinel"
    );
}

#[test]
fn legacy_auto_encoding_avoids_html_entity_mangling_on_gbk_and_sver160_supports_long_pic_text() {
    // 1. Legacy non-UTF-8 export with `TextEncoding::Auto` must fall back to GBK cleanly
    //    instead of letting Shift_JIS emit `&#32531;` HTML character references.
    let mut world = WorldState::new();
    world
        .globals
        .set_string(0, "缓慢 瞬间 自动文本速度".into())
        .unwrap();
    let snap = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "GbkAutoTest".into(),
            origin: SaveOrigin::WolfWeb,
            sav_title: Some("缓慢测试".into()),
            map_id: 0,
            tick_count: 0,
            player_tile: [0, 0],
            variable_patch_only: true,
        },
        world,
        vm: Vm::default(),
        scene: None,
        pictures: PictureManager::new(320, 240).unwrap(),
        audio: AudioController::new(),
    };
    let legacy_opts = NativeSavExportOptions {
        save_version: 128,
        encryption_mode: 0x00,
        is_utf8: false,
        text_encoding: TextEncoding::Auto,
        ..NativeSavExportOptions::default()
    };
    let raw_legacy = export_snapshot_to_native_sav(&snap, &legacy_opts).unwrap();
    let dec_legacy =
        decode_native_sav_with_encoding(&raw_legacy, &DatabaseBank::default(), TextEncoding::Gbk)
            .unwrap();
    assert_eq!(dec_legacy.title, "缓慢测试");
    assert_eq!(dec_legacy.world.globals.string(0), "缓慢 瞬间 自动文本速度");
    assert!(!dec_legacy.world.globals.string(0).contains("&#"));

    // 2. `sver >= 160` switches picture content length prefix from `i16` (<= 32767) to `u32`,
    //    so a 40,000-byte text picture exports cleanly at `sver=160` (and rejects at `sver=158`).
    let long_text = "A".repeat(40_000);
    let mut decoded = snapshot_to_decoded_native_sav(&snap, &NativeSavExportOptions::default());
    decoded.pictures.push(NativePicture {
        id: 1,
        deleting: false,
        deleted: false,
        anchor: 0,
        pic_type: 1,
        special_flag: 0,
        content: NativeSavPath {
            raw: long_text.as_bytes().to_vec(),
            is_utf8: true,
        },
        position: [0, 0],
        from_position: None,
        div_x: 1,
        div_y: 1,
        pattern: 1,
        opacity: 255,
        from_opacity: None,
        blend: 0,
        remaining: -1,
        duration: 1,
        scale_x: 100,
        scale_y: 100,
        from_scale: None,
        angle: 0,
        from_angle: None,
        base_color_to: [0, 0, 0],
        base_color_from: [0, 0, 0],
        color_rgb: [100, 100, 100],
        color_transition: NativeColorTransition::default(),
        offset_effect: NativeAxisTween::zero(),
        zoom: NativeZoomTween::default(),
        map_relative: false,
        mode_307: false,
        masked: false,
        sharp: false,
        free_deform: None,
        color_effect: None,
        scale_pulse: None,
        pattern_anim: None,
        shape_meta: [-1, -1, 1],
        rot_scale_offset: NativeAxisTween::zero(),
        scale_effect: NativeAxisTween::constant([100, 100]),
        rotation_effect: NativeScalarTween::default(),
        opacity_effect: NativeScalarTween::default(),
        video: None,
        conversion_filters: Vec::new(),
        special_source_kind: 0,
        crop_rect: None,
        draw_priority: 0,
        line_thickness: 1,
        color_overlay: None,
        color_flash: None,
        swing: None,
    });
    assert!(
        encode_native_sav(
            &decoded,
            &NativeSavExportOptions {
                save_version: 158,
                ..NativeSavExportOptions::default()
            }
        )
        .is_err()
    );
    let bytes_160 = encode_native_sav(
        &decoded,
        &NativeSavExportOptions {
            save_version: 160,
            ..NativeSavExportOptions::default()
        },
    )
    .expect("sver=160 supports >32KiB picture content");
    let dec_160 = decode_native_sav(&bytes_160, &DatabaseBank::default()).unwrap();
    assert_eq!(dec_160.save_version, 160);
    assert_eq!(dec_160.pictures[0].content.raw_bytes().len(), 40_000);
}
