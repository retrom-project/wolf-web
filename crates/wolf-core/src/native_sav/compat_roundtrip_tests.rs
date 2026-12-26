//! Regression tests for PC native `.sav` compatibility (`#118`, `#119`):
//! `sver >= 158` `CMapEvent` erase-fade timer (`[-1, -1]` vs `[0, 0]`), `sver >= 140`
//! `(standing_frame, page_base_direction)` pair, `sver >= 150` dynamic clone overrides,
//! `sver >= 156` event name overrides, Section 3 map-draw/BGM-SDB/scroll-lock/`Sys[21..23,138]`,
//! and quarter-logical-pixel camera unit conversion.

use super::import_tests::{TestAssets, setup_two_map_engine};
use super::*;
use crate::audio::AudioSpec;
use crate::host::{AudioBus, SaveStore};
use crate::save::SaveSlotRef;
use crate::world::DatabaseBank;
use wolf_data::TextEncoding;

fn make_utf8_path(s: &str) -> NativeSavPath {
    NativeSavPath {
        raw: s.as_bytes().to_vec(),
        is_utf8: true,
    }
}

#[test]
fn sver158_map_events_write_neg1_erase_fade_and_hero_writes_zero() {
    let mut assets = TestAssets::new();
    let (mut engine, mut store) = setup_two_map_engine(&mut assets);
    engine
        .load_map(1, [2, 2], None, &mut assets)
        .expect("load map 1 with events");
    let snap = engine.create_snapshot();

    for sver in [158u16, 160u16] {
        let opts = NativeSavExportOptions {
            save_version: sver,
            encryption_mode: 0x03,
            is_utf8: true,
            ..NativeSavExportOptions::default()
        };
        let bytes = export_snapshot_to_native_sav(&snap, &opts).expect("export native sav");
        let decoded = decode_native_sav(&bytes, &DatabaseBank::default()).expect("decode exported");
        assert!(
            !decoded.map.events.is_empty(),
            "test map must include at least one map event"
        );
        for ev in &decoded.map.events {
            assert_eq!(
                ev.erase_fade,
                Some([-1, -1]),
                "sver={sver} map event id={} must emit [-1, -1] erase_fade so Game.exe >= 3.56 keeps it visible",
                ev.id
            );
        }
        assert_eq!(
            decoded.hero.hero.erase_fade,
            Some([0, 0]),
            "sver={sver} hero uses base Chara [0, 0] erase_fade"
        );
        for fol in &decoded.hero.followers {
            assert_eq!(fol.erase_fade, Some([0, 0]));
        }
    }

    // Upgrading a decoded sver=156 save (where erase_fade is None) to sver=158 must also emit
    // [-1, -1] for map events and [0, 0] for hero/followers.
    let opts_156 = NativeSavExportOptions {
        save_version: 156,
        encryption_mode: 0x02,
        is_utf8: true,
        ..NativeSavExportOptions::default()
    };
    let bytes_156 = export_snapshot_to_native_sav(&snap, &opts_156).expect("export sver 156");
    let decoded_156 = decode_native_sav(&bytes_156, &DatabaseBank::default()).expect("decode 156");
    assert_eq!(decoded_156.map.events[0].erase_fade, None);
    let upgraded_158 = encode_native_sav(&decoded_156, &NativeSavExportOptions::default())
        .expect("upgrade to 158");
    let decoded_up =
        decode_native_sav(&upgraded_158, &DatabaseBank::default()).expect("decode upgraded 158");
    assert_eq!(decoded_up.map.events[0].erase_fade, Some([-1, -1]));
    assert_eq!(decoded_up.hero.hero.erase_fade, Some([0, 0]));

    // Importing a corrupted sver=158 save with erase_fade == [0, 0] marks the map event erased
    // (matching CMapEvent::Update 0xa063b2), while [-1, -1] keeps it alive.
    let mut poisoned = decoded_up;
    poisoned.map.events[0].erase_fade = Some([0, 0]);
    let poisoned_bytes =
        encode_native_sav(&poisoned, &NativeSavExportOptions::default()).expect("encode poisoned");
    store
        .write_slot(1, &poisoned_bytes)
        .expect("write poisoned slot");
    engine
        .load_from_save_slot_with_assets(&store, &SaveSlotRef::Numbered(1), &mut assets)
        .expect("load poisoned slot");
    let ev0_id = poisoned.map.events[0].id as u32;
    let scene = engine.scene.as_ref().expect("active scene");
    assert!(
        scene.events[&ev0_id].actor.erased,
        "expired sver=158 erase_fade [0, 0] must erase map event on import"
    );
}

