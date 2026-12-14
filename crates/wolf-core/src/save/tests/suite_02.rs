use super::*;

#[test]
fn wave13c_222_fresh_save_preserves_native_sys_defaults_and_221_boogie_man_sequence() {
    let mut store = InMemorySaveStore::new();
    let mut live = WorldState::new();
    live.apply_native_boot_sys_defaults([320, 240], 16);
    let ctx = VarContext::default();

    // 1. Simulate `The Boogie Man` `CE#400[16]`: `op=222 args=[1, 99, 2_300_001, 0]` patches
    //    1 global flag into absent `SaveData99.sav`.
    let patch_flag = raw_cmd(222, vec![1, 99, 2_300_001, 0]);
    execute_write_save_var_222(&patch_flag, &live, ctx, Some(&mut store), "BoogieMan").unwrap();

    // 2. Simulate `CE#223`: `op=221` reads `Sys[24]`, `Sys[100..=102]`, `Sys[52..=57]`,
    //    `Sys[1..=4]`, `Sys[17..=20]`, `Sys[37]`, `Sys[61]`, `Sys[65]`, `Sys[125]`,
    //    `Sys[129..=130]` and `V3[1]` (`2_300_001`) back from `SaveData99.sav` into live world.
    let mut cache = SaveReadCache::default();
    let read_sys24 = raw_cmd(221, vec![2_000_000, 99, 9_000_024, 0]);
    execute_read_save_var_221_cached(
        &read_sys24,
        &mut live,
        ctx,
        Some(&store),
        "BoogieMan",
        Some(&mut cache),
    )
    .unwrap();
    assert_eq!(live.globals.number(0), 1, "Sys[24] exists sentinel");

    let read_flag = raw_cmd(221, vec![2_000_001, 99, 2_300_001, 0]);
    execute_read_save_var_221_cached(
        &read_flag,
        &mut live,
        ctx,
        Some(&store),
        "BoogieMan",
        Some(&mut cache),
    )
    .unwrap();
    assert_eq!(live.globals.number(1), 1, "patched V3[1] must round-trip");

    for slot in [
        1, 2, 3, 4, 17, 18, 19, 20, 37, 52, 53, 54, 55, 56, 57, 61, 65, 100, 101, 102, 125, 129,
        130,
    ] {
        let sys_addr = 9_000_000 + slot;
        let read_sys = raw_cmd(221, vec![sys_addr, 99, sys_addr, 0]);
        execute_read_save_var_221_cached(
            &read_sys,
            &mut live,
            ctx,
            Some(&store),
            "BoogieMan",
            Some(&mut cache),
        )
        .unwrap();
    }

    // Audio volumes & keyboard/gamepad bindings remain at WOLF native boot defaults!
    assert_eq!(
        [
            live.systems.number(52),
            live.systems.number(53),
            live.systems.number(54),
            live.systems.number(55),
            live.systems.number(56),
            live.systems.number(57),
        ],
        [144, 145, 146, 301, 302, 303]
    );
    assert_eq!(
        [
            live.systems.number(100),
            live.systems.number(101),
            live.systems.number(102),
        ],
        [100, 100, 100]
    );
    assert_eq!(
        [
            live.systems.number(1),
            live.systems.number(2),
            live.systems.number(3),
            live.systems.number(4),
        ],
        [8, 152, 160, 85]
    );
    assert_eq!(
        [
            live.systems.number(17),
            live.systems.number(18),
            live.systems.number(19),
            live.systems.number(20),
        ],
        [-1, -1, -1, -1]
    );
    assert_eq!(live.systems.number(37), 1);
    assert_eq!(live.systems.number(61), -1);
    assert_eq!(live.systems.number(65), 255);
    assert_eq!(live.systems.number(125), 5);
    assert_eq!(live.systems.number(129), 100);
    assert_eq!(live.systems.number(130), 100);

    // 3. Defense-in-depth: even if a legacy pre-Wave-13C `SaveData99.sav` contains zeroed
    //    `Sys[52..=57] == [0; 6]`, loading them via `op=221` NEVER wipes live key bindings!
    let legacy_zero_snap = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "BoogieMan".into(),
            map_id: 0,
            tick_count: 0,
            player_tile: [0, 0],
            variable_patch_only: true,
        },
        world: WorldState::new(),
        vm: Vm::default(),
        scene: None,
        pictures: PictureManager::new(320, 240).unwrap(),
        audio: AudioController::new(),
    };
    save_snapshot(&mut store, &SaveSlotRef::Numbered(98), &legacy_zero_snap).unwrap();
    for slot in 52..=57 {
        let sys_addr = 9_000_000 + slot;
        let read_zero = raw_cmd(221, vec![sys_addr, 98, sys_addr, 0]);
        execute_read_save_var_221(&read_zero, &mut live, ctx, Some(&store), "BoogieMan").unwrap();
    }
    assert_eq!(
        [
            live.systems.number(52),
            live.systems.number(53),
            live.systems.number(54),
            live.systems.number(55),
            live.systems.number(56),
            live.systems.number(57),
        ],
        [144, 145, 146, 301, 302, 303]
    );
}

