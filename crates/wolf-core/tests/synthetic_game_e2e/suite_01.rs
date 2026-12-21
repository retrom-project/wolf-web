use super::*;

#[test]
fn full_synthetic_game_boot_intro_ui_walk_transfer_save_inspect_and_restore() {
    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();

    // 1. Boot engine with 9-slice window skin configured & Compat mode
    let cfg = EngineConfig {
        execution_mode: ExecutionMode::Compat,
        window_skin_path: Some("Picture/window_skin.png".into()),
        ..EngineConfig::default()
    };
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, cfg.clone()).unwrap();
    assert_synthetic_boot_and_intro(&mut engine, &mut assets, &mut saves);
    walk_and_transfer_to_dungeon(&mut engine, &mut assets, &mut saves);
    save_inspect_and_restore_slot1(&mut engine, &mut assets, &mut saves, cfg);
    verify_script_load_slot1(&mut assets, &mut saves);
}

fn assert_synthetic_boot_and_intro(
    engine: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
) {
    assert_synthetic_boot_state(engine);
    assert_synthetic_intro_reveal(engine, assets, saves);
}

fn assert_synthetic_boot_state(engine: &WolfEngine) {
    assert_eq!(engine.viewport, [320, 240]);
    assert_eq!(engine.render_scale, 2);
    assert_eq!(engine.backing_dimensions(), [640, 480]);
    assert_eq!(engine.world.systems.number(84), 0); // logical 320x240 screen class untouched!
    assert_eq!(engine.world.systems.number(116), 320);
    assert_eq!(engine.world.systems.number(117), 240);
    assert_eq!(engine.world.systems.number(119), 2); // GamePro 0xa3e1b3 promotes 320x240 base_draw_scale to 2
    assert_eq!(engine.game_identity, "SyntheticQuest");
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);
    assert_eq!(engine.audio.active_bgm_path(), Some("BGM/town.ogg"));
}

fn assert_synthetic_intro_reveal(
    engine: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
) {
    // 2. Tick 1: autorun intro runs 106 (silent), 1000 (Compat warning), sets S[0]="Hero", opens 101 Message!
    let out1 = engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();
    assert!(
        out1.audio_commands
            .iter()
            .any(|c| matches!(c, AudioCommand::StartVoice { bus: AudioBus::Bgm, path, .. } if path == "BGM/town.ogg"))
    );
    assert!(out1.diagnostics.iter().any(|d| {
        d.severity == DiagnosticSeverity::Warning && d.code == "OPTIONAL_EXTERNAL_OPCODE"
    }));
    // Built-in 101 Message overlay renders 9-slice window quads + DynamicText quad + text overlay!
    // Authentic GamePro defaults: Sys[9]=120 (4 units/tick), Sys[10]=1 (opens window frame 0,
    // starts revealing frame 1), Sys[11]=1_000_000 (150 text pictures only), Sys[14]=1.
    assert_eq!(engine.world.systems.number(9), 120);
    assert_eq!(engine.world.systems.number(10), 1);
    assert_eq!(engine.world.systems.number(11), 1_000_000);
    assert_eq!(engine.world.systems.number(14), 1);
    assert_eq!(out1.render_scene.text_overlays.len(), 1);
    assert_eq!(
        out1.render_scene.text_overlays[0].picture_id,
        MESSAGE_OVERLAY_PICTURE_ID
    );
    assert_eq!(out1.render_scene.text_overlays[0].text, "");
    assert!(out1.render_scene.quads.iter().any(|q| {
        matches!(q.texture, TextureRef::ImagePath(ref p) if p == "Picture/window_skin.png")
            && matches!(q.layer, RenderLayer::UiPicture(_))
    }));
    assert!(out1.render_scene.quads.iter().any(|q| {
        matches!(
            q.texture,
            TextureRef::DynamicText {
                picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                ..
            }
        )
    }));

    // Step progressive reveal (4 units/tick -> 5 ticks to finish 14-char "Welcome, Hero!").
    // Because `101` is immediately followed by `102`, completing reveal attaches `101` to `102`
    // simultaneously (`Sys[12] == 1 && Sys[20] == 0`) with BOTH the message AND choice overlays visible!
    let out1_mid = engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();
    assert_eq!(out1_mid.render_scene.text_overlays[0].text, "Welc");
    let mut out2 = out1_mid;
    for _ in 0..4 {
        out2 = engine
            .step_tick(&InputState::default(), assets, saves)
            .unwrap();
    }
    assert!(engine.vm.active_message().is_some());
    assert!(engine.vm.active_choice().is_some());
    assert_eq!(out2.render_scene.text_overlays.len(), 3);
    assert_eq!(
        out2.render_scene.text_overlays[0].picture_id,
        MESSAGE_OVERLAY_PICTURE_ID
    );
    assert_eq!(out2.render_scene.text_overlays[0].text, "Welcome, Hero!");
    assert_eq!(
        out2.render_scene.text_overlays[1].picture_id,
        CHOICE_OVERLAY_PICTURE_ID_BASE
    );
    assert_eq!(out2.render_scene.text_overlays[1].text, "Enter Dungeon");
    assert_eq!(out2.render_scene.text_overlays[2].text, "Stay");
    // Cursor highlight quad present on UiPicture(900_109)
    assert!(out2.render_scene.quads.iter().any(|q| {
        q.layer == RenderLayer::UiPicture(900_109) && q.texture == TextureRef::SolidWhite
    }));
}

