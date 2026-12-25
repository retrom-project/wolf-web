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