#[test]
fn issue26_wolf1_three_arg_221_and_222_default_indirect_flag_to_zero() {
    let mut store = InMemorySaveStore::default();
    let mut world = WorldState::new();
    let ctx = VarContext::default();
    world.globals.set_number(10, 4242);

    // WOLF 1.x 3-arg op=222: [src=V[10], slot=1, dst_in_save=V[10]] (no 4th indirect flag).
    let write3 = raw_cmd(222, vec![2_000_010, 1, 2_000_010]);
    execute_write_save_var_222(&write3, &world, ctx, Some(&mut store), "Makai").unwrap();

    // WOLF 1.x 3-arg op=221: [dst=V[11], slot=1, src_in_save=V[10]].
    let read3 = raw_cmd(221, vec![2_000_011, 1, 2_000_010]);
    execute_read_save_var_221(&read3, &mut world, ctx, Some(&store), "Makai").unwrap();
    assert_eq!(world.globals.number(11), 4242);
}

#[test]
fn phase2_sys127_skips_serializing_map_tile_overrides_in_snapshot() {
    let mut world = WorldState::new();
    let ws = |s: &str| wolf_data::WolfString {
        text: s.into(),
        raw: s.as_bytes().to_vec(),
        encoding: wolf_data::TextEncoding::Utf8,
        span: wolf_data::Span { start: 0, end: 0 },
    };
    let map = wolf_data::Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("TestMap"),
        tileset: 0,
        width: 2,
        height: 2,
        unknown: None,
        layers: 1,
        tiles_span: wolf_data::Span { start: 0, end: 0 },
        tiles: Some(vec![10, 20, 30, 40]),
        events: vec![],
    };
    let ts = wolf_data::TileSet {
        span: wolf_data::Span { start: 0, end: 0 },
        name: ws("Base"),
        images: vec![ws(""); 16],
        tags: vec![0; 64],
        flags_marker: 0xFF,
        flags: vec![0; 64],
    };
    let scene = MapScene::load(0, &map, ts, None, [0, 0], &world).unwrap();

    // Sys[127] == 0: map tiles are serialized normally.
    let snap_keep = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "Sys127Test".into(),
            map_id: 0,
            tick_count: 1,
            player_tile: [0, 0],
            variable_patch_only: false,
        },
        world: world.clone(),
        vm: Vm::default(),
        scene: Some(scene.clone()),
        pictures: PictureManager::new(320, 240).unwrap(),
        audio: AudioController::new(),
    };
    let decoded_keep = EngineSnapshot::decode(&snap_keep.encode().unwrap()).unwrap();
    assert_eq!(
        decoded_keep.scene.as_ref().unwrap().tiles.as_deref(),
        Some(&[10, 20, 30, 40][..])
    );

    // Sys[127] == 1: map tile overrides are omitted from encoded snapshot (`tiles == None`).
    world.systems.set_number(127, 1);
    let snap_skip = EngineSnapshot {
        world,
        scene: Some(scene),
        ..snap_keep
    };
    let decoded_skip = EngineSnapshot::decode(&snap_skip.encode().unwrap()).unwrap();
    assert!(
        decoded_skip.scene.as_ref().unwrap().tiles.is_none(),
        "Sys[127]=1 must omit serialized map tile buffer"
    );
}