fn walk_and_transfer_to_dungeon(
    engine: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
) {
    // 4. Navigate down -> up, confirm "Enter Dungeon" -> V[1] = 1, intro switches to Page 1!
    engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();
    engine.step_tick(&dir_input(2), assets, saves).unwrap();
    assert_eq!(engine.vm.active_choice().unwrap().cursor, 1);
    engine.step_tick(&dir_input(8), assets, saves).unwrap();
    assert_eq!(engine.vm.active_choice().unwrap().cursor, 0);
    engine.step_tick(&confirm_input(), assets, saves).unwrap();
    assert!(engine.vm.active_choice().is_none());
    assert_eq!(engine.world.globals.number(1), 1);
    assert_eq!(
        engine.scene.as_ref().unwrap().actor(0).unwrap().active_page,
        Some(1)
    );

    // 5. Release confirm and walk player right from (1, 2) -> (2, 2) facing right (toward Gatekeeper at (3, 2))
    engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();
    for _ in 0..20 {
        engine.step_tick(&dir_input(6), assets, saves).unwrap();
        if engine.scene.as_ref().unwrap().player.position == [4, 4]
            && engine.scene.as_ref().unwrap().player.step.is_none()
        {
            break;
        }
    }
    assert_eq!(engine.scene.as_ref().unwrap().player.position, [4, 4]);
    assert_eq!(engine.scene.as_ref().unwrap().player.direction, 6);

    // 6. Press confirm -> triggers Gatekeeper NPC -> sets V[42]=777, S[5]="Dungeon Gate", executes 130 MapTransfer to Map 1!
    let transfer_out = engine.step_tick(&confirm_input(), assets, saves).unwrap();
    assert_eq!(transfer_out.active_map_id, Some(1));
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 1);
    assert_eq!(engine.scene.as_ref().unwrap().player.position, [4, 4]);
    assert_eq!(engine.world.globals.number(42), 777);
    assert_eq!(engine.world.globals.string(5), "Dungeon Gate");
    assert_eq!(engine.audio.active_bgm_path(), Some("BGM/dungeon.ogg"));
    assert!(transfer_out.audio_commands.iter().any(|c| {
        matches!(c, AudioCommand::StartVoice { bus: AudioBus::Bgm, path, .. } if path == "BGM/dungeon.ogg")
    }));
}

