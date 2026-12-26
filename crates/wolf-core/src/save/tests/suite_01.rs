use super::*;

#[test]
fn snapshot_encode_decode_header_and_identity_isolation() {
    let mut store = InMemorySaveStore::new();
    let snap = make_snapshot("WolfQuest", 42, "Chapter 2");
    save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

    let hdr = inspect_slot_header(&store, &SaveSlotRef::Numbered(1), "WolfQuest")
        .unwrap()
        .unwrap();
    assert_eq!(hdr.map_id, 3);
    assert_eq!(hdr.tick_count, 1200);
    assert_eq!(hdr.player_tile, [4, 5]);

    // Foreign game identity is safely treated as absent
    assert!(
        load_snapshot(&store, &SaveSlotRef::Numbered(1), "OtherGame")
            .unwrap()
            .is_none()
    );
}

#[test]
fn opcodes_220_221_222_read_patch_and_missing_slot_defaults() {
    let mut store = InMemorySaveStore::new();
    let snap = make_snapshot("WolfQuest", 1234, "Town Square");
    save_snapshot(&mut store, &SaveSlotRef::Numbered(2), &snap).unwrap();

    let mut world = WorldState::new();
    let ctx = VarContext::default();

    // 220 parse check (save slot 2, load slot 2, slot 0 -> Save/SaveData)
    assert_eq!(
        parse_save_command_220(&raw_cmd(220, vec![0, 2]), &world, ctx).unwrap(),
        SaveRequest::Save {
            target: SaveSlotRef::Numbered(2)
        }
    );
    assert_eq!(
        parse_save_command_220(&raw_cmd(220, vec![1, 0]), &world, ctx).unwrap(),
        SaveRequest::Load {
            target: SaveSlotRef::Named("Save/SaveData".into())
        }
    );

    // 221 read numeric V[5] and string S[2] from slot 2 into live V[10] / S[10]
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_010, 2, 2_000_005, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.number(10), 1234);

    execute_read_save_var_221(
        &raw_cmd(221, vec![3_000_010, 2, 3_000_002, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.string(10), "Town Square");

    // 221 on missing slot 9 writes 0 / "" without failing
    world.globals.set_number(10, 99);
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_010, 9, 2_000_005, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.number(10), 0);

    // 222 patches V[5] = 5678 and S[2] = "Castle" inside slot 2
    world.globals.set_number(20, 5678);
    world.globals.set_string(20, "Castle".into()).unwrap();
    execute_write_save_var_222(
        &raw_cmd(222, vec![2_000_020, 2, 2_000_005, 0]),
        &world,
        ctx,
        Some(&mut store),
        "WolfQuest",
    )
    .unwrap();
    execute_write_save_var_222(
        &raw_cmd(222, vec![3_000_020, 2, 3_000_002, 0]),
        &world,
        ctx,
        Some(&mut store),
        "WolfQuest",
    )
    .unwrap();

    // Re-read patched values via 221
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_011, 2, 2_000_005, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    execute_read_save_var_221(
        &raw_cmd(221, vec![3_000_011, 2, 3_000_002, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.number(11), 5678);
    assert_eq!(world.globals.string(11), "Castle");

    // 221 on Sys[24] (`9_000_024`) returns `1` for existing valid slot, `0` for missing or foreign slot!
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_012, 2, 9_000_024, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.number(12), 1);

    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_012, 9, 9_000_024, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.number(12), 0);

    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_012, 2, 9_000_024, 0]),
        &mut world,
        ctx,
        Some(&store),
        "OtherGame",
    )
    .unwrap();
    assert_eq!(world.globals.number(12), 0);

    // 222 on an absent slot auto-creates a valid save file with matching game identity
    // (matching native WOLF SaveData99.sav / System.sav settings initialization).
    execute_write_save_var_222(
        &raw_cmd(222, vec![2_000_020, 99, 2_000_008, 0]),
        &world,
        ctx,
        Some(&mut store),
        "WolfQuest",
    )
    .unwrap();
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_013, 99, 2_000_008, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.number(13), 5678);
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_014, 99, 9_000_024, 0]),
        &mut world,
        ctx,
        Some(&store),
        "WolfQuest",
    )
    .unwrap();
    assert_eq!(world.globals.number(14), 1);

    // 222 on an existing foreign-game slot still refuses to overwrite it!
    assert!(matches!(
        execute_write_save_var_222(
            &raw_cmd(222, vec![2_000_020, 2, 2_000_005, 0]),
            &world,
            ctx,
            Some(&mut store),
            "OtherGame",
        ),
        Err(SaveError::MissingOrForeignSlot(_))
    ));
}