#[test]
fn perf_save_compressed_envelope_roundtrip_and_compact_world_serde() {
    use crate::arithmetic::DatabaseKind;

    let snap = make_large_realistic_snapshot("CompactSaveGame");
    let encoded = snap.encode().unwrap();

    // Exact 8-byte WLFWEB01 magic + 0x01 zlib framing tag.
    assert!(encoded.starts_with(SAVE_MAGIC));
    assert_eq!(encoded[SAVE_MAGIC.len()], SAVE_ENCODING_ZLIB);

    // Verify massive compression ratio & compact JSON trimming.
    let json_bytes = decode_snapshot_json(&encoded).unwrap();
    assert!(
        encoded.len() * 10 < json_bytes.len(),
        "expected >10x compression on realistic CDB+pictures snapshot: compressed={}B vs json={}B",
        encoded.len(),
        json_bytes.len()
    );
    let parsed_val: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
    let mutable = parsed_val["world"]["databases"]["mutable"]
        .as_array()
        .expect("mutable tables");
    // Table 0 was modified: `initial_rows` MUST be serialized.
    assert!(mutable[0].get("initial_rows").is_some());
    // Table 1 is unchanged (`rows == initial_rows`): `initial_rows` MUST be omitted on wire.
    assert!(mutable[1].get("initial_rows").is_none());
    // Table 2 started empty (`initial_rows == []`) and grew: `initial_rows` MUST be `[]`.
    assert_eq!(
        mutable[2]
            .get("initial_rows")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(0)
    );
    // Table 0 row 1 has all-empty strings -> `"strings"` omitted on wire.
    assert!(mutable[0]["rows"][1].get("strings").is_none());

    // Full round-trip fidelity (including `WorldState` PartialEq & `reset_mutable` on Table 3).
    let mut decoded = EngineSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded.header, snap.header);
    assert_eq!(decoded.world, snap.world);
    assert_eq!(
        decoded
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 14,
            })
            .unwrap(),
        1
    );
    assert_eq!(
        decoded
            .world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 60,
            })
            .unwrap(),
        "card/chain.png"
    );
    assert_eq!(
        decoded
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 2,
                row: 0,
                field: 0,
            })
            .unwrap(),
        999
    );
    // Resetting Table 3 (no `.project`) must restore original `initial_rows` (`77`, `"BootInit"`).
    decoded.world.databases.reset_mutable(3, None).unwrap();
    assert_eq!(
        decoded
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 3,
                row: 0,
                field: 0,
            })
            .unwrap(),
        77
    );
    assert_eq!(
        decoded
            .world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 3,
                row: 0,
                field: 2,
            })
            .unwrap(),
        "BootInit"
    );
}

