use super::*;
use std::sync::Arc;
use wolf_vfs::{MemorySource, RandomAccessSource};

#[test]
fn vfs_asset_host_list_paths_returns_mounted_entries() {
    let mut vfs = WolfVfs::new();
    let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![
        (
            "Data/BasicData/Game.dat".to_owned(),
            Arc::new(MemorySource::new(vec![1, 2, 3])),
        ),
        (
            "Data/Picture/title.png".to_owned(),
            Arc::new(MemorySource::new(vec![4, 5, 6])),
        ),
    ];
    vfs.mount_package_sources(sources)
        .expect("mount package sources");
    let host = VfsAssetHost::new(&vfs);
    let mut paths = host.list_paths();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "Data/BasicData/Game.dat".to_owned(),
            "Data/Picture/title.png".to_owned(),
        ]
    );
}

#[test]
fn vfs_asset_host_measures_text_and_rasterizes_rich_runs_with_inline_image() {
    use wolf_core::render_scene::DynamicTextRun;
    use wolf_core::rich_text::TextAlign;

    let icon_png = encode_png(&RgbaImage {
        width: 4,
        height: 4,
        pixels: [20, 220, 40, 255].repeat(16),
    })
    .expect("encode icon png");

    let mut vfs = WolfVfs::new();
    let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![
        (
            "Data/Font/test.ttf".to_owned(),
            Arc::new(MemorySource::new(synthetic_test_ttf("CliTestFont", 'A'))),
        ),
        (
            "Data/Picture/icon.png".to_owned(),
            Arc::new(MemorySource::new(icon_png)),
        ),
    ];
    vfs.mount_package_sources(sources).expect("mount sources");

    let mut host = VfsAssetHost::new(&vfs);
    assert!(
        host.measure_text("AA", &TextMeasureStyle::default())
            .expect("measure empty")
            .is_none()
    );

    assert_eq!(host.load_vfs_fonts(), 1);
    let style = TextMeasureStyle {
        font_size: 24,
        font_face: 0,
        ..TextMeasureStyle::default()
    };
    let metrics = host
        .measure_text("AA", &style)
        .expect("measure loaded")
        .expect("some metrics");
    assert!(metrics.width >= 20, "width={}", metrics.width);
    assert!(metrics.height >= 24, "height={}", metrics.height);

    let overlay = DynamicTextOverlay {
        picture_id: 10,
        revision: 1,
        text: "A".to_owned(),
        rect: [0.0, 0.0, 48.0, 32.0],
        canvas_size: [48, 32],
        font_size: 20,
        color: [255, 255, 255, 255],
        runs: vec![
            DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: "A".to_owned(),
                    font_size: 20,
                    font_slot: 0,
                    color_rgb: [255, 40, 40],
                    outline_width: 1,
                    outline_color_rgb: [0, 0, 200],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 2,
                y: 2,
                backbuffer_offset: [0, 0],
                width: 16,
                height: 20,
                align: TextAlign::Left,
            },
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "Picture/icon.png".to_owned(),
                },
                x: 30,
                y: 4,
                backbuffer_offset: [0, 0],
                width: 4,
                height: 4,
                align: TextAlign::Left,
            },
        ],
    };

    let mut warnings = Vec::new();
    let tex = rasterize_overlay(
        &overlay,
        &mut host,
        1,
        wolf_media::font::DEFAULT_FONT_WEIGHT,
        &mut warnings,
    );
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    assert_eq!((tex.width, tex.height), (48, 32));
    let red_pixels = tex
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] > 128 && px[0] > 200 && px[1] < 80)
        .count();
    assert!(red_pixels > 0, "expected styled red glyph pixels");
    let icon_idx = (4 * 48 + 30) * 4;
    assert_eq!(&tex.rgba[icon_idx..icon_idx + 4], &[20, 220, 40, 255]);
}

