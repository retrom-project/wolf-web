use super::*;
#[cfg(not(target_arch = "wasm32"))]
use crate::software::SoftwareTexture;
use std::collections::{BTreeMap, BTreeSet};
use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, PictureFilter, QuadFilter, QuadGeometry, RenderLayer,
    RenderScene, TextureRef, UvRect,
};

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn wgsl_shaders_validate_with_strict_portable_naga_capabilities() {
    for (name, source) in [("quad.wgsl", QUAD_WGSL), ("post.wgsl", POST_WGSL)] {
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|e| panic!("failed to parse {name}: {e}"));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("failed to validate {name}: {e}"));
    }
    assert_eq!(size_of::<SceneUniforms>(), 32);
    assert_eq!(size_of::<QuadInstance>(), 80);
    assert_eq!(size_of::<PostUniforms>(), 144);
}

#[test]
fn draw_batch_planner_merges_plain_quads_and_splits_two_pass_positive_tint() {
    let make = |tex: &str, blend: BlendMode, tint: [i16; 3]| DrawQuad {
        layer: RenderLayer::MapPicture(1),
        texture: TextureRef::ImagePath(tex.into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: tint,
        blend,
        masked: false,
    };
    let quads = vec![
        make("a.png", BlendMode::Normal, [0, 0, 0]),
        make("a.png", BlendMode::Normal, [-40, 0, 0]),
        make("a.png", BlendMode::Multiply, [50, -20, 0]),
        make("a.png", BlendMode::Normal, [0, 0, 0]),
    ];
    let (instances, batches) = plan_draw_batches(&quads);
    assert_eq!(instances.len(), 4);
    assert_eq!(batches.len(), 4);
    assert_eq!(batches[0].pipeline, QuadPipelineKind::Normal);
    assert_eq!(
        (batches[0].instance_start, batches[0].instance_count),
        (0, 2)
    );
    // Positive-tinted Multiply quad emits Pass 1 Multiply then Pass 2 PositiveTint
    assert_eq!(batches[1].pipeline, QuadPipelineKind::Multiply);
    assert_eq!(
        (batches[1].instance_start, batches[1].instance_count),
        (2, 1)
    );
    assert_eq!(batches[2].pipeline, QuadPipelineKind::PositiveTint);
    assert_eq!(
        (batches[2].instance_start, batches[2].instance_count),
        (2, 1)
    );
    assert_eq!(batches[3].pipeline, QuadPipelineKind::Normal);
    assert_eq!(
        (batches[3].instance_start, batches[3].instance_count),
        (3, 1)
    );
}

#[test]
fn plan_draw_batches_with_filters_populates_instance_hsb_and_blur() {
    let mut filters = BTreeMap::new();
    filters.insert(
        65_000,
        QuadFilter {
            hsb: [-50.0, -255.0, -100.0],
            blur_radius: 5,
        },
    );
    let quads = vec![
        DrawQuad {
            layer: RenderLayer::MapPicture(65_000),
            texture: TextureRef::ImagePath("portrait.png".into()),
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
        },
        DrawQuad {
            layer: RenderLayer::MapPicture(65_001),
            texture: TextureRef::ImagePath("portrait.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 64.0,
                y: 0.0,
                width: 64.0,
                height: 64.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        },
    ];
    let (instances, batches) = plan_draw_batches_with_filters(&quads, &filters);
    assert_eq!(instances.len(), 2);
    // Filtered quad gets a `baked_key` AND still executes on `fs_normal_fast` (1-tap baked texture!).
    assert_eq!(batches.len(), 2);
    assert!(batches[0].fast_shader);
    assert!(batches[1].fast_shader);
    assert_eq!(
        batches[0].baked_key.as_ref().unwrap().ops,
        vec![
            ConversionFilterOp::HsbRelative {
                hue_deg: -50,
                sat_delta: -255,
                bright_delta: -100,
            },
            ConversionFilterOp::GaussianBlur { radius: 5 },
        ]
    );
    assert!(batches[1].baked_key.is_none());

    // HueType=1 (`hue_lock`) synthesizes `HsbAbsolute` and stays active even at `[0,0,0]`!
    let mut locks = BTreeSet::new();
    locks.insert(65_000);
    locks.insert(65_001);
    let (locked_instances, locked_batches) =
        plan_draw_batches_with_filters_and_locks(&quads, &filters, &locks);
    assert_eq!(locked_instances.len(), 2);
    // Distinct filter stacks -> 2 separate baked textures, both running on `fs_normal_fast`!
    assert_eq!(locked_batches.len(), 2);
    assert!(locked_batches[0].fast_shader && locked_batches[1].fast_shader);
    assert_eq!(
        locked_batches[0].baked_key.as_ref().unwrap().ops,
        vec![
            ConversionFilterOp::HsbAbsolute {
                hue_deg: -50,
                sat_delta: -255,
                bright_delta: -100,
            },
            ConversionFilterOp::GaussianBlur { radius: 5 },
        ]
    );
    assert_eq!(
        locked_batches[1].baked_key.as_ref().unwrap().ops,
        vec![ConversionFilterOp::HsbAbsolute {
            hue_deg: 0,
            sat_delta: 0,
            bright_delta: 0,
        }]
    );
}

#[test]
fn linear_filter_selects_only_strictly_downscaled_full_uv_pictures() {
    let make_quad = |layer: RenderLayer, tex: TextureRef, uv: UvRect, w: f32, h: f32| DrawQuad {
        layer,
        texture: tex,
        uv,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    };
    let img = TextureRef::ImagePath("Picture/still.png".into());
    // 1. 640x480 Title.jpg drawn into 320x240 logical at render_scale=2 -> 640x480 physical (1:1 -> Nearest!)
    assert!(!should_use_linear_filter(
        &make_quad(
            RenderLayer::UiPicture(1),
            img.clone(),
            UvRect::FULL,
            320.0,
            240.0
        ),
        [640, 480],
        2,
    ));
    // 2. 2000x1500 CG drawn into 320x240 logical at render_scale=2 -> 640x480 physical (downscaled -> Linear!)
    assert!(should_use_linear_filter(
        &make_quad(
            RenderLayer::UiPicture(1),
            img.clone(),
            UvRect::FULL,
            320.0,
            240.0
        ),
        [2000, 1500],
        2,
    ));
    // 3. Sub-rect UV (sprite sheet / 9-slice) -> ALWAYS Nearest even when downscaled!
    assert!(!should_use_linear_filter(
        &make_quad(
            RenderLayer::UiPicture(1),
            img.clone(),
            UvRect {
                u_min: 0.0,
                v_min: 0.0,
                u_max: 0.5,
                v_max: 1.0
            },
            100.0,
            100.0,
        ),
        [2000, 1500],
        2,
    ));
    // 4. Map tile / actor -> ALWAYS Nearest!
    assert!(!should_use_linear_filter(
        &make_quad(RenderLayer::MapTilePriority0, img, UvRect::FULL, 16.0, 16.0),
        [256, 256],
        2,
    ));
    // 5. DynamicText -> ALWAYS Nearest (1:1 at render_scale)!
    assert!(!should_use_linear_filter(
        &make_quad(
            RenderLayer::UiPicture(2),
            TextureRef::DynamicText {
                picture_id: 2,
                revision: 1
            },
            UvRect::FULL,
            100.0,
            20.0,
        ),
        [200, 40],
        2,
    ));
}

fn assert_wide_strip_tile_straddle() {
    let wide_tiles = compute_texture_tiles(12_800, 960, 8192);
    assert_eq!(
        wide_tiles,
        vec![
            TextureTileRect {
                x: 0,
                y: 0,
                width: 8192,
                height: 960
            },
            TextureTileRect {
                x: 8192,
                y: 0,
                width: 4608,
                height: 960
            },
        ]
    );
    let straddle_uv = UvRect {
        u_min: 8000.0 / 12_800.0,
        v_min: 0.0,
        u_max: 8400.0 / 12_800.0,
        v_max: 1.0,
    };
    let straddle_corners = QuadGeometry::Rect {
        x: 100.0,
        y: 20.0,
        width: 400.0,
        height: 96.0,
    }
    .to_corners(0.0);
    let wide_pieces =
        split_quad_across_tiles(straddle_corners, straddle_uv, [12_800, 960], &wide_tiles);
    assert_eq!(wide_pieces.len(), 2);
    // Piece 0 covers `x=[100..292]` (192 px on tile 0), Piece 1 covers `x=[292..500]` (208 px on tile 1).
    assert_eq!(wide_pieces[0].0, 0);
    assert!((wide_pieces[0].1[0][0] - 100.0).abs() < 1e-3);
    assert!((wide_pieces[0].1[1][0] - 292.0).abs() < 1e-3);
    assert!((wide_pieces[0].2.u_max - 1.0).abs() < 1e-5);
    assert_eq!(wide_pieces[1].0, 1);
    assert!((wide_pieces[1].1[0][0] - 292.0).abs() < 1e-3);
    assert!((wide_pieces[1].1[1][0] - 500.0).abs() < 1e-3);
    assert!(wide_pieces[1].2.u_min.abs() < 1e-5);
}

fn assert_mirrored_tiled_batch_planning() {
    let cg_tiles = compute_texture_tiles(5760, 3840, 4096);
    assert_eq!(cg_tiles.len(), 2);
    let mirrored_quad = DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::ImagePath("Picture/oversized.png".into()),
        uv: UvRect {
            u_min: 1.0,
            v_min: 0.0,
            u_max: 0.0,
            v_max: 1.0,
        },
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 576.0,
            height: 384.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    };
    let empty_conv = BTreeMap::new();
    let empty_filters = BTreeMap::new();
    let empty_locks = BTreeSet::new();
    let empty_invert = BTreeSet::new();
    let empty_level = BTreeMap::new();
    let opts = BatchPlanOptions {
        picture_conversion_filters: &empty_conv,
        picture_filters: &empty_filters,
        picture_hsb_hue_lock: &empty_locks,
        picture_invert: &empty_invert,
        picture_level: &empty_level,
        render_scale: 1,
        smooth_scaling: false,
        map_smooth_zoom: false,
        map_zoomed: false,
        map_clip_rect: None,
    };
    let (insts, batches) = plan_draw_batches_full(&[mirrored_quad], &opts, |_| {
        Some(([5760, 3840], cg_tiles.as_slice(), 1, None))
    });
    assert_eq!(insts.len(), 2);
    assert_eq!(batches.len(), 2);
    // Mirrored: tile 0 `[0..4096]` appears on the RIGHT (`x=166.4..576.0`) with flipped U `1.0 -> 0.0`,
    // tile 1 `[4096..5760]` appears on the LEFT (`x=0.0..166.4`) with flipped U `1.0 -> 0.0`!
    let b0 = batches.iter().find(|b| b.tile_index == 0).unwrap();
    let b1 = batches.iter().find(|b| b.tile_index == 1).unwrap();
    let i0 = insts[b0.instance_start as usize];
    let i1 = insts[b1.instance_start as usize];
    assert!((i1.c0[0] - 0.0).abs() < 1e-3);
    assert!((i1.c1[0] - 166.4).abs() < 1e-2);
    assert!((i1.uv_rect[0] - 1.0).abs() < 1e-5);
    assert!(i1.uv_rect[2].abs() < 1e-5);
    assert!((i0.c0[0] - 166.4).abs() < 1e-2);
    assert!((i0.c1[0] - 576.0).abs() < 1e-2);
    assert!((i0.uv_rect[0] - 1.0).abs() < 1e-5);
    assert!(i0.uv_rect[2].abs() < 1e-5);
}

#[test]
fn wave9_virtual_tiled_texture_splits_oversized_strips_and_remaps_quads_seamlessly() {
    // 1. Single-tile fast path for normal textures
    assert_eq!(
        compute_texture_tiles(1024, 768, 4096),
        vec![TextureTileRect {
            x: 0,
            y: 0,
            width: 1024,
            height: 768
        }]
    );

    // 2. Vertical tileset (`320×14640` @ `8192` WebGPU/WebGL2 limit -> 2 tiles)
    let tall_tiles = compute_texture_tiles(320, 14_640, 8192);
    assert_eq!(
        tall_tiles,
        vec![
            TextureTileRect {
                x: 0,
                y: 0,
                width: 320,
                height: 8192
            },
            TextureTileRect {
                x: 0,
                y: 8192,
                width: 320,
                height: 6448
            },
        ]
    );
    // Tile purely in bottom half (`y=12000..12032`) maps exclusively to tile 1 with exact local V!
    let bottom_tile_uv = UvRect {
        u_min: 0.0,
        v_min: 12_000.0 / 14_640.0,
        u_max: 32.0 / 320.0,
        v_max: 12_032.0 / 14_640.0,
    };
    let corners = QuadGeometry::Rect {
        x: 64.0,
        y: 96.0,
        width: 32.0,
        height: 32.0,
    }
    .to_corners(0.0);
    let pieces = split_quad_across_tiles(corners, bottom_tile_uv, [320, 14_640], &tall_tiles);
    assert_eq!(pieces.len(), 1);
    assert_eq!(pieces[0].0, 1);
    assert_eq!(pieces[0].1, corners);
    assert!((pieces[0].2.v_min - (12_000.0 - 8192.0) / 6448.0).abs() < 1e-5);
    assert!((pieces[0].2.v_max - (12_032.0 - 8192.0) / 6448.0).abs() < 1e-5);

    // 3. Horizontal strip (`12800×960` @ `8192` -> 2 tiles) straddling `x=8192` seamlessly!
    assert_wide_strip_tile_straddle();

    // 4. 2D grid (`5760×3840` @ `4096` -> 2×1 tiles) with mirrored UVs (`u_min > u_max`) & batch planning
    assert_mirrored_tiled_batch_planning();

    // 5. Pixel extraction copies exact tile sub-rectangle without bleeding rows.
    let mut src = vec![0u8; 6 * 4 * 4];
    for y in 0..4u8 {
        for x in 0..6u8 {
            let idx = (usize::from(y) * 6 + usize::from(x)) * 4;
            src[idx..idx + 4].copy_from_slice(&[x, y, 42, 255]);
        }
    }
    let tile = TextureTileRect {
        x: 4,
        y: 2,
        width: 2,
        height: 2,
    };
    let extracted = extract_tile_rgba(&src, 6, tile);
    assert_eq!(
        extracted,
        vec![
            4, 2, 42, 255, 5, 2, 42, 255, // row y=2, x=4..6
            4, 3, 42, 255, 5, 3, 42, 255, // row y=3, x=4..6
        ]
    );
}

#[test]
fn issue23_fast_shader_flag_separates_plain_normal_quads_from_masked_or_filtered() {
    let base = DrawQuad {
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
    };
    let mut masked_q = base.clone();
    masked_q.masked = true;
    let mut filtered_q = base.clone();
    filtered_q.layer = RenderLayer::UiPicture(2);
    let mut add_q = base.clone();
    add_q.blend = BlendMode::Add;

    let mut filters = BTreeMap::new();
    filters.insert(
        2,
        QuadFilter {
            hsb: [45.0, 0.0, 0.0],
            blur_radius: 0,
        },
    );
    let (_, batches) = plan_draw_batches_with_filters(
        &[base.clone(), base, masked_q, filtered_q, add_q],
        &filters,
    );
    // 0: 2 plain unmasked Normal (`fs_normal_fast`, baked_key=None)
    // 1: 1 masked Normal (`fs_normal`, baked_key=None)
    // 2: 1 unmasked filtered Normal (`fs_normal_fast` sampling baked texture!)
    // 3: 1 Add (`fs_add_sub`)
    assert_eq!(batches.len(), 4);
    assert_eq!(batches[0].pipeline, QuadPipelineKind::Normal);
    assert_eq!(batches[0].instance_count, 2);
    assert!(batches[0].fast_shader && batches[0].baked_key.is_none());
    assert_eq!(batches[1].pipeline, QuadPipelineKind::Normal);
    assert_eq!(batches[1].instance_count, 1);
    assert!(
        !batches[1].fast_shader,
        "masked Normal quad must use fs_normal"
    );
    assert_eq!(batches[2].pipeline, QuadPipelineKind::Normal);
    assert_eq!(batches[2].instance_count, 1);
    assert!(
        batches[2].fast_shader && batches[2].baked_key.is_some(),
        "unmasked filtered Normal quad samples pre-baked texture on fs_normal_fast"
    );
    assert_eq!(batches[3].pipeline, QuadPipelineKind::Add);
    assert!(!batches[3].fast_shader);
}

#[test]
fn phase2_wgpu_batch_planner_packs_level_invert_and_smooth_sampling() {
    let mk_quad = |layer: RenderLayer, tex: TextureRef| DrawQuad {
        layer,
        texture: tex,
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
    };
    let img = TextureRef::ImagePath("sprite.png".into());
    let mut scene = RenderScene::new(64, 64);
    scene.quads = vec![
        mk_quad(RenderLayer::UiPicture(1), img.clone()), // invert only
        mk_quad(RenderLayer::UiPicture(2), img.clone()), // level only
        mk_quad(RenderLayer::UiPicture(3), img.clone()), // HSB + hue_lock + blur(5) + invert + level
        mk_quad(RenderLayer::UiPicture(4), img.clone()), // neutral level -> fast_shader
        mk_quad(RenderLayer::UiPicture(5), TextureRef::SolidWhite), // SolidWhite never linear
        mk_quad(RenderLayer::MapTilePriority0, img),     // map tile
    ];
    scene.picture_invert.insert(1);
    scene.picture_level.insert(2, [51, 204, 0, 255]);
    scene.picture_filters.insert(
        3,
        QuadFilter {
            hsb: [30.0, 10.0, -20.0],
            blur_radius: 5,
        },
    );
    scene.picture_hsb_hue_lock.insert(3);
    scene.picture_invert.insert(3);
    scene.picture_level.insert(3, [16, 240, 32, 224]);
    scene.picture_level.insert(4, [0, 255, 0, 255]); // neutral!
    scene.smooth_scaling = true;
    scene.map_smooth_zoom = true;
    scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
        center: [32.0, 32.0],
        scale_percent: 150.0,
    });

    let (instances, batches) = plan_draw_batches_for_scene(&scene);
    assert_eq!(instances.len(), 6);
    let batch_for = |inst_idx: u32| {
        batches
            .iter()
            .find(|b| {
                inst_idx >= b.instance_start && inst_idx < b.instance_start + b.instance_count
            })
            .unwrap()
    };
    // Pic 1: Invert baked key, fast_shader=true, linear_filter=true
    assert_eq!(
        batch_for(0).baked_key.as_ref().unwrap().ops,
        vec![ConversionFilterOp::Invert]
    );
    // Pic 2: Level baked key
    assert_eq!(
        batch_for(1).baked_key.as_ref().unwrap().ops,
        vec![ConversionFilterOp::Level {
            min: 51,
            max: 204,
            after_min: 0,
            after_max: 255,
        }]
    );
    // Pic 3: legacy synthesis order HsbAbsolute -> Level -> Invert -> GaussianBlur(5)
    assert_eq!(
        batch_for(2).baked_key.as_ref().unwrap().ops,
        vec![
            ConversionFilterOp::HsbAbsolute {
                hue_deg: 30,
                sat_delta: 10,
                bright_delta: -20,
            },
            ConversionFilterOp::Level {
                min: 16,
                max: 240,
                after_min: 32,
                after_max: 224,
            },
            ConversionFilterOp::Invert,
            ConversionFilterOp::GaussianBlur { radius: 5 },
        ]
    );
    // Pic 4: neutral level -> no baked key!
    assert!(batch_for(3).baked_key.is_none());

    // All unmasked Normal quads (including baked filtered pictures!) use `fs_normal_fast`.
    assert!(batch_for(0).fast_shader && batch_for(0).linear_filter);
    assert!(batch_for(1).fast_shader && batch_for(1).linear_filter);
    assert!(batch_for(2).fast_shader && batch_for(2).linear_filter);
    assert!(batch_for(3).fast_shader && batch_for(3).linear_filter);
    assert!(batch_for(4).fast_shader && !batch_for(4).linear_filter);
    assert!(batch_for(5).fast_shader && batch_for(5).linear_filter);

    // When unzoomed & smooth_scaling=false, both picture and map stay nearest (`linear_filter = false`).
    scene.smooth_scaling = false;
    scene.scene_zoom = None;
    let (_, crisp_batches) = plan_draw_batches_for_scene(&scene);
    assert!(crisp_batches.iter().all(|b| !b.linear_filter));
}