fn save_inspect_and_restore_slot1(
    engine: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
    cfg: EngineConfig,
) {
    // 7. On Map 1, face right toward SaveShrine at (3, 2), release confirm, press confirm -> runs Common 0 ("SaveAndInspect"):
    //    - Tick A: 220 Save Slot 1 commits snapshot (with V[42]=777, S[5]="Dungeon Gate", PC after 220!)
    //    - Tick B: resumes after 220, sets live V[42]=111, runs 221 read slot 1 -> V[80]=777 / S[80]="Dungeon Gate",
    //              then runs 222 patching slot 1 V[42]=888!
    engine.scene.as_mut().unwrap().player.direction = 6;
    engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();
    engine.step_tick(&confirm_input(), assets, saves).unwrap();
    engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();

    assert_eq!(engine.world.globals.number(42), 111); // live value changed post-save
    assert_eq!(engine.world.globals.number(82), 1); // 221 Sys[24] (`9_000_024`) detects existing slot 1!
    assert_eq!(engine.world.globals.number(83), 0); // 221 Sys[24] (`9_000_024`) reports 0 for empty slot 9!
    assert_eq!(engine.world.globals.number(80), 777); // 221 saw pre-mutation saved value!
    assert_eq!(engine.world.globals.string(80), "Dungeon Gate");

    // Inspect slot 1 header directly via save::inspect_slot_header
    let header = inspect_slot_header(saves, &SaveSlotRef::Numbered(1), "SyntheticQuest")
        .unwrap()
        .unwrap();
    assert_eq!(header.map_id, 1);
    assert_eq!(header.player_tile, [2, 2]);

    // 8. Boot a BRAND-NEW WolfEngine from scratch (starts on Map 0 with V[42]=0) and restore Slot 1!
    let mut restored = WolfEngine::boot(assets, saves, cfg).unwrap();
    assert_eq!(restored.scene.as_ref().unwrap().map_id, 0);
    assert_eq!(restored.world.globals.number(42), 0);

    restored
        .load_from_save_slot(saves, &SaveSlotRef::Numbered(1))
        .unwrap();
    assert_eq!(restored.scene.as_ref().unwrap().map_id, 1);
    assert_eq!(restored.scene.as_ref().unwrap().player.position, [4, 4]);
    // Reflects the 222 cross-slot patch (888)!
    assert_eq!(restored.world.globals.number(42), 888);
    assert_eq!(restored.world.globals.string(5), "Dungeon Gate");
    assert_eq!(restored.audio.active_bgm_path(), Some("BGM/dungeon.ogg"));

    // Stepping restored engine enters clean idle map gameplay per official WOLF `220` Load
    // semantics (SaveShrine's `Common 0` fiber is cleared rather than re-running post-220 menu code!),
    // resets Sys[12]=0 / Sys[13]=0 / Sys[20]=-1, AND emits audio sync commands (StopVoice old town
    // BGM + StartVoice restored dungeon BGM)!
    assert!(!restored.vm.is_main_active());
    assert_eq!(restored.world.systems.number(12), 0);
    assert_eq!(restored.world.systems.number(13), 0);
    assert_eq!(restored.world.systems.number(20), -1);
    let post_restore = restored
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();
    assert_eq!(post_restore.active_map_id, Some(1));
    assert_eq!(restored.world.globals.number(80), 0); // SaveShrine post-220 tail did NOT re-run!
    assert!(!post_restore.exit_requested);
    assert!(
        post_restore
            .audio_commands
            .iter()
            .any(|c| matches!(c, AudioCommand::StopVoice { .. }))
    );
    assert!(post_restore.audio_commands.iter().any(|c| {
        matches!(c, AudioCommand::StartVoice { bus: AudioBus::Bgm, path, .. } if path == "BGM/dungeon.ogg")
    }));
}

fn verify_script_load_slot1(assets: &mut MemoryAssets, saves: &mut InMemorySaveStore) {
    // 9. Also verify script-driven `220` Load (`args = [1, 1]`) restores from a freshly booted engine!
    let mut script_load_engine = WolfEngine::boot(assets, saves, EngineConfig::default()).unwrap();
    script_load_engine.library.register_program(
        wolf_core::vm::ProgramId::Named("load_slot_1".into()),
        "load_slot_1",
        vec![wolf_data::RawCommand {
            span: wolf_data::Span::new(0, 0),
            opcode: 220,
            args: vec![1, 1],
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        }],
    );
    script_load_engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::Main,
            wolf_core::vm::ProgramId::Named("load_slot_1".into()),
            wolf_core::world::VarContext::default(),
            &script_load_engine.library,
        )
        .unwrap();
    let loaded_out = script_load_engine
        .step_tick(&InputState::default(), assets, saves)
        .unwrap();
    assert_eq!(loaded_out.active_map_id, Some(1));
    assert_eq!(script_load_engine.world.globals.number(42), 888);
    assert_eq!(script_load_engine.world.globals.string(5), "Dungeon Gate");
}

#[test]
fn fallback_ui_panel_and_exit_175_request() {
    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    // No window skin configured -> falls back cleanly to translucent SolidWhite panel + border quads
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    let mut out = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    for _ in 0..5 {
        out = engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .unwrap();
    }
    assert_eq!(out.render_scene.text_overlays[0].text, "Welcome, Hero!");
    // Fallback box + 4 border quads use SolidWhite on UiPicture(900_000..=900_004)
    assert!(out.render_scene.quads.iter().any(|q| {
        q.layer == RenderLayer::UiPicture(900_000) && q.texture == TextureRef::SolidWhite
    }));

    // Spawn Common 1 ("QuitGame") executing opcode 175 -> exit_requested becomes true!
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::ParallelCommon { common_id: 1 },
            wolf_core::vm::ProgramId::Common(1),
            wolf_core::world::VarContext {
                map_id: Some(0),
                event_id: None,
                common_event: Some(1),
            },
            &engine.library,
        )
        .unwrap();
    let quit_out = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(quit_out.exit_requested);
}