#[test]
fn chara_v140_standing_dir_v150_clone_v156_name_and_extra_words_roundtrip() {
    let mut assets = TestAssets::new();
    let (mut engine, _store) = setup_two_map_engine(&mut assets);
    engine
        .load_map(1, [2, 2], None, &mut assets)
        .expect("load map 1 with events");
    let snap = engine.create_snapshot();
    let opts = NativeSavExportOptions {
        save_version: 158,
        encryption_mode: 0x03,
        is_utf8: true,
        ..NativeSavExportOptions::default()
    };
    let mut decoded = snapshot_to_decoded_native_sav(&snap, &opts);
    decoded.map.extra_words = vec![11, -22, 33];
    let ev = decoded
        .map
        .events
        .first_mut()
        .expect("map must have an event");
    ev.standing_frame = Some(2);
    ev.page_base_direction = Some(8);
    ev.dynamic_clone_override = Some((1, [3, 0, 0, -999, 2, 0]));
    ev.event_name_override = Some((1, make_utf8_path("石像")));
    decoded.hero.hero.standing_frame = Some(1);
    decoded.hero.hero.page_base_direction = Some(4);

    let raw = encode_native_sav(&decoded, &opts).expect("encode roundtrip");
    let back = decode_native_sav(&raw, &DatabaseBank::default()).expect("decode roundtrip");

    assert_eq!(back.map.extra_words, vec![11, -22, 33]);
    let ev_back = &back.map.events[0];
    assert_eq!(ev_back.standing_frame, Some(2));
    assert_eq!(ev_back.page_base_direction, Some(8));
    assert_eq!(
        ev_back.dynamic_clone_override,
        Some((1, [3, 0, 0, -999, 2, 0]))
    );
    assert_eq!(
        ev_back.event_name_override,
        Some((1, make_utf8_path("石像")))
    );
    assert_eq!(back.hero.hero.standing_frame, Some(1));
    assert_eq!(back.hero.hero.page_base_direction, Some(4));
}

#[test]
fn sec3_map_draw_bgm_sdb_scroll_lock_and_sys21_22_23_138_roundtrip() {
    let mut assets = TestAssets::new();
    let (mut engine, mut store) = setup_two_map_engine(&mut assets);
    let mut snap = engine.create_snapshot();
    snap.world.systems.set_number(21, 2);
    snap.world.systems.set_number(22, 1);
    snap.world.systems.set_number(23, 7);
    snap.world.systems.set_number(138, -1);
    if let Some(sc) = snap.scene.as_mut() {
        sc.camera.lock_mask = 0x03;
    }

    // Silent snapshot export must emit safe native defaults (map_draw_enabled=true, bgm_sdb=-1,
    // bgs_sdb=[(0,-1)], scale=1.0f, system_graphic_override=(-1, 10, 1)).
    let opts = NativeSavExportOptions::default();
    let silent_bytes = export_snapshot_to_native_sav(&snap, &opts).expect("export silent");
    let dec_silent =
        decode_native_sav(&silent_bytes, &DatabaseBank::default()).expect("decode silent");
    assert!(dec_silent.media.map_draw_enabled);
    assert_eq!(dec_silent.media.bgm_sdb_index, -1);
    assert_eq!(dec_silent.media.bgs_sdb_indices, vec![(0, -1)]);
    assert_eq!(dec_silent.media.game_speed_scale_bits, 1.0_f32.to_bits());
    assert_eq!(dec_silent.media.system_graphic_override, (-1, 10, 1));
    assert_eq!(dec_silent.media.scroll_lock_mask, 3);
    assert_eq!(dec_silent.world.systems.number(21), 2);
    assert_eq!(dec_silent.world.systems.number(22), 1);
    assert_eq!(dec_silent.world.systems.number(23), 7);
    assert_eq!(dec_silent.world.systems.number(138), -1);

    // Direct-file BGM/BGS export must emit -3 (never 0, which triggers System DB Type 1-0 errors).
    let _ = snap.audio.apply_spec(
        AudioSpec {
            bus: AudioBus::Bgm,
            row: -2,
            path: Some("BGM/Cave01.ogg".to_owned()),
            volume: 85,
            duration: 0,
            group: 0,
            action: 0,
            seek_ms: 0,
            pan: 0,
            pitch: 100,
            loop_start_ms: 0,
        },
        false,
    );
    let _ = snap.audio.apply_spec(
        AudioSpec {
            bus: AudioBus::Bgs,
            row: -2,
            path: Some("SE/Wind.ogg".to_owned()),
            volume: 60,
            duration: 0,
            group: 2,
            action: 0,
            seek_ms: 0,
            pan: 0,
            pitch: 100,
            loop_start_ms: 0,
        },
        false,
    );
    let audio_bytes = export_snapshot_to_native_sav(&snap, &opts).expect("export audio");
    let dec_audio =
        decode_native_sav(&audio_bytes, &DatabaseBank::default()).expect("decode audio");
    assert_eq!(dec_audio.media.bgm_sdb_index, -3);
    assert_eq!(dec_audio.media.bgs_sdb_indices, vec![(2, -3)]);

    // Importing restores scroll_lock_mask and locked_base onto MapScene::camera.
    store.write_slot(2, &silent_bytes).expect("write slot 2");
    engine
        .load_from_save_slot_with_assets(&store, &SaveSlotRef::Numbered(2), &mut assets)
        .expect("import slot 2");
    let sc = engine.scene.as_ref().expect("scene after import");
    assert_eq!(sc.camera.lock_mask, 0x03);
    assert_eq!(sc.camera.locked_base, Some(sc.camera.position));
    assert_eq!(engine.world.systems.number(21), 2);
    assert_eq!(engine.world.systems.number(22), 1);
    assert_eq!(engine.world.systems.number(23), 7);
    assert_eq!(engine.world.systems.number(138), -1);

    // Explicit `map_draw_enabled = false` also roundtrips losslessly on sver >= 110.
    let mut hidden_map = dec_silent;
    hidden_map.media.map_draw_enabled = false;
    let hidden_bytes = encode_native_sav(&hidden_map, &opts).expect("encode map_draw=false");
    let dec_hidden = decode_native_sav_with_encoding(
        &hidden_bytes,
        &DatabaseBank::default(),
        TextEncoding::Utf8,
    )
    .expect("decode map_draw=false");
    assert!(!dec_hidden.media.map_draw_enabled);
}