fn assert_baked_cache_frame_pinning_and_invalidation(
    cache: &mut BakedFilterCache<u32>,
    img_a: &TextureRef,
    dyn_1: &TextureRef,
    k1: &BakedFilterKey,
    k4: &BakedFilterKey,
) {
    // Frame-pinning safety: inserting 4 entries within the SAME frame 5 never evicts
    // another frame-5 entry mid-frame (even though max_entries == 3).
    cache.clear();
    for i in 0..4u32 {
        let kf = BakedFilterKey {
            texture: TextureRef::ImagePath(format!("frame5_{i}.png")),
            source_revision: 1,
            ops: vec![ConversionFilterOp::Invert],
        };
        cache.insert_for_frame(kf, i, 100, 5);
    }
    assert_eq!(
        cache.len(),
        4,
        "same-frame entries remain pinned until next frame"
    );
    // Next frame (6) triggers cleanup down to budget.
    let k_next = BakedFilterKey {
        texture: dyn_1.clone(),
        source_revision: 1,
        ops: vec![ConversionFilterOp::Invert],
    };
    cache.insert_for_frame(k_next.clone(), 999, 100, 6);
    assert_eq!(cache.len(), 3);
    assert_eq!(cache.get(&k_next), Some(&999));

    // Selective invalidation by TextureRef and predicate.
    cache.insert_for_frame(k1.clone(), 1, 100, 7);
    cache.insert_for_frame(k4.clone(), 2, 100, 7);
    cache.invalidate_texture(img_a);
    assert!(cache.get(k1).is_none());
    assert!(cache.get(k4).is_none());
    cache.invalidate_matching(|t| matches!(t, TextureRef::DynamicRgba { .. }));
    assert!(cache.get(&k_next).is_none());
}