#[test]
fn snapshot_encodes_and_decodes_populated_map_events_tuple_keys() {
    let mut world = WorldState::new();
    let mut slots = crate::world::Slots::new();
    slots.set_number(0, 42);
    slots.set_string(5, "unlocked".into()).unwrap();
    world.map_events.insert((1, 2), slots.clone());
    world.map_events.insert((7, 14), slots);

    let snap = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "CrookedTest".into(),
            origin: SaveOrigin::WolfWeb,
            sav_title: None,
            map_id: 1,
            tick_count: 3776,
            player_tile: [12, 8],
            variable_patch_only: false,
        },
        world,
        vm: Vm::default(),
        scene: None,
        pictures: PictureManager::new(320, 240).unwrap(),
        audio: AudioController::default(),
    };

    let bytes = snap
        .encode()
        .expect("snapshot with map_events must encode to JSON");
    let decoded = EngineSnapshot::decode(&bytes).expect("snapshot with map_events must decode");
    assert_eq!(decoded.world.map_events.len(), 2);
    assert_eq!(decoded.world.map_events[&(1, 2)].number(0), 42);
    assert_eq!(decoded.world.map_events[&(1, 2)].string(5), "unlocked");
    assert_eq!(decoded.world.map_events[&(7, 14)].number(0), 42);
}

fn build_sparse_db_world() -> WorldState {
    let make_type = |rows: Vec<(i32, &str)>| DatabaseType {
        span: Span::new(0, 0),
        tag: 100_000,
        extra: None,
        fields: vec![1000, 2000],
        rows: rows
            .into_iter()
            .map(|(n, s)| DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![n],
                strings: vec![make_utf8_wolf_string(s)],
            })
            .collect(),
    };
    // Build User DB with 3 tables:
    // - Table 0: 120 unmodified rows carrying a distinct sentinel payload
    // - Table 1: will be mutated before saving (`row 0 -> 999`)
    // - Table 2: remains unmodified even after `222` patches Table 0
    let big_rows: Vec<(i32, &str)> = (0..120)
        .map(|i| (100 + i, "UNMODIFIED_STATIC_SENTINEL"))
        .collect();
    let user_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            make_type(big_rows),
            make_type(vec![(200, "UserTable1Boot")]),
            make_type(vec![(300, "TABLE2_NEVER_DIRTY_SENTINEL")]),
        ],
        terminator: 0xC4,
    };
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![make_type(vec![(7, "SYS_STATIC_SENTINEL")])],
        terminator: 0xC4,
    };
    let mut_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![make_type(vec![(50, "CdbLive")])],
        terminator: 0xC4,
    };

    let mut world = WorldState::new();
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    world
        .databases
        .load(DatabaseKind::User, &user_db, None)
        .unwrap();
    world
        .databases
        .load(DatabaseKind::Mutable, &mut_db, None)
        .unwrap();
    world.databases.freeze_boot_static_baseline();
    world
}

