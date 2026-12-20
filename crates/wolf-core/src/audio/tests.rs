use super::*;
use crate::arithmetic::DatabaseKind;
use crate::world::VarContext;
use wolf_data::{Database, DatabaseRow, DatabaseType, RawCommand, Span, TextEncoding, WolfString};

fn ws(s: &str) -> WolfString {
    WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    }
}

fn sample_world_with_sys_audio() -> WorldState {
    let mut world = WorldState::new();
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            // Type 0: Map settings (fields: 0=name, 1=bgm_row, 2=bgs_row, 3=unused, 4=unused, 5=bgm_file, 6=bgs_file)
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002, 1003, 2001, 2002],
                rows: vec![
                    // Map 0: BGM row 0, BGS keep (-2)
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![0, -2, 0, 0],
                        strings: vec![ws("Town"), ws(""), ws("")],
                    },
                    // Map 1: BGM explicit (-3), BGS stop (-1)
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![-3, -1, 0, 0],
                        strings: vec![ws("Cave"), ws("BGM/cave.ogg"), ws("")],
                    },
                ],
            },
            // Type 1: BGM list (0=path, 1=vol, 2=pitch, 3=loop_start_ms)
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![80, 100, 1500],
                        strings: vec![ws("BGM/town.ogg")],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![100, 105, 0],
                        strings: vec![ws("BGM/battle.ogg")],
                    },
                ],
            },
            // Type 2: BGS list
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![60, 100, 0],
                    strings: vec![ws("BGS/rain.ogg")],
                }],
            },
            // Type 3: SE list
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![90, 100, 0],
                    strings: vec![ws("SE/click.wav")],
                }],
            },
        ],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    world
}

#[test]
fn audio_fade_uses_duration_plus_one_and_retarget_preserves_from() {
    let mut fade = AudioFade::new(0, 100, 3);
    assert_eq!(fade.total, 4);
    assert_eq!(fade.remaining, 4);
    let samples: Vec<i32> = (0..5).map(|_| fade.tick()).collect();
    assert_eq!(samples, vec![0, 25, 50, 75, 100]);
    assert!(fade.is_done());

    // Retarget after completion sets 1-tick step while keeping `from`
    fade.retarget(40);
    assert!(!fade.is_done());
    assert_eq!(fade.from, 0);
    assert_eq!(fade.tick(), 40);
    assert!(fade.is_done());
}

#[test]
fn bgm_retiring_slot_reuse_and_crossfade() {
    let world = sample_world_with_sys_audio();
    let mut audio = AudioController::new();
    let ctx = VarContext::default();

    // Play BGM row 0 immediately (duration 0)
    let play0 = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&play0, &world, ctx).unwrap();
    let id0 = audio.active_bgm_voice_id().unwrap();
    assert_eq!(audio.active_bgm_path(), Some("BGM/town.ogg"));
    let cmds = audio.drain_commands();
    assert!(matches!(
        cmds.as_slice(),
        [AudioCommand::StartVoice {
            voice_id,
            bus: AudioBus::Bgm,
            loop_start_ms: 1500,
            looping: true,
            ..
        }] if *voice_id == id0
    ));

    // Crossfade to BGM row 1 over 4 ticks -> row 0 enters retiring slot
    let play1 = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![1 << 8, 4, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&play1, &world, ctx).unwrap();
    assert_eq!(audio.retiring_bgm_voice_id(), Some(id0));
    let id1 = audio.active_bgm_voice_id().unwrap();
    assert_ne!(id0, id1);
    audio.drain_commands();

    // Advance 1 tick, then immediately switch back to row 0 -> reuses retiring voice id0!
    audio.tick().unwrap();
    let play0_fade = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0, 4, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&play0_fade, &world, ctx).unwrap();
    assert_eq!(audio.active_bgm_voice_id(), Some(id0));
    assert_eq!(audio.retiring_bgm_voice_id(), Some(id1));

    // Advance until retiring voice finishes and emits StopVoice(id1)
    for _ in 0..8 {
        audio.tick().unwrap();
    }
    assert_eq!(audio.retiring_bgm_voice_id(), None);
    assert!(
        audio
            .drain_commands()
            .iter()
            .any(|c| matches!(c, AudioCommand::StopVoice { voice_id } if *voice_id == id1))
    );
}