#[test]
fn save_tick_audio_does_not_leak_and_restore_voice_ids_stay_monotonic() {
    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Drain initial boot BGM command
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();

    // Register program that plays SE row 0 (140) and IMMEDIATELY executes 220 Save slot 3 on the same tick!
    engine.library.register_program(
        wolf_core::vm::ProgramId::Named("se_then_save".into()),
        "se_then_save",
        vec![
            wolf_data::RawCommand {
                span: wolf_data::Span::new(0, 0),
                opcode: 140,
                args: vec![0x20, 0, 0, 0, 0, 0, 0], // SE row 0 ("SE/ok.wav")
                indent: 0,
                strings: vec![],
                terminator: 0,
                movement: None,
                extension: None,
            },
            wolf_data::RawCommand {
                span: wolf_data::Span::new(0, 0),
                opcode: 220,
                args: vec![0, 3], // Save slot 3
                indent: 0,
                strings: vec![],
                terminator: 0,
                movement: None,
                extension: None,
            },
        ],
    );
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::ParallelCommon { common_id: 99 },
            wolf_core::vm::ProgramId::Named("se_then_save".into()),
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();

    // Save tick: live tick emits the SE StartVoice, while snapshot audio must NOT keep that queued SE!
    let save_tick_out = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(save_tick_out.audio_commands.iter().any(|c| {
        matches!(c, AudioCommand::StartVoice { bus: AudioBus::Se, path, .. } if path == "SE/ok.wav")
    }));

    // Advance live engine with several extra voices so its voice_id counter is strictly higher than the saved one
    for _ in 0..5 {
        engine.audio.play_route_se(&engine.world, 0).unwrap();
    }
    let pre_restore_max_id = engine
        .audio
        .drain_commands()
        .iter()
        .filter_map(|c| match c {
            AudioCommand::StartVoice { voice_id, .. } => Some(*voice_id),
            _ => None,
        })
        .max()
        .unwrap();
    assert!(pre_restore_max_id >= 5);

    // Restore slot 3 onto the already-running engine
    engine
        .load_from_save_slot(&saves, &SaveSlotRef::Numbered(3))
        .unwrap();
    let restore_out = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();

    // Verify ZERO leaked save-tick SE commands on restore!
    assert!(!restore_out.audio_commands.iter().any(|c| {
        matches!(
            c,
            AudioCommand::StartVoice {
                bus: AudioBus::Se,
                ..
            }
        )
    }));
    // Verify StopVoice precedes fresh StartVoice and restored BGM voice_id > pre_restore_max_id (monotonic, no collision!)
    let first_stop = restore_out
        .audio_commands
        .iter()
        .position(|c| matches!(c, AudioCommand::StopVoice { .. }))
        .expect("restore must stop previous voices");
    let first_start = restore_out
        .audio_commands
        .iter()
        .position(|c| {
            matches!(
                c,
                AudioCommand::StartVoice {
                    bus: AudioBus::Bgm,
                    ..
                }
            )
        })
        .expect("restore must restart active BGM");
    assert!(first_stop < first_start);
    let restored_bgm_id = engine.audio.active_bgm_voice_id().unwrap();
    assert!(
        restored_bgm_id > pre_restore_max_id,
        "restored voice_id {restored_bgm_id} must exceed previous max {pre_restore_max_id}"
    );
}

#[test]
fn boot_unprotects_v2_stride_and_guidelines_notice_basic_data() {
    fn encrypt_v2_stride(buf: &mut [u8], seeds: [u8; 3], seed_indices: [usize; 3]) {
        // Mirror wolf-vfs MsvcRng stride XOR (reversible since XOR is involutive)
        const INTERVALS: [usize; 3] = [1, 2, 5];
        for (i, &seed) in seeds.iter().enumerate() {
            buf[seed_indices[i]] = seed;
        }
        // Change byte 1 away from b'W' so unprotect_basic_data recognizes it as v2-obfuscated
        buf[1] = 0x11;
        for (&seed, &step) in seeds.iter().zip(&INTERVALS) {
            let mut state = u32::from(seed);
            let mut j = 10;
            while j < buf.len() {
                state = state.wrapping_mul(214_013).wrapping_add(2_531_011);
                let byte = (((state >> 16) & 0x7FFF) >> 12) as u8;
                buf[j] ^= byte;
                j += step;
            }
        }
    }

    let mut assets = MemoryAssets::synthetic_game();

    // Build legacy WOLF 2.x (non-UTF-8 byte 9 = 0x00) Game.dat, obfuscate with v2 stride XOR,
    // and prepend the 62-byte ENCRYPTED_GUIDELINES_NOTICE!
    let mut plain_game = build_game_dat("LegacyProtected", 320, 240);
    plain_game[9] = 0x00; // WOLF 2.x header marker
    encrypt_v2_stride(&mut plain_game, [0x2A, 0x17, 0x53], [0, 8, 6]);
    let mut wrapped_game = wolf_vfs::ENCRYPTED_GUIDELINES_NOTICE.to_vec();
    wrapped_game.extend_from_slice(&plain_game);
    assets
        .files
        .insert("BasicData/Game.dat".into(), wrapped_game);

    // Also prepend ENCRYPTED_GUIDELINES_NOTICE to SysDatabase.dat
    let plain_sys = assets
        .files
        .get("BasicData/SysDatabase.dat")
        .unwrap()
        .clone();
    let mut wrapped_sys = wolf_vfs::ENCRYPTED_GUIDELINES_NOTICE.to_vec();
    wrapped_sys.extend_from_slice(&plain_sys);
    assets
        .files
        .insert("BasicData/SysDatabase.dat".into(), wrapped_sys);

    let mut saves = InMemorySaveStore::new();
    let engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    assert_eq!(engine.game_identity, "LegacyProtected");
    assert_eq!(engine.viewport, [320, 240]);
    assert_eq!(engine.render_scale, 2);
    assert_eq!(engine.backing_dimensions(), [640, 480]);
    assert_eq!(engine.world.systems.number(84), 0); // logical 320x240 screen class untouched!
    assert_eq!(engine.world.systems.number(116), 320);
    assert_eq!(engine.world.systems.number(117), 240);
    assert_eq!(engine.world.systems.number(119), 2); // GamePro 0xa3e1b3 promotes 320x240 base_draw_scale to 2
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);
}

