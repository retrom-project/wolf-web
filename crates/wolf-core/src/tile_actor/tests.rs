use super::*;
use crate::render_scene::SceneZoom;

#[test]
fn base_atlas_is_eight_columns_and_priority_uses_native_precedence() {
    let images = vec!["base.png".into()];
    let mut flags = vec![0; 64];
    flags[41] = 0x100;
    let draws = resolve_tile_word(9, &images, &flags, 48, 0, |_| Ok([384, 96])).unwrap();
    assert_eq!(draws[0].source, [48, 48, 48, 48]);
    assert_eq!(draws[0].destination, [0, 0, 48, 48]);
    assert_eq!(draws[0].priority, 1);

    let quad = draws[0].to_draw_quad([96.0, 48.0], 96, 10);
    assert_eq!(
        quad.layer,
        RenderLayer::MapInterleaved {
            depth_y: 96,
            sub_order: 10
        }
    );
    assert_eq!(
        quad.uv,
        UvRect {
            u_min: 48.0 / 384.0,
            v_min: 48.0 / 96.0,
            u_max: 96.0 / 384.0,
            v_max: 96.0 / 96.0,
        }
    );

    flags[41] |= 0x10;
    assert_eq!(
        resolve_tile_word(9, &images, &flags, 48, 0, |_| Ok([384, 96])).unwrap()[0].priority,
        2
    );
    assert!(resolve_tile_word(16, &images, &flags, 48, 0, |_| Ok([384, 96])).is_err());
    assert!(resolve_tile_word(1, &images, &flags, 48, 0, |_| Ok([385, 96])).is_err());
}