#[test]
fn perf_save_legacy_uncompressed_backward_compat_decode_221_222_and_cache() {
    let snap = make_large_realistic_snapshot("LegacyCompatGame");
    let raw_json = serde_json::to_vec(&snap).unwrap();

    // 1. Legacy uncompressed `b"WLFWEB01{"` and ASCII-whitespace-prefixed `b"WLFWEB01 \n\t{"`.
    let mut legacy = Vec::with_capacity(SAVE_MAGIC.len() + raw_json.len());
    legacy.extend_from_slice(SAVE_MAGIC);
    legacy.extend_from_slice(&raw_json);

    let mut legacy_ws = Vec::with_capacity(SAVE_MAGIC.len() + 3 + raw_json.len());
    legacy_ws.extend_from_slice(SAVE_MAGIC);
    legacy_ws.extend_from_slice(b" \n\t");
    legacy_ws.extend_from_slice(&raw_json);

    let dec_legacy = EngineSnapshot::decode(&legacy).unwrap();
    let dec_ws = EngineSnapshot::decode(&legacy_ws).unwrap();
    assert_eq!(dec_legacy.world, snap.world);
    assert_eq!(dec_ws.world, snap.world);

    // `inspect_variable_patch_only` handles both legacy and compressed full & patch-only shells.
    assert_eq!(inspect_variable_patch_only(&legacy), Some(false));
    assert_eq!(inspect_variable_patch_only(&legacy_ws), Some(false));
    let compressed = snap.encode().unwrap();
    assert_eq!(inspect_variable_patch_only(&compressed), Some(false));

    let mut patch_shell = snap.clone();
    patch_shell.header.tick_count = 0;
    patch_shell.header.variable_patch_only = true;
    let patch_compressed = patch_shell.encode().unwrap();
    assert_eq!(inspect_variable_patch_only(&patch_compressed), Some(true));
    let legacy_pre_wave12 = br#"WLFWEB01{"header":{"tick_count":0},"scene":null}"#;
    assert_eq!(inspect_variable_patch_only(legacy_pre_wave12), Some(true));

    // 2. Store legacy uncompressed save in slot 1: `inspect_slot_header`, `op=221` (uncached
    //    & cached), and `op=222` patch must all work transparently!
    let mut store = InMemorySaveStore::new();
    store.write_slot(1, &legacy).unwrap();

    let hdr = inspect_slot_header(&store, &SaveSlotRef::Numbered(1), "LegacyCompatGame")
        .unwrap()
        .unwrap();
    assert_eq!(hdr.map_id, 4);
    assert_eq!(hdr.tick_count, 9876);

    let mut live = WorldState::new();
    let ctx = VarContext::default();
    let mut cache = SaveReadCache::new();

    // Uncached `op=221` on legacy slot
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_000, 1, 2_000_003, 0]),
        &mut live,
        ctx,
        Some(&store),
        "LegacyCompatGame",
    )
    .unwrap();
    assert_eq!(live.globals.number(0), 51);

    // Cached `op=221` burst on legacy slot (numeric + string + CDB cell)
    cache.begin_tick();
    execute_read_save_var_221_cached(
        &raw_cmd(221, vec![3_000_000, 1, 3_000_001, 0]),
        &mut live,
        ctx,
        Some(&store),
        "LegacyCompatGame",
        Some(&mut cache),
    )
    .unwrap();
    execute_read_save_var_221_cached(
        &raw_cmd(221, vec![2_000_001, 1, 1_100_000_014, 0]),
        &mut live,
        ctx,
        Some(&store),
        "LegacyCompatGame",
        Some(&mut cache),
    )
    .unwrap();
    cache.end_tick();
    assert_eq!(live.globals.string(0), "Heroine");
    assert_eq!(live.globals.number(1), 1);
    assert_eq!(cache.decode_count(), 1);

    // `op=222` patches legacy slot -> re-encodes as compressed `WLFWEB01\x01`, invalidates cache
    live.globals.set_number(5, 7777);
    execute_write_save_var_222_cached(
        &raw_cmd(222, vec![2_000_005, 1, 2_000_003, 0]),
        &live,
        ctx,
        Some(&mut store),
        "LegacyCompatGame",
        Some(&mut cache),
    )
    .unwrap();
    let updated_bytes = store.read_slot(1).unwrap().unwrap();
    assert_eq!(updated_bytes[SAVE_MAGIC.len()], SAVE_ENCODING_ZLIB);
    assert!(updated_bytes.len() < legacy.len() / 5);

    // Subsequent cached `op=221` reads both the patched value and preserved string/CDB values
    cache.begin_tick();
    execute_read_save_var_221_cached(
        &raw_cmd(221, vec![2_000_002, 1, 2_000_003, 0]),
        &mut live,
        ctx,
        Some(&store),
        "LegacyCompatGame",
        Some(&mut cache),
    )
    .unwrap();
    execute_read_save_var_221_cached(
        &raw_cmd(221, vec![3_000_002, 1, 3_000_001, 0]),
        &mut live,
        ctx,
        Some(&store),
        "LegacyCompatGame",
        Some(&mut cache),
    )
    .unwrap();
    cache.end_tick();
    assert_eq!(live.globals.number(2), 7777);
    assert_eq!(live.globals.string(2), "Heroine");
    assert_eq!(cache.decode_count(), 2);
}