#[test]
fn milestone2_e2e_2d_sheet_text_overlay_shapes_party_shake_tileset_return_to_title_and_missing_save()
 {
    use wolf_core::host::SaveStore;

    let mut assets = MemoryAssets::synthetic_game();
    // Register a 2D sprite sheet (96x64 -> 3x2 cells of 32x32)
    assets.dims.insert("Picture/sheet.png".into(), [96, 64]);

    // Build a custom Map0 autorun exercising Milestone 2 features end-to-end:
    // - 222 on absent slot 99 auto-creates SaveData99.sav cleanly (zero warning!), while
    //   220 Load on absent slot 98 emits a non-fatal SAVE_SLOT_MISSING warning (does NOT crash!)
    // - 150 2D 3x2 sheet picture 10 (cell 5)
    // - 150 variant 2 dynamic text picture 11 -> emits DynamicTextOverlay
    // - 150 <TRI-UP> procedural shape picture 12 -> emits FreeCorners SolidWhite quad
    // - 270 party follower slot 2 (-3)
    // - 280 screen shake
    // - 241 tileset swap (0 -> 0)
    // - 174 ReturnToTitle sets tick_out.return_to_title_requested
    let mut cmds = Vec::new();
    push_cmd(&mut cmds, 222, &[2_000_000, 99, 2_000_000, 0], 0, &[]);
    push_cmd(&mut cmds, 220, &[1, 98], 0, &[]);
    push_cmd(
        &mut cmds,
        150,
        &[0, 10, 0, 3, 2, 5, 255, 40, 50, 100, 0],
        0,
        &["Picture/sheet.png"],
    );
    push_cmd(
        &mut cmds,
        150,
        &[0x20, 11, 0, 1, 1, 1, 255, 20, 10, 100, 0],
        0,
        &[r"\c[2]\EStage 1"],
    );
    push_cmd(
        &mut cmds,
        150,
        &[0x30, 12, 0, 32, 32, 1, 255, 100, 100, 100, 0],
        0,
        &["<TRI-UP>"],
    );
    push_cmd(&mut cmds, 270, &[2, 2], 0, &["CharaChip/npc.png"]);
    push_cmd(&mut cmds, 280, &[0, 3, 2, 10], 0, &[]);
    push_cmd(&mut cmds, 241, &[0], 0, &[]);
    push_cmd(&mut cmds, 174, &[], 0, &[]);

    let m2_event = EventBuilder {
        id: 0,
        name: "M2Driver".into(),
        x: 0,
        y: 0,
        pages: vec![PageBuilder {
            graphic: String::new(),
            direction: 2,
            trigger: 1, // autorun
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 9,
            commands_bytes: cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map000.mps".into(),
        build_map_mps("M2Map", 6, 6, &[m2_event]),
    );

    let mut saves = InMemorySaveStore::new();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    // Sys[115..=118] initialized at boot
    assert_eq!(engine.world.systems.number(116), 320);
    assert_eq!(engine.world.systems.number(117), 240);

    // Tick 1 executes 222 (missing slot warning) and yields on 220 Load (missing slot warning)
    let out1 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        out1.diagnostics
            .iter()
            .any(|d| d.code == "SAVE_SLOT_MISSING")
    );

    // Tick 2 executes 150s + 270 + 280 + 241 + 174!
    let out2 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(out2.return_to_title_requested);
    assert!(engine.return_to_title_requested);
    assert_eq!(engine.pictures.picture_dimensions(10), Some([32, 32]));
    assert_eq!(out2.render_scene.text_overlays.len(), 1);
    assert_eq!(out2.render_scene.text_overlays[0].picture_id, 11);
    assert_eq!(out2.render_scene.text_overlays[0].text, "Stage 1");
    assert!(
        out2.render_scene
            .quads
            .iter()
            .any(|q| matches!(q.texture, TextureRef::SolidWhite))
    );
    assert_eq!(
        engine.scene.as_ref().unwrap().actor(-3).unwrap().graphic,
        "CharaChip/npc.png"
    );

    // Calling `reset_to_title` cleanly reboots to tick 0 while preserving `render_scale` & saves,
    // and sets `Sys[120] = 2` (reset via `[タイトル画面へ]`) while fresh boot sets `0`!
    assert_eq!(engine.world.systems.number(120), 0);
    assert_eq!(engine.world.systems.number(31), 60);
    assert_eq!(engine.world.systems.number(32), 60);
    assert_eq!(engine.world.systems.number(141), 0);
    // IDA `kalwud_exe/Game.exe` `sub_9CF060`/`sub_A25A20`: `Sys[28]` is the writable elapsed
    // frame counter (`(val + 1) % 10_000_000`), while `Sys[30]` is play-time milliseconds (`0..1999`).
    assert_eq!(engine.world.systems.number(28), engine.tick_count as i32);
    assert_eq!(
        engine.world.systems.number(30),
        ((engine.tick_count * 1000) / 60) as i32
    );
    assert_eq!(engine.world.systems.string(10), "CharaChip/hero.png");
    engine.set_render_scale(3);
    saves.write_named("Save/system.sav", b"persist").unwrap();
    engine.reset_to_title(&mut assets, &mut saves).unwrap();
    assert_eq!(engine.tick_count, 0);
    assert!(!engine.return_to_title_requested);
    assert_eq!(engine.world.systems.number(120), 2);
    assert_eq!(engine.render_scale, 3);
    assert_eq!(engine.pictures.picture_dimensions(10), None);
    assert_eq!(
        saves.read_named("Save/system.sav").unwrap().as_deref(),
        Some(b"persist".as_slice())
    );
    let mut mouse_inp = InputState::default();
    mouse_inp.pointer.position = [123.4, 87.6];
    let out_reboot = engine
        .step_tick(&mouse_inp, &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.tick_count, 1);
    assert!(!out_reboot.return_to_title_requested);
    assert_eq!(engine.world.systems.number(71), 123);
    assert_eq!(engine.world.systems.number(72), 88);
    assert_eq!(engine.world.systems.number(30), 16);
}

struct WideFontMetrics;

impl wolf_core::host::TextMetricsProvider for WideFontMetrics {
    fn measure_text(
        &mut self,
        text: &str,
        style: &wolf_core::host::TextMeasureStyle,
    ) -> Result<wolf_core::host::GlyphMetrics, HostError> {
        let adv: u32 = text
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    style.font_size * 2 / 3
                } else {
                    style.font_size
                }
            })
            .sum();
        Ok(wolf_core::host::GlyphMetrics {
            width: adv,
            height: style.font_size + 6,
            advance: adv as i32,
            line_height: style.font_size,
        })
    }

    fn measure_inline_image(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
        Ok([16, 16])
    }
}