#[test]
fn sparse_static_databases_omit_unmodified_tables_support_221_fallback_and_222_user_patch() {
    let mut world = build_sparse_db_world();
    let boot_baseline = world.databases.boot_static_baseline();

    // Mutate ONLY User table 1 (`row 0, field 0 = 999`)
    world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(999),
        )
        .unwrap();
    assert!(!world.databases.is_static_table_dirty(DatabaseKind::User, 0));
    assert!(world.databases.is_static_table_dirty(DatabaseKind::User, 1));

    // Save snapshot into Slot 1
    let mut store = InMemorySaveStore::new();
    let snap = EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "SparseDbTest".into(),
            origin: SaveOrigin::WolfWeb,
            sav_title: None,
            map_id: 0,
            tick_count: 100,
            player_tile: [1, 1],
            variable_patch_only: false,
        },
        world: world.clone_for_snapshot(),
        vm: Vm::default(),
        scene: None,
        pictures: PictureManager::new(320, 240).unwrap(),
        audio: AudioController::new(),
    };
    let raw_bytes = snap.encode().unwrap();
    let raw_json = decode_snapshot_json(&raw_bytes).unwrap();
    let raw_text = String::from_utf8_lossy(&raw_json);
    assert!(
        !raw_text.contains("UNMODIFIED_STATIC_SENTINEL"),
        "unmodified User table 0 must be omitted from encoded snapshot"
    );
    assert!(
        !raw_text.contains("SYS_STATIC_SENTINEL"),
        "unmodified System table 0 must be omitted from encoded snapshot"
    );
    assert!(raw_text.contains("UserTable1Boot"));
    assert!(raw_text.contains("CdbLive"));
    save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

    // Later live gameplay mutates User table 0 (`row 0 -> 555`) AFTER Slot 1 was saved!
    world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(555),
        )
        .unwrap();

    // `221` reads unmodified User[0:0:0] (`1_000_000_000`), unmodified System[0:0:0] (`1_300_000_000`),
    // and mutated User[1:0:0] (`1_001_000_000`): unmodified cells must return clean BOOT values (`100`, `7`)!
    let ctx = VarContext::default();
    for (dst, src) in [
        (2_000_010, 1_000_000_000),
        (2_000_011, 1_001_000_000),
        (2_000_013, 1_300_000_000),
    ] {
        execute_read_save_var_221(
            &raw_cmd(221, vec![dst, 1, src, 0]),
            &mut world,
            ctx,
            Some(&store),
            "SparseDbTest",
        )
        .unwrap();
    }
    assert_eq!(world.globals.number(10), 100);
    assert_eq!(world.globals.number(11), 999);
    assert_eq!(world.globals.number(13), 7);

    // `222` patches unmodified User[0:0:0] inside Slot 1 to `777`!
    world.globals.set_number(30, 777);
    execute_write_save_var_222(
        &raw_cmd(222, vec![2_000_030, 1, 1_000_000_000, 0]),
        &world,
        ctx,
        Some(&mut store),
        "SparseDbTest",
    )
    .unwrap();

    // Verify `221` now observes `777`, Table 2 STILL omitted from slot bytes, and hydration restores `777` & `999`!
    execute_read_save_var_221(
        &raw_cmd(221, vec![2_000_012, 1, 1_000_000_000, 0]),
        &mut world,
        ctx,
        Some(&store),
        "SparseDbTest",
    )
    .unwrap();
    assert_eq!(world.globals.number(12), 777);

    let patched_bytes = read_slot_bytes(&store, &SaveSlotRef::Numbered(1))
        .unwrap()
        .unwrap();
    let patched_json = decode_snapshot_json(&patched_bytes).unwrap();
    assert!(!String::from_utf8_lossy(&patched_json).contains("TABLE2_NEVER_DIRTY_SENTINEL"));

    let mut restored = load_snapshot(&store, &SaveSlotRef::Numbered(1), "SparseDbTest")
        .unwrap()
        .unwrap();
    restored
        .world
        .databases
        .hydrate_from_boot_static(&boot_baseline);
    for (type_id, expected_val, expected_dirty) in [(0, 777, true), (1, 999, true), (2, 300, false)]
    {
        assert_eq!(
            restored
                .world
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::User,
                    type_id,
                    row: 0,
                    field: 0,
                })
                .unwrap(),
            expected_val
        );
        assert_eq!(
            restored
                .world
                .databases
                .is_static_table_dirty(DatabaseKind::User, type_id),
            expected_dirty
        );
    }
}