#[test]
fn dir_save_store_persists_and_reloads_slots_and_named_files() {
    let dir = std::env::temp_dir().join(format!(
        "wolf_cli_dir_save_store_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);

    // First boot: non-existent directory starts empty cleanly.
    let mut store = DirSaveStore::load_from_dir(&dir).expect("load missing dir");
    assert!(store.saved_files().is_empty());
    assert!(store.save_slots().is_empty());

    store
        .write_slot(1, b"WLFWEB01_SLOT1")
        .expect("write slot 1");
    store
        .write_slot(3, b"WLFWEB01_SLOT3")
        .expect("write slot 3");
    store
        .write_named("Save\\CommonData.sav", b"COMMON")
        .expect("write named");
    assert!(store.write_named("../escape.sav", b"bad").is_err());
    assert!(store.write_named("BasicData/Game.dat", b"bad").is_err());

    store.persist_to_dir(&dir).expect("persist first session");

    // Second boot: fresh store reloads persisted files and resolves case-insensitively.
    let mut reloaded = DirSaveStore::load_from_dir(&dir).expect("reload dir");
    assert_eq!(reloaded.save_slots(), vec![1, 3]);
    assert_eq!(
        reloaded.saved_files(),
        vec![
            "save/commondata.sav".to_owned(),
            "save/savedata01.sav".to_owned(),
            "save/savedata03.sav".to_owned(),
        ]
    );
    assert_eq!(
        reloaded.read_slot(1).expect("read slot 1").as_deref(),
        Some(&b"WLFWEB01_SLOT1"[..])
    );
    assert_eq!(
        reloaded
            .read_named("Save/SaveData01.sav")
            .expect("read slot 1 via named")
            .as_deref(),
        Some(&b"WLFWEB01_SLOT1"[..])
    );
    assert_eq!(
        reloaded
            .read_named("Save/CommonData.sav")
            .expect("read common")
            .as_deref(),
        Some(&b"COMMON"[..])
    );

    // Delete slot 3 and persist deletion.
    reloaded.delete_slot(3).expect("delete slot 3");
    reloaded.persist_to_dir(&dir).expect("persist deletion");

    let third = DirSaveStore::load_from_dir(&dir).expect("reload after delete");
    assert_eq!(third.save_slots(), vec![1]);
    assert_eq!(third.read_slot(3).expect("read deleted slot"), None);
    assert!(third.written_files().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn invariant_passive_boot_saves_distinguish_settings_from_progress() {
    for settings in [
        "save/savedata99.sav",
        "save/option.sav",
        "save/opption.sav",
        "save/option2.dat",
        "save/options.dat",
        "save/commondata.sav",
        "save/system.sav",
        "save/systemdata.sav",
        "save/sys.dat",
        "save/global.sav",
        "game.ini",
        "config.dat",
    ] {
        assert!(
            !is_progress_save_path(settings, b"DATA"),
            "settings file should not be flagged: {settings}"
        );
    }
    assert!(!is_progress_save_path("save/savedata01.sav", b""));
    for progress in [
        "save/savedata01.sav",
        "Save\\SaveData00.sav",
        "save/save01.dat",
        "save/qsave1.dat",
        "save/quick01.dat",
        "save/autosave.dat",
        "save/chapter1.sav",
    ] {
        assert!(
            is_progress_save_path(progress, b"WLFWEB01"),
            "progress save should be flagged: {progress}"
        );
    }

    // Passive boot with only settings writes passes.
    let mut store = DirSaveStore::new();
    store.write_named("Save/SaveData99.sav", b"SYS").unwrap();
    store.write_named("Save/Opption.sav", b"OPT").unwrap();
    let mut ok_tracker = InvariantTracker::new(true, false);
    ok_tracker.check_passive_saves(&store.written_files());
    assert!(ok_tracker.finish().passed());

    // Passive boot writing slot 1 fails.
    store.write_slot(1, b"PROGRESS").unwrap();
    let mut bad_tracker = InvariantTracker::new(true, false);
    bad_tracker.check_passive_saves(&store.written_files());
    let bad_report = bad_tracker.finish();
    assert!(!bad_report.passed());
    assert_eq!(
        bad_report.passive_boot_progress_saves,
        vec!["save/savedata01.sav".to_owned()]
    );

    // Active (non-passive) boot writing slot 1 passes.
    let mut active_tracker = InvariantTracker::new(false, false);
    active_tracker.check_passive_saves(&store.written_files());
    assert!(active_tracker.finish().passed());
}

#[test]
fn invariant_raw_control_code_leaks_detected_and_clean_text_passes() {
    use wolf_core::render_scene::DynamicTextRun;
    use wolf_core::rich_text::TextAlign;

    for clean in [
        "Hello world!",
        "Contact hero@example.com or @hero",
        "HP: 100 / 100",
        "Price: 500G",
        // Issue #31: unclosed typewriter prefixes must not false-positive
        "\\c[|",
        "\\c[4|",
        "STAGE1 \\f[12|",
    ] {
        assert_eq!(
            find_raw_control_code_leak(clean),
            None,
            "clean text should not trigger: {clean}"
        );
    }

    for (raw, expected) in [
        ("@1\nHello", "@<digits>"),
        ("  @12Speaker", "@<digits>"),
        ("@-1", "@-<digits>"),
        ("Hello \\Eworld", "\\E"),
        ("Size \\f[20]big", "\\f["),
        ("Red \\c[2]alert", "\\c["),
        ("Var \\v[10]", "\\v["),
        ("Str \\s[3]", "\\s["),
        ("CSelf \\cself[0]", "\\cself["),
        ("Self \\self[5]", "\\self["),
        ("Sys \\sys[9]", "\\sys["),
        ("Icon \\i[4]", "\\i["),
        ("Img \\imgS[Picture/a.png]", "\\imgS["),
    ] {
        assert_eq!(
            find_raw_control_code_leak(raw),
            Some(expected),
            "raw tag should trigger: {raw}"
        );
    }

    let empty_vfs = WolfVfs::new();
    let mut tracker = InvariantTracker::new(true, false);
    let mut clean_scene = RenderScene::new(640, 480);
    clean_scene.text_overlays.push(DynamicTextOverlay::plain(
        1,
        1,
        "Normal dialogue line",
        [10.0, 10.0, 200.0, 40.0],
        18,
        [255, 255, 255, 255],
    ));
    tracker.observe_tick(1, &clean_scene, None, [640, 480], &empty_vfs);
    assert!(tracker.report.raw_control_code_leaks.is_empty());

    let mut dirty_scene = RenderScene::new(640, 480);
    dirty_scene.text_overlays.push(DynamicTextOverlay {
        picture_id: MESSAGE_OVERLAY_PICTURE_ID,
        revision: 2,
        text: "Clean fallback".to_owned(),
        rect: [16.0, 340.0, 600.0, 120.0],
        canvas_size: [600, 120],
        font_size: 20,
        color: [255, 255, 255, 255],
        runs: vec![DynamicTextRun {
            kind: DynamicTextRunKind::Text {
                text: "\\c[2]Leaked tag".to_owned(),
                font_size: 20,
                font_slot: 0,
                color_rgb: [255, 255, 255],
                outline_width: 1,
                outline_color_rgb: [0, 0, 0],
                letter_spacing: 0,
                antialias: true,
            },
            x: 0,
            y: 0,
            backbuffer_offset: [0, 0],
            width: 100,
            height: 20,
            align: TextAlign::Left,
        }],
    });
    tracker.observe_tick(2, &dirty_scene, None, [640, 480], &empty_vfs);
    let report = tracker.finish();
    assert_eq!(report.raw_control_code_leaks.len(), 1);
    assert_eq!(report.raw_control_code_leaks[0].tick, 2);
    assert!(report.raw_control_code_leaks[0].detail.contains("\\c["));
}

fn synthetic_map_scene(width: u32, height: u32, tile_px: u32, loop_axes: [bool; 2]) -> MapScene {
    use wolf_core::world::WorldState;
    use wolf_data::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, Span,
        TextEncoding, TileSet, WolfString,
    };

    let ws = |s: &str| {
        WolfString::from_raw(
            s.as_bytes().to_vec(),
            Span::new(0, 0),
            TextEncoding::Utf8,
            true,
        )
    };
    let page = Page {
        span: Span::new(0, 0),
        graphic: PageGraphic {
            tile_id: -1,
            name: ws("CharaChip/npc.png"),
            direction: 2,
            frame: 1,
            opacity: 255,
            render_mode: 0,
        },
        conditions: PageConditions {
            trigger: 0,
            conditions: [PageCondition {
                op: 0,
                var: 0,
                value: 0,
            }; 4],
            raw: vec![0; 37],
        },
        movement: PageMovement {
            animation_speed: 2,
            move_speed: 3,
            move_frequency: 3,
            move_type: 0,
        },
        flags: 0x02, // walk_anim only, step_anim = false
        route_flags: 0,
        routes: vec![],
        commands: vec![],
        features_count: 4,
        shadow_graphic: 0,
        collision_width: 0,
        collision_height: 0,
        page_transfer: None,
        extra_features: vec![],
    };
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("TestMap"),
        tileset: 0,
        width,
        height,
        unknown: None,
        layers: 3,
        tiles: Some(vec![0; (width * height * 3) as usize]),
        tiles_span: Span::new(0, 0),
        events: vec![MapEvent {
            span: Span::new(0, 0),
            id: 1,
            name: ws("npc"),
            x: 2,
            y: 2,
            pages: vec![page],
        }],
    };
    let tileset = TileSet {
        span: Span::new(0, 0),
        name: ws("TestSet"),
        images: vec![ws(""); 32],
        tags: vec![0; 512],
        flags_marker: 0,
        flags: vec![0; 512],
    };
    let world = WorldState::new();
    let mut scene = MapScene::load(1, &map, tileset, None, [1, 1], &world).expect("load map");
    scene.tile_px = tile_px;
    scene.loop_axes = loop_axes;
    scene
}

#[test]
fn invariant_camera_bounds_and_stationary_npc_stability() {
    let vp = [320, 240];
    let mut scene = synthetic_map_scene(20, 15, 32, [false, false]);
    // Map is 640x480 -> valid non-looping camera is X in 0..=320, Y in 0..=240.
    scene.camera.position = [100, 100];
    let render = RenderScene::new(vp[0], vp[1]);

    let empty_vfs = WolfVfs::new();
    let mut tracker = InvariantTracker::new(true, false);
    tracker.observe_tick(1, &render, Some(&scene), vp, &empty_vfs);
    tracker.observe_tick(2, &render, Some(&scene), vp, &empty_vfs);
    assert!(tracker.report.passed());

    // Camera overshoot on non-looping X and negative Y must trigger violations.
    scene.camera.position = [321, -1];
    tracker.observe_tick(3, &render, Some(&scene), vp, &empty_vfs);
    assert_eq!(tracker.report.camera_bounds_violations.len(), 2);

    // Looping axes allow arbitrary coordinates cleanly.
    scene.loop_axes = [true, true];
    scene.camera.position = [-500, 9999];
    tracker.observe_tick(4, &render, Some(&scene), vp, &empty_vfs);
    assert_eq!(tracker.report.camera_bounds_violations.len(), 2);

    // Restore valid camera and test stationary NPC sprite stability.
    scene.loop_axes = [false, false];
    scene.camera.position = [0, 0];
    tracker.observe_tick(5, &render, Some(&scene), vp, &empty_vfs);
    assert!(tracker.report.stationary_npc_flickers.is_empty());

    // Rogue frame toggle away from standing_frame triggers flicker violation.
    scene.events.get_mut(&1).unwrap().actor.frame = 2;
    tracker.observe_tick(6, &render, Some(&scene), vp, &empty_vfs);
    assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);
    assert_eq!(tracker.report.stationary_npc_flickers[0].tick, 6);

    // Post-walk idle settle returning back to standing_frame (2 -> 1) does NOT trigger.
    scene.events.get_mut(&1).unwrap().actor.frame = 1;
    tracker.observe_tick(7, &render, Some(&scene), vp, &empty_vfs);
    assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);

    // Explicit standing_frame + frame update (like route 50..52) does NOT trigger.
    {
        let npc = &mut scene.events.get_mut(&1).unwrap().actor;
        npc.standing_frame = 0;
        npc.frame = 0;
    }
    tracker.observe_tick(8, &render, Some(&scene), vp, &empty_vfs);
    assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);

    // Step-anim NPC toggling frame does NOT trigger.
    {
        let npc = &mut scene.events.get_mut(&1).unwrap().actor;
        npc.step_anim = true;
        npc.frame = 1;
    }
    tracker.observe_tick(9, &render, Some(&scene), vp, &empty_vfs);
    assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);
}