#[test]
fn se_groups_delayed_se_and_map_audio_policy() {
    let world = sample_world_with_sys_audio();
    let mut audio = AudioController::new();
    let ctx = VarContext::default();

    // Group 0 same-path replaces previous voice; group 1 stacks independently
    let se_g0 = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x20, 0, 0, 0, 0, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&se_g0, &world, ctx).unwrap();
    audio.execute_command(&se_g0, &world, ctx).unwrap();
    let cmds = audio.drain_commands();
    assert_eq!(
        cmds.iter()
            .filter(|c| matches!(c, AudioCommand::StopVoice { .. }))
            .count(),
        1
    );

    // Delayed SE (duration = 2): ticks 0,1 decrement; tick 2 fires!
    let se_delayed = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x20, 2, 0, 0, 0, 0, 3],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&se_delayed, &world, ctx).unwrap();
    assert!(audio.drain_commands().is_empty());
    audio.tick().unwrap();
    assert!(audio.drain_commands().is_empty());
    audio.tick().unwrap();
    assert!(audio.drain_commands().is_empty());
    audio.tick().unwrap();
    assert!(audio.drain_commands().iter().any(|c| matches!(
        c,
        AudioCommand::StartVoice {
            bus: AudioBus::Se,
            ..
        }
    )));

    // Map audio: Map 0 starts BGM/town.ogg, leaves BGS alone (-2)
    audio.apply_map_audio(&world, 0).unwrap();
    assert_eq!(audio.active_bgm_path(), Some("BGM/town.ogg"));

    // Start a BGS first, then switch to Map 1 (explicit BGM/cave.ogg, BGS stop -1)
    let bgs_play = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x10, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&bgs_play, &world, ctx).unwrap();
    assert_eq!(audio.active_bgs_path(0), Some("BGS/rain.ogg"));

    audio.apply_map_audio(&world, 1).unwrap();
    assert_eq!(audio.active_bgm_path(), Some("BGM/cave.ogg"));
    assert_eq!(audio.active_bgs_path(0), None);
    // Round-trip JSON serialization determinism
    let json = serde_json::to_string(&audio).unwrap();
    let restored: AudioController = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, audio);
}

#[test]
fn stop_and_fadeout_140_sign_extended_0x0f000000_source() {
    let world = sample_world_with_sys_audio();
    let mut audio = AudioController::new();
    let ctx = VarContext::default();

    // Start BGM (row 0), BGS (row 0, ch 0), and SE (row 0, group 2)
    for (flags, args) in [
        (0x00, vec![0x00, 0, 0]),
        (0x10, vec![0x10, 0, 0]),
        (0x20, vec![0x20, 0, 0, 0, 0, 0, 2]),
    ] {
        let cmd = RawCommand {
            span: Span::new(0, 0),
            opcode: 140,
            args,
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        };
        assert_eq!(cmd.args[0], flags);
        audio.execute_command(&cmd, &world, ctx).unwrap();
    }
    assert_eq!(audio.active_bgm_path(), Some("BGM/town.ogg"));
    assert_eq!(audio.active_bgs_path(0), Some("BGS/rain.ogg"));
    let _ = audio.drain_commands();

    // WOLF stop/fade-out BGM encoded as signed `(-1 << 8) | 0x00` (`0xFFFF_FF00`) with fade duration 2
    let bgm_fade_stop = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![(-1i32) << 8, 2, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&bgm_fade_stop, &world, ctx).unwrap();
    assert_eq!(audio.active_bgm_path(), None);
    // Retiring voice fades out (`duration = 2` -> `total = 3` -> 4 ticks to `-1`) and emits StopVoice
    for _ in 0..4 {
        audio.tick().unwrap();
    }
    let cmds = audio.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AudioCommand::StopVoice { .. }))
    );

    // WOLF stop BGS encoded as `0x0FFF_FF10` (28-bit variant, immediate stop)
    let bgs_stop = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x0FFF_FF10_u32 as i32, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&bgs_stop, &world, ctx).unwrap();
    assert_eq!(audio.active_bgs_path(0), None);
    assert!(
        audio
            .drain_commands()
            .iter()
            .any(|c| matches!(c, AudioCommand::StopVoice { .. }))
    );

    // WOLF stop SE group 2 encoded as `(-1 << 8) | 0x20` (`0xFFFF_FF20`)
    let se_stop = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![((-1i32) << 8) | 0x20, 0, 0, 0, 0, 0, 2],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&se_stop, &world, ctx).unwrap();
    assert!(
        audio
            .drain_commands()
            .iter()
            .any(|c| matches!(c, AudioCommand::StopVoice { .. }))
    );

    // Truly unknown source nibble (e.g. `0x0500_0000`) is still rejected
    let bad_src = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x0500_0000, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    assert!(matches!(
        audio.execute_command(&bad_src, &world, ctx),
        Err(AudioError::Unsupported(_))
    ));
}

