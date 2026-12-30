use super::*;
use crate::host::{ExecutionMode, InputPolicy, InputState};
use crate::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, TextureRef, UvRect};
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

struct VmTickCtx<'a> {
    vm: &'a Vm,
    lib: &'a ProgramLibrary,
    world: &'a WorldState,
    inp: &'a InputState,
    scene: &'a RenderScene,
}

fn observe_vm(
    det: &mut StuckDetector,
    tick: u64,
    map_id: Option<u32>,
    picture_count: usize,
    ctx: &VmTickCtx<'_>,
) -> Option<StuckReport> {
    let recent = ctx.vm.recent_stuck_events();
    det.observe_tick(&StuckTickObservation {
        tick,
        map_id,
        fibers: ctx.vm.fibers(),
        library: ctx.lib,
        world: ctx.world,
        policy: ctx.vm.input_policy,
        current_input: ctx.inp,
        prev_input: ctx.vm.prev_input_before_tick(),
        main_spawned_this_tick: ctx.vm.main_spawned_this_tick(),
        polled_123_edge_this_tick: ctx.vm.polled_123_edge_this_tick(),
        polled_input_device_mask_this_tick: ctx.vm.polled_input_device_mask_this_tick(),
        input_wait_resumed_this_tick: ctx.vm.input_wait_resumed_this_tick(),
        recent_events: &recent,
        picture_count,
        render_scene: ctx.scene,
    })
}

fn visible_scene(width: u32, height: u32) -> RenderScene {
    let mut scene = RenderScene::new(width, height);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("MapChip/grass.png".into()),
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene
}

#[test]
fn issue56_detects_hexahedron_choice_with_disabled_logical_mask() {
    // Scenario 1 (Hexahedron): op=126 disables logical mask (logical_mask=0), then op=102 Choice waits.
    // Verify works in Strict mode as diagnostic (not error), reports once per signature, and
    // captures Choice wait params + logical_mask=0 + op=126 recent event.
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
            cmd(102, vec![0x12], 0, vec!["NEW GAME", "CONTINUE"]),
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
        if let Some(rep) = observe_vm(
            &mut det,
            tick,
            Some(0),
            0,
            &VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            },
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

#[test]
fn issue56_detects_rimwing_held_pointer_edge_poll() {
    // Scenario 2 (RIMWING): Auto-run CE polls op=123 rising edge (0x20310) + Wait(1) + Exit
    // while pointer button stays stuck held (`now == prev == 0x01`), making lost-edge visible.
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
        if let Some(rep) = observe_vm(
            &mut det,
            tick,
            Some(0),
            0,
            &VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &held_left,
                scene: &scene,
            },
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

#[test]
fn issue56_detects_bgirl_op174_respawn_loop() {
    // Scenario 3 (B-Girl post-op174 loop when host doesn't handle op=174): auto-run map event
    // respawns the same program every tick after op=174 on a black screen.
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
        if let Some(rep) = observe_vm(
            &mut det,
            tick,
            Some(2),
            0,
            &VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            },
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

#[test]
fn issue61_suppresses_normal_idle_maps_and_unblocked_player_waits() {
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
            let obs = StuckTickObservation {
                tick,
                map_id: Some(1),
                fibers: &[],
                library: &lib,
                world: &world,
                policy: InputPolicy::default(),
                current_input: &inp,
                prev_input: &inp,
                main_spawned_this_tick: None,
                polled_123_edge_this_tick: true,
                polled_input_device_mask_this_tick: 0x01,
                input_wait_resumed_this_tick: false,
                recent_events: &[],
                picture_count: 0,
                render_scene: &scene,
            };
            if let Some(rep) = det.observe_tick(&obs) {
                suppressed_hits.push(rep);
            }
            if let Some(rep) = det_verbose.observe_tick(&obs) {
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
                cmd(102, vec![0x12], 0, vec!["START", "LOAD"]),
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
            let rep = observe_vm(
                &mut det,
                tick,
                Some(0),
                1,
                &VmTickCtx {
                    vm: &vm,
                    lib: &lib,
                    world: &world,
                    inp: &inp,
                    scene: &scene,
                },
            );
            assert!(
                rep.is_none(),
                "{name}: normal unblocked player wait must not fire [STUCK], got {rep:?}"
            );
        }
    }
}

#[test]
fn issue61_catches_unresponsive_input_and_dead_loops() {
    let scene = visible_scene(640, 480);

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
            if let Some(rep) = observe_vm(
                &mut det,
                tick,
                Some(0),
                1,
                &VmTickCtx {
                    vm: &vm,
                    lib: &lib,
                    world: &world,
                    inp: &inp,
                    scene: &scene,
                },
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
            if let Some(rep) = observe_vm(
                &mut det,
                tick,
                Some(0),
                1,
                &VmTickCtx {
                    vm: &vm,
                    lib: &lib,
                    world: &world,
                    inp: &inp,
                    scene: &scene,
                },
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].severity, StuckSeverity::Stuck);
    }
}

#[test]
fn issue61_catches_disabled_input_policies() {
    let scene = visible_scene(640, 480);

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
            if let Some(rep) = det.observe_tick(&StuckTickObservation {
                tick,
                map_id: Some(2),
                fibers: &[],
                library: &lib,
                world: &world,
                policy: blocked_policy,
                current_input: &inp,
                prev_input: &inp,
                main_spawned_this_tick: None,
                polled_123_edge_this_tick: false,
                polled_input_device_mask_this_tick: 0,
                input_wait_resumed_this_tick: false,
                recent_events: &[],
                picture_count: 0,
                render_scene: &scene,
            }) {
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
            if let Some(rep) = observe_vm(
                &mut det,
                tick,
                Some(0),
                1,
                &VmTickCtx {
                    vm: &vm,
                    lib: &lib,
                    world: &world,
                    inp: &inp,
                    scene: &scene,
                },
            ) {
                reports.push(rep);
            }
        }
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].severity, StuckSeverity::Stuck);
    }
}