#[test]
fn invariant_offscreen_builtin_ui_leak_detection() {
    use wolf_core::render_scene::{BlendMode, QuadGeometry, UvRect};

    let vp = [640, 480];
    let empty_vfs = WolfVfs::new();
    let mut tracker = InvariantTracker::new(true, false);

    // On-screen built-in 101 message + off-screen ordinary user picture -> clean.
    let mut clean = RenderScene::new(vp[0], vp[1]);
    clean.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(900_010),
        texture: TextureRef::DynamicText {
            picture_id: MESSAGE_OVERLAY_PICTURE_ID,
            revision: 1,
        },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 20.0,
            y: 360.0,
            width: 600.0,
            height: 100.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    clean.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_050),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: -1000.0,
            y: -1000.0,
            width: 64.0,
            height: 64.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    clean.text_overlays.push(DynamicTextOverlay::plain(
        MESSAGE_OVERLAY_PICTURE_ID,
        1,
        "On-screen text",
        [20.0, 360.0, 600.0, 100.0],
        20,
        [255, 255, 255, 255],
    ));
    tracker.observe_tick(1, &clean, None, vp, &empty_vfs);
    assert!(tracker.report.offscreen_builtin_ui_leaks.is_empty());

    // Off-screen built-in 102 choice box quad + off-screen choice overlay -> flagged.
    let mut leaky = RenderScene::new(vp[0], vp[1]);
    leaky.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(900_100),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: -1000.0,
            y: -1000.0,
            width: 200.0,
            height: 80.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    leaky.text_overlays.push(DynamicTextOverlay::plain(
        CHOICE_OVERLAY_PICTURE_ID_BASE,
        1,
        "Hidden choice",
        [700.0, 500.0, 120.0, 30.0],
        20,
        [255, 255, 255, 255],
    ));
    tracker.observe_tick(2, &leaky, None, vp, &empty_vfs);
    let report = tracker.finish();
    assert_eq!(report.offscreen_builtin_ui_leaks.len(), 2);
    assert!(!report.passed());
}