#[test]
fn perf_save_zip_bomb_and_corrupt_framing_rejected_safely() {
    // 1. Exact `inflate_bounded` off-by-one boundary check (`max_bytes` vs `max_bytes + 1`).
    let compress_bytes = |data: &[u8]| -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    };
    let exact_c = compress_bytes(&vec![b'A'; 4096]);
    let over_c = compress_bytes(&vec![b'A'; 4097]);
    assert_eq!(inflate_bounded(&exact_c, 4096).unwrap().len(), 4096);
    assert!(matches!(
        inflate_bounded(&over_c, 4096),
        Err(SaveError::CorruptSnapshot(_))
    ));

    // 2. End-to-end 65 MiB zero-filled zlib zip bomb (~65 KiB compressed) rejected safely!
    let mut bomb = Vec::from(SAVE_MAGIC.as_slice());
    bomb.push(SAVE_ENCODING_ZLIB);
    {
        let mut enc = ZlibEncoder::new(&mut bomb, Compression::fast());
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..65 {
            enc.write_all(&chunk).unwrap();
        }
        enc.finish().unwrap();
    }
    assert!(
        bomb.len() < 1024 * 1024,
        "zip bomb fixture should stay compact (< 1 MiB for 65 MiB uncompressed): {} bytes",
        bomb.len()
    );
    assert!(matches!(
        decode_snapshot_json(&bomb),
        Err(SaveError::CorruptSnapshot(_))
    ));
    assert!(matches!(
        EngineSnapshot::decode(&bomb),
        Err(SaveError::CorruptSnapshot(_))
    ));
    assert_eq!(inspect_variable_patch_only(&bomb), None);

    let mut store = InMemorySaveStore::new();
    store.write_slot(7, &bomb).unwrap();
    assert!(
        inspect_slot_header(&store, &SaveSlotRef::Numbered(7), "AnyGame")
            .unwrap()
            .is_none()
    );
    let mut world = WorldState::new();
    world.globals.set_number(0, 123);
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_000, 7, 2_000_000, 0]),
        &mut world,
        VarContext::default(),
        Some(&store),
        "AnyGame",
    )
    .unwrap();
    assert_eq!(world.globals.number(0), 0);

    // 3. Corrupt framing tags, truncated/bit-flipped zlib streams, and invalid JSON payloads.
    let valid = make_snapshot("CorruptTest", 1, "ok").encode().unwrap();
    let mut flipped_adler = valid.clone();
    *flipped_adler.last_mut().unwrap() ^= 0xFF;
    let mut flipped_body = valid.clone();
    let mid = SAVE_MAGIC.len() + 4;
    flipped_body[mid] ^= 0x55;
    let truncated = &valid[..valid.len() - 4];

    let mut non_json_zlib = Vec::from(SAVE_MAGIC.as_slice());
    non_json_zlib.push(SAVE_ENCODING_ZLIB);
    non_json_zlib.extend_from_slice(&compress_bytes(b"not valid json"));

    let bad_cases: Vec<&[u8]> = vec![
        b"",
        b"BADMAGIC{}",
        b"WLFWEB01",
        b"WLFWEB01\x00{}",
        b"WLFWEB01\x02{}",
        b"WLFWEB01\xff{}",
        b"WLFWEB01[]",
        b"WLFWEB01   []",
        b"WLFWEB01\x01",
        b"WLFWEB01\x01not-zlib",
        truncated,
        &flipped_adler,
        &flipped_body,
        &non_json_zlib,
    ];
    for bad in bad_cases {
        assert!(
            matches!(
                EngineSnapshot::decode(bad),
                Err(SaveError::CorruptSnapshot(_))
            ),
            "expected CorruptSnapshot for payload len={} head={:?}",
            bad.len(),
            &bad[..bad.len().min(16)]
        );
    }
}