#[test]
fn wave9_opcode_221_empty_target_and_negative_slot_compat_vs_strict_and_security() {
    let store = InMemorySaveStore::new();
    let ctx = VarContext {
        common_event: Some(220),
        ..VarContext::default()
    };

    // 1. Compat mode: empty string target (`cself[5] == ""`) degrades to 0 / "" with warning.
    let mut compat = WorldState::new();
    compat.execution_mode = ExecutionMode::Compat;
    compat.globals.set_number(10, 999);
    compat.globals.set_string(10, "nonempty".into()).unwrap();

    let read_num_empty = raw_cmd(221, vec![2_000_010, 1_600_005, 9_000_024, 0]);
    let warn = execute_read_save_var_221_with_warning(
        &read_num_empty,
        &mut compat,
        ctx,
        Some(&store),
        "Game",
    )
    .unwrap();
    assert!(warn.is_some());
    assert_eq!(compat.globals.number(10), 0);

    let read_str_empty = raw_cmd(221, vec![3_000_010, 1_600_005, 3_000_001, 0]);
    let warn_str = execute_read_save_var_221_with_warning(
        &read_str_empty,
        &mut compat,
        ctx,
        Some(&store),
        "Game",
    )
    .unwrap();
    assert!(warn_str.is_some());
    assert_eq!(compat.globals.string(10), "");

    // Negative slot in Compat degrades to 0 with warning.
    compat.globals.set_number(10, 123);
    let read_neg_slot = raw_cmd(221, vec![2_000_010, -1, 9_000_024, 0]);
    let warn_neg = execute_read_save_var_221_with_warning(
        &read_neg_slot,
        &mut compat,
        ctx,
        Some(&store),
        "Game",
    )
    .unwrap();
    assert!(warn_neg.is_some());
    assert_eq!(compat.globals.number(10), 0);

    // 2. Security invariants: path traversal & BasicData targets remain rejected in Compat!
    for bad in [
        "../escape.sav",
        "/etc/passwd",
        "C:evil.sav",
        "BasicData/Game.dat",
    ] {
        compat.globals.set_string(5, bad.into()).unwrap();
        let cmd = raw_cmd(221, vec![2_000_010, 3_000_005, 9_000_024, 0]);
        assert!(
            matches!(
                execute_read_save_var_221_with_warning(
                    &cmd,
                    &mut compat,
                    ctx,
                    Some(&store),
                    "Game"
                ),
                Err(SaveError::InvalidTarget(_))
            ),
            "expected InvalidTarget for {bad:?}"
        );
    }

    // 3. Strict mode: empty target and negative slot remain strict InvalidTarget errors.
    let mut strict = WorldState::new();
    strict.execution_mode = ExecutionMode::Strict;
    assert!(matches!(
        execute_read_save_var_221_with_warning(
            &read_num_empty,
            &mut strict,
            ctx,
            Some(&store),
            "Game"
        ),
        Err(SaveError::InvalidTarget(_))
    ));
    assert!(matches!(
        execute_read_save_var_221_with_warning(
            &read_neg_slot,
            &mut strict,
            ctx,
            Some(&store),
            "Game"
        ),
        Err(SaveError::InvalidTarget(_))
    ));
}

// Revisionless wrapper mimicking `WebSaveStore` / `DirSaveStore` (`revision() == None`)
struct RevisionlessStore(InMemorySaveStore);

impl SaveStore for RevisionlessStore {
    fn read_slot(&self, slot: u32) -> Result<Option<Vec<u8>>, HostError> {
        self.0.read_slot(slot)
    }
    fn write_slot(&mut self, slot: u32, data: &[u8]) -> Result<(), HostError> {
        self.0.write_slot(slot, data)
    }
    fn delete_slot(&mut self, slot: u32) -> Result<(), HostError> {
        self.0.delete_slot(slot)
    }
    fn list_slots(&self) -> Result<Vec<u32>, HostError> {
        self.0.list_slots()
    }
    fn read_named(&self, key: &str) -> Result<Option<Vec<u8>>, HostError> {
        self.0.read_named(key)
    }
    fn write_named(&mut self, key: &str, data: &[u8]) -> Result<(), HostError> {
        self.0.write_named(key, data)
    }
}