fn parallel_common_event(id: u32, name: &str, commands: Vec<RawCommand>) -> wolf_data::CommonEvent {
    wolf_data::CommonEvent {
        span: Span::new(0, 0),
        id,
        condition: wolf_data::CommonCondition {
            flags: 3, // trigger_mode = 3 (Parallel always)
            encoded_lhs: 0,
            raw_rhs: 0,
            remaining: [0; 2],
        },
        unknown1: 0,
        name: ws(name),
        commands,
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
    }
}

fn run_parallel_locked_map_case(
    name: &str,
    commands: Vec<RawCommand>,
    mouse_enabled: bool,
    held_pointer: bool,
) -> Vec<StuckReport> {
    let scene = visible_scene(640, 480);
    let mut lib = ProgramLibrary::new();
    lib.register_common_event(&parallel_common_event(7, name, commands));
    let mut world = WorldState::new();
    let mut vm = Vm::new(VmConfig::default());
    vm.input_policy.logical_mask = 0;
    vm.input_policy.player_mask = 0;
    vm.input_policy.mouse_enabled = mouse_enabled;
    let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
    let mut inp = InputState::default();
    if held_pointer {
        inp.pointer.buttons = 0x01;
    }
    let mut reports = Vec::new();
    for tick in 1..=650u64 {
        vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
            .unwrap();
        if let Some(rep) = observe_vm(
            &mut det,
            tick,
            Some(1),
            8,
            &VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            },
        ) {
            reports.push(rep);
        }
    }
    reports
}