#[test]
#[ignore = "benchmark helper: run with --release -- --ignored --nocapture"]
fn perf_save_benchmark_encode_decode_and_compression_levels() {
    let (label, legacy_bytes, snap) = match std::env::var("WOLF_BENCH_SNAPSHOT") {
        Ok(path) => {
            let raw = std::fs::read(&path).expect("read WOLF_BENCH_SNAPSHOT");
            let snap = EngineSnapshot::decode(&raw).expect("decode legacy snapshot");
            (path, raw, snap)
        }
        Err(_) => {
            let snap = make_large_realistic_snapshot("BenchGame");
            let mut raw = Vec::from(SAVE_MAGIC.as_slice());
            raw.extend_from_slice(&serde_json::to_vec(&snap).unwrap());
            ("synthetic-large".to_owned(), raw, snap)
        }
    };

    let iters = 20u32;
    let t_dec_legacy = std::time::Instant::now();
    for _ in 0..iters {
        let _ = EngineSnapshot::decode(&legacy_bytes).unwrap();
    }
    let legacy_dec_ms = t_dec_legacy.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

    let compact_json = serde_json::to_vec(&snap).unwrap();
    let t_enc_json = std::time::Instant::now();
    for _ in 0..iters {
        let _ = serde_json::to_vec(&snap).unwrap();
    }
    let compact_json_ms = t_enc_json.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

    println!(
        "=== Benchmark [{label}] ===\n  legacy raw: {} B (base64 ~{} B), decode={:.2} ms\n  compact json: {} B, to_vec={:.2} ms",
        legacy_bytes.len(),
        legacy_bytes.len().div_ceil(3) * 4,
        legacy_dec_ms,
        compact_json.len(),
        compact_json_ms,
    );

    for level in [1u32, 2, 3, 4, 6] {
        let t_enc = std::time::Instant::now();
        let mut out = Vec::new();
        for _ in 0..iters {
            let json = serde_json::to_vec(&snap).unwrap();
            let mut buf = Vec::with_capacity(SAVE_MAGIC.len() + 1 + (json.len() / 8).max(256));
            buf.extend_from_slice(SAVE_MAGIC);
            buf.push(SAVE_ENCODING_ZLIB);
            let mut enc = ZlibEncoder::new(buf, Compression::new(level));
            enc.write_all(&json).unwrap();
            out = enc.finish().unwrap();
        }
        let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

        let t_dec = std::time::Instant::now();
        let mut decoded = None;
        for _ in 0..iters {
            decoded = Some(EngineSnapshot::decode(&out).unwrap());
        }
        let dec_ms = t_dec.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
        let decoded = decoded.unwrap();
        assert_eq!(
            decoded.world, snap.world,
            "round-trip world mismatch at level {level}"
        );
        assert_eq!(decoded.header, snap.header);

        println!(
            "  zlib lvl {level}: {} B (base64 ~{} B, {:.1}x smaller) | encode={:.2} ms | decode={:.2} ms",
            out.len(),
            out.len().div_ceil(3) * 4,
            legacy_bytes.len() as f64 / out.len() as f64,
            enc_ms,
            dec_ms,
        );
    }

    // Also test default `EngineSnapshot::encode()` / `decode()` directly
    let t_api_enc = std::time::Instant::now();
    let mut api_out = Vec::new();
    for _ in 0..iters {
        api_out = snap.encode().unwrap();
    }
    let api_enc_ms = t_api_enc.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
    let t_api_dec = std::time::Instant::now();
    let mut api_dec = None;
    for _ in 0..iters {
        api_dec = Some(EngineSnapshot::decode(&api_out).unwrap());
    }
    let api_dec_ms = t_api_dec.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
    assert_eq!(api_dec.unwrap().world, snap.world);
    println!(
        "  EngineSnapshot API (lvl {SAVE_COMPRESSION_LEVEL}): {} B | encode={:.2} ms | decode={:.2} ms",
        api_out.len(),
        api_enc_ms,
        api_dec_ms,
    );
}