fn make_cache_test_snapshot() -> EngineSnapshot {
    let mut saved_world = WorldState::new();
    for i in 0..68 {
        saved_world.globals.set_number(i, 1000 + i);
    }
    saved_world.globals.set_string(1, "Hero".into()).unwrap();
    let mut pics = PictureManager::new(1280, 720).unwrap();
    for id in 1..=20 {
        let show = [0, id, 0, 1, 1, 1, 255, id * 10, 0, 100, 0];
        pics.execute(150, &show, &show, "pic.png", |_| Ok([64, 64]))
            .unwrap();
    }
    EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: "DragoNokaTest".into(),
            origin: SaveOrigin::WolfWeb,
            sav_title: None,
            map_id: 11,
            tick_count: 1234,
            player_tile: [10, 12],
            variable_patch_only: false,
        },
        world: saved_world,
        vm: Vm::default(),
        scene: None,
        pictures: pics,
        audio: AudioController::new(),
    }
}

#[test]
fn wave10_save_read_cache_coherence_eviction_and_burst_hits() {
    let snap = make_cache_test_snapshot();
    let mut store = RevisionlessStore(InMemorySaveStore::new());
    save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

    // inspect_slot_header uses header-only fast path cleanly
    let hdr = inspect_slot_header(&store, &SaveSlotRef::Numbered(1), "DragoNokaTest")
        .unwrap()
        .unwrap();
    assert_eq!(hdr.map_id, 11);
    assert_eq!(hdr.tick_count, 1234);

    let mut live = WorldState::new();
    let ctx = VarContext::default();
    let mut cache = SaveReadCache::new();

    // 1. Burst of 100 `op=221` reads inside a single tick -> exactly 1 JSON world decode!
    let t_burst = std::time::Instant::now();
    cache.begin_tick();
    for i in 0..100 {
        let slot_var = i % 68;
        let cmd = raw_cmd(221, vec![2_000_000 + slot_var, 1, 2_000_000 + slot_var, 0]);
        execute_read_save_var_221_cached(
            &cmd,
            &mut live,
            ctx,
            Some(&store),
            "DragoNokaTest",
            Some(&mut cache),
        )
        .unwrap();
        assert_eq!(live.globals.number(slot_var), 1000 + slot_var);
    }
    cache.end_tick();
    assert_eq!(cache.decode_count(), 1);
    // Warm cached 100× burst (revisionless store: 1 content-hash check + 99 zero-copy hits)
    let t_warm = std::time::Instant::now();
    cache.begin_tick();
    for i in 0..100 {
        let slot_var = i % 68;
        let cmd = raw_cmd(221, vec![2_000_000 + slot_var, 1, 2_000_000 + slot_var, 0]);
        execute_read_save_var_221_cached(
            &cmd,
            &mut live,
            ctx,
            Some(&store),
            "DragoNokaTest",
            Some(&mut cache),
        )
        .unwrap();
        assert_eq!(live.globals.number(slot_var), 1000 + slot_var);
    }
    cache.end_tick();
    assert_eq!(cache.decode_count(), 1);
    assert!(
        t_burst.elapsed().as_millis() < 500 && t_warm.elapsed().as_millis() < 50,
        "100x cached op=221 regression: cold={:?}, warm={:?}",
        t_burst.elapsed(),
        t_warm.elapsed()
    );

    // 2. Cross-tick page flip on unchanged revisionless store -> content hash matches, STILL 1 decode!
    cache.begin_tick();
    let read_str = raw_cmd(221, vec![3_000_005, 1, 3_000_001, 0]);
    execute_read_save_var_221_cached(
        &read_str,
        &mut live,
        ctx,
        Some(&store),
        "DragoNokaTest",
        Some(&mut cache),
    )
    .unwrap();
    cache.end_tick();
    assert_eq!(live.globals.string(5), "Hero");
    assert_eq!(cache.decode_count(), 1);

    // 3. `op=222` write invalidates cache and subsequent `221` reads patched value immediately!
    live.globals.set_number(90, 7777);
    let patch = raw_cmd(222, vec![2_000_090, 1, 2_000_000, 0]);
    execute_write_save_var_222_cached(
        &patch,
        &live,
        ctx,
        Some(&mut store),
        "DragoNokaTest",
        Some(&mut cache),
    )
    .unwrap();
    let read0 = raw_cmd(221, vec![2_000_091, 1, 2_000_000, 0]);
    execute_read_save_var_221_cached(
        &read0,
        &mut live,
        ctx,
        Some(&store),
        "DragoNokaTest",
        Some(&mut cache),
    )
    .unwrap();
    assert_eq!(live.globals.number(91), 7777);
    assert_eq!(cache.decode_count(), 2);

    // 4. External cloud import mutating the revisionless store out-of-band is detected via hash!
    let mut imported = snap;
    imported.world.globals.set_number(0, 9999);
    save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &imported).unwrap();
    execute_read_save_var_221_cached(
        &read0,
        &mut live,
        ctx,
        Some(&store),
        "DragoNokaTest",
        Some(&mut cache),
    )
    .unwrap();
    assert_eq!(live.globals.number(91), 9999);
    assert_eq!(cache.decode_count(), 3);

    // 5. Bounded LRU eviction caps memory at MAX_SAVE_READ_CACHE_ENTRIES (32).
    for slot in 1..=(MAX_SAVE_READ_CACHE_ENTRIES as i32 + 10) {
        let cmd = raw_cmd(221, vec![2_000_092, slot, 9_000_024, 0]);
        execute_read_save_var_221_cached(
            &cmd,
            &mut live,
            ctx,
            Some(&store),
            "DragoNokaTest",
            Some(&mut cache),
        )
        .unwrap();
    }
    assert!(cache.len() <= MAX_SAVE_READ_CACHE_ENTRIES);
}