#[test]
fn milestone3_e2e_real_text_metrics_rich_102_choice_alignment_and_zero_clipping() {
    use wolf_core::render_scene::{DynamicTextRunKind, QuadGeometry, RenderLayer};

    let mut assets = MemoryAssets::synthetic_game();
    // Map0 autorun:
    // 1. 150 variant-2 text picture 15: "\c[1]\E\f[24]新游戏"
    // 2. 102 Choice with empty option 0 + "\E\f[50]新游戏" + "设置" and offset `401 args=[2, 3, 4]`
    let mut cmds = Vec::new();
    push_cmd(
        &mut cmds,
        150,
        &[0x20, 15, 0, 1, 1, 1, 255, 20, 40, 100, 0],
        0,
        &[r"\c[1]\E\f[24]新游戏"],
    );
    push_cmd(&mut cmds, 102, &[0x03], 0, &["", r"\E\f[50]新游戏", "设置"]);
    push_cmd(&mut cmds, 401, &[2], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_077, 10, 0, 0x04 | 0x08], 1, &[]);
    push_cmd(&mut cmds, 401, &[3], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_077, 77, 0, 0x04 | 0x08], 1, &[]);
    push_cmd(&mut cmds, 401, &[4], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_077, 99, 0, 0x04 | 0x08], 1, &[]);
    push_cmd(&mut cmds, 499, &[], 0, &[]);

    let ev = EventBuilder {
        id: 0,
        name: "M3RichUi".into(),
        x: 0,
        y: 0,
        pages: vec![PageBuilder {
            graphic: String::new(),
            direction: 2,
            trigger: 1,
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 9,
            commands_bytes: cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map000.mps".into(),
        build_map_mps("M3Map", 6, 6, &[ev]),
    );

    let mut saves = InMemorySaveStore::new();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    let mut wide_metrics = WideFontMetrics;

    let out = engine
        .step_tick_with_metrics(
            &InputState::default(),
            &mut assets,
            &mut saves,
            Some(&mut wide_metrics),
        )
        .unwrap();

    // 1. Check 150 text picture 15: real WideFontMetrics (3 * 24 = 72w, 30h) + outline + margins -> zero clipping!
    let pic15 = out
        .render_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 15)
        .expect("pic 15 DynamicTextOverlay missing");
    assert_eq!(pic15.text, "新游戏");
    assert_eq!(pic15.font_size, 24);
    assert!(pic15.canvas_size[0] >= 72 + 4);
    assert!(pic15.canvas_size[1] >= 30 + 4);
    assert_eq!(pic15.runs.len(), 1);
    assert!(matches!(
        &pic15.runs[0].kind,
        DynamicTextRunKind::Text {
            text,
            font_size: 24,
            outline_width: 1,
            ..
        } if text == "新游戏"
    ));

    // 2. Check 102 Choice: empty option hidden, rich text parsed (no literal `\E\f[50]`), highlight bar wraps option 0!
    let choice0 = out
        .render_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == -900_100)
        .expect("choice option 0 missing");
    let choice1 = out
        .render_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == -900_101)
        .expect("choice option 1 missing");
    assert!(
        out.render_scene
            .text_overlays
            .iter()
            .all(|o| o.picture_id != -900_102)
    );
    assert_eq!(choice0.text, "新游戏");
    assert_eq!(choice0.font_size, 50);
    assert_eq!(choice1.text, "设置");
    assert!(matches!(
        &choice0.runs[0].kind,
        DynamicTextRunKind::Text {
            text,
            font_size: 50,
            outline_width: 1,
            ..
        } if text == "新游戏"
    ));

    let cursor_quad = out
        .render_scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_109))
        .expect("choice highlight cursor bar missing");
    let QuadGeometry::Rect {
        y: cursor_y,
        height: cursor_h,
        ..
    } = cursor_quad.geometry
    else {
        panic!("expected Rect geometry for highlight bar");
    };
    let run0 = &choice0.runs[0];
    let text_top = choice0.rect[1] + run0.y as f32;
    let text_bottom = text_top + run0.height as f32;
    assert!(
        cursor_y <= text_top && text_bottom <= cursor_y + cursor_h + 0.5,
        "cursor bar [{cursor_y}..{}] must enclose choice0 glyphs [{text_top}, {text_bottom}]",
        cursor_y + cursor_h,
    );

    // 3. Confirming option 0 ("新游戏") jumps to `401 [3]` branch setting V[77] = 77!
    let mut confirm = InputState::default();
    confirm.logical.buttons = 1;
    engine
        .step_tick_with_metrics(&confirm, &mut assets, &mut saves, Some(&mut wide_metrics))
        .unwrap();
    assert_eq!(engine.world.globals.number(77), 77);
}