#[test]
fn db_audio_140_clamps_volume_above_100_and_defaults_zero_pitch() {
    let mut world = WorldState::new();
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000],
                rows: vec![],
            },
            // Type 1: BGM list with vol=130 (> 100) and pitch=0 (default 100%)
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![130, 0, 0],
                    strings: vec![ws("BGM/loud.ogg")],
                }],
            },
        ],
        terminator: 0xC4,
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    let mut audio = AudioController::new();
    let play = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x00, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio
        .execute_command(&play, &world, VarContext::default())
        .unwrap();
    let cmds = audio.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AudioCommand::StartVoice {
            bus: AudioBus::Bgm,
            gain: 256,
            pitch: 100,
            ..
        }
    )));
}

#[test]
fn variable_audio_140_negative_and_oob_db_rows_are_silent_noops_without_stopping_bus() {
    let mut world = sample_world_with_sys_audio();
    let mut audio = AudioController::new();
    let ctx = VarContext::default();

    // Start a real SE (row 0) first so we can prove `-2` & OOB rows do NOT stop active voices.
    let play_se = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x0100_0020, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    audio.execute_command(&play_se, &world, ctx).unwrap();
    assert_eq!(audio.drain_commands().len(), 1);

    // Variable-selected `-2` (unvoiced dialogue line) -> silent no-op, zero commands emitted
    world.globals.set_number(12, -2);
    let unvoiced = RawCommand {
        args: vec![0x0100_0020, 1, 2_000_012, 0],
        ..play_se.clone()
    };
    audio.execute_command(&unvoiced, &world, ctx).unwrap();
    assert!(audio.drain_commands().is_empty());

    // Variable-selected out-of-range DB row `999` -> silent no-op, zero commands emitted
    world.globals.set_number(12, 999);
    audio.execute_command(&unvoiced, &world, ctx).unwrap();
    assert!(audio.drain_commands().is_empty());

    // Variable-selected `-1` STILL acts as explicit stop!
    world.globals.set_number(12, -1);
    let stop_se = RawCommand {
        args: vec![0x0100_0020, 0, 2_000_012, 0],
        ..play_se
    };
    audio.execute_command(&stop_se, &world, ctx).unwrap();
    assert!(
        audio
            .drain_commands()
            .iter()
            .any(|c| matches!(c, AudioCommand::StopVoice { .. }))
    );
}

#[test]
fn wave2_audio_queries_elapsed_ms_world_sync_and_legacy_voice_serde() {
    let mut world = sample_world_with_sys_audio();
    let mut audio = AudioController::new();
    let ctx = VarContext::default();

    // Initially silent: row = -1, ms = 0, Sys[95/96] = 100, SysS[33/34] = ""
    assert_eq!(audio.active_bgm_row(), -1);
    assert_eq!(audio.active_bgs_row(), -1);
    assert_eq!(audio.active_bgm_position_ms(), 0);
    assert_eq!(audio.active_bgs_position_ms(), 0);
    audio.sync_to_world(&mut world);
    assert_eq!(world.systems.number(95), 100);
    assert_eq!(world.systems.number(96), 100);
    assert_eq!(world.systems.string(33), "");
    assert_eq!(world.systems.string(34), "");

    // Play BGM SysDB row 0 (`BGM/town.ogg`, vol=80, pitch=100) + BGS SysDB row 0 (`BGS/rain.ogg`)
    let play_bgm = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x0100_0000, 0, 0, 1000], // seek_ms = 1000
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let play_bgs = RawCommand {
        args: vec![0x0100_0010, 0, 0, 0],
        ..play_bgm.clone()
    };
    audio.execute_command(&play_bgm, &world, ctx).unwrap();
    audio.execute_command(&play_bgs, &world, ctx).unwrap();
    for _ in 0..60 {
        audio.tick().unwrap();
    }
    assert_eq!(audio.active_bgm_row(), 0);
    assert_eq!(audio.active_bgs_row(), 0);
    assert_eq!(audio.active_bgm_position_ms(), 2000);
    assert_eq!(audio.active_bgs_position_ms(), 1000);
    audio.sync_to_world(&mut world);
    assert_eq!(world.systems.number(95), 80);
    assert_eq!(world.systems.number(96), 100);
    assert_eq!(world.systems.string(33), "BGM/town.ogg");
    assert_eq!(world.systems.string(34), "BGS/rain.ogg");

    // Checkpoint backward-compatibility (`#316`): legacy AudioController JSON missing `elapsed_ticks`
    let json = serde_json::to_string(&audio).unwrap();
    let legacy_json = json.replace(r#","elapsed_ticks":60"#, "");
    assert!(!legacy_json.contains("elapsed_ticks"));
    let restored: AudioController = serde_json::from_str(&legacy_json).unwrap();
    assert_eq!(restored.active_bgm_row(), 0);
    assert_eq!(restored.active_bgm_position_ms(), 1000); // seek_ms + 0 elapsed ticks
}