#[test]
fn wave12_op222_db_string_operands_and_variable_patch_only_header() {
    use crate::arithmetic::DatabaseKind;
    use wolf_data::{Database, DatabaseRow, DatabaseType, TextEncoding, WolfString};

    let ws = |s: &str| WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    };
    let empty_type = || DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: vec![DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![],
            strings: vec![ws("")],
        }],
    };

    let mut user_types: Vec<DatabaseType> = (0..=22).map(|_| empty_type()).collect();
    let mut udb22_rows: Vec<DatabaseRow> = (0..=10)
        .map(|_| DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![],
            strings: vec![ws("")],
        })
        .collect();
    udb22_rows[10].strings[0] = ws("LockedLabel");
    user_types[22] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![2000],
        rows: udb22_rows,
    };
    let user_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: user_types,
        terminator: 0xC4,
    };

    let mut cdb_types: Vec<DatabaseType> = (0..=2).map(|_| empty_type()).collect();
    let mut cdb2_rows: Vec<DatabaseRow> = (0..=4)
        .map(|_| DatabaseRow {
            span: Span::new(0, 0),
            integers: vec![0],
            strings: vec![ws("")],
        })
        .collect();
    cdb2_rows[4].strings[0] = ws("Initial");
    cdb_types[2] = DatabaseType {
        span: Span::new(0, 0),
        tag: 0,
        extra: None,
        fields: vec![1000, 2000],
        rows: cdb2_rows,
    };
    let cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: cdb_types,
        terminator: 0xC4,
    };

    let mut world = WorldState::new();
    world
        .databases
        .load(DatabaseKind::User, &user_db, None)
        .unwrap();
    world
        .databases
        .load(DatabaseKind::Mutable, &cdb, None)
        .unwrap();
    world
        .globals
        .set_string(1, "Save/System.sav".to_owned())
        .unwrap();
    world
        .globals
        .set_string(4, "PatchedCdb".to_owned())
        .unwrap();

    let mut store = InMemorySaveStore::new();
    let ctx = VarContext::default();

    // 1. `op=222` writing from `DatabaseAddress` (`1_022_001_000`) into `S[3]` (`3_000_003`)
    //    on an absent `Save/System.sav` synthesizes a `variable_patch_only == true` shell.
    let patch_db_to_str = raw_cmd(222, vec![1_022_001_000, 3_000_001, 3_000_003, 0]);
    execute_write_save_var_222(
        &patch_db_to_str,
        &world,
        ctx,
        Some(&mut store),
        "ZettaiTest",
    )
    .unwrap();

    let target = SaveSlotRef::Named("Save/System.sav".into());
    let first_snap = load_snapshot(&store, &target, "ZettaiTest")
        .unwrap()
        .expect("222 must synthesize shell");
    assert!(first_snap.header.variable_patch_only);
    assert_eq!(first_snap.header.tick_count, 0);
    assert!(first_snap.scene.is_none());
    assert_eq!(first_snap.world.globals.string(3), "LockedLabel");

    // 2. Second `op=222` patch (`S[4]` -> `CDataBase[2][4][1]` `1_102_000_401`) preserves
    //    `variable_patch_only == true` and updates the mutable DB cell cleanly.
    let patch_str_to_db = raw_cmd(222, vec![3_000_004, 3_000_001, 1_102_000_401, 0]);
    execute_write_save_var_222(
        &patch_str_to_db,
        &world,
        ctx,
        Some(&mut store),
        "ZettaiTest",
    )
    .unwrap();
    let second_snap = load_snapshot(&store, &target, "ZettaiTest")
        .unwrap()
        .expect("patched shell must reload");
    assert!(second_snap.header.variable_patch_only);
    assert_eq!(
        second_snap
            .world
            .databases
            .read_text(DatabaseAddress::decode(1_102_000_401).unwrap())
            .unwrap(),
        "PatchedCdb"
    );

    // 3. Full snapshot (`variable_patch_only == false`) omits the field from JSON and stays
    //    `variable_patch_only == false` even after a subsequent `222` patch.
    let full = make_snapshot("ZettaiTest", 10, "Full");
    let full_bytes = full.encode().unwrap();
    let full_json_bytes = decode_snapshot_json(&full_bytes).unwrap();
    let full_json = std::str::from_utf8(&full_json_bytes).unwrap();
    assert!(!full_json.contains("variable_patch_only"));
    save_snapshot(&mut store, &target, &full).unwrap();
    execute_write_save_var_222(
        &patch_db_to_str,
        &world,
        ctx,
        Some(&mut store),
        "ZettaiTest",
    )
    .unwrap();
    let patched_full = load_snapshot(&store, &target, "ZettaiTest")
        .unwrap()
        .expect("patched full snapshot must reload");
    assert!(!patched_full.header.variable_patch_only);
    assert_eq!(patched_full.world.globals.string(3), "LockedLabel");

    // 4. `#316` backward compatibility: legacy `SaveHeader` JSON without `variable_patch_only`.
    let legacy_header_json = r#"{"format_version":1,"game_identity":"Old","map_id":2,"tick_count":50,"player_tile":[1,2]}"#;
    let legacy_header: SaveHeader = serde_json::from_str(legacy_header_json).unwrap();
    assert!(!legacy_header.variable_patch_only);
}