#[test]
fn issue64_suppresses_mouse_interaction_map_idle_under_op126_movement_lock() {
    let scene = visible_scene(640, 480);

    // ParallelCommon polling op=123 / op=124 Mouse or waiting in FiberWait::Input under op=126
    // movement lock (`logical_mask=0, player_mask=0, mouse_enabled=true`) -> IdleWait (suppressed),
    // including after a brief 4-tick click tail.
    for (label, commands, brief_click) in [
        (
            "parallel_op123_mouse_idle",
            vec![cmd(123, vec![2_000_001, 0x20310], 0, vec![])],
            false,
        ),
        (
            "parallel_op123_mouse_brief_click_tail",
            vec![cmd(123, vec![2_000_001, 0x20310], 0, vec![])],
            true,
        ),
        (
            "parallel_op124_mouse_query_idle",
            vec![cmd(124, vec![2_000_001, 0x3000, 7], 0, vec![])],
            false,
        ),
        (
            "parallel_op123_mouse_wait_fiber_idle",
            vec![cmd(123, vec![2_000_001, 0x00380], 0, vec![])],
            false,
        ),
    ] {
        let mut lib = ProgramLibrary::new();
        lib.register_common_event(&parallel_common_event(7, label, commands));
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.input_policy.logical_mask = 0;
        vm.input_policy.player_mask = 0;
        vm.input_policy.mouse_enabled = true;
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let mut det_verbose =
            StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS).with_report_idle_waits(true);
        let mut suppressed_hits = Vec::new();
        let mut idle_hits = Vec::new();
        for tick in 1..=700u64 {
            let mut inp = InputState::default();
            if brief_click && (10..=13).contains(&tick) {
                inp.pointer.buttons = 0x01;
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(1), 8, &ctx) {
                suppressed_hits.push(rep);
            }
            if let Some(rep) = observe_vm(&mut det_verbose, tick, Some(1), 8, &ctx) {
                idle_hits.push(rep);
            }
        }
        assert!(
            suppressed_hits.is_empty(),
            "{label}: mouse-interaction map idle must not emit [STUCK], got {suppressed_hits:?}"
        );
        assert_eq!(idle_hits.len(), 1, "{label}: expected 1 IdleWait report");
        assert_eq!(idle_hits[0].severity, StuckSeverity::IdleWait);
        assert_eq!(
            idle_hits[0].last_main_program, None,
            "{label}: must exercise S3b (main_absent)"
        );
    }
}

#[test]
fn issue64_catches_locked_mouse_room_softlocks_and_unresponsive_input() {
    let scene = visible_scene(640, 480);

    // 1. ParallelCommon polls Mouse under `player_mask == 0`, BUT `mouse_enabled == false` -> Stuck.
    let disabled_poll = run_parallel_locked_map_case(
        "mouse_poll_disabled",
        vec![cmd(123, vec![2_000_001, 0x20310], 0, vec![])],
        false,
        false,
    );
    assert_eq!(disabled_poll.len(), 1);
    assert_eq!(disabled_poll[0].severity, StuckSeverity::Stuck);

    // 2. ParallelCommon waits in `FiberWait::Input` (Mouse+Wait), `player_mask == 0`,
    //    AND `mouse_enabled == false` -> Stuck.
    let disabled_wait = run_parallel_locked_map_case(
        "mouse_wait_fiber_disabled",
        vec![cmd(123, vec![2_000_001, 0x00380], 0, vec![])],
        false,
        false,
    );
    assert_eq!(disabled_wait.len(), 1);
    assert_eq!(disabled_wait[0].severity, StuckSeverity::Stuck);

    // 3. `player_mask == 0` with default `mouse_enabled == true` and HUD pictures present,
    //    but ZERO parallel input polling or waits -> MUST remain Stuck (true soft-lock).
    let lib = ProgramLibrary::new();
    let world = WorldState::new();
    let inp = InputState::default();
    let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
    let locked_policy = InputPolicy {
        player_mask: 0,
        mouse_enabled: true,
        ..InputPolicy::default()
    };
    let mut no_poller_reports = Vec::new();
    for tick in 1..=650u64 {
        if let Some(rep) = det.observe_tick(&StuckTickObservation {
            tick,
            map_id: Some(2),
            fibers: &[],
            library: &lib,
            world: &world,
            policy: locked_policy,
            current_input: &inp,
            prev_input: &inp,
            main_spawned_this_tick: None,
            polled_123_edge_this_tick: false,
            polled_input_device_mask_this_tick: 0,
            input_wait_resumed_this_tick: false,
            recent_events: &[],
            picture_count: 8,
            render_scene: &scene,
        }) {
            no_poller_reports.push(rep);
        }
    }
    assert_eq!(no_poller_reports.len(), 1);
    assert_eq!(no_poller_reports[0].severity, StuckSeverity::Stuck);

    // 4. ParallelCommon polls Mouse under `player_mask == 0` and `mouse_enabled == true`,
    //    WITH sustained unanswered pointer input (>= 30 ticks) -> MUST fire Stuck.
    let unresponsive = run_parallel_locked_map_case(
        "mouse_poll_unresponsive",
        vec![cmd(123, vec![2_000_001, 0x20310], 0, vec![])],
        true,
        true,
    );
    assert_eq!(unresponsive.len(), 1);
    assert_eq!(unresponsive[0].severity, StuckSeverity::Stuck);
    assert!(unresponsive[0].unanswered_input_ticks >= 30);
}