pub(super) fn synthetic_test_ttf(family: &str, mapped_char: char) -> Vec<u8> {
    let cp = u16::try_from(mapped_char as u32).expect("BMP char");
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
    head[40..42].copy_from_slice(&700i16.to_be_bytes());
    head[42..44].copy_from_slice(&800i16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&700u16.to_be_bytes());
    hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&3u16.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    let mut hmtx = Vec::new();
    for &(adv, lsb) in &[(600u16, 0i16), (400u16, 0i16), (700u16, 100i16)] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    let mut glyf = Vec::new();
    for v in [1i16, 100, 0, 600, 700] {
        glyf.extend_from_slice(&v.to_be_bytes());
    }
    glyf.extend_from_slice(&3u16.to_be_bytes());
    glyf.extend_from_slice(&0u16.to_be_bytes());
    glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    for dx in [100i16, 0, 500, 0] {
        glyf.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 700, 0, -700] {
        glyf.extend_from_slice(&dy.to_be_bytes());
    }
    while !glyf.len().is_multiple_of(4) {
        glyf.push(0);
    }

    let mut loca = Vec::new();
    for off in [0u32, 0, 0, glyf.len() as u32] {
        loca.extend_from_slice(&off.to_be_bytes());
    }

    let mut entries = vec![(0x0020u16, 1u16), (cp, 2u16)];
    entries.sort_by_key(|&(c, _)| c);
    let seg_count = (entries.len() + 1) as u16;
    let seg_count_x2 = seg_count * 2;
    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes());
    let len_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&seg_count_x2.to_be_bytes());
    f4.extend_from_slice(&4u16.to_be_bytes());
    f4.extend_from_slice(&1u16.to_be_bytes());
    f4.extend_from_slice(&(seg_count_x2.saturating_sub(4)).to_be_bytes());
    for &(c, _) in &entries {
        f4.extend_from_slice(&c.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    for &(c, _) in &entries {
        f4.extend_from_slice(&c.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    for &(c, gid) in &entries {
        f4.extend_from_slice(&(gid.wrapping_sub(c) as i16).to_be_bytes());
    }
    f4.extend_from_slice(&1i16.to_be_bytes());
    for _ in 0..seg_count {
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

    let utf16: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut name = Vec::new();
    for v in [0u16, 1, 18, 3, 1, 0x0409, 1, utf16.len() as u16, 0] {
        name.extend_from_slice(&v.to_be_bytes());
    }
    name.extend_from_slice(&utf16);

    let mut tables = vec![
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let mut cursor = 12 + tables.len() * 16;
    let mut records = Vec::with_capacity(tables.len());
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
    for v in [8u16, 128, 3, 0] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    for (tag, csum, off, len) in records {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&csum.to_be_bytes());
        out.extend_from_slice(&off.to_be_bytes());
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(&payloads);
    out
}

fn build_rule3_overlap_scene() -> RenderScene {
    use wolf_core::render_scene::{BlendMode, DynamicTextRun, QuadGeometry, UvRect};
    use wolf_core::rich_text::TextAlign;

    let mut scene = RenderScene::new(640, 480);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: TextureRef::DynamicText {
            picture_id: 100_001,
            revision: 1,
        },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 20.0,
            y: 20.0,
            width: 240.0,
            height: 60.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.text_overlays.push(DynamicTextOverlay {
        picture_id: 100_001,
        revision: 1,
        text: "Line1\nLine2".to_owned(),
        rect: [20.0, 20.0, 240.0, 60.0],
        canvas_size: [240, 60],
        font_size: 16,
        color: [255, 255, 255, 255],
        runs: vec![
            DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: "Line 1 HP 100".to_owned(),
                    font_size: 16,
                    font_slot: 0,
                    color_rgb: [255, 255, 255],
                    outline_width: 1,
                    outline_color_rgb: [0, 0, 0],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 2,
                y: 2,
                backbuffer_offset: [0, 0],
                width: 120,
                height: 18,
                align: TextAlign::Left,
            },
            // Overlapping line 2 (simulating broken \ay[2] resetting y to 4)
            DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: "Line 2 MP 50".to_owned(),
                    font_size: 16,
                    font_slot: 0,
                    color_rgb: [255, 255, 255],
                    outline_width: 1,
                    outline_color_rgb: [0, 0, 0],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 2,
                y: 4,
                backbuffer_offset: [0, 0],
                width: 110,
                height: 18,
                align: TextAlign::Left,
            },
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "BasicData/icon0.png".to_owned(),
                },
                x: 140,
                y: 2,
                backbuffer_offset: [0, 0],
                width: 16,
                height: 16,
                align: TextAlign::Left,
            },
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "BasicData/icon999.png".to_owned(),
                },
                x: 160,
                y: 2,
                backbuffer_offset: [0, 0],
                width: 16,
                height: 16,
                align: TextAlign::Left,
            },
        ],
    });
    scene
}

