//! Map event scripts for the synthetic acceptance game (`Map000`, `Map001`, `Map002`).

use super::binary::{MapEventSpec, build_map, encode_cmd, encode_gbk};

/// Builds Map 0 (`SynthStartMap`): exercises DXA v8 streaming BGM & `.ogv`, `op=221` native save
/// read, `op=123 0x500` POV, `op=160 kind=-2`, `op=1000 sub=0/1`, `op=255`/`op=256` XY array CSV
/// export+import, `op=222` COW patch onto `Save/System.sav`, multi-face `.ttc` text rendering,
/// and a 4-branch interactive Choice menu (including Map 2 `LogicHazard -> StuckDetector` room).
pub(super) fn build_map0() -> Vec<u8> {
    let mut cmds = build_map0_boot_cmds();
    cmds.extend(build_map0_choice_loop_cmds());
    let events = [MapEventSpec {
        id: 0,
        name: b"MainMenu",
        x: 0,
        y: 0,
        trigger: 1, // autorun
        commands: &cmds,
    }];
    build_map(b"SynthStartMap", 0, &events)
}

fn build_map0_boot_cmds() -> Vec<Vec<u8>> {
    let banner_text =
        encode_gbk("WOLF 综合验收 (TTC+DXA+OGV+SAV)\nV20=\\v[20] XY=\\v[25]/\\v[26] POV=\\v[30]");
    vec![
        // Play streaming WAV BGM from DXA v8 (`huffman_kb=12`) Data.wolf
        encode_cmd(140, &[0x0000, 0, 0, 80, 100], 0, &[b"BGM/stream_theme.wav"]),
        // Open looping Ogg Theora+Vorbis video from DXA v8 (`huffman_kb=12`) Data.wolf on Picture 5
        encode_cmd(
            150,
            &[0, 5, 0, 1, 1, 1, 255, 430, 24, 300, 0],
            0,
            &[b"Movie/test_clip.ogv"],
        ),
        // Show procedural banner image on Picture 6
        encode_cmd(
            150,
            &[0, 6, 0, 1, 1, 1, 255, 24, 360, 100, 0],
            0,
            &[b"Picture/banner.png"],
        ),
        // Read V[27] (=4242) from PC native Save/SaveData01.sav into V[20] via op=221
        encode_cmd(221, &[2_000_020, 1, 2_000_027], 0, &[]),
        // Poll op=123 device=0x0500 (POV D-Pad 0x501..0x502) into V[30], V[31]
        encode_cmd(123, &[2_000_030, 0x501], 0, &[]),
        encode_cmd(123, &[2_000_031, 0x502], 0, &[]),
        // Transition config kind=0 mask + kind=-2 keep-mask duration=6 + prepare(161) + start(162)
        encode_cmd(160, &[0, 20], 0, &[]),
        encode_cmd(160, &[-2, 6], 0, &[]),
        encode_cmd(161, &[], 0, &[]),
        encode_cmd(162, &[], 0, &[]),
        // Virtual mkdir (1000 sub=1) + `<<GET_DIRECTORY_EXIST>>` probe + JPEG (sub=0) & PNG (sub=4)
        // screenshots + gamepad rumble (sub=9)
        encode_cmd(1000, &[1], 0, &[b"Save/shots"]),
        encode_cmd(
            122,
            &[3_000_002, 0x500],
            0,
            &[b"<<GET_DIRECTORY_EXIST>>Save/shots"],
        ),
        encode_cmd(
            122,
            &[3_000_003, 0x500],
            0,
            &[b"<<GET_DIRECTORY_EXIST>>Data/"],
        ),
        encode_cmd(1000, &[0], 0, &[b"Save/shots/synth_boot.jpg"]),
        encode_cmd(1000, &[4], 0, &[b"Save/shots/synth_boot.png"]),
        encode_cmd(1000, &[9, 500, 120], 0, &[]),
        // op=255 write XY array 1 cells + op=256 CSV export -> import -> op=255 read back into V[25]
        encode_cmd(255, &[1, 0, 0, 0x0000, 11], 0, &[]),
        encode_cmd(255, &[1, 0, 1, 0x0000, 22], 0, &[]),
        encode_cmd(255, &[1, 1, 0, 0x0000, 33], 0, &[]),
        encode_cmd(255, &[1, 1, 1, 0x0000, 44], 0, &[]),
        encode_cmd(256, &[1, 0, 0, 0x1000, 2], 0, &[b"Save/xy_grid.csv"]),
        encode_cmd(256, &[2, 0, 0, 0x0000, 2], 0, &[b"Save/xy_grid.csv"]),
        encode_cmd(255, &[2, 1, 1, 0x1000, 2_000_025], 0, &[]),
        // op=256 VFS fallback CSV import from Data/xy_seed.csv (native WOLF BOM + "Array Data," header)
        encode_cmd(256, &[3, 0, 0, 0x0000, 3], 0, &[b"Data/xy_seed.csv"]),
        encode_cmd(255, &[3, 0, 1, 0x1000, 2_000_026], 0, &[]),
        encode_cmd(255, &[3, 1, 1, 0x1000, 2_000_028], 0, &[]),
        // Set S[1] = "Save/System.sav" and COW patch V[5]=99 onto Save/System.sav (op=222)
        encode_cmd(122, &[3_000_001, 0], 0, &[b"Save/System.sav"]),
        encode_cmd(121, &[2_000_005, 99, 0, 0], 0, &[]),
        encode_cmd(222, &[2_000_005, 3_000_001, 2_000_005], 0, &[]),
        // Status banner text picture rendered with our 4-face TTC font
        encode_cmd(
            150,
            &[0x20, 10, 0, 1, 1, 1, 255, 24, 24, 100, 0],
            0,
            &[&banner_text],
        ),
    ]
}