#[test]
fn camera_pos_converts_between_logical_px_and_native_quarter_logical_px_across_resolutions() {
    let mut assets = TestAssets::new();
    let (mut engine, mut store) = setup_two_map_engine(&mut assets);
    engine
        .load_map(1, [2, 2], None, &mut assets)
        .expect("load map 1");
    let opts = NativeSavExportOptions::default();

    // Verify exact 4× conversion across tile sizes (16/32/40) and viewports (320x240..1280x720),
    // including the #119 case [160, 224] <-> [640, 896] and INSANITY Remake [8, 48] <-> [32, 192].
    let cases = [
        (16u32, [320u32, 240u32], [8i32, 48i32], [32i32, 192i32]),
        (16, [320, 240], [0, 8], [0, 32]),
        (32, [640, 480], [160, 224], [640, 896]),
        (32, [960, 540], [288, 176], [1152, 704]),
        (40, [1280, 720], [360, 200], [1440, 800]),
    ];
    for (tile_px, viewport, logical_cam, expected_wire) in cases {
        let mut snap = engine.create_snapshot();
        if let Some(sc) = snap.scene.as_mut() {
            sc.tile_px = tile_px;
            sc.last_viewport = viewport;
            sc.camera.position = logical_cam;
        }
        let raw = export_snapshot_to_native_sav(&snap, &opts).expect("export camera case");
        let dec = decode_native_sav(&raw, &DatabaseBank::default()).expect("decode camera case");
        assert_eq!(
            dec.map.camera_pos, expected_wire,
            "tile_px={tile_px} viewport={viewport:?} logical={logical_cam:?} must emit 4x quarter-px wire camera"
        );
    }

    // Verify import divides wire quarter-px by 4 before clamping and mirrors into Sys[104..=105].
    let mut snap = engine.create_snapshot();
    if let Some(sc) = snap.scene.as_mut() {
        sc.camera.position = [16, 12];
    }
    let raw = export_snapshot_to_native_sav(&snap, &opts).expect("export map 1 camera");
    let dec = decode_native_sav(&raw, &DatabaseBank::default()).expect("decode map 1 camera");
    assert_eq!(dec.map.camera_pos, [64, 48]);

    // Map 1 in setup_two_map_engine is 12x10 tiles (384x320 px at tile_px=32) with 320x240 viewport:
    // max_cam = [64, 80]. Without `/ 4`, wire [64, 48] would erroneously import as [64, 48] instead of [16, 12]!
    store.write_slot(3, &raw).expect("write slot 3");
    engine
        .load_from_save_slot_with_assets(&store, &SaveSlotRef::Numbered(3), &mut assets)
        .expect("import slot 3");
    let sc = engine.scene.as_ref().expect("scene after camera import");
    assert_eq!(sc.camera.position, [16, 12]);
    assert_eq!(engine.world.systems.number(104), 16);
    assert_eq!(engine.world.systems.number(105), 12);
}