#[test]
fn rule3_hard_invariants_catch_black_map_no_file_missing_icon_and_text_overlap() {
    use wolf_core::render_scene::{BlendMode, QuadGeometry, UvRect};

    let mut vfs = WolfVfs::new();
    let icon_png = encode_png(&RgbaImage {
        width: 8,
        height: 8,
        pixels: [255, 255, 0, 255].repeat(64),
    })
    .expect("encode icon");
    vfs.mount_package_sources(vec![(
        "Data/BasicData/icon0.png".to_owned(),
        Arc::new(MemorySource::new(icon_png)),
    )])
    .expect("mount");

    // 1. Rule 3(b): <NoFile> and standalone "no file" detection (without prose false positives)
    assert_eq!(find_no_file_text_leak("Result: <NoFile>"), Some("<NoFile>"));
    assert_eq!(find_no_file_text_leak("  no file \n"), Some("no file"));
    assert_eq!(find_no_file_text_leak("NOFILE"), Some("no file"));
    assert_eq!(
        find_no_file_text_leak("There is no file in this desk."),
        None
    );

    // 2. Rule 3(c) & 3(d): Missing inline icon + intra-overlay \ay overlap collision
    let mut scene = build_rule3_overlap_scene();

    let missing_icons = find_missing_inline_icon_paths(&scene, &vfs);
    assert_eq!(
        missing_icons,
        vec![(100_001, "BasicData/icon999.png".to_owned())]
    );

    let collisions = find_overlapping_text_collisions(&scene);
    assert_eq!(
        collisions.len(),
        1,
        "expected 1 overlap, got {collisions:?}"
    );
    assert!(collisions[0].contains("intra-overlay pic=100001"));

    // Fix line 2 y -> 22: zero overlaps!
    scene.text_overlays[0].runs[1].y = 22;
    assert!(find_overlapping_text_collisions(&scene).is_empty());

    // 3. Rule 3(a): Black Map 1 render detection
    let mut host = VfsAssetHost::new(&vfs);
    let black_scene = RenderScene::new(320, 240);
    let mut rep = InvariantReport {
        enter_gameplay_mode: true,
        ..InvariantReport::default()
    };
    let mut px_opt = None;
    let captures = CliCaptureHistory::default();
    evaluate_gameplay_render_samples(
        &[(100, Some(1), black_scene)],
        &mut host,
        &captures,
        &mut rep,
        &mut px_opt,
    );
    assert_eq!(px_opt, Some(0));
    assert_eq!(rep.black_gameplay_frames.len(), 1);
    assert!(!rep.passed());

    // Non-black scene with MapParallax passes cleanly!
    let mut lit_scene = RenderScene::new(320, 240);
    lit_scene.quads.push(DrawQuad {
        layer: RenderLayer::MapParallax,
        texture: TextureRef::ImagePath("BasicData/icon0.png".to_owned()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 320.0,
            height: 240.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let mut rep_ok = InvariantReport {
        enter_gameplay_mode: true,
        ..InvariantReport::default()
    };
    let mut px_ok = None;
    evaluate_gameplay_render_samples(
        &[(100, Some(1), lit_scene)],
        &mut host,
        &captures,
        &mut rep_ok,
        &mut px_ok,
    );
    assert!(px_ok.unwrap_or(0) > 0);
    assert!(rep_ok.black_gameplay_frames.is_empty());
    assert!(rep_ok.passed());
}

#[test]
fn enter_gameplay_driver_pulses_confirm_and_stops_when_settled_on_new_map() {
    let mut driver = EnterGameplayDriver::new(Some(0));
    // Initial settle window (tick < 45) -> neutral
    assert_eq!(
        driver
            .next_input(10, 1800, Some(0), true, false, false)
            .logical
            .buttons,
        0
    );
    // Tick 45 -> Confirm pulse (Z + logical bit 0)
    let inp45 = driver.next_input(45, 1800, Some(0), true, false, false);
    assert_eq!(inp45.logical.buttons & 1, 1);
    assert!(inp45.is_key_down(44));
    // Tick 69 -> next Confirm pulse alternates to Return (28)
    let inp69 = driver.next_input(69, 1800, Some(0), true, false, false);
    assert_eq!(inp69.logical.buttons & 1, 1);
    assert!(inp69.is_key_down(28));
    // Transition to Map 1 with free control for 20 ticks -> driver settles & stops pulsing
    for t in 100..125u64 {
        let _ = driver.next_input(t, 1800, Some(1), false, false, false);
    }
    assert!(driver.map_changed());
    assert_eq!(
        driver
            .next_input(141, 1800, Some(1), false, false, false)
            .logical
            .buttons,
        0
    );
}

#[test]
fn issue41_software_render_preloads_screen_mask_image_and_falls_back_cleanly() {
    use wolf_core::render_scene::{BlendMode, QuadGeometry, ScreenMaskOp, UvRect};
    use wolf_media::{RgbaImage, encode_png};
    use wolf_vfs::MountPriority;

    let mut vfs = WolfVfs::new();
    let img = RgbaImage::new(4, 4, vec![255; 4 * 4 * 4]).unwrap();
    let png = encode_png(&img).unwrap();
    vfs.mount_loose_bytes("Picture/mask_ok.png", png, "test", MountPriority::Loose)
        .unwrap();
    let mut host = VfsAssetHost::new(&vfs);

    let mut scene = RenderScene::new(32, 32);
    scene.screen_mask_ops.push(ScreenMaskOp::OrImage {
        texture: TextureRef::ImagePath("Picture/mask_ok.png".into()),
        x: 0,
        y: 0,
        centered: false,
    });
    scene.screen_mask_ops.push(ScreenMaskOp::OrImage {
        texture: TextureRef::ImagePath("Picture/mask_missing.png".into()),
        x: 0,
        y: 0,
        centered: false,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::SolidWhite,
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

    let mut warnings = Vec::new();
    let surface = render_scene_to_surface(&scene, &mut host, &mut warnings)
        .expect("screen mask preload must not discard the whole frame");
    let px = surface.pixel(0, 0);
    assert!(px[0] > 0 || px[1] > 0 || px[2] > 0);
    assert!(warnings.iter().any(|w| w.contains("mask_missing.png")));
    assert!(!warnings.iter().any(|w| w.contains("mask_ok.png")));
}

#[test]
fn inline_image_slice_tags_resolve_vfs_and_crop_in_boot_overlay() {
    use wolf_core::render_scene::DynamicTextRun;
    use wolf_core::rich_text::TextAlign;
    use wolf_media::{RgbaImage, encode_png};
    use wolf_vfs::MountPriority;

    // 4x4 sprite sheet split 2x2: TL=red, TR=green, BL=blue, BR=yellow
    let mut rgba = vec![0u8; 4 * 4 * 4];
    for y in 0..4usize {
        for x in 0..4usize {
            let c = match (x >= 2, y >= 2) {
                (false, false) => [255, 0, 0, 255],
                (true, false) => [0, 255, 0, 255],
                (false, true) => [0, 0, 255, 255],
                (true, true) => [255, 255, 0, 255],
            };
            rgba[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].copy_from_slice(&c);
        }
    }
    let png = encode_png(&RgbaImage::new(4, 4, rgba).unwrap()).unwrap();
    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes("Pic/quads.png", png, "test", MountPriority::Loose)
        .unwrap();

    let overlay = DynamicTextOverlay {
        picture_id: 1,
        revision: 1,
        text: String::new(),
        rect: [0.0, 0.0, 8.0, 4.0],
        canvas_size: [8, 4],
        font_size: 16,
        color: [255, 255, 255, 255],
        runs: vec![
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "<DIV/X2/Y2/4>Pic/quads.png".into(),
                },
                x: 0,
                y: 0,
                backbuffer_offset: [0, 0],
                width: 2,
                height: 2,
                align: TextAlign::Left,
            },
            DynamicTextRun {
                kind: DynamicTextRunKind::InlineImage {
                    path: "<CUT/X2-4/Y0-2>Pic/quads.png".into(),
                },
                x: 4,
                y: 0,
                backbuffer_offset: [0, 0],
                width: 2,
                height: 2,
                align: TextAlign::Left,
            },
        ],
    };
    let mut scene = RenderScene::new(16, 16);
    scene.text_overlays.push(overlay.clone());

    // Stripped `<DIV>`/`<CUT>` paths exist -> zero missing inline icons!
    assert!(find_missing_inline_icon_paths(&scene, &vfs).is_empty());

    // Rasterizer crops cell 4 (BR=yellow) at (0,0) and CUT TR (green) at (4,0)!
    let mut host = VfsAssetHost::new(&vfs);
    let mut warnings = Vec::new();
    let tex = rasterize_overlay(
        &overlay,
        &mut host,
        1,
        wolf_media::font::DEFAULT_FONT_WEIGHT,
        &mut warnings,
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let px_div = &tex.rgba[0..4];
    let px_cut = &tex.rgba[4 * 4..4 * 4 + 4];
    assert_eq!(px_div, &[255, 255, 0, 255], "DIV cell 4 must be BR yellow");
    assert_eq!(px_cut, &[0, 255, 0, 255], "CUT X2-4/Y0-2 must be TR green");
}

#[test]
fn common_sav_and_variable_patch_only_are_non_progress_in_boot_invariants() {
    let full_save = br#"WLFWEB01{"header":{"tick_count":120,"variable_patch_only":false},"scene":{"map_id":1}}"#;
    let patch_222 =
        br#"WLFWEB01{"header":{"tick_count":0,"variable_patch_only":true},"scene":null}"#;

    assert!(!is_progress_save_path("save/common.sav", full_save));
    assert!(!is_progress_save_path("save/common.save", full_save));
    assert!(!is_progress_save_path("save/ver.save", full_save));
    assert!(!is_progress_save_path("save/savedata01.sav", patch_222));
    assert!(is_progress_save_path("save/savedata01.sav", full_save));
    assert!(is_progress_save_path("save/quick.save", full_save));
}

#[test]
fn vfs_asset_host_binds_filename_font_slots_and_syncs_runtime_syss_overrides() {
    use wolf_data::{GameConfig, Span, TextEncoding, WolfString};

    let mut vfs = WolfVfs::new();
    vfs.mount_package_sources(vec![
        (
            "Data/Font/00_AlphaDisplay.ttf".to_owned(),
            Arc::new(MemorySource::new(synthetic_test_ttf("AlphaDisplay", 'A'))),
        ),
        (
            "Data/Font/BetaSans.ttf".to_owned(),
            Arc::new(MemorySource::new(synthetic_test_ttf("BetaSans", 'A'))),
        ),
    ])
    .expect("mount test fonts");

    let mut host = VfsAssetHost::new(&vfs);
    assert_eq!(host.load_vfs_fonts(), 2);
    let id_alpha = host.font_bank().find_family("AlphaDisplay").unwrap();
    let id_beta = host.font_bank().find_family("BetaSans").unwrap();

    let empty = WolfString::empty(Span::new(0, 0), TextEncoding::Utf8);
    let cfg = GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: Vec::new(),
        string_count: 8,
        title: empty.clone(),
        decrypt_key_len: 0,
        font: WolfString::from_raw(
            b"BetaSans.ttf\0".to_vec(),
            Span::new(0, 13),
            TextEncoding::Utf8,
            true,
        ),
        fallback_fonts: Vec::new(),
        default_character_graphic: empty,
        extra_strings: Vec::new(),
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words: Vec::new(),
        internal_offsets: [0, 0],
        opaque_tail: Vec::new(),
        opaque_tail_span: Span::new(0, 0),
    };
    host.bind_game_font_slots(&cfg);
    assert_eq!(
        host.font_bank().slot_font(0),
        Some(id_beta),
        "Game.dat `.ttf` filename must bind slot 0 to BetaSans"
    );

    AssetHost::sync_font_slot_overrides(
        &mut host,
        [Some("00_AlphaDisplay.ttf"), None, None, None, None],
    );
    assert_eq!(
        host.font_bank().slot_font(0),
        Some(id_alpha),
        "runtime SysS[62] filename override must rebind slot 0"
    );

    AssetHost::sync_font_slot_overrides(&mut host, [None, None, None, None, None]);
    assert_eq!(
        host.font_bank().slot_font(0),
        Some(id_beta),
        "clearing SysS[62] must restore Game.dat default slot 0"
    );
}

#[test]
fn issue80_headless_video_emits_warning_for_non_ogv_and_clears_on_close() {
    use wolf_core::render_scene::{
        BlendMode, DrawQuad, QuadGeometry, RenderLayer, TextureRef, UvRect,
    };
    use wolf_vfs::MountPriority;

    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes(
        "Picture/clip.mp4",
        b"fake-mp4".to_vec(),
        "test",
        MountPriority::Loose,
    )
    .unwrap();
    let mut host = VfsAssetHost::new(&vfs);
    host.apply_video_commands(
        &[wolf_core::host::VideoCommand::Open {
            picture_id: 7,
            path: "Picture/clip.mp4".to_owned(),
            looping: true,
        }],
        16.6,
    );
    let mut scene = RenderScene::new(64, 64);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(7),
        texture: TextureRef::Video {
            picture_id: 7,
            frame_index: 0,
        },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 64.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let mut warnings = Vec::new();
    let _surface = render_scene_to_surface(&scene, &mut host, &mut warnings).unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("non-OGV") && w.contains("Picture/clip.mp4")),
        "expected non-OGV warning, got {warnings:?}"
    );
    host.apply_video_commands(
        &[wolf_core::host::VideoCommand::Close { picture_id: 7 }],
        16.6,
    );
    assert!(host.load_video_texture(7).is_err());
}