#[test]
fn wave9_opcode_140_action3_releases_all_preloaded_and_supports_legacy_serde() {
    let world = sample_world_with_sys_audio();
    let mut audio = AudioController::new();
    let ctx = VarContext::default();

    // Action 1: Preload BGM row 0 and SE file path.
    let preload_bgm = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x0000_0001, 0, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let preload_se = RawCommand {
        args: vec![0x0200_0021, 0, 0, 0, 100, 100],
        strings: vec![ws("SE/hit.wav")],
        ..preload_bgm.clone()
    };
    let preload_bgs = RawCommand {
        args: vec![0x0000_0011, 0, 0, 0],
        ..preload_bgm.clone()
    };
    audio.execute_command(&preload_bgm, &world, ctx).unwrap();
    audio.execute_command(&preload_se, &world, ctx).unwrap();
    audio.execute_command(&preload_bgs, &world, ctx).unwrap();
    assert_eq!(
        audio.drain_commands(),
        vec![
            AudioCommand::Preload {
                path: "BGM/town.ogg".into()
            },
            AudioCommand::Preload {
                path: "SE/hit.wav".into()
            },
            AudioCommand::Preload {
                path: "BGS/rain.ogg".into()
            },
        ]
    );

    // Action 2: Release a single path (`BGS/rain.ogg`), leaving 2 tracked paths.
    let release_bgs = RawCommand {
        args: vec![0x0000_0012, 0, 0, 0],
        ..preload_bgm.clone()
    };
    audio.execute_command(&release_bgs, &world, ctx).unwrap();
    assert_eq!(
        audio.drain_commands(),
        vec![AudioCommand::Release {
            path: "BGS/rain.ogg".into()
        }]
    );

    // Action 3: Release All Preloaded Audio (even with minimal args or stop-like flags).
    let release_all = RawCommand {
        args: vec![0x0000_0003, 0, 0, 0],
        ..preload_bgm.clone()
    };
    audio.execute_command(&release_all, &world, ctx).unwrap();
    assert_eq!(
        audio.drain_commands(),
        vec![
            AudioCommand::Release {
                path: "BGM/town.ogg".into()
            },
            AudioCommand::Release {
                path: "SE/hit.wav".into()
            },
        ]
    );

    // Second Release All is a clean no-op emitting 0 commands.
    audio.execute_command(&release_all, &world, ctx).unwrap();
    assert!(audio.drain_commands().is_empty());

    // Checkpoint compatibility (`#316`): legacy JSON missing `preloaded_paths` loads cleanly.
    let mut val = serde_json::to_value(&audio).unwrap();
    val.as_object_mut().unwrap().remove("preloaded_paths");
    let restored: AudioController = serde_json::from_value(val).unwrap();
    assert!(restored.preloaded_paths.is_empty());
}