#[test]
fn wave13_save_221_222_map_event_cself_compat_noop_vs_strict_error() {
    let mut store = InMemorySaveStore::new();
    let snap = make_snapshot("CselfSaveGame", 10, "ok");
    save_snapshot(&mut store, &SaveSlotRef::Numbered(1), &snap).unwrap();

    let map_ctx = VarContext {
        map_id: Some(1),
        event_id: Some(3),
        common_event: None,
    };
    let read_to_cself_num = raw_cmd(221, vec![1_600_000, 1, 2_000_000, 0]);
    let read_to_cself_str = raw_cmd(221, vec![1_600_005, 1, 3_000_000, 0]);
    let write_to_cself_num = raw_cmd(222, vec![42, 1, 1_600_000, 0]);
    let write_to_cself_str = raw_cmd(222, vec![3_000_000, 1, 1_600_005, 0]);

    let mut strict = WorldState::new();
    strict.execution_mode = ExecutionMode::Strict;
    assert!(
        execute_read_save_var_221(
            &read_to_cself_num,
            &mut strict,
            map_ctx,
            Some(&store),
            "CselfSaveGame",
        )
        .is_err()
    );
    assert!(
        execute_read_save_var_221(
            &read_to_cself_str,
            &mut strict,
            map_ctx,
            Some(&store),
            "CselfSaveGame",
        )
        .is_err()
    );
    assert!(
        execute_write_save_var_222(
            &write_to_cself_num,
            &strict,
            map_ctx,
            Some(&mut store),
            "CselfSaveGame",
        )
        .is_err()
    );
    assert!(
        execute_write_save_var_222(
            &write_to_cself_str,
            &strict,
            map_ctx,
            Some(&mut store),
            "CselfSaveGame",
        )
        .is_err()
    );

    let mut compat = WorldState::new();
    compat.execution_mode = ExecutionMode::Compat;
    execute_read_save_var_221(
        &read_to_cself_num,
        &mut compat,
        map_ctx,
        Some(&store),
        "CselfSaveGame",
    )
    .unwrap();
    execute_read_save_var_221(
        &read_to_cself_str,
        &mut compat,
        map_ctx,
        Some(&store),
        "CselfSaveGame",
    )
    .unwrap();
    execute_write_save_var_222(
        &write_to_cself_num,
        &compat,
        map_ctx,
        Some(&mut store),
        "CselfSaveGame",
    )
    .unwrap();
    execute_write_save_var_222(
        &write_to_cself_str,
        &compat,
        map_ctx,
        Some(&mut store),
        "CselfSaveGame",
    )
    .unwrap();
}