#[test]
fn op221_and_op222_read_and_copy_on_write_prebundled_native_vfs_sav_without_dirtying_boot() {
    use crate::host::{AssetHost, HostError, InMemorySaveStore};
    use std::collections::BTreeMap;

    struct MapAssetHost(BTreeMap<String, Vec<u8>>);
    impl AssetHost for MapAssetHost {
        fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
            self.0
                .get(&path.to_ascii_lowercase())
                .cloned()
                .ok_or_else(|| HostError::NotFound(path.to_owned()))
        }
        fn exists(&self, path: &str) -> bool {
            self.0.contains_key(&path.to_ascii_lowercase())
        }
        fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            Err(HostError::NotFound(path.to_owned()))
        }
    }

    // Build a valid WOLF 3.5+ (mode 0x03) native `.sav` containing `V[27] = 20`.
    let payload = crate::native_sav::tests::build_synthetic_sver146_payload(20, "日本語", 77);
    let raw = crate::native_sav::tests::encrypt_mode_01_or_03(&payload, 0x03, 101);

    let mut assets = MapAssetHost(BTreeMap::from([("save/savedata99.sav".to_owned(), raw)]));
    let mut store = InMemorySaveStore::new();
    let mut world = WorldState::new();
    let mut cache = SaveReadCache::new();

    // 1. op=221 reads Sys[24]==1 and V[27]==20 directly from VFS without touching SaveStore!
    let read_sys24 = RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode: 221,
        args: vec![2_000_000, 99, 9_000_024, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    execute_read_save_var_221_with_assets(
        &read_sys24,
        &mut world,
        VarContext::default(),
        Some(&store),
        Some(&mut assets),
        "TestGame",
        Some(&mut cache),
    )
    .unwrap();
    assert_eq!(world.globals.number(0), 1);

    let read_v27 = RawCommand {
        args: vec![2_000_001, 99, 2_000_027, 0],
        ..read_sys24.clone()
    };
    execute_read_save_var_221_with_assets(
        &read_v27,
        &mut world,
        VarContext::default(),
        Some(&store),
        Some(&mut assets),
        "TestGame",
        Some(&mut cache),
    )
    .unwrap();
    assert_eq!(world.globals.number(1), 20);
    assert!(
        store.list_slots().unwrap().is_empty(),
        "read-only VFS fallback must NOT write SaveStore"
    );

    // 2. op=222 patching V[28]=80 copies on write from VFS, preserving V[27]=20!
    let write_v28 = RawCommand {
        opcode: 222,
        args: vec![80, 99, 2_000_028, 0],
        ..read_sys24.clone()
    };
    execute_write_save_var_222_with_assets(
        &write_v28,
        &world,
        VarContext::default(),
        Some(&mut store),
        Some(&mut assets),
        "TestGame",
        Some(&mut cache),
    )
    .unwrap();
    let read_v28 = RawCommand {
        args: vec![2_000_002, 99, 2_000_028, 0],
        ..read_sys24.clone()
    };
    execute_read_save_var_221_with_assets(
        &read_v27,
        &mut world,
        VarContext::default(),
        Some(&store),
        Some(&mut assets),
        "TestGame",
        Some(&mut cache),
    )
    .unwrap();
    execute_read_save_var_221_with_assets(
        &read_v28,
        &mut world,
        VarContext::default(),
        Some(&store),
        Some(&mut assets),
        "TestGame",
        Some(&mut cache),
    )
    .unwrap();
    assert_eq!(
        world.globals.number(1),
        20,
        "copy-on-write 222 must preserve bundled V[27]=20"
    );
    assert_eq!(
        world.globals.number(2),
        80,
        "patched V[28]=80 must be visible"
    );
}
