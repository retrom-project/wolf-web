use super::*;
use crate::host::{
    HapticCommand, InMemorySaveStore, ProScreenshotFormat, ProScreenshotRequest, SaveStore,
};

#[test]
fn pro_op1000_copy_delete_save_files_and_freeze_wait() {
    let mut store = InMemorySaveStore::new();
    store.write_slot(1, b"slot1-payload").unwrap();
    store
        .write_named("Save/CommonData.sav", b"common-payload")
        .unwrap();

    let mut world = WorldState::new();
    world.globals.set_string(0, "Backup".to_owned()).unwrap();
    world.globals.set_number(10, 50); // 50 ms

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("pro_1000_ops".into());
    lib.register_program(
        prog.clone(),
        "pro_1000_ops",
        vec![
            cmd(
                1000,
                vec![2],
                0,
                vec!["Save/SaveData01.sav", "Save/SaveData02.sav"],
            ),
            cmd(
                1000,
                vec![2],
                0,
                vec!["Save/CommonData.sav", r"Save/\s[0].sav"],
            ),
            cmd(1000, vec![3], 0, vec!["Save/SaveData01.sav"]),
            cmd(1000, vec![3], 0, vec!["Save/CommonData.sav"]),
            cmd(1000, vec![3], 0, vec!["Data/BasicData/Game.dat"]),
            cmd(1000, vec![3], 0, vec!["../outside.sav"]),
            cmd(1000, vec![5, 2_000_010], 0, vec![]),
            cmd(1000, vec![5, 30], 0, vec![]),
            cmd(1000, vec![5, -20], 0, vec![]),
            cmd(1000, vec![0], 0, vec!["Save/shot.png"]),
            cmd(1000, vec![4], 0, vec!["Save/shot_pro.png"]),
            cmd(1000, vec![1], 0, vec!["Save/shots"]),
            cmd(1000, vec![9, 200, 500], 0, vec![]),
            cmd(1000, vec![6], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();

    let mut subs = VmSubsystems {
        save_store: Some(&mut store),
        ..VmSubsystems::default()
    };
    let report = vm
        .tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    assert_eq!(store.read_slot(1).unwrap(), None, "slot 1 deleted");
    assert_eq!(
        store.read_slot(2).unwrap().as_deref(),
        Some(b"slot1-payload".as_slice()),
        "slot 1 copied to slot 2"
    );
    assert_eq!(
        store.read_named("Save/CommonData.sav").unwrap(),
        None,
        "CommonData.sav deleted"
    );
    assert_eq!(
        store.read_named("Save/Backup.sav").unwrap().as_deref(),
        Some(b"common-payload".as_slice()),
        "CommonData.sav copied to Save/Backup.sav"
    );
    assert_eq!(vm.take_pro_freeze_ms(), 60);
    assert_eq!(
        vm.take_pro_screenshots(),
        vec![
            ProScreenshotRequest {
                path: "Save/shot.png".into(),
                format: ProScreenshotFormat::Jpeg { quality: 85 },
            },
            ProScreenshotRequest {
                path: "Save/shot_pro.png".into(),
                format: ProScreenshotFormat::Png,
            },
        ]
    );
    assert_eq!(
        vm.take_haptic_commands(),
        vec![HapticCommand::Rumble {
            power: 200,
            duration_ms: 500,
        }]
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "PRO_1000_DELETE_PROTECTED")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "PRO_1000_INVALID_PATH")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "OPTIONAL_EXTERNAL_OPCODE")
    );
}

