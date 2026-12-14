use super::*;
use crate::host::{ExecutionMode, InputState};
use crate::vm::{ProgramId, ProgramLibrary, Vm, VmConfig, VmSubsystems};
use crate::world::{VarContext, WorldState};
use wolf_data::{RawCommand, Span, TextEncoding, WolfString};

fn ws(s: &str) -> WolfString {
    WolfString::from_raw(
        s.as_bytes().to_vec(),
        Span::new(0, 0),
        TextEncoding::Utf8,
        true,
    )
}

fn cmd(opcode: u32, args: Vec<i32>, indent: u8, strings: Vec<&str>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

#[test]
fn issue56_detects_hexahedron_choice_rimwing_edge_poll_and_bgirl_op174_loop_within_600_ticks() {
    // Scenario 1 (Hexahedron): op=126 disables logical mask (logical_mask=0), then op=102 Choice waits.
    // Verify works in Strict mode as diagnostic (not error), reports once per signature, and
    // captures Choice wait params + logical_mask=0 + op=126 recent event.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        };
        lib.register_program(
            prog.clone(),
            "HexahedronTitle",
            vec![
                cmd(126, vec![0x2F7], 0, vec![]), // disable all logical buttons
                cmd(102, vec![0x02], 0, vec!["NEW GAME", "CONTINUE"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        world.globals.set_number(1, 42);
        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Strict,
            ..VmConfig::default()
        });
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let scene = RenderScene::new(640, 480);
        let inp = InputState::default();
        let mut reports = Vec::new();
        for tick in 1..=650u64 {
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            if let Some(rep) = det.observe_tick(
                tick,
                Some(0),
                vm.fibers(),
                &lib,
                &world,
                vm.input_policy,
                &inp,
                vm.prev_input_before_tick(),
                vm.main_spawned_this_tick(),
                vm.polled_123_edge_this_tick(),
                vm.polled_input_device_mask_this_tick(),
                &vm.recent_stuck_events(),
                0,
                &scene,
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1, "must report at most once per signature");
        let r = &reports[0];
        assert!(
            r.tick <= 601,
            "must report within ~600 ticks (got {})",
            r.tick
        );
        assert_eq!(r.input_policy.logical_mask, 0);
        assert_eq!(r.fibers.len(), 1);
        assert_eq!(r.fibers[0].wait.wait_type, "Choice");
        assert_eq!(
            r.fibers[0].wait.choice_options.as_deref(),
            Some(&["NEW GAME".to_owned(), "CONTINUE".to_owned()][..])
        );
        assert_eq!(r.non_zero_vars.v.get(&1), Some(&42));
        assert!(
            r.recent_events.iter().any(|e| e.kind == "op126_policy"),
            "recent events must include op126_policy"
        );
        assert!(r.summary_line().starts_with("[STUCK] "));
    }

    // Scenario 2 (RIMWING): Auto-run CE polls op=123 rising edge (0x20310) + Wait(1) + Exit
    // while pointer button stays stuck held (`now == prev == 0x01`), making lost-edge visible.
    {
        let mut lib = ProgramLibrary::new();
        let ce = wolf_data::CommonEvent {
            span: Span::new(0, 0),
            id: 3,
            condition: wolf_data::CommonCondition {
                flags: (2 << 4) | 1, // Auto-run when V[0] == 0
                encoded_lhs: 2_000_000,
                raw_rhs: 0,
                remaining: [0; 2],
            },
            unknown1: 0,
            name: ws("RIMWING_TitlePoll"),
            commands: vec![
                cmd(123, vec![2_000_001, 0x20310], 0, vec![]),
                cmd(180, vec![1], 0, vec![]),
                cmd(172, vec![], 0, vec![]),
            ],
            unknown2: [0; 7],
            metadata: wolf_data::CommonMetadata {
                unknown11: ws(""),
                description: ws(""),
                arg_names: Vec::new(),
                arg_special_types: Vec::new(),
                arg_choice_strings: Vec::new(),
                arg_choice_values: Vec::new(),
                unknown7: Vec::new(),
                local_names: Vec::new(),
                section_tail_marker: 0x91,
                unknown9: None,
                tail_marker: 0x92,
                tail: None,
            },
        };
        lib.register_common_event(&ce);
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let scene = RenderScene::new(800, 600);
        let mut held_left = InputState::default();
        held_left.pointer.position = [400.0, 300.0];
        held_left.pointer.buttons = 0x01;
        let mut reports = Vec::new();
        for tick in 1..=650u64 {
            vm.tick(&lib, &mut world, &held_left, &mut VmSubsystems::default())
                .unwrap();
            if let Some(rep) = det.observe_tick(
                tick,
                Some(0),
                vm.fibers(),
                &lib,
                &world,
                vm.input_policy,
                &held_left,
                vm.prev_input_before_tick(),
                vm.main_spawned_this_tick(),
                vm.polled_123_edge_this_tick(),
                vm.polled_input_device_mask_this_tick(),
                &vm.recent_stuck_events(),
                0,
                &scene,
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert!(r.tick <= 605);
        assert_eq!(r.input_current.pointer_buttons, 0x01);
        assert_eq!(r.input_previous.pointer_buttons, 0x01);
        assert!(
            r.recent_events
                .iter()
                .any(|e| e.kind == "op123_edge" && e.detail.contains("ptr_btn_now=0x01")),
            "expected op123_edge with now==prev pointer state: {:?}",
            r.recent_events
        );
    }

    // Scenario 3 (B-Girl post-op174 loop when host doesn't handle op=174): auto-run map event
    // respawns the same program every tick after op=174 on a black screen.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::MapPage {
            map_id: 2,
            event_id: 1,
            page_index: 0,
        };
        lib.register_program(
            prog.clone(),
            "BGirlTitleLoop",
            vec![cmd(174, vec![], 0, vec![])],
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let scene = RenderScene::new(640, 480);
        let inp = InputState::default();
        let mut reports = Vec::new();
        for tick in 1..=650u64 {
            vm.return_to_title_requested = false;
            vm.spawn_main_if_idle(prog.clone(), VarContext::default(), &lib)
                .unwrap();
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            if let Some(rep) = det.observe_tick(
                tick,
                Some(2),
                vm.fibers(),
                &lib,
                &world,
                vm.input_policy,
                &inp,
                vm.prev_input_before_tick(),
                vm.main_spawned_this_tick(),
                vm.polled_123_edge_this_tick(),
                vm.polled_input_device_mask_this_tick(),
                &vm.recent_stuck_events(),
                0,
                &scene,
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert!(r.tick <= 605);
        assert_eq!(r.trigger_reason, "main_respawning_same_program");
        assert!(r.render.black_screen);
        assert!(
            r.recent_events
                .iter()
                .any(|e| e.kind == "op174_return_to_title"),
            "expected op174_return_to_title in recent_events: {:?}",
            r.recent_events
        );
        assert_eq!(r.severity, StuckSeverity::Stuck);
    }
}

fn visible_scene(width: u32, height: u32) -> RenderScene {
    let mut scene = RenderScene::new(width, height);
    scene.quads.push(DrawQuad {
        layer: crate::render_scene::RenderLayer::MapTilePriority0,
        texture: crate::render_scene::TextureRef::ImagePath("MapChip/grass.png".into()),
        geometry: crate::render_scene::QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
        },
        uv: crate::render_scene::UvRect::FULL,
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: crate::render_scene::BlendMode::Normal,
        masked: false,
    });
    scene
}

#[test]
fn issue61_suppresses_normal_idle_maps_and_unblocked_player_waits_while_catching_true_softlocks() {
    let scene = visible_scene(640, 480);

    // 1. Visible idle map with fibers=0 (even when parallel 123 edge poll runs) -> NO false positive.
    {
        let lib = ProgramLibrary::new();
        let world = WorldState::new();
        let inp = InputState::default();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let mut det_verbose =
            StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS).with_report_idle_waits(true);
        let mut suppressed_hits = Vec::new();
        let mut idle_hits = Vec::new();
        for tick in 1..=700u64 {
            if let Some(rep) = det.observe_tick(
                tick,
                Some(1),
                &[],
                &lib,
                &world,
                InputPolicy::default(),
                &inp,
                &inp,
                None,
                true,
                0x01,
                &[],
                0,
                &scene,
            ) {
                suppressed_hits.push(rep);
            }
            if let Some(rep) = det_verbose.observe_tick(
                tick,
                Some(1),
                &[],
                &lib,
                &world,
                InputPolicy::default(),
                &inp,
                &inp,
                None,
                true,
                0x01,
                &[],
                0,
                &scene,
            ) {
                idle_hits.push(rep);
            }
        }
        assert!(
            suppressed_hits.is_empty(),
            "visible idle map must not emit [STUCK]: {suppressed_hits:?}"
        );
        assert_eq!(idle_hits.len(), 1);
        assert_eq!(idle_hits[0].severity, StuckSeverity::IdleWait);
    }

    // 2. Visible Choice / TextInput / op=123+Wait(1) input-poll loop with NO input -> NO false positive.
    for (name, cmds) in [
        (
            "visible_choice",
            vec![
                cmd(102, vec![0x02], 0, vec!["START", "LOAD"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        ),
        (
            "visible_op123_poll_loop",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(123, vec![2_000_001, 0x00310], 0, vec![]), // Mouse level poll
                cmd(180, vec![1], 0, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        ),
        (
            "visible_op124_mouse_poll_loop",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(124, vec![2_000_001, 0x3000, 7], 0, vec![]), // op=124 0x3000 sel=7 mouse click poll
                cmd(180, vec![1], 0, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        ),
        (
            "visible_long_countdown_wait",
            vec![cmd(180, vec![900], 0, vec![])],
        ),
    ] {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(10);
        lib.register_program(prog.clone(), name, cmds);
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let inp = InputState::default();
        for tick in 1..=700u64 {
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let rep = det.observe_tick(
                tick,
                Some(0),
                vm.fibers(),
                &lib,
                &world,
                vm.input_policy,
                &inp,
                vm.prev_input_before_tick(),
                vm.main_spawned_this_tick(),
                vm.polled_123_edge_this_tick(),
                vm.polled_input_device_mask_this_tick(),
                &vm.recent_stuck_events(),
                1,
                &scene,
            );
            assert!(
                rep.is_none(),
                "{name}: normal unblocked player wait must not fire [STUCK], got {rep:?}"
            );
        }
    }

    // 3. Visible op=123+Wait(1) loop WITH ignored player click -> MUST fire StuckSeverity::Stuck.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(11);
        lib.register_program(
            prog.clone(),
            "unresponsive_click_loop",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(123, vec![2_000_001, 0x20310], 0, vec![]),
                cmd(180, vec![1], 0, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let mut reports = Vec::new();
        for tick in 1..=700u64 {
            let mut inp = InputState::default();
            if (100..=104).contains(&tick) {
                inp.pointer.buttons = 0x01;
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            if let Some(rep) = det.observe_tick(
                tick,
                Some(0),
                vm.fibers(),
                &lib,
                &world,
                vm.input_policy,
                &inp,
                vm.prev_input_before_tick(),
                vm.main_spawned_this_tick(),
                vm.polled_123_edge_this_tick(),
                vm.polled_input_device_mask_this_tick(),
                &vm.recent_stuck_events(),
                1,
                &scene,
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].severity, StuckSeverity::Stuck);
        assert_eq!(reports[0].unanswered_input_ticks, 5);
    }

    // 4. Visible dead condition loop `Loop { Wait(1); }` with ZERO input polling -> MUST fire Stuck.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(12);
        lib.register_program(
            prog.clone(),
            "dead_condition_loop",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(180, vec![1], 0, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let inp = InputState::default();
        let mut reports = Vec::new();
        for tick in 1..=650u64 {
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            if let Some(rep) = det.observe_tick(
                tick,
                Some(0),
                vm.fibers(),
                &lib,
                &world,
                vm.input_policy,
                &inp,
                vm.prev_input_before_tick(),
                vm.main_spawned_this_tick(),
                vm.polled_123_edge_this_tick(),
                vm.polled_input_device_mask_this_tick(),
                &vm.recent_stuck_events(),
                1,
                &scene,
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].severity, StuckSeverity::Stuck);
    }

    // 5. Visible idle map where op=126 disabled player movement (`player_mask == 0`) -> MUST fire Stuck.
    {
        let lib = ProgramLibrary::new();
        let world = WorldState::new();
        let inp = InputState::default();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let blocked_policy = InputPolicy {
            player_mask: 0,
            ..InputPolicy::default()
        };
        let mut reports = Vec::new();
        for tick in 1..=650u64 {
            if let Some(rep) = det.observe_tick(
                tick,
                Some(2),
                &[],
                &lib,
                &world,
                blocked_policy,
                &inp,
                &inp,
                None,
                false,
                0,
                &[],
                0,
                &scene,
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].severity, StuckSeverity::Stuck);
    }

    // 6. Visible op=123 wait-mode whose device (Mouse) is disabled by op=126 -> MUST fire Stuck.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(13);
        lib.register_program(
            prog.clone(),
            "mouse_wait_disabled",
            vec![cmd(123, vec![2_000_001, 0x00380], 0, vec![])], // Mouse + Wait(0x80)
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.input_policy.mouse_enabled = false;
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let inp = InputState::default();
        let mut reports = Vec::new();
        for tick in 1..=650u64 {
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            if let Some(rep) = det.observe_tick(
                tick,
                Some(0),
                vm.fibers(),
                &lib,
                &world,
                vm.input_policy,
                &inp,
                vm.prev_input_before_tick(),
                vm.main_spawned_this_tick(),
                vm.polled_123_edge_this_tick(),
                vm.polled_input_device_mask_this_tick(),
                &vm.recent_stuck_events(),
                1,
                &scene,
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].severity, StuckSeverity::Stuck);
    }
}