#[test]
fn baked_filter_cache_lru_hits_eviction_frame_pinning_and_invalidation() {
    let img_a = TextureRef::ImagePath("a.png".into());
    let img_b = TextureRef::ImagePath("b.png".into());
    let vid_1 = TextureRef::Video {
        picture_id: 7,
        frame_index: 1,
    };
    let dyn_1 = TextureRef::DynamicRgba { image_id: 99 };

    let ops_blur_lvl = vec![
        ConversionFilterOp::GaussianBlur { radius: 4 },
        ConversionFilterOp::Level {
            min: 100,
            max: 160,
            after_min: 0,
            after_max: 255,
        },
    ];
    let ops_lvl_blur = vec![
        ConversionFilterOp::Level {
            min: 100,
            max: 160,
            after_min: 0,
            after_max: 255,
        },
        ConversionFilterOp::GaussianBlur { radius: 4 },
    ];

    let k1 = BakedFilterKey {
        texture: img_a.clone(),
        source_revision: 1,
        ops: ops_blur_lvl.clone(),
    };
    let k2 = BakedFilterKey {
        texture: img_a.clone(),
        source_revision: 1,
        ops: ops_lvl_blur,
    };
    let k3 = BakedFilterKey {
        texture: img_b,
        source_revision: 1,
        ops: ops_blur_lvl.clone(),
    };
    let k4 = BakedFilterKey {
        texture: img_a.clone(),
        source_revision: 2, // revision bump -> distinct key!
        ops: ops_blur_lvl,
    };

    let mut cache: BakedFilterCache<u32> = BakedFilterCache::new(3, 1024);
    assert!(cache.is_empty());

    // Frame 1: miss -> insert k1 (300B), k2 (300B).
    assert!(!cache.touch_for_frame(&k1, 1));
    cache.insert_for_frame(k1.clone(), 101, 300, 1);
    assert!(!cache.touch_for_frame(&k2, 1));
    cache.insert_for_frame(k2.clone(), 102, 300, 1);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.total_bytes(), 600);
    assert_eq!(cache.stats().misses, 2);
    assert_eq!(cache.stats().hits, 0);

    // Frame 2: hit k1 (refreshes LRU recency ahead of k2!), miss -> insert k3 (300B).
    assert!(cache.touch_for_frame(&k1, 2));
    assert_eq!(cache.get(&k1), Some(&101));
    assert!(!cache.touch_for_frame(&k3, 2));
    cache.insert_for_frame(k3.clone(), 103, 300, 2);
    assert_eq!(cache.len(), 3);
    assert_eq!(cache.total_bytes(), 900);
    assert_eq!(cache.stats().hits, 1);
    assert_eq!(cache.stats().evictions, 0);

    // Frame 3: inserting k4 (300B) exceeds BOTH max_entries(3) and max_bytes(1024):
    // k2 (last used frame 1) is the oldest LRU victim; k1 (frame 2) and k3 (frame 2) survive?
    // 900 - 300 (k2) + 300 (k4) = 900 <= 1024 and len 3 <= 3 -> ONLY k2 evicted!
    assert!(!cache.touch_for_frame(&k4, 3));
    cache.insert_for_frame(k4.clone(), 104, 300, 3);
    assert_eq!(cache.len(), 3);
    assert_eq!(cache.total_bytes(), 900);
    assert!(
        cache.get(&k2).is_none(),
        "least-recently-used k2 must be evicted"
    );
    assert_eq!(cache.get(&k1), Some(&101));
    assert_eq!(cache.get(&k3), Some(&103));
    assert_eq!(cache.get(&k4), Some(&104));
    assert_eq!(cache.stats().evictions, 1);

    // Frame 4: inserting a 750B entry must evict multiple older entries until total_bytes <= 1024.
    let k_big = BakedFilterKey {
        texture: vid_1,
        source_revision: 1,
        ops: vec![ConversionFilterOp::Invert],
    };
    cache.insert_for_frame(k_big.clone(), 200, 750, 4);
    assert!(cache.total_bytes() <= 1024);
    assert_eq!(cache.get(&k_big), Some(&200));
    assert!(cache.stats().evictions >= 3);

    assert_baked_cache_frame_pinning_and_invalidation(&mut cache, &img_a, &dyn_1, &k1, &k4);
}