#[test]
fn wave13_sys97_98_bgs_channel_sync_live_override_and_play_system_se() {
    let mut world = sample_world_with_sys_audio();
    let mut audio = AudioController::new();
    let ctx = VarContext::default();

    // Start BGS on channel 0 (`BGS/rain.ogg`, vol=70, pitch=100) and channel 1 (`BGS/wind.ogg`, vol=90, pitch=120).
    let play_bgs0 = RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args: vec![0x0200_0010, 0, 0, 0, 70, 100, 0, 0, 0],
        indent: 0,
        strings: vec![ws("BGS/rain.ogg")],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let play_bgs1 = RawCommand {
        args: vec![0x0200_0010, 0, 0, 0, 90, 120, 0, 0, 1],
        strings: vec![ws("BGS/wind.ogg")],
        ..play_bgs0.clone()
    };
    audio.execute_command(&play_bgs0, &world, ctx).unwrap();
    audio.execute_command(&play_bgs1, &world, ctx).unwrap();
    let _ = audio.drain_commands();

    // Sync channel 0 (`Sys[99] == 0`): publishes `Sys[97]=70`, `Sys[98]=100`, `SysS[34]="BGS/rain.ogg"`.
    audio.sync_to_world(&mut world);
    assert_eq!(world.systems.number(97), 70);
    assert_eq!(world.systems.number(98), 100);
    assert_eq!(world.systems.string(34), "BGS/rain.ogg");

    // Switching `Sys[99] = 1` alone reads channel 1's `(90, 120, "BGS/wind.ogg")` without overwriting ch1!
    world.write_system_number(99, 1).unwrap();
    audio.sync_master_volumes(&world).unwrap();
    assert!(audio.drain_commands().is_empty());
    audio.sync_to_world(&mut world);
    assert_eq!(world.systems.number(97), 90);
    assert_eq!(world.systems.number(98), 120);
    assert_eq!(world.systems.string(34), "BGS/wind.ogg");

    // Script writes `Sys[97] = 45` & `Sys[98] = 150` on channel 1 -> emits live `UpdateVoice`!
    world.write_system_number(97, 45).unwrap();
    world.write_system_number(98, 150).unwrap();
    audio.sync_master_volumes(&world).unwrap();
    let cmds = audio.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            AudioCommand::UpdateVoice {
                gain,
                pitch: 150,
                ..
            } if *gain > 0 && *gain < 256
        )),
        "expected live BGS UpdateVoice(pitch=150), got {cmds:?}"
    );
    audio.sync_to_world(&mut world);
    assert_eq!(audio.active_bgs_volume(1), 45);
    assert_eq!(audio.active_bgs_pitch(1), 150);
    // Channel 0 remains untouched at `(70, 100)`.
    assert_eq!(audio.active_bgs_volume(0), 70);
    assert_eq!(audio.active_bgs_pitch(0), 100);

    // `play_system_se`: negative or OOB rows are silent no-ops; row 0 plays `SE/click.wav`.
    audio.play_system_se(&world, -1).unwrap();
    audio.play_system_se(&world, 99).unwrap();
    assert!(audio.drain_commands().is_empty());
    audio.play_system_se(&world, 0).unwrap();
    let se_cmds = audio.drain_commands();
    assert!(se_cmds.iter().any(|c| matches!(
        c,
        AudioCommand::StartVoice {
            bus: AudioBus::Se,
            path,
            ..
        } if path == "SE/click.wav"
    )));
}