#[test]
fn auto_quadrants_select_decimal_rows_and_horizontal_animation_phase() {
    let images = vec!["base.png".into(), "water_FRAME=3.png".into()];
    let draws =
        resolve_tile_word(201_234, &images, &[0, 0x100], 48, 5, |_| Ok([144, 240])).unwrap();
    assert_eq!(
        draws.iter().map(|d| d.source).collect::<Vec<_>>(),
        vec![
            [48, 48, 24, 24],
            [72, 96, 24, 24],
            [48, 168, 24, 24],
            [72, 216, 24, 24],
        ]
    );
    assert_eq!(
        draws.iter().map(|d| d.destination).collect::<Vec<_>>(),
        vec![
            [0, 0, 24, 24],
            [24, 0, 24, 24],
            [0, 24, 24, 24],
            [24, 24, 24, 24],
        ]
    );
    assert!(draws.iter().all(|d| d.priority == 1 && d.path == images[1]));

    let looped = resolve_tile_word(201_234, &images, &[], 48, 9, |_| Ok([144, 240])).unwrap();
    assert_eq!(looped[0].source[0], 0);
    assert!(resolve_tile_word(205_000, &images, &[], 48, 0, |_| Ok([144, 240])).is_err());
    assert!(
        resolve_tile_word(-1, &[], &[], 48, 0, |_| unreachable!())
            .unwrap()
            .is_empty()
    );
    assert!(
        resolve_tile_word(100_000, &[], &[], 48, 0, |_| unreachable!())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn animation_period_marker_case_and_clamping_match_native() {
    for (path, tick, expected_x) in [
        ("water.png", 19, 0),
        ("water.png", 20, 48),
        ("water_frame=1.png", 1, 0),
        ("water_FRAME=0.png", 1, 48),
        ("water_FRAME=-2.png", 1, 48),
        ("water_FRAME=+2.png", 2, 48),
    ] {
        let images = vec![String::new(), path.into()];
        let draws = resolve_tile_word(200_000, &images, &[], 48, tick, |_| Ok([144, 240])).unwrap();
        assert_eq!(draws[0].source[0], expected_x, "{path}");
    }
}

fn actor(graphic: &str, direction: i16, frame: i16, animated: bool) -> ActorSpec<'_> {
    ActorSpec {
        graphic,
        tile_id: -1,
        direction,
        frame,
        animated,
    }
}

#[test]
fn cardinal_and_diagonal_frames_use_separate_horizontal_halves() {
    for (direction, row, diagonal) in [
        (2, 0, false),
        (4, 1, false),
        (6, 2, false),
        (8, 3, false),
        (1, 0, true),
        (3, 1, true),
        (7, 2, true),
        (9, 3, true),
    ] {
        let result = resolve_actor_layout(
            actor("chara.png", direction, 2, false),
            [288, 256],
            32,
            8,
            3,
        )
        .unwrap();
        assert_eq!(
            result.source,
            [if diagonal { 240 } else { 96 }, row * 64, 48, 64]
        );
        assert_eq!(result.origin, [24, 64]);
    }
}

#[test]
fn standing_and_twin_sheets_switch_only_with_animation_state() {
    let standing = actor("CharaChip/a_T.png", 6, 1, false);
    assert_eq!(
        resolve_actor_layout(standing, [160, 200], 32, 4, 3)
            .unwrap()
            .source,
        [0, 100, 40, 50]
    );
    assert_eq!(
        resolve_actor_layout(
            ActorSpec {
                animated: true,
                ..standing
            },
            [160, 200],
            32,
            4,
            3,
        )
        .unwrap()
        .source,
        [80, 100, 40, 50]
    );
    let twin = actor("CharaChip/a_TX.png", 7, 1, false);
    assert_eq!(
        resolve_actor_layout(twin, [480, 200], 32, 8, 3)
            .unwrap()
            .source,
        [280, 100, 40, 50]
    );
    assert_eq!(
        resolve_actor_layout(
            ActorSpec {
                animated: true,
                ..twin
            },
            [480, 200],
            32,
            8,
            3,
        )
        .unwrap()
        .source,
        [400, 100, 40, 50]
    );
}

#[test]
fn single_image_and_tile_actors_bypass_direction_rules() {
    let single = resolve_actor_layout(actor("a$.PNG", 0, 99, false), [71, 83], 32, 4, 3).unwrap();
    assert_eq!(single.source, [0, 0, 71, 83]);
    assert_eq!(single.origin, [35, 83]);

    let tile = ActorSpec {
        tile_id: 10,
        ..actor("ignored", 0, 99, false)
    };
    assert_eq!(
        resolve_actor_layout(tile, [256, 256], 32, 4, 3)
            .unwrap()
            .source,
        [64, 32, 32, 32]
    );
    assert!(resolve_actor_layout(tile, [32, 32], 32, 4, 3).is_err());
    assert!(
        resolve_actor_layout(actor("<<HALF>>a.png", 2, 1, false), [96, 128], 32, 4, 3).is_err()
    );
}

#[test]
fn map_scene_emission_interleaves_actors_before_equal_depth_priority_one_tiles() {
    let images = vec!["base.png".into()];
    let mut flags = vec![0; 40];
    flags[32] = 0; // tile 0 -> priority 0
    flags[33] = 0x100; // tile 1 -> priority 1
    flags[34] = 0x10; // tile 2 -> priority 2
    // 1x1 map with 3 layers: tile 0, tile 1, tile 2
    let tiles = vec![0, 1, 2];
    let actors = vec![MapActorRenderInput {
        id: 1,
        graphic: "hero.png".into(),
        tile_id: -1,
        position_half_tiles: [0, 0],
        render_quarters: [0, 0],
        jump_offset_pixels: 0,
        offset_pixels: [0, 0],
        direction: 2,
        frame: 0,
        animated: false,
        forced_cell: None,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
        through: false,
        above_player: false,
        overlay_graphics: Vec::new(),
    }];
    let quads = emit_map_scene_quads(
        &MapViewportInput {
            viewport: [32, 32],
            camera: [0, 0],
            map_size: [1, 1],
            layers: 3,
            loop_axes: [false, false],
            tile_px: 32,
            tiles: &tiles,
            tileset_images: &images,
            tileset_flags: &flags,
            tileset_slots: WOLF3_TILESET_SLOTS,
            tick: 0,
            directions: 4,
            patterns: 3,
            actors: &actors,
            scene_zoom: None,
            map_masked: false,
        },
        |path| match path {
            "base.png" => Ok([256, 32]),
            "hero.png" => Ok([96, 128]),
            other => Err(format!("missing {other}")),
        },
    )
    .unwrap();
    assert_eq!(quads.len(), 4);
    assert_eq!(quads[0].layer, RenderLayer::MapTilePriority0);
    // Actor precedes priority-1 tile at equal depth_y = 32
    assert_eq!(quads[1].texture, TextureRef::ImagePath("hero.png".into()));
    assert_eq!(quads[2].texture, TextureRef::ImagePath("base.png".into()));
    assert_eq!(quads[3].layer, RenderLayer::MapTilePriority2);
}

#[test]
fn wolf2_sixteen_slot_tileset_uses_offset_16_and_bounds_auto_groups() {
    let mut images: Vec<String> = vec![String::new(); WOLF2_TILESET_SLOTS];
    images[0] = "base2x.png".into();
    images[15] = "auto16.png".into();
    let mut flags = vec![0; 32];
    // Base tile 0 -> flags[16], base tile 3 -> flags[19]
    flags[16] = 0x100; // priority 1
    flags[19] = 0x10; // priority 2
    flags[15] = 0x100; // autotile group 16 -> flags[15]

    let tile0 = resolve_tile_word(0, &images, &flags, 16, 0, |_| Ok([128, 32])).unwrap();
    assert_eq!(tile0[0].priority, 1);

    let tile3 =
        resolve_tile_word_with_slots(3, &images, &flags, WOLF2_TILESET_SLOTS, 16, 0, |_| {
            Ok([128, 32])
        })
        .unwrap();
    assert_eq!(tile3[0].priority, 2);

    // Autotile group 16 is the last valid group in 16-slot WOLF 2.x tilesets
    let auto16 = resolve_tile_word(1_600_000, &images, &flags, 16, 0, |_| Ok([16, 80])).unwrap();
    assert_eq!(auto16.len(), 4);
    assert_eq!(auto16[0].priority, 1);
    assert_eq!(auto16[0].path, "auto16.png");

    // Group 17 exceeds 16-slot WOLF 2.x tileset
    assert!(matches!(
        resolve_tile_word(1_700_000, &images, &flags, 16, 0, |_| Ok([16, 80])),
        Err(TileActorError::UnsupportedAutoGroup { group: 17, .. })
    ));
}

#[test]
fn out_of_bounds_tiles_and_actor_tiles_skip_cleanly_like_dxlib() {
    let mut images = vec![String::new(); WOLF2_TILESET_SLOTS];
    images[0] = "main_school_a.png".into();
    let flags = vec![0; 64];

    // 256x2048 at 32px/tile = 8 cols x 64 rows = 512 base tiles; word 610 exceeds bottom
    // while word 1 is in bounds. `emit_map_scene_quads` skips OOB tiles & OOB tile actors cleanly.
    let oob_actor = MapActorRenderInput {
        id: 5,
        graphic: String::new(),
        tile_id: 610,
        position_half_tiles: [0, 0],
        render_quarters: [0, 0],
        jump_offset_pixels: 0,
        offset_pixels: [0, 0],
        direction: 2,
        frame: 0,
        animated: false,
        forced_cell: None,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
        through: false,
        above_player: false,
        overlay_graphics: Vec::new(),
    };
    let quads = emit_map_scene_quads(
        &MapViewportInput {
            viewport: [64, 32],
            camera: [0, 0],
            map_size: [2, 1],
            layers: 1,
            loop_axes: [false, false],
            tile_px: 32,
            tiles: &[1, 610],
            tileset_images: &images,
            tileset_flags: &flags,
            tileset_slots: WOLF2_TILESET_SLOTS,
            tick: 0,
            directions: 4,
            patterns: 3,
            actors: &[oob_actor],
            scene_zoom: None,
            map_masked: false,
        },
        |_| Ok([256, 2048]),
    )
    .unwrap();
    assert_eq!(quads.len(), 1);
    assert_eq!(
        quads[0].texture,
        TextureRef::ImagePath("main_school_a.png".into())
    );
}

#[test]
fn wave2_bush_flag_0x40_splits_grounded_actor_lower_half_to_half_opacity() {
    let mut images = vec![String::new(); WOLF2_TILESET_SLOTS];
    images[0] = "base.png".into();
    let mut flags = vec![0; 64];
    flags[WOLF2_TILESET_SLOTS + 1] = 0x40; // base tile 1 = bush (`足元半透明`)

    let grounded = MapActorRenderInput {
        id: -2,
        graphic: "hero.png".into(),
        tile_id: -1,
        position_half_tiles: [0, 0],
        render_quarters: [0, 0],
        jump_offset_pixels: 0,
        offset_pixels: [0, 0],
        direction: 2,
        frame: 1,
        animated: false,
        forced_cell: None,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
        through: false,
        above_player: false,
        overlay_graphics: Vec::new(),
    };
    let mut jumping = grounded.clone();
    jumping.id = 1;
    jumping.jump_offset_pixels = 8;

    let quads = emit_map_scene_quads(
        &MapViewportInput {
            viewport: [64, 64],
            camera: [0, 0],
            map_size: [1, 1],
            layers: 1,
            loop_axes: [false, false],
            tile_px: 32,
            tiles: &[1],
            tileset_images: &images,
            tileset_flags: &flags,
            tileset_slots: WOLF2_TILESET_SLOTS,
            tick: 0,
            directions: 4,
            patterns: 3,
            actors: &[grounded, jumping],
            scene_zoom: None,
            map_masked: false,
        },
        |path| {
            if path == "base.png" {
                Ok([256, 64])
            } else {
                Ok([96, 128])
            }
        },
    )
    .unwrap();

    let hero_quads: Vec<_> = quads
        .iter()
        .filter(|q| q.texture == TextureRef::ImagePath("hero.png".into()))
        .collect();
    // Native equal-Y tie-break draws Map Event (id=1, jumping -> 1 quad 255) before
    // Player (id=-2, grounded bush -> 2 halves 255 & 127).
    assert_eq!(hero_quads.len(), 3);
    let opacities: Vec<u8> = hero_quads.iter().map(|q| q.opacity).collect();
    assert_eq!(opacities, vec![255, 255, 127]);
}

#[test]
fn wave6_three_bucket_actor_draw_order_and_player_tiebreak() {
    let images = vec!["base.png".into()];
    let mut flags = vec![0; 40];
    flags[32] = 0; // tile 0 -> priority 0
    flags[33] = 0x100; // tile 1 -> priority 1
    flags[34] = 0x10; // tile 2 -> priority 2
    let tiles = vec![0, 1, 2];

    let mk_actor =
        |id: i32, graphic: &str, through: bool, above_player: bool| MapActorRenderInput {
            id,
            graphic: graphic.into(),
            tile_id: -1,
            position_half_tiles: [0, 0],
            render_quarters: [0, 0],
            jump_offset_pixels: 0,
            offset_pixels: [0, 0],
            direction: 2,
            frame: 0,
            animated: false,
            forced_cell: None,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
            through,
            above_player,
            overlay_graphics: Vec::new(),
        };

    // Mix input order intentionally to verify sort order:
    // - Ev#4 (`through=true`, fire extinguisher on player's tile) -> Bucket 0
    // - Ev#2 (normal event at same Y) -> Bucket 1 (first)
    // - Follower -4 (furthest) & Follower -3 (closest) -> Bucket 1 (after events, before Player)
    // - Player -2 -> Bucket 1 (LAST at equal Y, before Priority-1 tile)
    // - Ev#9 (`above_player=true`, even with `through=true`) -> Bucket 2 (after Priority-1, before Priority-2)
    let actors = vec![
        mk_actor(-2, "player.png", false, false),
        mk_actor(9, "above.png", true, true),
        mk_actor(-3, "follower_near.png", false, false),
        mk_actor(4, "extinguisher_through.png", true, false),
        mk_actor(2, "event_normal.png", false, false),
        mk_actor(-4, "follower_far.png", false, false),
    ];

    let quads = emit_map_scene_quads(
        &MapViewportInput {
            viewport: [32, 32],
            camera: [0, 0],
            map_size: [1, 1],
            layers: 3,
            loop_axes: [false, false],
            tile_px: 32,
            tiles: &tiles,
            tileset_images: &images,
            tileset_flags: &flags,
            tileset_slots: WOLF3_TILESET_SLOTS,
            tick: 0,
            directions: 4,
            patterns: 3,
            actors: &actors,
            scene_zoom: None,
            map_masked: false,
        },
        |path| match path {
            "base.png" => Ok([256, 32]),
            _ => Ok([96, 128]),
        },
    )
    .unwrap();

    let order: Vec<(&str, &str)> = quads
        .iter()
        .map(|q| {
            let kind = match q.layer {
                RenderLayer::MapTilePriority0 => "p0",
                RenderLayer::MapActorBelow { .. } => "b0",
                RenderLayer::MapInterleaved { sub_order, .. } if sub_order >= 1_000_000 => "p1",
                RenderLayer::MapInterleaved { .. } => "b1",
                RenderLayer::MapActorAbove { .. } => "b2",
                RenderLayer::MapTilePriority2 => "p2",
                _ => "other",
            };
            let tex = match &q.texture {
                TextureRef::ImagePath(p) => p.as_str(),
                _ => "",
            };
            (kind, tex)
        })
        .collect();

    assert_eq!(
        order,
        vec![
            ("p0", "base.png"),
            ("b0", "extinguisher_through.png"),
            ("b1", "event_normal.png"),
            ("b1", "follower_far.png"),
            ("b1", "follower_near.png"),
            ("b1", "player.png"),
            ("p1", "base.png"),
            ("b2", "above.png"),
            ("p2", "base.png"),
        ]
    );
    // Every actor bucket remains affected by map screen_tone and map scene_zoom/shake.
    for q in &quads {
        assert!(q.layer.affected_by_screen_tone());
        assert!(q.layer.is_map_pass());
    }
}

#[test]
fn wave11_part2_map_zoom_out_expands_tile_culling_beyond_unzoomed_viewport_and_skips_zero_zoom() {
    let mut images = vec![String::new(); WOLF2_TILESET_SLOTS];
    images[0] = "base.png".into();
    let flags = vec![0; 64];
    // 8x6 map of tile 1 (`32px`), viewport `128x64` (4x2 unzoomed tiles), camera at `(64, 64)`
    // (showing tiles `2..6` × `2..4` unzoomed).
    let tiles = vec![1; 8 * 6];
    let base_input = |zoom: Option<SceneZoom>| -> Vec<DrawQuad> {
        emit_map_scene_quads(
            &MapViewportInput {
                viewport: [128, 64],
                camera: [64, 64],
                map_size: [8, 6],
                layers: 1,
                loop_axes: [false, false],
                tile_px: 32,
                tiles: &tiles,
                tileset_images: &images,
                tileset_flags: &flags,
                tileset_slots: WOLF2_TILESET_SLOTS,
                tick: 0,
                directions: 4,
                patterns: 3,
                actors: &[],
                scene_zoom: zoom,
                map_masked: false,
            },
            |_| Ok([256, 64]),
        )
        .unwrap()
    };

    // 1. Unzoomed: strictly 4 * 2 = 8 tiles inside `[0..128, 0..64]`.
    let q_normal = base_input(None);
    assert_eq!(q_normal.len(), 8);

    // 2. 50% zoom centered at `[64, 32]`: native WOLF / Browser Woditor (`#106`) keeps tile
    //    culling strictly bounded to `[0..128, 0..64]` (the renderer letterboxes the zoomed map
    //    viewport with black borders instead of expanding tile culling beyond the screen).
    let q_half = base_input(Some(SceneZoom {
        center: [64.0, 32.0],
        scale_percent: 50.0,
    }));
    assert_eq!(q_half.len(), 8);
    assert!(
        q_half.iter().all(
            |q| matches!(q.geometry, QuadGeometry::Rect { x, .. } if (0.0..128.0).contains(&x))
        )
    );

    // 3. 0% zoom: cleanly skips all map tiles (`0` quads).
    let q_zero = base_input(Some(SceneZoom {
        center: [64.0, 32.0],
        scale_percent: 0.0,
    }));
    assert!(q_zero.is_empty());
}

#[test]
fn four_direction_sheet_folds_diagonal_directions_without_error() {
    // Native WOLF (`Game.exe` `sub_4B3C90`): 4-dir sheets (e.g. `LiEat` `chou1.png` 42x80)
    // map diagonal directions via C integer `(dir - 2) / 2` without diagonal column shift.
    for (dir, expected_row) in [(1, 0), (3, 0), (7, 2), (9, 3)] {
        let layout = resolve_actor_layout(
            actor("CharaChip/chou1.png", dir, 1, false),
            [42, 80],
            16,
            4,
            3,
        )
        .unwrap_or_else(|e| panic!("direction {dir} on 4-dir sheet must not fault: {e}"));
        assert_eq!(layout.size, [14, 20]);
        assert_eq!(layout.source, [14, expected_row * 20, 14, 20]);
    }
    // Invalid directions outside 1..=9 (excluding 5) still fault cleanly.
    assert!(matches!(
        resolve_actor_layout(
            actor("CharaChip/chou1.png", 5, 1, false),
            [42, 80],
            16,
            4,
            3
        ),
        Err(TileActorError::UnsupportedActorDirection(5))
    ));
}

#[test]
fn issue38_actor_frame_out_of_range_clamps_to_last_pattern() {
    let layout = resolve_actor_layout(
        actor("CharaChip/hero.png", 2, 3, false),
        [96, 128],
        32,
        4,
        3,
    )
    .expect("frame=3 on 3-pattern sheet must clamp instead of crashing");
    // Clamped to column 2 (x = 2 * 32 = 64).
    assert_eq!(layout.source, [64, 0, 32, 32]);
}

#[test]
fn emit_actor_quad_skips_sub_atlas_blocker_image_like_native_draw_rect_graph() {
    let blocker = actor("CharaChip/blocker.png", 2, 0, false);
    // 8x4 invisible blocker image on an 8-dir x 5-pattern (10x4) atlas yields cell_w = 0.
    let err = resolve_actor_layout(blocker, [8, 4], 40, 8, 5).unwrap_err();
    assert!(matches!(
        err,
        TileActorError::ActorImageTooSmall {
            ref path,
            width: 8,
            height: 4,
            columns: 10,
            rows: 4,
        } if path == "CharaChip/blocker.png"
    ));

    // `emit_actor_quad` matches native DXLib `DrawRectGraph(w=0 || h=0)` no-op without faulting.
    let render_input = MapActorRenderInput {
        id: 1,
        graphic: "CharaChip/blocker.png".into(),
        tile_id: -1,
        position_half_tiles: [0, 0],
        render_quarters: [0, 0],
        jump_offset_pixels: 0,
        offset_pixels: [0, 0],
        direction: 2,
        frame: 0,
        animated: false,
        forced_cell: None,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
        through: false,
        above_player: false,
        overlay_graphics: Vec::new(),
    };
    let emitted = emit_actor_quad(&render_input, "", 40, [0, 0], 8, 5, 0, |_| Ok([8, 4]))
        .expect("sub-atlas actor image must skip cleanly rather than faulting");
    assert!(emitted.is_none());

    // Missing actor image (e.g. author-baked mojibake filename) must skip cleanly like native
    // DxLib `LoadGraph() == -1 -> DrawRectGraph` no-op instead of aborting map rendering.
    let missing_emitted = emit_actor_quad(&render_input, "", 40, [0, 0], 8, 5, 0, |p| {
        Err(format!("missing asset: {p}"))
    })
    .expect("missing actor image must degrade to Ok(None) rather than faulting");
    assert!(missing_emitted.is_none());
}