#[test]
fn pro_op1000_typed_screenshots_overflow_diag_virtual_mkdir_and_haptic_operands() {
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Named("pro_1000_complete".into());
    lib.register_program(
        prog.clone(),
        "pro_1000_complete",
        vec![
            // Empty-path defaults: sub=0 -> Save/ScreenShot.jpg (JPEG q=85), sub=4 -> Save/ScreenShot.png (PNG)
            cmd(1000, vec![0], 0, vec![""]),
            cmd(1000, vec![4], 0, vec![""]),
            // Distinct paths up to 4/tick cap, then 5th emits PRO_1000_SCREENSHOT_LIMIT
            cmd(1000, vec![0], 0, vec!["Save/sub/a.dat"]),
            cmd(1000, vec![4], 0, vec!["Save/sub/b.dat"]),
            cmd(1000, vec![4], 0, vec!["Save/sub/overflow.png"]),
            // Virtual mkdir nested path + directory existence query
            cmd(1000, vec![1], 0, vec!["Save/nested/deep"]),
            cmd(
                122,
                vec![3_000_000, 0x500],
                0,
                vec!["<<GET_DIRECTORY_EXIST>>Save/nested"],
            ),
            cmd(
                122,
                vec![3_000_001, 0x500],
                0,
                vec!["<<GET_DIRECTORY_EXIST>>Save/nested/deep/"],
            ),
            cmd(
                122,
                vec![3_000_002, 0x500],
                0,
                vec!["<<GET_DIRECTORY_EXIST>>Save/sub"],
            ),
            // Haptics via variable operands (`V[1] = 1500 -> clamp 1000`, `V[2] = 75000 -> clamp 60000`, then Stop)
            cmd(1000, vec![9, 2_000_001, 2_000_002], 0, vec![]),
            cmd(1000, vec![9, 0, 500], 0, vec![]),
            cmd(1000, vec![9, 400, 0], 0, vec![]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    let mut world = WorldState::new();
    world.globals.set_number(1, 1_500);
    world.globals.set_number(2, 75_000);
    let mut store = InMemorySaveStore::new();
    vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
        .unwrap();

    let report = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems {
                save_store: Some(&mut store),
                ..VmSubsystems::default()
            },
        )
        .unwrap();

    assert_eq!(
        vm.take_pro_screenshots(),
        vec![
            ProScreenshotRequest {
                path: "Save/ScreenShot.jpg".into(),
                format: ProScreenshotFormat::Jpeg { quality: 85 },
            },
            ProScreenshotRequest {
                path: "Save/ScreenShot.png".into(),
                format: ProScreenshotFormat::Png,
            },
            ProScreenshotRequest {
                path: "Save/sub/a.dat".into(),
                format: ProScreenshotFormat::Jpeg { quality: 85 },
            },
            ProScreenshotRequest {
                path: "Save/sub/b.dat".into(),
                format: ProScreenshotFormat::Png,
            },
        ]
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "PRO_1000_SCREENSHOT_LIMIT"),
        "5th screenshot in one tick must emit PRO_1000_SCREENSHOT_LIMIT: {:?}",
        report.diagnostics
    );
    assert_eq!(world.globals.string(0), "1");
    assert_eq!(world.globals.string(1), "1");
    assert_eq!(world.globals.string(2), "1");
    assert_eq!(
        vm.take_haptic_commands(),
        vec![
            HapticCommand::Rumble {
                power: 1000,
                duration_ms: 60_000,
            },
            HapticCommand::Stop,
            HapticCommand::Stop,
        ]
    );
}

#[test]
fn issue_105_op125_mode2_mouse_pos_native_draw_scale_matrix() {
    use crate::picture::PictureManager;

    // Matrix verified directly against unmodified Windows GamePro.exe 3.73:
    // (vw, vh, base_screen_scale, input_xy, expected_xy)
    type MouseScaleCase = (u32, u32, u32, [i32; 2], [i32; 2]);
    let cases: &[MouseScaleCase] = &[
        (320, 240, 1, [240, 60], [120, 30]),
        (320, 240, 1, [241, 61], [120, 30]),
        (320, 240, 1, [-10, -20], [0, 0]),
        (320, 240, 1, [999, 999], [320, 240]),
        (480, 360, 1, [241, 61], [241, 61]),
        (480, 360, 1, [999, 999], [480, 360]),
        (640, 360, 1, [241, 61], [241, 61]),
        (640, 360, 2, [241, 61], [120, 30]),
        (640, 360, 2, [999, 999], [499, 360]),
        (640, 480, 1, [241, 61], [241, 61]),
        (640, 480, 2, [241, 61], [120, 30]),
        (640, 480, 2, [999, 999], [499, 480]),
        (800, 600, 1, [241, 61], [241, 61]),
        (800, 600, 1, [999, 999], [800, 600]),
        (1280, 720, 1, [240, 60], [240, 60]),
        (1280, 720, 1, [640, 480], [640, 480]),
    ];

    for &(vw, vh, base_scale, [ix, iy], [ex, ey]) in cases {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("op125_scale".into());
        lib.register_program(
            prog.clone(),
            "op125_scale",
            vec![
                // Pre-write Sys[71/72] directly so `script_mouse_override` is armed; op=125 mode 2
                // must clear that stale override so op=124 0x3000 sel=20/21 matches op=123 & Sys[71/72].
                cmd(121, vec![9_000_071, 77, 0, 0x04], 0, vec![]),
                cmd(121, vec![9_000_072, 88, 0, 0x04], 0, vec![]),
                cmd(125, vec![0x2000_0008, ix, iy], 0, vec![]),
                cmd(180, vec![1], 0, vec![]),
                cmd(123, vec![2_000_000, 0x301], 0, vec![]),
                cmd(123, vec![2_000_001, 0x302], 0, vec![]),
                cmd(124, vec![2_000_002, 0x3000, 20], 0, vec![]),
                cmd(124, vec![2_000_003, 0x3000, 21], 0, vec![]),
            ],
        );
        let mut world = WorldState::new();
        let mut pictures = PictureManager::new(vw, vh).unwrap();
        pictures.set_base_screen_scale(base_scale);
        let mut vm = Vm::default();
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        for _ in 0..2 {
            let mut subs = VmSubsystems {
                pictures: Some(&mut pictures),
                ..VmSubsystems::default()
            };
            vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
                .unwrap();
        }
        assert_eq!(
            [world.globals.number(0), world.globals.number(1)],
            [ex, ey],
            "op=123 mouse pos mismatch for {vw}x{vh} sc={base_scale} input=({ix},{iy})"
        );
        assert_eq!(
            [world.globals.number(2), world.globals.number(3)],
            [ex, ey],
            "op=124 mouse pos mismatch for {vw}x{vh} sc={base_scale} input=({ix},{iy})"
        );
        assert_eq!(
            [world.systems.number(71), world.systems.number(72)],
            [ex, ey],
            "Sys[71/72] mismatch for {vw}x{vh} sc={base_scale} input=({ix},{iy})"
        );
    }
}

#[test]
fn issue_123_op112_empty_string_and_full_string_regex_match_parity() {
    // Verified directly against unmodified Windows GamePro.exe 3.73:
    // (lhs, rhs, expected [op0..=op6])
    let matrix: &[(&str, &str, [i32; 7])] = &[
        ("hello", "", [0, 1, 0, 0, 1, 0, 0]),
        ("", "", [1, 0, 0, 0, 1, 0, 1]),
        ("hello", "hello", [1, 0, 1, 1, 0, 1, 1]),
        ("hello", "he", [0, 1, 1, 1, 0, 0, 0]),
        ("hello", "lo", [0, 1, 1, 0, 0, 1, 0]),
        ("hello", "ell", [0, 1, 1, 0, 0, 0, 0]),
        ("hello", "^h.*o$", [0, 1, 0, 0, 1, 0, 1]),
        ("ab", "a|ab", [0, 1, 0, 0, 1, 0, 1]),
    ];

    assert_eq!(crate::world::wolf_find_substring("hello", ""), None);
    assert_eq!(crate::world::wolf_find_substring("", ""), None);

    for &(lhs, rhs, expected) in matrix {
        for rhs_mode in [0u32, 1u32] {
            let mut cmds = Vec::new();
            for op in 0u32..7 {
                let packed = ((op << 28) | (rhs_mode << 24) | 3_000_000) as i32;
                let (args, strs) = if rhs_mode == 0 {
                    (vec![1, packed], vec![rhs])
                } else {
                    (vec![1, packed, 3_000_001], vec![])
                };
                cmds.push(cmd(121, vec![2_000_000 + op as i32, 0, 0, 0x04], 0, vec![]));
                cmds.push(cmd(112, args, 0, strs));
                cmds.push(cmd(401, vec![1], 0, vec![]));
                cmds.push(cmd(121, vec![2_000_000 + op as i32, 1, 0, 0x04], 1, vec![]));
                cmds.push(cmd(499, vec![], 0, vec![]));
            }
            let mut lib = ProgramLibrary::new();
            let prog = ProgramId::Named("op112_matrix".into());
            lib.register_program(prog.clone(), "op112_matrix", cmds);

            let mut world = WorldState::new();
            world.globals.set_string(0, lhs.to_owned()).unwrap();
            world.globals.set_string(1, rhs.to_owned()).unwrap();
            let mut vm = Vm::default();
            vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
                .unwrap();
            vm.tick(
                &lib,
                &mut world,
                &InputState::default(),
                &mut VmSubsystems::default(),
            )
            .unwrap();

            let actual: [i32; 7] = std::array::from_fn(|i| world.globals.number(i as i32));
            assert_eq!(
                actual, expected,
                "op=112 mismatch for lhs={lhs:?} rhs={rhs:?} rhs_mode={rhs_mode}"
            );
        }
    }
}

#[test]
fn issue124_sys20_preserved_in_choice_branches_and_cleared_at_tick_end() {
    // Native `Game.exe` (`0x6ac8c0..0x6ad108`): when `op=102` closes on Confirm, Cancel,
    // Left, Right, or `op=104` ForceStopChoice, `Sys[20]` (`9_000_020`) holds the resolved
    // cursor throughout the resumed branch tick (until Wait/end-of-tick resets it to `-1` or
    // a chained `op=102` replaces it).
    let mut lib = ProgramLibrary::new();

    // 1. Confirm on option index 2 -> ChoiceCase reads Sys[20] == 2 before Wait(1), then -1 after Wait(1).
    let confirm_prog = ProgramId::Named("sys20_confirm".into());
    lib.register_program(
        confirm_prog.clone(),
        "sys20_confirm",
        vec![
            cmd(102, vec![0x13], 0, vec!["A", "B", "C"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]),
            cmd(401, vec![3], 0, vec![]),
            cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]),
            cmd(122, vec![3_000_001, 0], 1, vec!["idx=\\sys[20]"]),
            cmd(180, vec![1], 1, vec![]),
            cmd(121, vec![2_000_002, 9_000_020, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    // Parallel observer that records Sys[20] into V[3] once V[1] has been written on the resolve tick.
    lib.register_common_event(&common_event(
        1,
        "obs_sys20",
        3,
        0,
        0,
        vec![
            cmd(111, vec![0x01, 2_000_001, 2, 0x10 | 2], 0, vec![]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_003, 9_000_020, 0, 0], 1, vec![]),
            cmd(121, vec![2_000_004, 1, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
            cmd(180, vec![1], 0, vec![]),
        ],
        None,
    ));

    let mut vm = Vm::new(VmConfig::default());
    let mut world = WorldState::new();
    world.globals.set_number(1, -99);
    world.globals.set_number(2, -99);
    world.globals.set_number(3, -99);
    vm.spawn(FiberKind::Main, confirm_prog, VarContext::default(), &lib)
        .unwrap();

    let empty = InputState::default();
    let mut down = InputState::default();
    down.logical.directions[0] = 2;
    let mut confirm = InputState::default();
    confirm.logical.buttons = 1;

    // Tick 1: open choice (cursor=0)
    vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.systems.number(20), 0);
    // Move cursor 0 -> 1 -> 2
    vm.tick(&lib, &mut world, &down, &mut VmSubsystems::default())
        .unwrap();
    vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
        .unwrap();
    vm.tick(&lib, &mut world, &down, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.systems.number(20), 2);
    // Confirm option 2: ChoiceCase AND same-tick parallel observer see Sys[20] == 2; tick ends at -1!
    vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(1), 2);
    assert_eq!(world.globals.string(1), "idx=2");
    assert_eq!(world.globals.number(3), 2);
    assert_eq!(world.systems.number(20), -1);
    // Next tick after Wait(1): Sys[20] is -1 inside ChoiceCase.
    vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(world.globals.number(2), -1);

    // 2. CancelBranch (Sys[20] == -2), SelectOption cancel (Sys[20] == idx), Left (98), Right (99).
    let special_prog = ProgramId::Named("sys20_special".into());
    lib.register_program(
        special_prog.clone(),
        "sys20_special",
        vec![
            // flags: count=2, cancel_nibble=0 (CancelBranch), hi_nibble=3 (Left+Right)
            cmd(102, vec![0x302], 0, vec!["X", "Y"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_010, 9_000_020, 0, 0], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_010, 9_000_020, 0, 0], 1, vec![]),
            cmd(421, vec![], 0, vec![]),
            cmd(121, vec![2_000_010, 9_000_020, 0, 0], 1, vec![]),
            cmd(402, vec![100], 0, vec![]),
            cmd(121, vec![2_000_010, 9_000_020, 0, 0], 1, vec![]),
            cmd(402, vec![101], 0, vec![]),
            cmd(121, vec![2_000_010, 9_000_020, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    let mut cancel_in = InputState::default();
    cancel_in.logical.buttons = 2;
    let mut left_in = InputState::default();
    left_in.logical.directions[0] = 4;
    let mut right_in = InputState::default();
    right_in.logical.directions[0] = 6;
    for (inp, expected) in [(&cancel_in, -2), (&left_in, 98), (&right_in, 99)] {
        let mut vm2 = Vm::new(VmConfig::default());
        let mut w2 = WorldState::new();
        w2.globals.set_number(10, -99);
        vm2.spawn(
            FiberKind::Main,
            special_prog.clone(),
            VarContext::default(),
            &lib,
        )
        .unwrap();
        vm2.tick(&lib, &mut w2, &empty, &mut VmSubsystems::default())
            .unwrap();
        vm2.tick(&lib, &mut w2, inp, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(w2.globals.number(10), expected);
        assert_eq!(w2.systems.number(20), -1);
    }

    // Cancel with SelectOption(1) (`flags=0x32`, cancel_nibble=3 -> option index 1)
    let cancel_opt_prog = ProgramId::Named("sys20_cancel_opt".into());
    lib.register_program(
        cancel_opt_prog.clone(),
        "sys20_cancel_opt",
        vec![
            cmd(102, vec![0x32], 0, vec!["Opt0", "Opt1"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(121, vec![2_000_011, 9_000_020, 0, 0], 1, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(121, vec![2_000_011, 9_000_020, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    let mut vm_co = Vm::new(VmConfig::default());
    let mut w_co = WorldState::new();
    vm_co
        .spawn(
            FiberKind::Main,
            cancel_opt_prog,
            VarContext::default(),
            &lib,
        )
        .unwrap();
    vm_co
        .tick(&lib, &mut w_co, &empty, &mut VmSubsystems::default())
        .unwrap();
    vm_co
        .tick(&lib, &mut w_co, &cancel_in, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(w_co.globals.number(11), 1);
    assert_eq!(w_co.systems.number(20), -1);
}

#[test]
fn issue124_sys20_chained_choice_force_stop_and_programmatic_cancel() {
    let mut lib = ProgramLibrary::new();
    let empty = InputState::default();
    let mut down = InputState::default();
    down.logical.directions[0] = 2;

    // 1. Chained `op=102` inside `ChoiceCase`: outer reads `2`, inner opens at `Sys[7]=1` -> tick ends with Sys[20] == 1.
    let chain_prog = ProgramId::Named("sys20_chain".into());
    lib.register_program(
        chain_prog.clone(),
        "sys20_chain",
        vec![
            cmd(102, vec![0x13], 0, vec!["A", "B", "C"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(401, vec![3], 0, vec![]),
            cmd(121, vec![2_000_020, 9_000_020, 0, 0], 1, vec![]),
            cmd(121, vec![9_000_007, 1, 0, 0], 1, vec![]),
            cmd(102, vec![0x12], 1, vec!["Sub0", "Sub1"]),
            cmd(401, vec![1], 1, vec![]),
            cmd(401, vec![2], 1, vec![]),
            cmd(499, vec![], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    let mut vm_ch = Vm::new(VmConfig::default());
    let mut w_ch = WorldState::new();
    vm_ch
        .spawn(FiberKind::Main, chain_prog, VarContext::default(), &lib)
        .unwrap();
    vm_ch
        .tick(&lib, &mut w_ch, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm_ch.select_choice(2));
    vm_ch
        .tick(&lib, &mut w_ch, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(w_ch.globals.number(20), 2);
    assert_eq!(w_ch.systems.number(20), 1);

    // 2. `op=104` ForceStopChoice preserves pre-stop cursor in `402 [102]` branch, then clears to -1.
    let mut lib_fs = ProgramLibrary::new();
    let fs_main = ProgramId::Named("sys20_force_stop".into());
    lib_fs.register_program(
        fs_main.clone(),
        "sys20_force_stop",
        vec![
            cmd(102, vec![0x412], 0, vec!["F0", "F1"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(402, vec![102], 0, vec![]),
            cmd(121, vec![2_000_030, 9_000_020, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    lib_fs.register_common_event(&common_event(
        1,
        "force_stopper",
        (2 << 4) | 2,
        2_000_031,
        1,
        vec![
            cmd(104, vec![], 0, vec![]),
            cmd(121, vec![2_000_031, 0, 0, 0], 0, vec![]),
        ],
        None,
    ));
    let mut vm_fs = Vm::new(VmConfig::default());
    let mut w_fs = WorldState::new();
    w_fs.globals.set_number(30, -99);
    vm_fs
        .spawn(FiberKind::Main, fs_main, VarContext::default(), &lib_fs)
        .unwrap();
    vm_fs
        .tick(&lib_fs, &mut w_fs, &empty, &mut VmSubsystems::default())
        .unwrap();
    vm_fs
        .tick(&lib_fs, &mut w_fs, &down, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(w_fs.systems.number(20), 1);
    w_fs.globals.set_number(31, 1);
    vm_fs
        .tick(&lib_fs, &mut w_fs, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(w_fs.globals.number(30), 1);
    assert_eq!(w_fs.systems.number(20), -1);
    assert_eq!(w_fs.systems.number(13), 0);

    // 3. Programmatic `cancel_choice` on CancelBranch delivers Sys[20] == -2, then -1.
    let cancel_prog = ProgramId::Named("sys20_prog_cancel".into());
    lib.register_program(
        cancel_prog.clone(),
        "sys20_prog_cancel",
        vec![
            cmd(102, vec![0x02], 0, vec!["X", "Y"]),
            cmd(401, vec![1], 0, vec![]),
            cmd(401, vec![2], 0, vec![]),
            cmd(421, vec![], 0, vec![]),
            cmd(121, vec![2_000_010, 9_000_020, 0, 0], 1, vec![]),
            cmd(499, vec![], 0, vec![]),
        ],
    );
    let mut vm_pc = Vm::new(VmConfig::default());
    let mut w_pc = WorldState::new();
    w_pc.globals.set_number(10, -99);
    vm_pc
        .spawn(FiberKind::Main, cancel_prog, VarContext::default(), &lib)
        .unwrap();
    vm_pc
        .tick(&lib, &mut w_pc, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert!(vm_pc.cancel_choice());
    vm_pc
        .tick(&lib, &mut w_pc, &empty, &mut VmSubsystems::default())
        .unwrap();
    assert_eq!(w_pc.globals.number(10), -2);
    assert_eq!(w_pc.systems.number(20), -1);
}

#[test]
fn default_instruction_budget_finishes_heavy_compute_loop_fast_and_still_preempts_infinite_loop() {
    use crate::vm::DEFAULT_INSTRUCTION_BUDGET;

    // 1. A 150,000-instruction zero-Wait compute loop (50,000 iterations * 3 cmds) completes in
    //    ONE tick under `DEFAULT_INSTRUCTION_BUDGET` instead of stalling across 3+ black frames.
    let mut lib = ProgramLibrary::new();
    let compute_id = ProgramId::Named("heavy_init_compute".into());
    lib.register_program(
        compute_id.clone(),
        "heavy_init_compute",
        vec![
            cmd(179, vec![50_000], 0, vec![]),
            cmd(
                121,
                vec![2_000_000, 1, 0, 0x04 | 0x08 | (1 << 8)],
                1,
                vec![],
            ),
            cmd(498, vec![], 0, vec![]),
        ],
    );
    let mut vm = Vm::new(VmConfig::default());
    let mut world = WorldState::new();
    vm.spawn(FiberKind::Main, compute_id, VarContext::default(), &lib)
        .unwrap();
    let rep = vm
        .tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(!rep.budget_exhausted);
    assert_eq!(world.globals.number(0), 50_000);

    // 2. A genuine infinite loop still hits the hard `DEFAULT_INSTRUCTION_BUDGET` safety cap on
    //    every tick and yields cleanly with `budget_exhausted == true`.
    let spin_id = ProgramId::Named("hard_cap_infinite_spin".into());
    lib.register_program(
        spin_id.clone(),
        "hard_cap_infinite_spin",
        vec![
            cmd(170, vec![], 0, vec![]),
            cmd(
                121,
                vec![2_000_001, 1, 0, 0x04 | 0x08 | (1 << 8)],
                1,
                vec![],
            ),
            cmd(498, vec![], 0, vec![]),
        ],
    );
    let mut spin_vm = Vm::new(VmConfig::default());
    let mut spin_world = WorldState::new();
    spin_vm
        .spawn(FiberKind::Main, spin_id, VarContext::default(), &lib)
        .unwrap();
    let spin_rep = spin_vm
        .tick(
            &lib,
            &mut spin_world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
    assert!(spin_rep.budget_exhausted);
    assert_eq!(spin_rep.instructions_executed, DEFAULT_INSTRUCTION_BUDGET);
    assert!(spin_world.globals.number(1) > 0);
}

#[test]
fn issue149_op102_cancel_nibble_native_encoding_all_modes_and_edge_cases() {
    let empty = InputState::default();
    let mut cancel_in = InputState::default();
    cancel_in.logical.buttons = 0x02;
    let mut right_click = InputState::default();
    right_click.pointer.buttons = 0x02;

    // 1. cancel_nibble == 0 with 421 [0] -> CancelBranch, Sys[20] == -2, authentic 401 [2..=3].
    //    cancel_nibble == 0 WITHOUT 421 -> still cancels to exit_pc with Sys[20] == -2 (Game.exe `0 - 2 = -2`).
    {
        let mut lib = ProgramLibrary::new();
        let with_421 = ProgramId::Named("c0_421".into());
        lib.register_program(
            with_421.clone(),
            "c0_421",
            vec![
                cmd(102, vec![0x02], 0, vec!["Yes", "No"]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_000, 10, 0, 0x04], 1, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(121, vec![2_000_000, 20, 0, 0x04], 1, vec![]),
                cmd(421, vec![0], 0, vec![]),
                cmd(121, vec![2_000_000, 99, 0, 0x04], 1, vec![]),
                cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut vm = Vm::new(VmConfig::default());
        let mut world = WorldState::new();
        vm.spawn(FiberKind::Main, with_421, VarContext::default(), &lib)
            .unwrap();
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        vm.tick(&lib, &mut world, &cancel_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_choice().is_none());
        assert_eq!(world.globals.number(0), 99);
        assert_eq!(world.globals.number(1), -2);
        assert_eq!(world.systems.number(20), -1);

        let no_421 = ProgramId::Named("c0_no421".into());
        lib.register_program(
            no_421.clone(),
            "c0_no421",
            vec![
                cmd(102, vec![0x02], 0, vec!["Yes", "No"]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_000, 10, 0, 0x04], 1, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(121, vec![2_000_000, 20, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
                cmd(121, vec![2_000_000, 77, 0, 0x04], 0, vec![]),
                cmd(121, vec![2_000_001, 9_000_020, 0, 0], 0, vec![]),
            ],
        );
        let mut vm2 = Vm::new(VmConfig::default());
        let mut world2 = WorldState::new();
        vm2.spawn(FiberKind::Main, no_421, VarContext::default(), &lib)
            .unwrap();
        vm2.tick(&lib, &mut world2, &empty, &mut VmSubsystems::default())
            .unwrap();
        vm2.tick(&lib, &mut world2, &cancel_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm2.active_choice().is_none());
        assert_eq!(world2.globals.number(0), 77);
        assert_eq!(world2.globals.number(1), -2);
    }

    // 2. cancel_nibble == 1 (`キャンセル不能`, `1 - 2 = -1`) -> Disallow on key, right-click & API.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("c1_disallow".into());
        lib.register_program(
            prog.clone(),
            "c1_disallow",
            vec![
                cmd(102, vec![0x12], 0, vec!["Start", "Load"]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_000, 10, 0, 0x04], 1, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(121, vec![2_000_000, 20, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut vm = Vm::new(VmConfig::default());
        let mut world = WorldState::new();
        world.systems.set_number(73, 1);
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(
            vm.active_choice().unwrap().cancel_mode,
            ChoiceCancelMode::Disallow
        );
        vm.tick(&lib, &mut world, &cancel_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(
            vm.active_choice().is_some(),
            "cancel_nibble=1 must ignore keyboard Cancel"
        );
        vm.tick(&lib, &mut world, &right_click, &mut VmSubsystems::default())
            .unwrap();
        assert!(
            vm.active_choice().is_some(),
            "cancel_nibble=1 must ignore right-click Cancel"
        );
        assert!(!vm.cancel_choice(), "programmatic cancel must return false");
        assert_eq!(world.globals.number(0), 0);
    }

    // 3. cancel_nibble == 2..=count+1 -> SelectOption(cancel_nibble - 2) (`2` -> opt 0, `3` -> opt 1,
    //    `count+1` -> last option, `0xB` on 10 options -> opt 9).
    for (flags, opts, expected_val, expected_sys20) in [
        (0x22, vec!["No", "Yes"], 100, 0),
        (0x32, vec!["Heal", "Nothing"], 200, 1),
        (0x43, vec!["A", "B", "Back"], 300, 2),
    ] {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named(format!("c_sel_{flags:x}"));
        let mut cmds = vec![cmd(102, vec![flags], 0, opts.clone())];
        for i in 0..opts.len() {
            cmds.push(cmd(401, vec![(i + 2) as i32], 0, vec![]));
            cmds.push(cmd(
                121,
                vec![2_000_000, ((i + 1) * 100) as i32, 0, 0x04],
                1,
                vec![],
            ));
            cmds.push(cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]));
        }
        cmds.push(cmd(499, vec![], 0, vec![]));
        lib.register_program(prog.clone(), "c_sel", cmds);
        let mut vm = Vm::new(VmConfig::default());
        let mut world = WorldState::new();
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        vm.tick(&lib, &mut world, &cancel_in, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(0), expected_val);
        assert_eq!(world.globals.number(1), expected_sys20);
    }

    // 4. cancel_nibble > count+1 (e.g. `0x75`: cnt=5, cancel=7 -> idx 5, no 401[7]) -> exits to 499+1 with Sys[20]=5.
}

#[test]
fn issue149_op102_cancel_nibble_oob_filtered_and_all_empty_options() {
    let empty = InputState::default();
    let mut cancel_in = InputState::default();
    cancel_in.logical.buttons = 0x02;

    // 1. cancel_nibble > count+1 (e.g. `0x75`: cnt=5, cancel=7 -> idx 5, no 401[7]) -> exits to 499+1 with Sys[20]=5.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("c_oob".into());
        lib.register_program(
            prog.clone(),
            "c_oob",
            vec![
                cmd(102, vec![0x75], 0, vec!["1", "2", "3", "4", "5"]),
                cmd(401, vec![2], 0, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(401, vec![4], 0, vec![]),
                cmd(401, vec![5], 0, vec![]),
                cmd(401, vec![6], 0, vec![]),
                cmd(499, vec![], 0, vec![]),
                cmd(121, vec![2_000_000, 9_000_020, 0, 0], 0, vec![]),
            ],
        );
        let mut vm = Vm::new(VmConfig::default());
        let mut world = WorldState::new();
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        vm.tick(&lib, &mut world, &cancel_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_choice().is_none());
        assert_eq!(world.globals.number(0), 5);
    }

    // 5. Filtered empty option (`["A", "", "C"]`) with cancel_nibble=4 (raw idx 2 = "C") AND
    //    cancel_nibble=3 (raw idx 1 = hidden "") preserve exact target branch and Sys[20].
    for (flags, expected_val, expected_sys20) in [(0x43, 30, 2), (0x33, 20, 1)] {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named(format!("c_filt_{flags:x}"));
        lib.register_program(
            prog.clone(),
            "c_filt",
            vec![
                cmd(102, vec![flags], 0, vec!["A", "", "C"]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_000, 10, 0, 0x04], 1, vec![]),
                cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(121, vec![2_000_000, 20, 0, 0x04], 1, vec![]),
                cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]),
                cmd(401, vec![4], 0, vec![]),
                cmd(121, vec![2_000_000, 30, 0, 0x04], 1, vec![]),
                cmd(121, vec![2_000_001, 9_000_020, 0, 0], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut vm = Vm::new(VmConfig::default());
        let mut world = WorldState::new();
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(vm.active_choice().unwrap().options, vec!["A", "C"]);
        vm.tick(&lib, &mut world, &cancel_in, &mut VmSubsystems::default())
            .unwrap();
        assert_eq!(world.globals.number(0), expected_val);
        assert_eq!(world.globals.number(1), expected_sys20);
    }

    // 6. All-empty options (`["", ""]`) immediately auto-resolve via cancel_nibble without blocking;
    //    when preceded by `101`, waits for `101` confirm first instead of swallowing the message.
    {
        let mut lib = ProgramLibrary::new();
        let prog = ProgramId::Named("c_all_empty".into());
        lib.register_program(
            prog.clone(),
            "c_all_empty",
            vec![
                cmd(101, vec![], 0, vec!["Notice"]),
                cmd(102, vec![0x02], 0, vec!["", ""]),
                cmd(401, vec![2], 0, vec![]),
                cmd(121, vec![2_000_000, 10, 0, 0x04], 1, vec![]),
                cmd(401, vec![3], 0, vec![]),
                cmd(121, vec![2_000_000, 20, 0, 0x04], 1, vec![]),
                cmd(421, vec![0], 0, vec![]),
                cmd(121, vec![2_000_000, 88, 0, 0x04], 1, vec![]),
                cmd(499, vec![], 0, vec![]),
            ],
        );
        let mut vm = Vm::new(VmConfig::default());
        let mut world = WorldState::new();
        world.systems.set_number(9, 1_000_000);
        vm.spawn(FiberKind::Main, prog, VarContext::default(), &lib)
            .unwrap();
        // Tick 1: 101 reveals and tries to attach to all-empty 102 -> falls back to waiting on 101 confirm!
        vm.tick(&lib, &mut world, &empty, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_message().is_some());
        assert!(vm.active_choice().is_none());
        assert_eq!(world.globals.number(0), 0);
        // Tick 2: confirm 101 -> all-empty 102 immediately resolves into 421 without opening choice!
        let mut ok_in = InputState::default();
        ok_in.logical.buttons = 0x01;
        vm.tick(&lib, &mut world, &ok_in, &mut VmSubsystems::default())
            .unwrap();
        assert!(vm.active_message().is_none());
        assert!(vm.active_choice().is_none());
        assert_eq!(world.globals.number(0), 88);
    }
}
