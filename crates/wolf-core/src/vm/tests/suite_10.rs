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