#[test]
fn engine_completes_consecutive_and_gated_162_transitions() {
    use wolf_core::vm::ProgramId;
    use wolf_data::command::RawCommand;

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut engine = WolfEngine::boot(
        &mut assets,
        &mut saves,
        EngineConfig {
            execution_mode: ExecutionMode::Compat,
            ..EngineConfig::default()
        },
    )
    .unwrap();

    // Register a custom program performing:
    //   1) `160 [-1, 1]` + `162` (1-tick fade, ungated)
    //   2) `121 V[50] = 1`
    //   3) `160 [-1, 0x10000 | 3]` + `162` (3-tick fade, gated with `0x10000`)
    //   4) `121 V[50] = 2` (must wait until gated transition completes)
    //   5) `160 [-1, 1]` + `162` (third consecutive transition — must NOT deadlock!)
    //   6) `121 V[50] = 3`
    let mk = |opcode: u32, args: Vec<i32>| RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: Vec::new(),
        terminator: 0,
        movement: None,
        extension: None,
    };
    let cmds = vec![
        mk(160, vec![-1, 1]),
        mk(162, vec![]),
        mk(121, vec![2_000_050, 1, 0, 0]),
        mk(160, vec![-1, 0x10000 | 3]),
        mk(162, vec![]),
        mk(121, vec![2_000_050, 2, 0, 0]),
        mk(160, vec![-1, 1]),
        mk(162, vec![]),
        mk(121, vec![2_000_050, 3, 0, 0]),
    ];
    let prog_id = ProgramId::Common(900);
    engine
        .library
        .register_program(prog_id.clone(), "trans_test", cmds);
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::ParallelCommon { common_id: 900 },
            prog_id,
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();

    let empty = InputState::default();
    // Tick 1: first `162` (duration 1) starts, sets V[50]=1, hits second `162` which retries
    // until tick 1 finishes the first transition via `complete_transition_frame()`.
    let _out1 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(50), 1);
    assert!(!engine.pictures.transition_active());

    // Tick 2: second `162` (gated, duration 3) starts and sets `vm_blocked() == true`!
    let out2 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(50), 1);
    assert!(out2.render_scene.transition.is_some());
    assert!(engine.pictures.vm_blocked());

    // Tick 3: still blocked while gated transition draws (`draw_timer` = 0 -> visible, still active)
    let out3 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(50), 1);
    assert!(out3.render_scene.transition.is_some());
    assert!(engine.pictures.vm_blocked());

    // Tick 4: gated transition reaches `draw_timer < 0` and clears `active`/`vm_blocked` after emit
    let out4 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(50), 1);
    assert!(out4.render_scene.transition.is_none());
    assert!(!engine.pictures.vm_blocked());

    // Tick 5: VM resumes, sets V[50] = 2, runs third `162` cleanly (zero deadlock!), sets V[50] = 3
    let _out5 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(50), 3);
    assert!(!engine.pictures.transition_active());
}