fn sample_rgba_linear(rgba: &[u8], w: u32, h: u32, u: f32, v: f32) -> [f32; 4] {
    let fx = (u * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let fy = (v * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let x0 = (fx.floor() as u32).min(w - 1);
    let x1 = (x0 + 1).min(w - 1);
    let y0 = (fy.floor() as u32).min(h - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let px = |x: u32, y: u32| -> [f32; 4] {
        let i = (y as usize * w as usize + x as usize) * 4;
        [
            f32::from(rgba[i]) / 255.0,
            f32::from(rgba[i + 1]) / 255.0,
            f32::from(rgba[i + 2]) / 255.0,
            f32::from(rgba[i + 3]) / 255.0,
        ]
    };
    let p00 = px(x0, y0);
    let p10 = px(x1, y0);
    let p01 = px(x0, y1);
    let p11 = px(x1, y1);
    std::array::from_fn(|c| {
        let top = p00[c] * (1.0 - tx) + p10[c] * tx;
        let bot = p01[c] * (1.0 - tx) + p11[c] * tx;
        top * (1.0 - ty) + bot * ty
    })
}

fn simulate_gpu_blur_1d_pass(rgba: &[u8], w: u32, h: u32, uniforms: &PostUniforms) -> Vec<u8> {
    let tap_count = (uniforms.params[0] + 0.5).floor().max(0.0) as usize;
    let scale = uniforms.params[1].max(1.0);
    let axis = [uniforms.params[2], uniforms.params[3]];
    let weight = |idx: usize| -> f32 { uniforms.blur_weights[idx >> 2][idx & 3] };
    let bx = 1.0 / (w.max(1) as f32);
    let by = 1.0 / (h.max(1) as f32);
    let uv_lo = [0.5 * bx, 0.5 * by];
    let uv_hi = [1.0 - 0.5 * bx, 1.0 - 0.5 * by];
    let step = [axis[0] * bx, axis[1] * by];

    let mut out = vec![0u8; rgba.len()];
    for y in 0..h {
        for x in 0..w {
            let uv = [(x as f32 + 0.5) * bx, (y as f32 + 0.5) * by];
            let color = if tap_count <= 1 {
                sample_rgba_linear(rgba, w, h, uv[0], uv[1])
            } else {
                let c0 = sample_rgba_linear(
                    rgba,
                    w,
                    h,
                    uv[0].clamp(uv_lo[0], uv_hi[0]),
                    uv[1].clamp(uv_lo[1], uv_hi[1]),
                );
                let mut acc = c0.map(|v| v * weight(0));
                if scale <= 1.5 {
                    for k in 1..tap_count.min(16) {
                        let w_k = weight(k);
                        let ox = (k as f32 * 2.0 - 0.5) * step[0];
                        let oy = (k as f32 * 2.0 - 0.5) * step[1];
                        let sp = sample_rgba_linear(
                            rgba,
                            w,
                            h,
                            (uv[0] + ox).clamp(uv_lo[0], uv_hi[0]),
                            (uv[1] + oy).clamp(uv_lo[1], uv_hi[1]),
                        );
                        let sn = sample_rgba_linear(
                            rgba,
                            w,
                            h,
                            (uv[0] - ox).clamp(uv_lo[0], uv_hi[0]),
                            (uv[1] - oy).clamp(uv_lo[1], uv_hi[1]),
                        );
                        for c in 0..4 {
                            acc[c] += (sp[c] + sn[c]) * w_k;
                        }
                    }
                } else {
                    let sx = step[0] * scale;
                    let sy = step[1] * scale;
                    for k in 1..tap_count.min(16) {
                        let hw = weight(k) * 0.5;
                        let d0x = (k * 2 - 1) as f32 * sx;
                        let d0y = (k * 2 - 1) as f32 * sy;
                        let d1x = (k * 2) as f32 * sx;
                        let d1y = (k * 2) as f32 * sy;
                        for (ox, oy) in [(d0x, d0y), (d1x, d1y), (-d0x, -d0y), (-d1x, -d1y)] {
                            let s = sample_rgba_linear(
                                rgba,
                                w,
                                h,
                                (uv[0] + ox).clamp(uv_lo[0], uv_hi[0]),
                                (uv[1] + oy).clamp(uv_lo[1], uv_hi[1]),
                            );
                            for c in 0..4 {
                                acc[c] += s[c] * hw;
                            }
                        }
                    }
                }
                acc
            };
            let idx = (y as usize * w as usize + x as usize) * 4;
            for c in 0..4 {
                out[idx + c] = (color[c] * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

#[test]
fn separable_2pass_gpu_blur_formula_matches_filter_rs_reference() {
    // 1. Structural shader checks: ZERO 2D nested blur loops and ZERO `exp()` in WGSL code!
    let strip_comments = |src: &str| -> String {
        src.lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let quad_code = strip_comments(QUAD_WGSL);
    let post_code = strip_comments(POST_WGSL);
    assert!(
        !quad_code.contains("for ("),
        "quad.wgsl hot path must contain no blur loops"
    );
    assert!(!quad_code.contains("exp("), "quad.wgsl must not call exp()");
    assert!(
        !post_code.contains("exp("),
        "post.wgsl must use precomputed CPU Gaussian weights with zero exp()"
    );

    // 2. Exact CPU simulation of `post.wgsl::sample_primary_blur_1d` (including GPU
    //    ClampToEdge + linear interpolation between adjacent texels and Rgba8Unorm quantization
    //    between the H-pass and V-pass).
    for (w, h) in [(1u32, 1u32), (3, 5), (5, 4), (17, 13), (32, 24)] {
        let mut src = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = if x < w / 2 { 24 } else { 232 };
                let g = ((x * 37 + y * 53) & 255) as u8;
                let b = if y < h / 2 { 200 } else { 40 };
                let a = if (x + y) % 5 == 0 { 128 } else { 255 };
                src.extend_from_slice(&[r, g, b, a]);
            }
        }
        for scale in [1u32, 2u32] {
            for radius in 0..=16u8 {
                let (_, _, ref_out) =
                    crate::filter::blur_rgba_region_scaled(w, h, &src, [0, 0, w, h], radius, scale);
                let h_u = PostUniforms::blur_1d(radius, scale, [1.0, 0.0]);
                let v_u = PostUniforms::blur_1d(radius, scale, [0.0, 1.0]);
                let mid = simulate_gpu_blur_1d_pass(&src, w, h, &h_u);
                let gpu_out = simulate_gpu_blur_1d_pass(&mid, w, h, &v_u);
                for (i, (&got, &want)) in gpu_out.iter().zip(ref_out.iter()).enumerate() {
                    let diff = got.abs_diff(want);
                    assert!(
                        diff <= 1,
                        "separable 2-pass blur mismatch at {w}x{h} scale={scale} radius={radius} byte={i}: gpu={got} vs filter.rs={want}"
                    );
                }
            }
        }
    }

    // 3. Batch planner distinguishes ordered stacks & merges identical baked stacks on `fs_normal_fast`.
    let img = TextureRef::ImagePath("cg.png".into());
    let mk_quad = |id: i32, x: f32| DrawQuad {
        layer: RenderLayer::UiPicture(id),
        texture: img.clone(),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y: 0.0,
            width: 32.0,
            height: 32.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    };
    let mut f_bl = PictureFilter::new();
    f_bl.push(ConversionFilterOp::GaussianBlur { radius: 4 });
    f_bl.push(ConversionFilterOp::Level {
        min: 100,
        max: 160,
        after_min: 0,
        after_max: 255,
    });
    let mut f_lb = PictureFilter::new();
    f_lb.push(ConversionFilterOp::Level {
        min: 100,
        max: 160,
        after_min: 0,
        after_max: 255,
    });
    f_lb.push(ConversionFilterOp::GaussianBlur { radius: 4 });

    let mut scene = RenderScene::new(128, 32);
    scene.picture_conversion_filters.insert(1, f_bl.clone());
    scene.picture_conversion_filters.insert(2, f_bl);
    scene.picture_conversion_filters.insert(3, f_lb);
    scene.quads = vec![mk_quad(1, 0.0), mk_quad(2, 32.0), mk_quad(3, 64.0)];
    let (_, batches) = plan_draw_batches_for_scene(&scene);
    assert_eq!(
        batches.len(),
        2,
        "identical ordered stacks (pic 1 & 2) merge into 1 batch; reversed stack (pic 3) is separate"
    );
    assert_eq!(batches[0].instance_count, 2);
    assert!(batches[0].fast_shader && batches[1].fast_shader);
    assert_ne!(batches[0].baked_key, batches[1].baked_key);
}

#[cfg(not(target_arch = "wasm32"))]
fn poll_ready<F: Future>(fut: F) -> F::Output {
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    let mut fut = std::pin::pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        match Pin::as_mut(&mut fut).poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn render_and_readback_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    compositor: &mut WgpuCompositor,
    scene: &RenderScene,
) -> Vec<u8> {
    use std::sync::{Arc, Mutex};

    let [w, h] = scene.backing_dimensions();
    let out_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test gpu output"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let out_view = out_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("test gpu encoder"),
    });
    compositor
        .encode_scene(device, queue, &mut encoder, &out_view, scene)
        .unwrap();

    let bytes_per_row =
        (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test readback"),
        size: u64::from(bytes_per_row) * u64::from(h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &out_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(std::iter::once(encoder.finish()));

    let slice = readback.slice(..);
    let done = Arc::new(Mutex::new(false));
    let done_cb = Arc::clone(&done);
    slice.map_async(wgpu::MapMode::Read, move |res| {
        res.unwrap();
        *done_cb.lock().unwrap() = true;
    });
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    assert!(*done.lock().unwrap());

    let mapped = slice.get_mapped_range().unwrap();
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for row in 0..h as usize {
        let start = row * bytes_per_row as usize;
        pixels.extend_from_slice(&mapped[start..start + (w as usize) * 4]);
    }
    drop(mapped);
    readback.unmap();
    pixels
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn wgpu_compositor_gpu_baked_filter_cache_and_separable_blur_match_software_reference() {
    use crate::software::{SoftwareRenderer, SoftwareTextureStore};

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let Ok(adapter) = poll_ready(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    })) else {
        return;
    };
    let Ok((device, queue)) =
        poll_ready(adapter.request_device(&wgpu::DeviceDescriptor::default()))
    else {
        return;
    };

    // 16x16 step image: left half dark [40, 60, 80, 255], right half bright [220, 200, 180, 255].
    let mut src_rgba = Vec::with_capacity(16 * 16 * 4);
    for _y in 0..16 {
        for x in 0..16 {
            if x < 8 {
                src_rgba.extend_from_slice(&[40, 60, 80, 255]);
            } else {
                src_rgba.extend_from_slice(&[220, 200, 180, 255]);
            }
        }
    }
    let img = TextureRef::ImagePath("step.png".into());
    let mut compositor =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, [48, 16]);
    compositor.upload_rgba_texture(&device, &queue, img.clone(), 16, 16, &src_rgba);
    let mut sw_store = SoftwareTextureStore::new();
    sw_store.insert_image(
        "step.png",
        SoftwareTexture::new(16, 16, src_rgba.clone()).unwrap(),
    );

    // 3 pictures side-by-side:
    // Pic 1: Blur(4) -> Level(100,160,0,255)
    // Pic 2: Level(100,160,0,255) -> Blur(4)
    // Pic 3: HsbAbsolute(210, 60, -20) -> Invert -> Blur(2)
    let mut f1 = PictureFilter::new();
    f1.push(ConversionFilterOp::GaussianBlur { radius: 4 });
    f1.push(ConversionFilterOp::Level {
        min: 100,
        max: 160,
        after_min: 0,
        after_max: 255,
    });
    let mut f2 = PictureFilter::new();
    f2.push(ConversionFilterOp::Level {
        min: 100,
        max: 160,
        after_min: 0,
        after_max: 255,
    });
    f2.push(ConversionFilterOp::GaussianBlur { radius: 4 });
    let mut f3 = PictureFilter::new();
    f3.push(ConversionFilterOp::HsbAbsolute {
        hue_deg: 210,
        sat_delta: 60,
        bright_delta: -20,
    });
    f3.push(ConversionFilterOp::Invert);
    f3.push(ConversionFilterOp::GaussianBlur { radius: 2 });

    let mut scene = RenderScene::new(48, 16);
    scene.picture_conversion_filters.insert(1, f1);
    scene.picture_conversion_filters.insert(2, f2);
    scene.picture_conversion_filters.insert(3, f3);
    for (i, id) in [1, 2, 3].into_iter().enumerate() {
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(id),
            texture: img.clone(),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: (i * 16) as f32,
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
    }

    // Frame 1: 3 cache misses -> GPU bakes all 3 stacks once.
    let gpu_frame1 = render_and_readback_gpu(&device, &queue, &mut compositor, &scene);
    assert_eq!(compositor.baked_filter_stats().misses, 3);
    assert_eq!(compositor.baked_filter_stats().hits, 0);

    // Frame 2: 3 cache hits -> ZERO re-baking!
    let gpu_frame2 = render_and_readback_gpu(&device, &queue, &mut compositor, &scene);
    assert_eq!(compositor.baked_filter_stats().misses, 3);
    assert_eq!(compositor.baked_filter_stats().hits, 3);
    assert_eq!(gpu_frame1, gpu_frame2);

    // Exact GPU vs SoftwareRenderer parity (`<= 2` LSB across all 48x16 pixels!).
    let sw_surf = SoftwareRenderer::new()
        .render_scene(&scene, &sw_store)
        .unwrap();
    for (idx, (&g, &s)) in gpu_frame1.iter().zip(sw_surf.rgba.iter()).enumerate() {
        assert!(
            g.abs_diff(s) <= 2,
            "GPU baked filter vs Software mismatch at byte {idx}: gpu={g}, sw={s}"
        );
    }
    // Confirm Pic 1 (x=5) vs Pic 2 (x=16+5=21) genuinely differ on GPU!
    let p1_x5 = gpu_frame1[(8 * 48 + 5) * 4];
    let p2_x5 = gpu_frame1[(8 * 48 + 21) * 4];
    assert!(
        p1_x5 < p2_x5,
        "GPU Blur->Level ({p1_x5}) must differ from Level->Blur ({p2_x5})"
    );

    // Overwriting source texture invalidates cached baked textures and triggers fresh re-bake.
    compositor.upload_rgba_texture(&device, &queue, img.clone(), 16, 16, &src_rgba);
    assert_eq!(compositor.baked_filter_stats().invalidations, 3);
    let _ = render_and_readback_gpu(&device, &queue, &mut compositor, &scene);
    assert_eq!(compositor.baked_filter_stats().misses, 6);

    // Full-screen separable 2-pass blur (`screen_blur_radius=4`) + HSB + Map blur (`map_blur_radius=3`)
    // on GPU must match SoftwareRenderer within `<= 2` LSB!
    let mut post_scene = RenderScene::new(16, 16);
    post_scene.map_blur_radius = 3;
    post_scene.map_hsb_filter = [30.0, 20.0, -10.0];
    post_scene.screen_blur_radius = 4;
    post_scene.screen_hsb_filter = [-40.0, -50.0, 15.0];
    post_scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: img,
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
    let gpu_post = render_and_readback_gpu(&device, &queue, &mut compositor, &post_scene);
    let sw_post = SoftwareRenderer::new()
        .render_scene(&post_scene, &sw_store)
        .unwrap();
    for (idx, (&g, &s)) in gpu_post.iter().zip(sw_post.rgba.iter()).enumerate() {
        assert!(
            g.abs_diff(s) <= 2,
            "GPU separable map/screen blur+HSB vs Software mismatch at byte {idx}: gpu={g}, sw={s}"
        );
    }
}

#[test]
fn issue_106_wgpu_batch_planner_assigns_map_zoom_scissor_only_to_map_pass() {
    let mut scene = RenderScene::new(320, 240);
    scene.render_scale = 2;
    scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
        center: [160.0, 120.0],
        scale_percent: 50.0,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::SolidWhite,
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
    scene.quads.push(DrawQuad {
        layer: RenderLayer::for_picture_id(1),
        texture: TextureRef::SolidWhite,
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

    let (_, batches) = plan_draw_batches_for_scene(&scene);
    assert_eq!(
        batches.len(),
        2,
        "map and UI batches must not merge across different clip_rect"
    );
    // At 2x render_scale, 50% zoom centered at (160, 120) clips [80..240, 60..180] -> [160, 120, 320, 240]
    assert_eq!(batches[0].clip_rect, Some([160, 120, 320, 240]));
    assert_eq!(batches[1].clip_rect, None);

    // At 200% zoom centered at (160, 120), full viewport is covered -> no scissor needed.
    scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
        center: [160.0, 120.0],
        scale_percent: 200.0,
    });
    let (_, zoomed_in_batches) = plan_draw_batches_for_scene(&scene);
    assert!(zoomed_in_batches.iter().all(|b| b.clip_rect.is_none()));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn issue_142_wgpu_clear_all_textures_evicts_atlas_baked_filters_and_mask_while_keeping_solid_white()
{
    use wolf_core::render_scene::{ConversionFilterOp, PictureFilter, ScreenMaskOp};

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let Ok(adapter) = poll_ready(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    })) else {
        return;
    };
    let Ok((device, queue)) =
        poll_ready(adapter.request_device(&wgpu::DeviceDescriptor::default()))
    else {
        return;
    };

    let mut compositor =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, [8, 8]);
    let img_key = TextureRef::ImagePath("Picture/portrait.png".into());
    // 4x3 solid red (atlas-eligible `<= 128x128`)
    let red_4x3 = [255u8, 0, 0, 255].repeat(4 * 3);
    compositor.upload_rgba_texture(&device, &queue, img_key.clone(), 4, 3, &red_4x3);
    assert_eq!(compositor.texture_dimensions(&img_key), Some([4, 3]));
    assert!(compositor.atlas_stats().allocated_pages >= 1);

    let mut filter = PictureFilter::new();
    filter.push(ConversionFilterOp::Invert);
    let mut scene1 = RenderScene::new(8, 8);
    scene1.picture_conversion_filters.insert(1, filter);
    scene1.screen_mask_ops.push(ScreenMaskOp::Fill);
    scene1.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: img_key.clone(),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 3.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let _ = render_and_readback_gpu(&device, &queue, &mut compositor, &scene1);
    assert!(compositor.baked_filter_bytes() > 0);

    // Remount invalidation must drop atlas pages, static ImagePath, baked filters, and dirty mask
    // while keeping built-in SolidWhite and TextureCache invariants intact.
    compositor.clear_all_textures();
    assert_eq!(compositor.texture_dimensions(&img_key), None);
    assert_eq!(
        compositor.texture_dimensions(&TextureRef::SolidWhite),
        Some([1, 1])
    );
    assert_eq!(compositor.atlas_stats().allocated_pages, 0);
    assert_eq!(compositor.baked_filter_bytes(), 0);
    assert!(compositor.textures.invariants_hold());

    // Upload blue 2x2 under the exact same ImagePath and render with empty mask_ops + masked=true:
    // mask must have reset to drawable (0) and pixels must be blue (not stale red).
    let blue_2x2 = [0u8, 0, 255, 255].repeat(2 * 2);
    compositor.upload_rgba_texture(&device, &queue, img_key.clone(), 2, 2, &blue_2x2);
    assert_eq!(compositor.texture_dimensions(&img_key), Some([2, 2]));
    let mut scene2 = RenderScene::new(8, 8);
    scene2.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: img_key,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 2.0,
            height: 2.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: true,
    });
    let px = render_and_readback_gpu(&device, &queue, &mut compositor, &scene2);
    assert_eq!(&px[0..4], &[0, 0, 255, 255]);
    assert!(compositor.textures.invariants_hold());
}