fn build_map0_choice_loop_cmds() -> Vec<Vec<u8>> {
    let opt1 = encode_gbk("1. 读取PC原生SaveData01 (进入Map1)");
    let opt2 = encode_gbk("2. 保存到Slot 2 (测试跨重载存档)");
    let opt3 = encode_gbk("3. 拒绝加载无地图System.sav");
    let opt4 = encode_gbk("4. 进入故障卡死房间 (LogicHazard->Stuck)");
    let saved_msg = encode_gbk("已保存到 Slot 2! V11=\\v[11]");
    let refused_msg = encode_gbk("无地图System.sav已安全拦截!");

    vec![
        encode_cmd(170, &[], 0, &[]),
        encode_cmd(102, &[0x04], 1, &[&opt1, &opt2, &opt3, &opt4]),
        // Branch 1: Load native SaveData01.sav (op=220 mode=1, slot=1) -> enters Map 1
        encode_cmd(401, &[1], 1, &[]),
        encode_cmd(220, &[1, 1], 2, &[]),
        // Branch 2: Save Slot 2 (V[11]=1337, op=220 mode=0, slot=2)
        encode_cmd(401, &[2], 1, &[]),
        encode_cmd(121, &[2_000_011, 1337, 0, 0], 2, &[]),
        encode_cmd(220, &[0, 2], 2, &[]),
        encode_cmd(
            150,
            &[0x20, 11, 0, 1, 1, 1, 255, 24, 100, 100, 0],
            2,
            &[&saved_msg],
        ),
        // Branch 3: Attempt to load mapless Save/System.sav (safely refused)
        encode_cmd(401, &[3], 1, &[]),
        encode_cmd(220, &[1, 3_000_001], 2, &[]),
        encode_cmd(
            150,
            &[0x20, 11, 0, 1, 1, 1, 255, 24, 100, 100, 0],
            2,
            &[&refused_msg],
        ),
        // Branch 4: Transfer Player (-1) to Map 2 (LogicHazard -> StuckDetector trigger room)
        encode_cmd(401, &[4], 1, &[]),
        encode_cmd(130, &[-1, 2, 2, 2, 0], 2, &[]),
        encode_cmd(171, &[], 2, &[]),
        encode_cmd(499, &[], 1, &[]),
        encode_cmd(498, &[], 0, &[]),
    ]
}

/// Builds Map 1 (`NativeRestoredMap1`): target map of PC native `Save/SaveData01.sav`.
pub(super) fn build_map1() -> Vec<u8> {
    let hud_text = encode_gbk("MAP 1 原生存档已完整恢复!\nV27=\\v[27] | S0=\\s[0]");
    let cmds = vec![
        encode_cmd(
            150,
            &[0x20, 30, 0, 1, 1, 1, 255, 24, 24, 100, 0],
            0,
            &[&hud_text],
        ),
        encode_cmd(121, &[2_000_001, 1, 0, 0], 0, &[]),
    ];
    let events = [MapEventSpec {
        id: 0,
        name: b"RestoredHud",
        x: 0,
        y: 0,
        trigger: 1,
        commands: &cmds,
    }];
    build_map(b"NativeRestoredMap1", 1, &events)
}

/// Builds Map 2 (`HazardStuckRoom`): deterministic `LogicHazard -> StuckDetector` trigger room.
///
/// 1. Executes a 2-iteration `op=179` loop calling missing CommonEvent `500_099`, emitting a
///    deduplicated `MISSING_COMMON_EVENT` (`CompatDegradeRisk::LogicHazard`, `repeat_count=2`)
///    recorded into `StuckReport.recent_events` as `compat_logic_hazard`.
/// 2. Disables player input (`op=126 [0x2F7]`) and blocks on an unreachable `op=102` Choice
///    so `StuckDetector` deterministically emits `StuckSeverity::Stuck`.
pub(super) fn build_map2_hazard_room() -> Vec<u8> {
    let hazard_banner = encode_gbk("故障卡死触发房间 (LogicHazard -> StuckDetector)");
    let wait_a = encode_gbk("锁定A");
    let wait_b = encode_gbk("锁定B");
    let cmds = vec![
        encode_cmd(
            150,
            &[0x20, 40, 0, 1, 1, 1, 255, 24, 24, 100, 0],
            0,
            &[&hazard_banner],
        ),
        // 2x repeated missing CommonEvent call -> deduplicated `compat_logic_hazard` (`repeat_count=2`)
        encode_cmd(179, &[2], 0, &[]),
        encode_cmd(210, &[500_099, 0], 1, &[]),
        encode_cmd(498, &[], 0, &[]),
        // Disable logical + raw mouse/keyboard/pad input and block on unreachable Choice to trigger StuckDetector
        encode_cmd(126, &[0x2F7], 0, &[]),
        encode_cmd(126, &[0x1000_0103], 0, &[]),
        encode_cmd(102, &[0x02], 0, &[&wait_a, &wait_b]),
        encode_cmd(401, &[1], 0, &[]),
        encode_cmd(401, &[2], 0, &[]),
        encode_cmd(499, &[], 0, &[]),
    ];
    let events = [MapEventSpec {
        id: 0,
        name: b"HazardTrigger",
        x: 0,
        y: 0,
        trigger: 1,
        commands: &cmds,
    }];
    build_map(b"HazardStuckRoom", 2, &events)
}
