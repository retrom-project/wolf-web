use super::*;

#[test]
fn cmp3x_commit5a_sliced_sysdb9_shadows_zero_based_and_pixel_trail_followers() {
    use wolf_data::{Database, DatabaseRow, DatabaseType};

    let mut world = WorldState::new();
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: Vec::new(),
        rows: Vec::new(),
    };
    let mut types: Vec<DatabaseType> = (0..10).map(|_| empty_type()).collect();
    types[9] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: Vec::new(),
            strings: vec![ws("CharaChip\\shadow_sheet.png")],
        }],
    };
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types,
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    // Sys[36] = 0 -> 0-based SysDB[9][0]; Sys[87] = -1 inherits; Sys[88] = -2 hides.
    world.systems.set_number(36, 0);
    world.systems.set_number(87, -1);
    world.systems.set_number(88, -2);
    world.systems.set_number(37, 1);

    let ev_with_shadow = make_wave13_event(1, 6, 5, 0);
    let ev_no_shadow = make_wave13_event(2, 7, 5, 0xFF);
    let map = sample_map(20, 20, 3, vec![ev_with_shadow, ev_no_shadow]);
    let mut ts = make_tileset(16);
    ts.images[0] = ws("MapChip/base.png");
    let mut cfg_bytes = vec![0; 42];
    cfg_bytes[0] = 32;
    cfg_bytes[1] = 4;
    cfg_bytes[2] = 4;
    cfg_bytes[5] = 1;
    cfg_bytes[7] = 3; // 3 patterns -> 3x4 sheet
    cfg_bytes[8] = 1;
    let cfg = make_wave13_config(cfg_bytes);

    let mut scene = MapScene::load(0, &map, ts, Some(&cfg), [8, 8], &world).unwrap();
    scene.party_followers.get_mut(&-3).unwrap().graphic = "CharaChip/ally1.png".into();
    scene.party_followers.get_mut(&-4).unwrap().graphic = "CharaChip/ally2.png".into();
    scene.update_camera([320, 240]);

    let dims = |p: &str| -> Result<[u32; 2], String> {
        match p {
            "MapChip/base.png" => Ok([256, 256]),
            "CharaChip/shadow_sheet.png" => Ok([96, 128]),
            _ => Ok([96, 128]),
        }
    };
    let quads = scene.emit_draw_quads([320, 240], dims).unwrap();
    let shadows: Vec<_> = quads
        .iter()
        .filter(|q| q.texture == TextureRef::ImagePath("CharaChip/shadow_sheet.png".into()))
        .collect();
    // Player (Sys[36]=0) + Follower -3 (Sys[87]=-1) + Event 1 (shadow_graphic=0) = 3;
    // Follower -4 (Sys[88]=-2) and Event 2 (shadow_graphic=0xFF) emit NO shadow.
    assert_eq!(shadows.len(), 3);
    for q in &shadows {
        assert!((q.uv.u_max - q.uv.u_min - (1.0 / 3.0)).abs() < 1e-4);
        assert!((q.uv.v_max - q.uv.v_min - 0.25).abs() < 1e-4);
    }

    // Pixel-move caterpillar trail (`move_actor_pixels` -> follower -3 tracks player).
    let start_f3 = scene.party_followers[&-3].render_quarters;
    for _ in 0..8 {
        scene.move_actor_pixels(PLAYER_ACTOR_ID, 2, 0);
        scene.update_caterpillar_followers(&world);
    }
    let end_f3 = scene.party_followers[&-3].render_quarters;
    assert!(
        end_f3[0] > start_f3[0],
        "follower must trail player pixel movement"
    );
}