#[test]
fn engine_maintains_sys28_elapsed_ms_sys29_playtime_sys111_focus_and_sys25_slot() {
    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut engine = WolfEngine::boot(
        &mut assets,
        &mut saves,
        EngineConfig {
            execution_mode: ExecutionMode::Compat,
            ..EngineConfig::default()
        },
    )
    .unwrap();

    // Boot defaults: focused window (`Sys[111] == 1`), no saved slot yet (`Sys[25] == -1`),
    // screen size class `Sys[84]` matches IDA `sub_9D08D0 case 84` (`320x240` -> `0`,
    // `640x480` -> `1`, `800x600` -> `2`, custom resolutions -> `-1`).
    assert_eq!(engine.world.systems.number(84), 0);
    assert_eq!(engine.world.systems.number(111), 1);
    assert_eq!(engine.world.systems.number(25), -1);
    assert_eq!(engine.world.systems.number(28), 0);

    for ((w, h), expected_sys84) in [
        ((640i16, 480i16), 1),
        ((800, 600), 2),
        ((1024, 576), -1),
        ((1280, 720), -1),
    ] {
        let mut res_assets = MemoryAssets::synthetic_game();
        res_assets.files.insert(
            "BasicData/Game.dat".into(),
            build_game_dat("ResCheck", w, h),
        );
        let mut res_saves = InMemorySaveStore::new();
        let res_eng =
            WolfEngine::boot(&mut res_assets, &mut res_saves, EngineConfig::default()).unwrap();
        assert_eq!(res_eng.world.systems.number(84), expected_sys84, "{w}x{h}");
    }

    let active = InputState::default();
    engine.step_tick(&active, &mut assets, &mut saves).unwrap();
    // IDA `kalwud_exe/Game.exe` `sub_A25A20`: `Sys[28]` is elapsed frames (`(val + 1) % 10_000_000`),
    // while `Sys[30]` is play-time milliseconds.
    assert_eq!(engine.world.systems.number(28), 1);
    assert_eq!(engine.world.systems.number(30), 16);
    assert_eq!(engine.world.systems.number(111), 1);

    let blocked = InputState {
        blocked: true,
        ..InputState::default()
    };
    engine.step_tick(&blocked, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.systems.number(28), 2);
    assert_eq!(engine.world.systems.number(30), 33);
    assert_eq!(engine.world.systems.number(111), 0);

    for _ in 0..58 {
        engine.step_tick(&active, &mut assets, &mut saves).unwrap();
    }
    // At tick 60: Sys[28] == 60 frames, Sys[29] == 1 s, Sys[30] == 1000 ms, Sys[111] == 1
    assert_eq!(engine.world.systems.number(28), 60);
    assert_eq!(engine.world.systems.number(29), 1);
    assert_eq!(engine.world.systems.number(30), 1000);
    assert_eq!(engine.world.systems.number(111), 1);

    // Writable `Sys[28]` increments in place from script-written values (e.g. PEDESTAL Remake).
    engine.world.write_system_number(28, 500).unwrap();
    engine.step_tick(&active, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.systems.number(28), 501);
}