#[test]
fn issue69_suppresses_choice_waits_filtered_op123_and_ending_loops() {
    let scene = visible_scene(640, 480);

    // 1. ParallelCommon custom choice (`op=123 flags=0x81`) receiving repeated `Up` presses
    //    that wake the wait and loop back to the same PC within the same tick -> NO [STUCK].
    {
        let mut lib = ProgramLibrary::new();
        lib.register_common_event(&parallel_common_event(
            6,
            "choice_loop",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(123, vec![2_000_001, 0x81], 0, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        ));
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let mut hits = Vec::new();
        for tick in 1..=900u64 {
            let mut inp = InputState::default();
            if tick % 120 < 18 && tick >= 120 {
                inp.logical.directions[0] = 8;
                inp.logical.directions[2] = 8;
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(0), 15, &ctx) {
                hits.push(rep);
            }
        }
        assert!(
            hits.is_empty(),
            "same-tick op=123 resume must not fire [STUCK], got {hits:?}"
        );
    }

    // 2. ParallelCommon filtered `op=123 flags=0x10083` (UP-only selector 3) receiving unrelated
    //    Left/Right presses -> non-matching keys must not count as unanswered input -> IdleWait.
    {
        let mut lib = ProgramLibrary::new();
        lib.register_common_event(&parallel_common_event(
            6,
            "up_only_wait",
            vec![cmd(123, vec![2_000_001, 0x10083], 0, vec![])],
        ));
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let mut hits = Vec::new();
        for tick in 1..=900u64 {
            let mut inp = InputState::default();
            if tick % 120 < 18 && tick >= 120 {
                inp.logical.directions[0] = 4; // Left (unrelated to selector 3 = Up)
                inp.logical.directions[4] = 4;
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(0), 14, &ctx) {
                hits.push(rep);
            }
        }
        assert!(
            hits.is_empty(),
            "unrelated keys on filtered op=123 must be IdleWait, got {hits:?}"
        );
    }
}

#[test]
fn issue69_suppresses_ending_wait_loops_and_active_choice_navigation() {
    let scene = visible_scene(640, 480);

    // 3. Visible non-black ParallelCommon ending loop `Loop { Wait(60); }` with scripted post-clear
    //    inputs -> IdleWait (suppressed).
    {
        let mut lib = ProgramLibrary::new();
        lib.register_common_event(&parallel_common_event(
            6,
            "ending_loop",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(180, vec![60], 0, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        ));
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let mut hits = Vec::new();
        for tick in 1..=900u64 {
            let mut inp = InputState::default();
            if tick % 120 < 18 && tick >= 120 {
                inp.logical.directions[0] = 6;
                inp.logical.directions[5] = 6;
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(0), 15, &ctx) {
                hits.push(rep);
            }
        }
        assert!(
            hits.is_empty(),
            "visible ending Wait(60) loop must be IdleWait, got {hits:?}"
        );
    }

    // 4. Active built-in `op=102` 8-option Choice receiving periodic Down presses -> cursor
    //    advances cleanly and must NOT fire [STUCK].
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(20);
        let mut cmds = vec![cmd(
            102,
            vec![8],
            0,
            vec![
                "OPT0", "OPT1", "OPT2", "OPT3", "OPT4", "OPT5", "OPT6", "OPT7",
            ],
        )];
        for i in 1..=8 {
            cmds.push(cmd(401, vec![i], 0, vec![]));
        }
        cmds.push(cmd(499, vec![], 0, vec![]));
        lib.register_program(prog.clone(), "choice8", cmds);
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(DEFAULT_STUCK_DETECT_TICKS);
        let mut hits = Vec::new();
        for tick in 1..=900u64 {
            let mut inp = InputState::default();
            if tick >= 200 && tick % 200 < 10 {
                inp.logical.directions[0] = 2;
                inp.logical.directions[3] = 2;
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(0), 0, &ctx) {
                hits.push(rep);
            }
        }
        assert!(
            hits.is_empty(),
            "active op=102 cursor navigation must not fire [STUCK], got {hits:?}"
        );
        assert_eq!(vm.active_choice().unwrap().cursor, 4);
    }
}

#[test]
fn issues_74_and_77_suppress_consumed_hold_irrelevant_keys_and_non_matching_parallel_polls() {
    let scene = visible_scene(640, 480);

    // 1. Consumed multi-tick tap (6-tick hold consumed on tick 1 -> ticks 2..6 held tail) on
    //    `op=123` wait-mode loop must NOT accumulate unanswered input or fire [STUCK] (#77).
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(65);
        lib.register_program(
            prog.clone(),
            "menu_wait_loop",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(123, vec![2_000_000, 0x81], 0, vec![]), // wait logical dir
                cmd(498, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(180);
        let mut hits = Vec::new();
        for tick in 1..=450u64 {
            let mut inp = InputState::default();
            if (100..106).contains(&tick) {
                inp.logical.directions[0] = 4;
                inp.logical.directions[4] = 4;
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(0), 2, &ctx) {
                hits.push(rep);
            }
        }
        assert!(
            hits.is_empty(),
            "held tail of already-consumed tap must not fire [STUCK], got {hits:?}"
        );
    }

    // 2. Irrelevant keys on `Choice` (e.g. Left/Right/Sub when no LR branch exists) or on
    //    `Message` (e.g. directional keys) must NOT trigger [STUCK] (#74).
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Common(74);
        lib.register_program(
            prog.clone(),
            "choice_no_lr",
            vec![
                cmd(102, vec![0x12], 0, vec!["YES", "NO"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(180);
        let mut hits = Vec::new();
        for tick in 1..=320u64 {
            let mut inp = InputState::default();
            if (50..90).contains(&tick) {
                inp.logical.buttons = 0x04; // sub key (ignored by Choice)
                inp.logical.directions[0] = 4;
                inp.logical.directions[4] = 4; // left (no left branch)
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(0), 2, &ctx) {
                hits.push(rep);
            }
        }
        assert!(
            hits.is_empty(),
            "irrelevant keys on Choice must not fire [STUCK], got {hits:?}"
        );
    }

    // 3. Free-map idle (`Main` absent) with a parallel menu opener polling ONLY Cancel (`0x20`)
    //    while player repeatedly taps Confirm on an empty tile must NOT fire [STUCK] (#74).
    {
        let mut lib = ProgramLibrary::new();
        let par = ProgramId::Common(63);
        lib.register_program(
            par.clone(),
            "cancel_menu_poller",
            vec![
                cmd(170, vec![], 0, vec![]),
                cmd(123, vec![2_000_000, 0x20], 0, vec![]), // polls Cancel only
                cmd(180, vec![1], 0, vec![]),
                cmd(498, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig::default());
        vm.spawn(
            FiberKind::ParallelCommon { common_id: 63 },
            par,
            VarContext::default(),
            &lib,
        )
        .unwrap();
        let mut det = StuckDetector::new(180);
        let mut hits = Vec::new();
        for tick in 1..=400u64 {
            let mut inp = InputState::default();
            if tick % 20 < 4 {
                inp.logical.buttons = 0x01; // Confirm tap on empty tile
            }
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            let ctx = VmTickCtx {
                vm: &vm,
                lib: &lib,
                world: &world,
                inp: &inp,
                scene: &scene,
            };
            if let Some(rep) = observe_vm(&mut det, tick, Some(5), 2, &ctx) {
                hits.push(rep);
            }
        }
        assert!(
            hits.is_empty(),
            "tapping Confirm on free map with Cancel-only parallel poller must not fire [STUCK], got {hits:?}"
        );
    }
}

#[test]
fn p3_compat_logic_hazard_surfaces_in_stuck_recent_events_while_cosmetic_and_asset_missing_do_not()
{
    use crate::picture::PictureManager;

    // 1. Cosmetic + AssetMissing degradations in Compat mode must NOT pollute recent_stuck_events.
    {
        struct MissingAssetHost;
        impl crate::host::AssetHost for MissingAssetHost {
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, crate::host::HostError> {
                Err(crate::host::HostError::NotFound(path.to_owned()))
            }
            fn exists(&self, _path: &str) -> bool {
                false
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], crate::host::HostError> {
                Err(crate::host::HostError::NotFound(path.to_owned()))
            }
        }

        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("compat_cosmetic_and_asset".into());
        lib.register_program(
            prog.clone(),
            "compat_cosmetic_and_asset",
            vec![
                // Cosmetic: optional external op=1000 submode=6 (desktop exe restart)
                cmd(1000, vec![6], 0, vec![]),
                // Cosmetic: invalid picture args
                cmd(150, vec![0], 0, vec![]),
                // AssetMissing: op=160 mask referencing nonexistent file
                cmd(160, vec![0, 10], 0, vec!["Picture/missing_mask.png"]),
                cmd(180, vec![1], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut pics = PictureManager::new(320, 240).unwrap();
        let mut assets = MissingAssetHost;
        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        let mut subs = VmSubsystems {
            assets: Some(&mut assets),
            pictures: Some(&mut pics),
            ..VmSubsystems::default()
        };
        let report = vm
            .tick(&lib, &mut world, &InputState::default(), &mut subs)
            .unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "OPTIONAL_EXTERNAL_OPCODE"),
            "cosmetic op=1000 sub=4 should emit diagnostic"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "INVALID_PICTURE_ARGS"),
            "cosmetic op=150 invalid args should emit diagnostic"
        );
        assert!(
            !vm.recent_stuck_events()
                .iter()
                .any(|e| e.kind == "compat_logic_hazard"),
            "cosmetic & asset-missing degradations must not record compat_logic_hazard: {:?}",
            vm.recent_stuck_events()
        );
    }

    // 2. LogicHazard degradation (calling missing CommonEvent) MUST record `compat_logic_hazard`
    //    (deduplicated across consecutive repeats) and surface inside `StuckReport.recent_events`.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::MapPage {
            map_id: 0,
            event_id: 0,
            page_index: 0,
        };
        lib.register_program(
            prog.clone(),
            "compat_logic_hazard_stuck",
            vec![
                // 2-iteration loop executing the exact same failing op=210 PC twice -> deduplicated with repeat_count=2
                cmd(179, vec![2], 0, vec![]),
                cmd(210, vec![500_099, 0], 1, vec![]),
                cmd(498, vec![], 0, vec![]),
                // Then deadlock on disabled Choice so StuckDetector fires
                cmd(126, vec![0x2F7], 0, vec![]),
                cmd(102, vec![0x12], 0, vec!["WAIT_A", "WAIT_B"]),
                cmd(401, vec![1], 0, vec![]),
                cmd(401, vec![2], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut vm = Vm::new(VmConfig {
            execution_mode: ExecutionMode::Compat,
            ..VmConfig::default()
        });
        vm.spawn_main_if_idle(prog, VarContext::default(), &lib)
            .unwrap();
        let mut det = StuckDetector::new(120);
        let scene = RenderScene::new(320, 240);
        let inp = InputState::default();
        let mut fired = None;
        for tick in 1..=150u64 {
            vm.tick(&lib, &mut world, &inp, &mut VmSubsystems::default())
                .unwrap();
            if let Some(rep) = observe_vm(
                &mut det,
                tick,
                Some(0),
                0,
                &VmTickCtx {
                    vm: &vm,
                    lib: &lib,
                    world: &world,
                    inp: &inp,
                    scene: &scene,
                },
            ) {
                fired = Some(rep);
                break;
            }
        }
        let rep = fired.expect("StuckDetector must fire on disabled Choice");
        let hazard_events: Vec<_> = rep
            .recent_events
            .iter()
            .filter(|e| e.kind == "compat_logic_hazard")
            .collect();
        assert_eq!(
            hazard_events.len(),
            1,
            "consecutive identical logic hazards at the same PC must be deduplicated, got {hazard_events:?}"
        );
        assert_eq!(hazard_events[0].repeat_count, 2);
        assert!(
            hazard_events[0].detail.contains("MISSING_COMMON_EVENT"),
            "detail must identify the hazard code: {:?}",
            hazard_events[0]
        );
    }
}