#[test]
fn issue_119_legacy_wlfweb01_without_vm_config_test_play_decodes_json_and_zlib() {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let mut snap = make_snapshot("LegacyGame", 42, "hero");
    snap.world.globals.set_number(7, 42);
    snap.world.globals.set_string(7, "hero".into()).unwrap();
    let mut val = serde_json::to_value(&snap).unwrap();
    // Simulate a pre-v0.6.x WLFWEB01 snapshot lacking `vm.config.test_play` and newer optional fields.
    val.pointer_mut("/vm/config")
        .and_then(|v| v.as_object_mut())
        .expect("vm.config object")
        .remove("test_play");
    if let Some(hdr) = val.pointer_mut("/header").and_then(|v| v.as_object_mut()) {
        hdr.remove("origin");
        hdr.remove("sav_title");
        hdr.remove("variable_patch_only");
    }
    let stripped_json = serde_json::to_vec(&val).unwrap();

    // 1. Legacy uncompressed `WLFWEB01` + JSON
    let mut raw_uncompressed = b"WLFWEB01".to_vec();
    raw_uncompressed.extend_from_slice(&stripped_json);
    let dec_plain = EngineSnapshot::decode(&raw_uncompressed)
        .expect("legacy uncompressed WLFWEB01 without test_play must decode");
    assert!(!dec_plain.vm.config.test_play);
    assert_eq!(dec_plain.header.game_identity, "LegacyGame");
    assert_eq!(dec_plain.world.globals.number(7), 42);

    // 2. Legacy zlib-compressed `WLFWEB01` + zlib(JSON)
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&stripped_json).unwrap();
    let zlib_payload = enc.finish().unwrap();
    let mut raw_zlib = b"WLFWEB01\x01".to_vec();
    raw_zlib.extend_from_slice(&zlib_payload);
    let dec_zlib = EngineSnapshot::decode(&raw_zlib)
        .expect("legacy zlib WLFWEB01 without test_play must decode");
    assert!(!dec_zlib.vm.config.test_play);
    assert_eq!(dec_zlib.world.globals.string(7), "hero");
}