#[test]
fn wave13b_140_single_arg_inline_preload_and_var_source_validation() {
    let world = sample_world_with_sys_audio();
    let mut audio = AudioController::default();
    let ctx = VarContext::default();
    let mk = |args: Vec<i32>| RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args,
        indent: 0,
        strings: Vec::new(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1-arg inline Preload (`action=1`, `kind=0` BGM, `source=0`, inline `row=0` -> `0x0001`).
    let preload_bgm = mk(vec![0x0001]);
    audio.execute_command(&preload_bgm, &world, ctx).unwrap();
    let cmds = audio.drain_commands();
    assert_eq!(
        cmds,
        vec![AudioCommand::Preload {
            path: "BGM/town.ogg".into()
        }]
    );

    // 1-arg inline Preload on BGS row 0 (`action=1`, `kind=1` BGS, inline `row=0` -> `0x0011`).
    let preload_bgs = mk(vec![0x0011]);
    audio.execute_command(&preload_bgs, &world, ctx).unwrap();
    assert_eq!(
        audio.drain_commands(),
        vec![AudioCommand::Preload {
            path: "BGS/rain.ogg".into()
        }]
    );

    // 1-arg inline Preload on out-of-range row (`0x0d01` -> row 13, matching GIA CE#200[615])
    // degrades cleanly to a silent no-op instead of returning InvalidArgs.
    let preload_oob = mk(vec![0x0d01]);
    audio.execute_command(&preload_oob, &world, ctx).unwrap();
    assert!(audio.drain_commands().is_empty());

    // Variable-row source (`0x0100_0000`) still requires at least 3 operands (`args[2]`).
    let bad_var = mk(vec![0x0100_0001, 0]);
    assert!(matches!(
        audio.execute_command(&bad_var, &world, ctx),
        Err(AudioError::InvalidArgs(_))
    ));
}

#[test]
fn opcode_140_zero_volume_defaults_to_100_when_config39_enabled() {
    let mut world = WorldState::new();
    let sys_db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        terminator: 0xC1,
        types: vec![
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![0, -2],
                    strings: vec![ws("Map0")],
                }],
            },
            // Type 1: BGM with volume == 0, pitch == 0 (matches INSANITY Remake / Misao HD / The Hanged Man)
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![0, 0, 0],
                    strings: vec![ws("BGM/theme.ogg")],
                }],
            },
            // Type 2: BGS with volume == 0, pitch == 0
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![0, 0, 0],
                    strings: vec![ws("BGS/wind.ogg")],
                }],
            },
            // Type 3: SE with volume == 0, pitch == 0
            DatabaseType {
                span: Span::new(0, 0),
                tag: 100_000,
                extra: None,
                fields: vec![2000, 1000, 1001, 1002],
                rows: vec![DatabaseRow {
                    span: Span::new(0, 0),
                    integers: vec![0, 0, 0],
                    strings: vec![ws("SE/cursor.ogg")],
                }],
            },
        ],
    };
    world
        .databases
        .load(DatabaseKind::System, &sys_db, None)
        .unwrap();
    let ctx = VarContext::default();
    let mk = |args: Vec<i32>, strings: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode: 140,
        args,
        indent: 0,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // Default `zero_is_default = true` (WOLF 2.x–3.4x or 3.5+ with configuration[39] == 1):
    // SysDB BGM/BGS/SE AND explicit-file `0x0200_0000` with `volume == 0` play at full gain 256.
    let mut audio = AudioController::new();
    for cmd in [
        mk(vec![0x0000, 0, 0], vec![]),             // SysDB BGM row 0
        mk(vec![0x0010, 0, 0], vec![]),             // SysDB BGS row 0
        mk(vec![0x0020, 0, 0, 0, 0, 0, 0], vec![]), // SysDB SE row 0
        mk(vec![0x0200_0020, 0, 0, 0, 0, 0, 0], vec!["SE/file.ogg"]), // Explicit-file SE vol=0
    ] {
        audio.execute_command(&cmd, &world, ctx).unwrap();
    }
    let starts: Vec<(AudioBus, u16)> = audio
        .drain_commands()
        .into_iter()
        .filter_map(|c| match c {
            AudioCommand::StartVoice { bus, gain, .. } => Some((bus, gain)),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        vec![
            (AudioBus::Bgm, 256),
            (AudioBus::Bgs, 256),
            (AudioBus::Se, 256),
            (AudioBus::Se, 256),
        ]
    );

    // Stop (`-1 << 8`) still clears the active BGM instead of treating `0` as `100`.
    audio
        .execute_command(&mk(vec![(-1i32) << 8, 0, 0], vec![]), &world, ctx)
        .unwrap();
    assert_eq!(audio.active_bgm_path(), None);

    // Explicit `zero_is_default = false` (WOLF 3.5+ with `configuration[39] == 0`):
    // `volume == 0` stays `0` (BGM gain=0, SE minimum clamp gain=2).
    let mut explicit_zero = AudioController::with_zero_is_default(false);
    explicit_zero
        .execute_command(&mk(vec![0x0000, 0, 0], vec![]), &world, ctx)
        .unwrap();
    explicit_zero
        .execute_command(
            &mk(vec![0x0200_0020, 0, 0, 0, 0, 0, 0], vec!["SE/file.ogg"]),
            &world,
            ctx,
        )
        .unwrap();
    let zero_starts: Vec<(AudioBus, u16)> = explicit_zero
        .drain_commands()
        .into_iter()
        .filter_map(|c| match c {
            AudioCommand::StartVoice { bus, gain, .. } => Some((bus, gain)),
            _ => None,
        })
        .collect();
    // #95: explicit vol=0 (with cfg[39]=0) is completely silent (`gain=0`) on all buses including SE.
    assert_eq!(zero_starts, vec![(AudioBus::Bgm, 0), (AudioBus::Se, 0)]);

    // Legacy checkpoint JSON without `zero_is_default` deserializes with `true`.
    let mut val = serde_json::to_value(&explicit_zero).unwrap();
    val.as_object_mut().unwrap().remove("zero_is_default");
    let restored: AudioController = serde_json::from_value(val).unwrap();
    assert!(restored.zero_is_default());
}

#[test]
fn phase2_sys93_sys94_live_pan_and_cached_audio_duration_ms() {
    struct DurationHost {
        probes: usize,
    }
    impl AssetHost for DurationHost {
        fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, crate::host::HostError> {
            Err(crate::host::HostError::NotFound(path.to_owned()))
        }
        fn exists(&self, _path: &str) -> bool {
            false
        }
        fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], crate::host::HostError> {
            Err(crate::host::HostError::NotFound(path.to_owned()))
        }
        fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, crate::host::HostError> {
            self.probes += 1;
            Ok(match path {
                "BGM/theme.ogg" => Some(123_456),
                "BGS/rain.ogg" => Some(45_000),
                _ => None,
            })
        }
    }

    let mut audio = AudioController::new();
    let mut world = WorldState::new();
    let mut host = DurationHost { probes: 0 };

    // Silent queries return 0.
    assert_eq!(audio.active_bgm_duration_ms(Some(&mut host)), 0);
    assert_eq!(audio.active_bgs_duration_ms(0, Some(&mut host)), 0);

    // Start BGM and BGS on channel 2.
    audio
        .apply_spec(
            AudioSpec {
                bus: AudioBus::Bgm,
                path: Some("Data/BGM/theme.ogg".into()),
                row: 1,
                volume: 100,
                pitch: 100,
                duration: 0,
                seek_ms: 0,
                loop_start_ms: 0,
                group: 0,
                pan: 0,
                action: 0,
            },
            false,
        )
        .unwrap();
    audio
        .apply_spec(
            AudioSpec {
                bus: AudioBus::Bgs,
                path: Some("BGS/rain.ogg".into()),
                row: 2,
                volume: 80,
                pitch: 100,
                duration: 0,
                seek_ms: 0,
                loop_start_ms: 0,
                group: 2,
                pan: 0,
                action: 0,
            },
            false,
        )
        .unwrap();
    audio.drain_commands();

    // Duration queries resolve through host and cache results across repeated reads.
    assert_eq!(audio.active_bgm_duration_ms(Some(&mut host)), 123_456);
    let probes_after_bgm = host.probes;
    assert_eq!(audio.active_bgm_duration_ms(Some(&mut host)), 123_456);
    assert_eq!(host.probes, probes_after_bgm, "BGM duration must be cached");
    assert_eq!(audio.active_bgs_duration_ms(2, Some(&mut host)), 45_000);
    assert_eq!(audio.active_bgs_duration_ms(1, Some(&mut host)), 0);

    // Sys[93] live BGM pan & Sys[94] live BGS pan on Sys[99] = 2 (clamped [-255, 255]).
    world.write_system_number(99, 2).unwrap();
    world.write_system_number(93, -300).unwrap();
    world.write_system_number(94, 180).unwrap();
    assert_eq!(world.systems.number(93), -255);
    assert_eq!(world.systems.number(94), 180);
    audio.sync_master_volumes(&world).unwrap();
    let updates: Vec<i16> = audio
        .drain_commands()
        .into_iter()
        .filter_map(|c| match c {
            AudioCommand::UpdateVoice { pan, .. } => Some(pan),
            _ => None,
        })
        .collect();
    assert_eq!(updates, vec![-255, 180]);
    audio.sync_to_world(&mut world);
    assert_eq!(world.systems.number(93), -255);
    assert_eq!(world.systems.number(94), 180);
}
