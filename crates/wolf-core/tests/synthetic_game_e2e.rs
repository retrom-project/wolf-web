//! End-to-end headless synthetic WOLF RPG Editor game integration tests for `WolfEngine`.
//!
//! Constructs real binary `Game.dat`, `Game.ini`, `SysDatabase.dat`, `DataBase.dat`,
//! `CDataBase.dat`, `CommonEvent.dat`, `TileSetData.dat`, and `.mps` map files, boots
//! `WolfEngine::boot` over an in-memory `AssetHost` + `InMemorySaveStore`, and drives:
//! boot -> initial map BGM -> autorun intro (`106`/`1000` compat, `101` message UI quads,
//! `102` choice UI quads) -> player walking + decide trigger -> `130` map transfer ->
//! `220` save + `221` slot variable/string read + `222` slot patch -> fresh `WolfEngine`
//! boot + restore!

use std::collections::BTreeMap;
use wolf_core::engine::{
    CHOICE_OVERLAY_PICTURE_ID_BASE, EngineConfig, MESSAGE_OVERLAY_PICTURE_ID, WolfEngine,
};
use wolf_core::host::{
    AssetHost, AudioBus, AudioCommand, DiagnosticSeverity, ExecutionMode, HostError,
    InMemorySaveStore, InputState,
};
use wolf_core::render_scene::{RenderLayer, TextureRef};
use wolf_core::save::{SaveSlotRef, inspect_slot_header};

// ---- Minimal real WOLF binary encoders (uncompressed UTF-8 WOLF 3.x / 2.x formats) ----

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_bytes(out: &mut Vec<u8>, data: &[u8]) {
    push_u32(out, data.len() as u32);
    out.extend_from_slice(data);
}

fn push_str(out: &mut Vec<u8>, text: &str) {
    let mut raw = text.as_bytes().to_vec();
    raw.push(0);
    push_bytes(out, &raw);
}

fn push_cmd(out: &mut Vec<u8>, opcode: u32, args: &[i32], indent: u8, strings: &[&str]) {
    out.push((args.len() + 1) as u8);
    push_u32(out, opcode);
    for &arg in args {
        push_i32(out, arg);
    }
    out.push(indent);
    out.push(strings.len() as u8);
    for s in strings {
        push_str(out, s);
    }
    out.push(0); // terminator (no movement route)
}

fn build_game_dat(title: &str, width: i16, height: i16) -> Vec<u8> {
    let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55]; // UTF-8
    let mut config = vec![0u8; 40];
    config[0] = 32; // tile size = 32px
    config[1] = 4; // 4 directions
    config[7] = 3; // 3 animation patterns
    config[8] = 1; // full-tile step width (2 half-tiles)
    config[36] = 2; // collision layer limit = 2
    push_bytes(&mut out, &config);
    push_u32(&mut out, 8); // string_count
    push_str(&mut out, title);
    push_str(&mut out, "0000-0000");
    push_bytes(&mut out, b"KEY");
    push_str(&mut out, "FontMain");
    push_str(&mut out, "");
    push_str(&mut out, "");
    push_str(&mut out, "");
    push_str(&mut out, "CharaChip/hero.png");

    let size_pos = out.len();
    push_u32(&mut out, 0); // patched below
    push_u32(&mut out, 0); // unknown_size
    let word_count = 24usize;
    push_u32(&mut out, word_count as u32);
    let mut words = vec![0i16; word_count];
    words[15] = 229; // decoy non-version word (WOLF 3.50 value)
    words[16] = width;
    words[17] = height;
    words[18] = 369; // native engine version word (WOLF 3.50)
    words[22] = 1000;
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let declared = (out.len() - 1) as u32;
    out[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    out
}

fn push_db_type(body: &mut Vec<u8>, fields: &[u32], rows: &[(&[i32], &[&str])]) {
    body.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(body, 0);
    push_u32(body, fields.len() as u32);
    for &f in fields {
        push_u32(body, f);
    }
    push_u32(body, rows.len() as u32);
    for &(ints, strs) in rows {
        for &n in ints {
            push_i32(body, n);
        }
        for &s in strs {
            push_str(body, s);
        }
    }
}

fn build_database(types: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let version: u8 = 0xC3; // uncompressed UTF-8
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, version,
    ];
    types(&mut out);
    out.push(version);
    out
}

fn build_sys_database() -> Vec<u8> {
    build_database(|body| {
        push_u32(body, 8); // 8 types (0..=7)
        // Type 0: Map list (0=path, 1=bgm_row, 2=bgs_row, 3=unused, 4=unused, 5=bgm_file, 6=bgs_file)
        push_db_type(
            body,
            &[2000, 1000, 1001, 1002, 1003, 2001, 2002],
            &[
                (&[0, -2, 0, 0], &["MapData/Map000.mps", "", ""]),
                (&[1, -2, 0, 0], &["MapData/Map001.mps", "", ""]),
            ],
        );
        // Type 1: BGM table (0=path, 1=vol, 2=pitch, 3=loop_start_ms)
        push_db_type(
            body,
            &[2000, 1000, 1001, 1002],
            &[
                (&[80, 100, 0], &["BGM/town.ogg"]),
                (&[90, 100, 500], &["BGM/dungeon.ogg"]),
            ],
        );
        // Type 2: BGS table
        push_db_type(body, &[2000, 1000, 1001, 1002], &[]);
        // Type 3: SE table
        push_db_type(
            body,
            &[2000, 1000, 1001, 1002],
            &[(&[85, 100, 0], &["SE/ok.wav"])],
        );
        // Types 4..=6: empty placeholders
        for _ in 4..=6 {
            push_db_type(body, &[1000], &[(&[0], &[])]);
        }
        // Type 7: Initial start position (0=map_id, 1=start_x, 2=start_y)
        push_db_type(body, &[1000, 1001, 1002], &[(&[0, 1, 2], &[])]);
    })
}

fn build_empty_database() -> Vec<u8> {
    build_database(|body| {
        push_u32(body, 1);
        push_db_type(body, &[1000, 2000], &[(&[10], &["Default"])]);
    })
}

fn build_tileset_data() -> Vec<u8> {
    let version: u8 = 0xD3; // 32-slot UTF-8
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, version,
    ];
    push_u32(&mut out, 1); // 1 tileset
    push_str(&mut out, "MainSet");
    push_str(&mut out, "MapChip/base.png");
    for _ in 1..32 {
        push_str(&mut out, "");
    }
    out.push(0xFF);
    let total_slots = 40usize;
    push_u32(&mut out, total_slots as u32);
    out.extend(std::iter::repeat_n(0u8, total_slots));
    out.push(0xFF);
    push_u32(&mut out, total_slots as u32);
    for _ in 0..total_slots {
        push_i32(&mut out, 0); // all passable
    }
    out.push(version);
    out
}

fn build_common_events() -> Vec<u8> {
    let version: u8 = 0x92; // uncompressed UTF-8 with CommonTail
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x43, 0x00, version,
    ];
    push_u32(&mut out, 2); // 2 common events

    // Common 0 ("SaveAndInspect"):
    // 0: 220 Save slot 1
    // 1: 121 V[42] = 111 (runs after 220 save — NOT stored in slot 1!)
    // 2: 221 Read slot 1 Sys[24] (9_000_024) -> V[82] (expects 1: slot exists!)
    // 3: 221 Read slot 9 Sys[24] (9_000_024) -> V[83] (expects 0: missing slot!)
    // 4: 221 Read slot 1 V[42] -> V[80] (expects 777)
    // 5: 221 Read slot 1 S[5]  -> S[80] (expects "Dungeon Gate")
    // 6: 121 V[81] = 888
    // 7: 222 Patch slot 1 V[42] = V[81] (888)
    push_common_event(&mut out, 0, "SaveAndInspect", 0, |cmds| {
        push_u32(cmds, 8);
        push_cmd(cmds, 220, &[0, 1], 0, &[]);
        push_cmd(cmds, 121, &[2_000_042, 111, 0, 0x04 | 0x08], 0, &[]);
        push_cmd(cmds, 221, &[2_000_082, 1, 9_000_024, 0], 0, &[]);
        push_cmd(cmds, 221, &[2_000_083, 9, 9_000_024, 0], 0, &[]);
        push_cmd(cmds, 221, &[2_000_080, 1, 2_000_042, 0], 0, &[]);
        push_cmd(cmds, 221, &[3_000_080, 1, 3_000_005, 0], 0, &[]);
        push_cmd(cmds, 121, &[2_000_081, 888, 0, 0x04 | 0x08], 0, &[]);
        push_cmd(cmds, 222, &[2_000_081, 1, 2_000_042, 0], 0, &[]);
    });

    // Common 1 ("QuitGame"): 175 Exit
    push_common_event(&mut out, 1, "QuitGame", 0, |cmds| {
        push_u32(cmds, 1);
        push_cmd(cmds, 175, &[], 0, &[]);
    });

    out.push(version);
    out
}

fn push_common_event(
    out: &mut Vec<u8>,
    id: u32,
    name: &str,
    cond_flags: u8,
    write_cmds: impl FnOnce(&mut Vec<u8>),
) {
    out.push(0x8E);
    push_u32(out, id);
    let mut cond = [0u8; 11];
    cond[0] = cond_flags;
    out.extend_from_slice(&cond);
    push_str(out, name);
    write_cmds(out);
    push_str(out, "");
    push_str(out, "");
    out.push(0x8F);
    push_u32(out, 0); // arg_names
    push_u32(out, 0); // arg_special_types
    push_u32(out, 0); // arg_choice_strings
    push_u32(out, 0); // arg_choice_values
    out.extend_from_slice(&[0u8; 29]); // unknown7
    for _ in 0..100 {
        push_str(out, "");
    }
    out.push(0x91);
    push_str(out, "");
    out.push(0x92);
    push_str(out, "");
    push_i32(out, 0);
    out.push(0x92);
}

struct PageBuilder {
    graphic: String,
    direction: u8,
    trigger: u8,
    cond_op: u8,
    cond_var: i32,
    cond_val: i32,
    commands_count: u32,
    commands_bytes: Vec<u8>,
}

struct EventBuilder {
    id: u32,
    name: String,
    x: u32,
    y: u32,
    pages: Vec<PageBuilder>,
}

fn build_map_mps(label: &str, width: u32, height: u32, events: &[EventBuilder]) -> Vec<u8> {
    let version = 100u32; // uncompressed UTF-8, 3 layers, no extension bytes
    let mut out = vec![0u8; 10];
    out.extend_from_slice(b"WOLFM\0");
    out.push(0x55); // UTF-8
    out.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut out, version);
    out.push(0x66);

    push_str(&mut out, label);
    push_u32(&mut out, 0); // tileset 0
    push_u32(&mut out, width);
    push_u32(&mut out, height);
    push_u32(&mut out, events.len() as u32);
    // 3 layers of tile words (layer 0 = base tile 0, layers 1..2 = transparent autotile 100_000)
    let cells = (width * height) as usize;
    for _ in 0..cells {
        push_i32(&mut out, 0);
    }
    for _ in 0..(cells * 2) {
        push_i32(&mut out, 100_000);
    }

    for ev in events {
        out.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
        push_u32(&mut out, ev.id);
        push_str(&mut out, &ev.name);
        push_u32(&mut out, ev.x);
        push_u32(&mut out, ev.y);
        push_u32(&mut out, ev.pages.len() as u32);
        out.extend_from_slice(&[0, 0, 0, 0]);
        for page in &ev.pages {
            out.push(0x79);
            push_i32(&mut out, -1); // tile_id
            push_str(&mut out, &page.graphic);
            out.extend_from_slice(&[page.direction, 1, 255, 0]);
            let mut cond = [0u8; 37];
            cond[0] = page.trigger;
            cond[1] = page.cond_op;
            cond[5..9].copy_from_slice(&page.cond_var.to_le_bytes());
            cond[21..25].copy_from_slice(&page.cond_val.to_le_bytes());
            out.extend_from_slice(&cond);
            out.extend_from_slice(&[2, 3, 3, 0]); // movement
            out.push(0x02); // walk_anim
            out.push(0x00); // route_flags
            push_u32(&mut out, 0); // routes count
            push_u32(&mut out, page.commands_count);
            out.extend_from_slice(&page.commands_bytes);
            push_u32(&mut out, 4); // features_count
            out.extend_from_slice(&[0, 0, 0, 0]); // shadow, col_w, col_h, page_transfer
            out.push(0x7A);
        }
        out.push(0x70);
    }
    out.push(0x66);
    out
}

fn build_map0() -> Vec<u8> {
    // Event 0: Autorun Intro (Page 0 when V[1]==0, Page 1 empty when V[1]==1)
    let mut intro_cmds = Vec::new();
    push_cmd(&mut intro_cmds, 106, &[], 0, &["release debug msg"]);
    push_cmd(&mut intro_cmds, 1000, &[], 0, &[]); // optional external/Steam compat command
    push_cmd(&mut intro_cmds, 122, &[3_000_000, 0x000], 0, &["Hero"]); // S[0] = "Hero"
    push_cmd(&mut intro_cmds, 101, &[], 0, &["Welcome, \\s[0]!"]);
    push_cmd(
        &mut intro_cmds,
        102,
        &[0x50 | 2],
        0,
        &["Enter Dungeon", "Stay"],
    );
    push_cmd(&mut intro_cmds, 401, &[1], 0, &[]);
    push_cmd(
        &mut intro_cmds,
        121,
        &[2_000_001, 1, 0, 0x04 | 0x08],
        1,
        &[],
    ); // V[1] = 1
    push_cmd(&mut intro_cmds, 401, &[2], 0, &[]);
    push_cmd(
        &mut intro_cmds,
        121,
        &[2_000_001, 2, 0, 0x04 | 0x08],
        1,
        &[],
    );
    push_cmd(&mut intro_cmds, 499, &[], 0, &[]);

    let intro = EventBuilder {
        id: 0,
        name: "Intro".into(),
        x: 0,
        y: 0,
        pages: vec![
            PageBuilder {
                graphic: String::new(),
                direction: 2,
                trigger: 1, // Auto
                cond_op: 0,
                cond_var: 0,
                cond_val: 0,
                commands_count: 10,
                commands_bytes: intro_cmds,
            },
            PageBuilder {
                graphic: String::new(),
                direction: 2,
                trigger: 0,            // Idle once V[1] >= 1
                cond_op: (1 << 4) | 1, // V[1] >= 1
                cond_var: 2_000_001,
                cond_val: 1,
                commands_count: 0,
                commands_bytes: Vec::new(),
            },
        ],
    };

    // Event 1: Gatekeeper NPC at (3, 2) (player starts at (1, 2), walks right 1 tile to (2, 2) and presses confirm!)
    let mut gate_cmds = Vec::new();
    push_cmd(
        &mut gate_cmds,
        121,
        &[2_000_042, 777, 0, 0x04 | 0x08],
        0,
        &[],
    );
    push_cmd(
        &mut gate_cmds,
        122,
        &[3_000_005, 0x000],
        0,
        &["Dungeon Gate"],
    );
    push_cmd(&mut gate_cmds, 130, &[-1, 2, 2, 1, 0], 0, &[]); // transfer Player (-1) to Map 1 (2, 2)

    let gatekeeper = EventBuilder {
        id: 1,
        name: "Gatekeeper".into(),
        x: 3,
        y: 2,
        pages: vec![PageBuilder {
            graphic: "CharaChip/npc.png".into(),
            direction: 4, // facing left toward player
            trigger: 0,   // Decide key
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 3,
            commands_bytes: gate_cmds,
        }],
    };

    build_map_mps("Town", 6, 5, &[intro, gatekeeper])
}

fn build_map1() -> Vec<u8> {
    // Event 0: Save Shrine at (3, 2) (player lands at (2, 2) facing right -> confirm triggers SaveAndInspect!)
    let mut shrine_cmds = Vec::new();
    push_cmd(&mut shrine_cmds, 300, &[0, 0], 0, &["SaveAndInspect"]);

    let shrine = EventBuilder {
        id: 0,
        name: "SaveShrine".into(),
        x: 3,
        y: 2,
        pages: vec![PageBuilder {
            graphic: "CharaChip/shrine.png".into(),
            direction: 2,
            trigger: 0,
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 1,
            commands_bytes: shrine_cmds,
        }],
    };

    build_map_mps("Dungeon", 6, 5, &[shrine])
}

struct MemoryAssets {
    files: BTreeMap<String, Vec<u8>>,
    dims: BTreeMap<String, [u32; 2]>,
}

impl MemoryAssets {
    fn synthetic_game() -> Self {
        let mut files = BTreeMap::new();
        files.insert(
            "BasicData/Game.dat".into(),
            build_game_dat("SyntheticQuest", 320, 240),
        );
        files.insert(
            "Game.ini".into(),
            b"SEandBGM=3\nWindowModeFlag=1\n".to_vec(),
        );
        files.insert("BasicData/SysDatabase.dat".into(), build_sys_database());
        files.insert("BasicData/DataBase.dat".into(), build_empty_database());
        files.insert("BasicData/CDataBase.dat".into(), build_empty_database());
        files.insert("BasicData/CommonEvent.dat".into(), build_common_events());
        files.insert("BasicData/TileSetData.dat".into(), build_tileset_data());
        files.insert("MapData/Map000.mps".into(), build_map0());
        files.insert("MapData/Map001.mps".into(), build_map1());

        let mut dims = BTreeMap::new();
        dims.insert("MapChip/base.png".into(), [256, 256]);
        dims.insert("CharaChip/hero.png".into(), [96, 128]);
        dims.insert("CharaChip/npc.png".into(), [96, 128]);
        dims.insert("CharaChip/shrine.png".into(), [96, 128]);
        dims.insert("Picture/window_skin.png".into(), [36, 36]); // valid 3x3 9-slice
        Self { files, dims }
    }
}

impl AssetHost for MemoryAssets {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }

    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        self.dims
            .get(path)
            .copied()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }
}

fn confirm_input() -> InputState {
    let mut inp = InputState::default();
    inp.logical.buttons = 1;
    inp
}

fn dir_input(dir: i32) -> InputState {
    let mut inp = InputState::default();
    inp.logical.directions[0] = dir;
    inp
}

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

    // 2. Tick 1: autorun intro runs 106 (silent), 1000 (Compat warning), sets S[0]="Hero", opens 101 Message!
    let out1 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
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
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(out1_mid.render_scene.text_overlays[0].text, "Welc");
    let mut out2 = out1_mid;
    for _ in 0..4 {
        out2 = engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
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

    // 4. Navigate down -> up, confirm "Enter Dungeon" -> V[1] = 1, intro switches to Page 1!
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    engine
        .step_tick(&dir_input(2), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.vm.active_choice().unwrap().cursor, 1);
    engine
        .step_tick(&dir_input(8), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.vm.active_choice().unwrap().cursor, 0);
    engine
        .step_tick(&confirm_input(), &mut assets, &mut saves)
        .unwrap();
    assert!(engine.vm.active_choice().is_none());
    assert_eq!(engine.world.globals.number(1), 1);
    assert_eq!(
        engine.scene.as_ref().unwrap().actor(0).unwrap().active_page,
        Some(1)
    );

    // 5. Release confirm and walk player right from (1, 2) -> (2, 2) facing right (toward Gatekeeper at (3, 2))
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    for _ in 0..20 {
        engine
            .step_tick(&dir_input(6), &mut assets, &mut saves)
            .unwrap();
        if engine.scene.as_ref().unwrap().player.position == [4, 4]
            && engine.scene.as_ref().unwrap().player.step.is_none()
        {
            break;
        }
    }
    assert_eq!(engine.scene.as_ref().unwrap().player.position, [4, 4]);
    assert_eq!(engine.scene.as_ref().unwrap().player.direction, 6);

    // 6. Press confirm -> triggers Gatekeeper NPC -> sets V[42]=777, S[5]="Dungeon Gate", executes 130 MapTransfer to Map 1!
    let transfer_out = engine
        .step_tick(&confirm_input(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(transfer_out.active_map_id, Some(1));
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 1);
    assert_eq!(engine.scene.as_ref().unwrap().player.position, [4, 4]);
    assert_eq!(engine.world.globals.number(42), 777);
    assert_eq!(engine.world.globals.string(5), "Dungeon Gate");
    assert_eq!(engine.audio.active_bgm_path(), Some("BGM/dungeon.ogg"));
    assert!(transfer_out.audio_commands.iter().any(|c| {
        matches!(c, AudioCommand::StartVoice { bus: AudioBus::Bgm, path, .. } if path == "BGM/dungeon.ogg")
    }));

    // 7. On Map 1, face right toward SaveShrine at (3, 2), release confirm, press confirm -> runs Common 0 ("SaveAndInspect"):
    //    - Tick A: 220 Save Slot 1 commits snapshot (with V[42]=777, S[5]="Dungeon Gate", PC after 220!)
    //    - Tick B: resumes after 220, sets live V[42]=111, runs 221 read slot 1 -> V[80]=777 / S[80]="Dungeon Gate",
    //              then runs 222 patching slot 1 V[42]=888!
    engine.scene.as_mut().unwrap().player.direction = 6;
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    engine
        .step_tick(&confirm_input(), &mut assets, &mut saves)
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();

    assert_eq!(engine.world.globals.number(42), 111); // live value changed post-save
    assert_eq!(engine.world.globals.number(82), 1); // 221 Sys[24] (`9_000_024`) detects existing slot 1!
    assert_eq!(engine.world.globals.number(83), 0); // 221 Sys[24] (`9_000_024`) reports 0 for empty slot 9!
    assert_eq!(engine.world.globals.number(80), 777); // 221 saw pre-mutation saved value!
    assert_eq!(engine.world.globals.string(80), "Dungeon Gate");

    // Inspect slot 1 header directly via save::inspect_slot_header
    let header = inspect_slot_header(&saves, &SaveSlotRef::Numbered(1), "SyntheticQuest")
        .unwrap()
        .unwrap();
    assert_eq!(header.map_id, 1);
    assert_eq!(header.player_tile, [2, 2]);

    // 8. Boot a BRAND-NEW WolfEngine from scratch (starts on Map 0 with V[42]=0) and restore Slot 1!
    let mut restored = WolfEngine::boot(&mut assets, &mut saves, cfg).unwrap();
    assert_eq!(restored.scene.as_ref().unwrap().map_id, 0);
    assert_eq!(restored.world.globals.number(42), 0);

    restored
        .load_from_save_slot(&saves, &SaveSlotRef::Numbered(1))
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
        .step_tick(&InputState::default(), &mut assets, &mut saves)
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

    // 9. Also verify script-driven `220` Load (`args = [1, 1]`) restores from a freshly booted engine!
    let mut script_load_engine =
        WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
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
        .step_tick(&InputState::default(), &mut assets, &mut saves)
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
            .any(|q| matches!(q.texture, wolf_core::render_scene::TextureRef::SolidWhite))
    );
    assert_eq!(
        engine.scene.as_ref().unwrap().actor(-3).unwrap().graphic,
        "CharaChip/npc.png"
    );

    // Calling `reset_to_title` cleanly reboots to tick 0 while preserving `render_scale` & saves,
    // and sets `Sys[120] = 2` (reset via `[タイトル画面へ]`) while fresh boot sets `0`!
    use wolf_core::host::SaveStore;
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

#[test]
fn milestone3_e2e_real_text_metrics_rich_102_choice_alignment_and_zero_clipping() {
    use wolf_core::host::{GlyphMetrics, HostError, TextMeasureStyle, TextMetricsProvider};
    use wolf_core::render_scene::{DynamicTextRunKind, QuadGeometry, RenderLayer};

    struct WideFontMetrics;
    impl TextMetricsProvider for WideFontMetrics {
        fn measure_text(
            &mut self,
            text: &str,
            style: &TextMeasureStyle,
        ) -> Result<GlyphMetrics, HostError> {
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
            Ok(GlyphMetrics {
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
    assert!(
        cursor_y <= choice0.rect[1]
            && choice0.rect[1] + choice0.rect[3] <= cursor_y + cursor_h + 0.5,
        "cursor bar [{cursor_y}..{}] must enclose choice0 [{}, {}]",
        cursor_y + cursor_h,
        choice0.rect[1],
        choice0.rect[1] + choice0.rect[3]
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

#[test]
fn restore_snapshot_loads_cross_map_caller_frames_and_reverts_later_user_db_edits() {
    use wolf_core::arithmetic::{DatabaseAddress, DatabaseKind};
    use wolf_core::save::read_slot_bytes;
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::{DatabaseValue, VarContext};

    // Customize synthetic game with a 2-table User DB (`DataBase.dat`), a Map 1 event that calls
    // Common 50 (which transfers to Map 0 + saves Slot 1 while Map 1 Ev 0 stays on the call stack,
    // then returns to Map 1 Ev 0 to write V[77] = 42!).
    let mut assets = MemoryAssets::synthetic_game();

    // Build User DB (`BasicData/DataBase.dat`) with 2 tables:
    // - Table 0: unmodified boot table (row 0 = 100, "UNMODIFIED_USER_TABLE0_SENTINEL")
    // - Table 1: mutated before Save Slot 1 (row 0 = 200 -> 111)
    let udb = build_database(|body| {
        push_u32(body, 2);
        push_db_type(
            body,
            &[1000, 2000],
            &[(&[100], &["UNMODIFIED_USER_TABLE0_SENTINEL"])],
        );
        push_db_type(body, &[1000, 2000], &[(&[200], &["UserTable1"])]);
    });
    assets.files.insert("BasicData/DataBase.dat".into(), udb);

    // Map 1 Ev 0: calls Common 50 (`210 [500_050, 0]`), then on return writes V[77] = 42!
    let mut m1_ev0_cmds = Vec::new();
    push_cmd(&mut m1_ev0_cmds, 210, &[500_050, 0], 0, &[]);
    push_cmd(
        &mut m1_ev0_cmds,
        121,
        &[2_000_077, 42, 0, 0x04 | 0x08],
        0,
        &[],
    );
    let m1_ev0 = EventBuilder {
        id: 0,
        name: "CrossMapCaller".into(),
        x: 3,
        y: 2,
        pages: vec![PageBuilder {
            graphic: "CharaChip/shrine.png".into(),
            direction: 2,
            trigger: 0,
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 2,
            commands_bytes: m1_ev0_cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map001.mps".into(),
        build_map_mps("Dungeon", 6, 5, &[m1_ev0]),
    );

    let mut saves = InMemorySaveStore::new();
    let cfg = EngineConfig {
        execution_mode: ExecutionMode::Compat,
        ..EngineConfig::default()
    };
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, cfg.clone()).unwrap();

    // Register Common 50: transfers to Map 0 (`130`), then saves Slot 1 (`220 [0, 1]`), then waits 1 tick (`180 [1]`)
    let mk = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let common50_cmds = vec![
        mk(130, vec![-1, 1, 2, 0, 0]),
        mk(220, vec![0, 1]),
        mk(180, vec![1]),
    ];
    engine.library.register_program(
        ProgramId::Common(50),
        "CrossMapAutoSave",
        common50_cmds.clone(),
    );

    // Load Map 1, mutate User table 1 (`200 -> 111`), and spawn Map 1 Ev 0 on Main!
    engine.load_map(1, [4, 4], None, &mut assets).unwrap();
    engine
        .world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(111),
        )
        .unwrap();
    engine
        .vm
        .spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 0,
            },
            VarContext {
                map_id: Some(1),
                event_id: Some(0),
                common_event: None,
            },
            &engine.library,
        )
        .unwrap();

    // Step until Slot 1 is saved (after `130` transferred scene back to Map 0 while Map 1 Ev 0 is still on stack!)
    let empty = InputState::default();
    for _ in 0..3 {
        engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }
    let slot1_bytes = read_slot_bytes(&saves, &SaveSlotRef::Numbered(1))
        .unwrap()
        .expect("Slot 1 must be saved");
    assert!(
        !String::from_utf8_lossy(&slot1_bytes).contains("UNMODIFIED_USER_TABLE0_SENTINEL"),
        "unmodified User table 0 must not be serialized into Slot 1"
    );
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);

    // Boot a FRESH engine (starts on Map 0 — Map 1 is NEVER loaded into `fresh.library`!)
    // Also mutate User table 0 (`100 -> 888`) and table 1 (`200 -> 222`) BEFORE restoring Slot 1.
    let mut fresh = WolfEngine::boot(&mut assets, &mut saves, cfg).unwrap();
    fresh
        .library
        .register_program(ProgramId::Common(50), "CrossMapAutoSave", common50_cmds);
    assert!(
        fresh
            .library
            .get(&ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 0,
            })
            .is_none(),
        "fresh engine must not have Map 1 registered before restore"
    );
    fresh
        .world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(888),
        )
        .unwrap();
    fresh
        .world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(222),
        )
        .unwrap();

    // Restore Slot 1 with assets -> official WOLF `220` Load clears Save-Menu/cross-map VM
    // fibers (`Sys[12]=0, Sys[13]=0, Sys[20]=-1`) while reverting User table 0 (`888 -> 100`)
    // and restoring User table 1 (`222 -> 111`) cleanly!
    fresh
        .load_from_save_slot_with_assets(&saves, &SaveSlotRef::Numbered(1), &mut assets)
        .unwrap();
    assert!(
        !fresh.vm.is_main_active(),
        "restore_snapshot_with_assets must clear active Save-Menu/event fibers per official WOLF spec"
    );
    assert_eq!(fresh.world.systems.number(12), 0);
    assert_eq!(fresh.world.systems.number(13), 0);
    assert_eq!(fresh.world.systems.number(20), -1);
    assert_eq!(
        fresh
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        100,
        "later User table 0 edit (888) must be cleanly reverted to boot baseline (100)"
    );
    assert_eq!(
        fresh
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            })
            .unwrap(),
        111
    );

    // Step fresh engine: cleared Save-Menu fiber does NOT execute Map 1 Ev 0's post-save tail (`V[77]` stays `0`).
    for _ in 0..3 {
        fresh.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }
    assert_eq!(fresh.world.globals.number(77), 0);

    // Re-saving to Slot 2 preserves restored User table 1 (`111`) while still omitting User table 0!
    let slot2 = fresh.create_snapshot();
    let slot2_bytes = slot2.encode().unwrap();
    assert!(!String::from_utf8_lossy(&slot2_bytes).contains("UNMODIFIED_USER_TABLE0_SENTINEL"));
    wolf_core::save::save_snapshot(&mut saves, &SaveSlotRef::Numbered(2), &slot2).unwrap();
    let mut fresh2 = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    fresh2
        .load_from_save_slot(&saves, &SaveSlotRef::Numbered(2))
        .unwrap();
    assert_eq!(
        fresh2
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            })
            .unwrap(),
        111
    );
}

#[test]
fn milestone6_e2e_sys8_font_custom_msg_window_offscreen_102_cull_and_125_decide() {
    // Customize synthetic 320x240 game: Map 0 autorun Ev 0 sets Sys[8]=10, Sys[1]=20, Sys[2]=178,
    // Sys[3]=-1000, Sys[4]=-1000, shows `@2\nHello Tiny` (custom pos, no fallback navy box,
    // font 10, Sys[0]=2), then shows off-screen `102` Choice (0 quads/overlays emitted, Sys[20] tracks 0 -> 1!).
    let mut assets = MemoryAssets::synthetic_game();
    assets.files.insert(
        "BasicData/Game.dat".into(),
        build_game_dat("M6UI", 320, 240),
    );

    let mut cmds = Vec::new();
    push_cmd(&mut cmds, 121, &[9_000_008, 10, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_001, 20, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_002, 178, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_003, -1000, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_004, -1000, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 101, &[], 0, &["@2\nHello Tiny"]);
    push_cmd(&mut cmds, 102, &[0x02], 0, &["New", "Load"]);
    push_cmd(&mut cmds, 401, &[1], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_001, 1, 0, 0], 1, &[]);
    push_cmd(&mut cmds, 401, &[2], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_001, 2, 0, 0], 1, &[]);
    push_cmd(&mut cmds, 499, &[], 0, &[]);

    let ev0 = EventBuilder {
        id: 0,
        name: "AutoUI".into(),
        x: 0,
        y: 0,
        pages: vec![PageBuilder {
            graphic: String::new(),
            direction: 2,
            trigger: 1, // Auto (fires while V[1] == 0 so selecting an option completes the event)
            cond_op: (2 << 4) | 1,
            cond_var: 2_000_001,
            cond_val: 0,
            commands_count: 12,
            commands_bytes: cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map000.mps".into(),
        build_map_mps("UI", 10, 8, &[ev0]),
    );

    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    // Sys[20] must boot to -1 (no active choice)
    assert_eq!(eng.world.systems.number(20), -1);

    let empty = InputState::default();
    let t1 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    // Custom Sys[1,2]=(20,178), Sys[8]=10, @2 stripped into Sys[0]=2, Sys[12]=1, ZERO fallback navy box!
    // On open tick (frame 0), 0 chars are revealed yet so custom-positioned text emits no premature overlay.
    assert_eq!(eng.world.systems.number(0), 2);
    assert_eq!(eng.world.systems.number(12), 1);
    assert_eq!(eng.world.systems.number(13), 1);
    assert_eq!(
        t1.render_scene
            .quads
            .iter()
            .filter(|q| matches!(q.layer, RenderLayer::UiPicture(900_000..=900_009)))
            .count(),
        0,
        "custom Sys[1]/Sys[2] message must suppress fallback dark-navy box"
    );
    assert!(
        t1.render_scene
            .text_overlays
            .iter()
            .all(|o| o.picture_id != MESSAGE_OVERLAY_PICTURE_ID),
        "custom Sys[1]/Sys[2] message must omit empty text overlay before chars reveal"
    );
    // Step 4 ticks at default Sys[9]=120 (4 units/tick) -> "Hello Tiny" (10 chars) finishes
    // revealing AND immediately attaches to the following off-screen `102` Choice
    // (`Sys[12] == 1 && Sys[20] == 0`), keeping the message visible while culling choice quads!
    let mut t_revealed = t1;
    for _ in 0..4 {
        t_revealed = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }
    let msg_ov = t_revealed
        .render_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == MESSAGE_OVERLAY_PICTURE_ID)
        .unwrap();
    assert_eq!(msg_ov.font_size, 10);
    assert_eq!(msg_ov.text, "Hello Tiny");
    assert_eq!(msg_ov.rect[0] + msg_ov.runs[0].x as f32, 20.0);
    assert_eq!(msg_ov.rect[1] + msg_ov.runs[0].y as f32, 178.0);
    assert!(msg_ov.rect[0] + msg_ov.rect[2] <= 320.0);
    assert_eq!(eng.world.systems.number(12), 1);
    assert_eq!(eng.world.systems.number(20), 0);
    assert_eq!(
        t_revealed
            .render_scene
            .quads
            .iter()
            .filter(|q| matches!(q.layer, RenderLayer::UiPicture(900_100..=900_199)))
            .count(),
        0,
        "off-screen Sys[3]/Sys[4] 102 choice must emit zero quads"
    );
    assert!(
        t_revealed
            .render_scene
            .text_overlays
            .iter()
            .all(|o| o.picture_id > CHOICE_OVERLAY_PICTURE_ID_BASE),
        "off-screen 102 choice must emit zero text overlays"
    );

    // ArrowDown moves Sys[20] 0 -> 1, confirm picks option 2 (V[1] = 2) and clears BOTH Sys[12] -> 0 & Sys[20] -> -1
    let mut confirm = InputState::default();
    confirm.logical.buttons = 1;
    let mut down = InputState::default();
    down.logical.directions[0] = 2;
    eng.step_tick(&down, &mut assets, &mut saves).unwrap();
    assert_eq!(eng.world.systems.number(20), 1);
    eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    eng.step_tick(&confirm, &mut assets, &mut saves).unwrap();
    assert_eq!(eng.world.globals.number(1), 2);
    assert_eq!(eng.world.systems.number(12), 0);
    assert_eq!(eng.world.systems.number(20), -1);
}

#[test]
fn milestone6_wave2_e2e_transfer_preserves_player_graphic_sys_clock_and_key_labels() {
    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // 1. Boot defaults: Sys[15]=25, Sys[16]=15, Sys[77..=82] = 2026-01-01 00:00:00, SysS[1..=6] non-empty
    assert_eq!(eng.world.systems.number(15), 25);
    assert_eq!(eng.world.systems.number(16), 15);
    assert_eq!(eng.world.systems.number(77), 2026);
    assert_eq!(eng.world.systems.number(78), 1);
    assert_eq!(eng.world.systems.number(79), 1);
    assert_eq!(eng.world.systems.number(80), 0);
    assert_eq!(eng.world.systems.number(81), 0);
    assert_eq!(eng.world.systems.number(82), 0);
    assert_eq!(eng.world.systems.string(1), "Z");
    assert_eq!(eng.world.systems.string(2), "X");
    assert_eq!(eng.world.systems.string(3), "C");

    // Advance 60 ticks -> deterministic clock ticks 00:00:00 -> 00:00:01
    let empty = InputState::default();
    for _ in 0..60 {
        eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }
    assert_eq!(eng.world.systems.number(82), 1);

    // 2. Customize player graphic + follower via `270` party command, then transfer to Map 1
    let party_p1 = wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode: 270,
        args: vec![2, 1],
        indent: 0,
        strings: vec![wolf_data::WolfString {
            span: wolf_data::Span::new(0, 0),
            raw: b"CharaChip/aki_custom.png".to_vec(),
            text: "CharaChip/aki_custom.png".into(),
            encoding: wolf_data::TextEncoding::Utf8,
        }],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let party_p2 = wolf_data::RawCommand {
        args: vec![2, 2],
        strings: vec![wolf_data::WolfString {
            span: wolf_data::Span::new(0, 0),
            raw: b"CharaChip/partner.png".to_vec(),
            text: "CharaChip/partner.png".into(),
            encoding: wolf_data::TextEncoding::Utf8,
        }],
        ..party_p1.clone()
    };
    {
        let sc = eng.scene.as_mut().unwrap();
        sc.execute_party_command(
            &party_p1,
            &eng.world,
            wolf_core::world::VarContext::default(),
        )
        .unwrap();
        sc.execute_party_command(
            &party_p2,
            &eng.world,
            wolf_core::world::VarContext::default(),
        )
        .unwrap();
    }

    // Transfer to Map 1 at half-tile [6, 8] facing UP (8)
    eng.load_map(1, [6, 8], Some(8), &mut assets).unwrap();
    let sc = eng.scene.as_ref().unwrap();
    assert_eq!(sc.player.graphic, "CharaChip/aki_custom.png");
    assert_eq!(sc.player.direction, 8);
    assert_eq!(sc.player.position, [6, 8]);
    let follower = sc
        .actor(-3)
        .expect("follower -3 must carry over across map transfer");
    assert_eq!(follower.graphic, "CharaChip/partner.png");
    assert_eq!(follower.position, [6, 8]);
}

#[test]
fn milestone6_wave3_e2e_222_autocreate_220_clear_fibers_and_font_slot_overrides() {
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;
    use wolf_data::{CommonCondition, CommonEvent, CommonMetadata};

    let ws_e2e = |s: &str| wolf_data::WolfString {
        span: wolf_data::Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: wolf_data::TextEncoding::Utf8,
    };

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Clear initial Map 0 autorun so we drive Wave 3 CEs deterministically
    eng.world.globals.set_number(1, 1);
    eng.scene
        .as_mut()
        .unwrap()
        .reselect_all_pages(&eng.world, true)
        .unwrap();

    let mk = |opcode: u32, args: Vec<i32>, strings: Vec<&str>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strings
            .into_iter()
            .map(|s| wolf_data::WolfString {
                span: wolf_data::Span::new(0, 0),
                raw: s.as_bytes().to_vec(),
                text: s.to_owned(),
                encoding: wolf_data::TextEncoding::Utf8,
            })
            .collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1. CE 30: writes V[8]=1 directly to ABSENT SaveData99.sav via `222`, then reads back via `221`
    eng.world.globals.set_number(50, 1);
    eng.library.register_program(
        ProgramId::Common(30),
        "TitleInitSettings",
        vec![
            mk(222, vec![2_000_050, 99, 2_000_008, 0], vec![]),
            mk(221, vec![2_000_051, 99, 2_000_008, 0], vec![]),
            mk(221, vec![2_000_052, 99, 9_000_024, 0], vec![]),
        ],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Common(30),
            VarContext {
                common_event: Some(30),
                ..VarContext::default()
            },
            &eng.library,
        )
        .unwrap();
    let out_settings = eng
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        out_settings.diagnostics.is_empty(),
        "222 on absent slot 99 must auto-create with ZERO diagnostics, got {:?}",
        out_settings.diagnostics
    );
    assert_eq!(eng.world.globals.number(51), 1);
    assert_eq!(eng.world.globals.number(52), 1);

    // 2. CE 35 (PARANOIAC Save-Menu pattern): saves Slot 1 (`220 [0, 1]`), then IMMEDIATELY
    //    sets V[55] = 999 and draws Save Menu picture 10000 (`150`) on the next instructions!
    eng.library.register_program(
        ProgramId::Common(35),
        "SaveMenu",
        vec![
            mk(220, vec![0, 1], vec![]),
            mk(121, vec![2_000_055, 999, 0, 0x04 | 0x08], vec![]),
            mk(
                150,
                vec![0x30, 10_000, 0, 40, 20, 1, 255, 10, 10, 100, 0],
                vec!["<BOX>"],
            ),
        ],
    );
    // Register an Always-Parallel CE 95 (`trigger_mode == 3`) that sets V[95] += 1 to prove
    // parallel CEs respawn cleanly after `220` Load!
    eng.library.register_common_event(&CommonEvent {
        span: wolf_data::Span::new(0, 0),
        id: 95,
        unknown1: 0,
        unknown2: [0; 7],
        name: ws_e2e("PostLoadParallel"),
        condition: CommonCondition {
            flags: 3, // Always parallel
            encoded_lhs: 0,
            raw_rhs: 0,
            remaining: [0, 0],
        },
        commands: vec![mk(121, vec![2_000_095, 1, 0, 0x04 | 0x08 | 0x100], vec![])],
        metadata: CommonMetadata {
            unknown11: ws_e2e(""),
            description: ws_e2e(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: None,
        },
    });

    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Common(35),
            VarContext {
                common_event: Some(35),
                ..VarContext::default()
            },
            &eng.library,
        )
        .unwrap();
    // Tick A commits Save Slot 1 (while CE 35 is suspended right after `220 [0, 1]`)
    eng.step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    // Tick B in the LIVE session runs the Save-Menu redraw tail (V[55]=999, pic 10000)
    eng.step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(eng.world.globals.number(55), 999);
    assert!(eng.pictures.picture_dimensions(10_000).is_some());

    // 3. Now execute in-game `220 [1, 1]` Load -> MUST clear CE 35's fiber so Save Menu does NOT
    //    re-open (`V[55] == 0`, pic `10000` absent), reset Sys[12]=0 / Sys[13]=0 / Sys[20]=-1,
    //    and let Parallel CE 95 respawn naturally on the next tick!
    eng.library.register_program(
        ProgramId::Named("load_slot_1".into()),
        "load_slot_1",
        vec![mk(220, vec![1, 1], vec![])],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("load_slot_1".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();
    eng.step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(!eng.vm.is_main_active());
    assert_eq!(eng.world.systems.number(12), 0);
    assert_eq!(eng.world.systems.number(13), 0);
    assert_eq!(eng.world.systems.number(20), -1);
    assert_eq!(eng.world.globals.number(55), 0);
    assert!(eng.pictures.picture_dimensions(10_000).is_none());

    let before_v95 = eng.world.globals.number(95);
    eng.step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(
        eng.world.globals.number(55),
        0,
        "Save Menu fiber must NEVER resume after 220 Load"
    );
    assert!(eng.pictures.picture_dimensions(10_000).is_none());
    assert_eq!(
        eng.world.globals.number(95),
        before_v95 + 1,
        "Always-parallel CE 95 must respawn cleanly after 220 Load"
    );

    // 4. `WolfEngine::font_slot_overrides()` exposes runtime Pro SysS[62..=65] overrides cleanly
    assert_eq!(eng.font_slot_overrides(), [None, None, None, None]);
    eng.world
        .systems
        .set_string(62, "Aozora Mincho Regular".into())
        .unwrap();
    eng.world
        .systems
        .set_string(63, "Aozora Mincho Bold".into())
        .unwrap();
    eng.world
        .systems
        .set_string(64, "Mgen+ 1pp regular".into())
        .unwrap();
    eng.world.systems.set_string(65, "   ".into()).unwrap();
    assert_eq!(
        eng.font_slot_overrides(),
        [
            Some("Aozora Mincho Regular"),
            Some("Aozora Mincho Bold"),
            Some("Mgen+ 1pp regular"),
            None,
        ]
    );
}

#[test]
fn wolf_2x_and_31x_220_load_preserves_live_input_policy_while_350_restores_it() {
    use wolf_core::host::InputPolicy;
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;

    let mk = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1. WOLF 2.x / 3.14 (`is_utf8=false` or `string_count < 14 && cfg_len < 36`):
    //    Save-Menu pattern executes `126 [0x2F7]` (locks ALL dirs + confirm/cancel/sub -> 0x00)
    //    right before `220 [0, 1]` Save, then unlocks after save (like Misao 2.225 CE#6 & HD CE#61).
    let mut assets_v2 = MemoryAssets::synthetic_game();
    let mut saves_v2 = InMemorySaveStore::new();
    let mut eng_v2 =
        WolfEngine::boot(&mut assets_v2, &mut saves_v2, EngineConfig::default()).unwrap();
    eng_v2.game_config.is_utf8 = false;
    eng_v2.game_config.string_count = 9;
    eng_v2.game_config.configuration.truncate(22);
    assert!(!eng_v2.persists_input_policy_in_saves());

    // Clear initial intro autorun so player is free on Map 0
    eng_v2.world.globals.set_number(1, 1);
    eng_v2
        .scene
        .as_mut()
        .unwrap()
        .reselect_all_pages(&eng_v2.world, true)
        .unwrap();

    // Save-Menu CE locks `126 [0x2F7]` then calls `220 [0, 1]` Save
    eng_v2.library.register_program(
        ProgramId::Common(6),
        "MisaoSaveMenu",
        vec![
            mk(126, vec![0x2F7]), // disable ALL 0xF7 logical+player inputs
            mk(220, vec![0, 1]),  // save slot 1 while locked!
            mk(126, vec![0x0F7]), // unlock after save (not reached on load!)
        ],
    );
    eng_v2
        .vm
        .spawn(
            FiberKind::Main,
            ProgramId::Common(6),
            VarContext {
                common_event: Some(6),
                ..VarContext::default()
            },
            &eng_v2.library,
        )
        .unwrap();
    eng_v2
        .step_tick(&InputState::default(), &mut assets_v2, &mut saves_v2)
        .unwrap();
    assert_eq!(eng_v2.vm.input_policy.player_mask, 0x00);

    // Boot a fresh WOLF 2.x engine (live InputPolicy is default 0xF7) and load Slot 1 via `220 [1, 1]`.
    let mut loaded_v2 =
        WolfEngine::boot(&mut assets_v2, &mut saves_v2, EngineConfig::default()).unwrap();
    loaded_v2.game_config.is_utf8 = false;
    loaded_v2.game_config.string_count = 9;
    loaded_v2.game_config.configuration.truncate(22);
    loaded_v2.library.register_program(
        ProgramId::Named("load1".into()),
        "load1",
        vec![mk(220, vec![1, 1])],
    );
    loaded_v2
        .vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("load1".into()),
            VarContext::default(),
            &loaded_v2.library,
        )
        .unwrap();
    loaded_v2
        .step_tick(&InputState::default(), &mut assets_v2, &mut saves_v2)
        .unwrap();
    assert_eq!(
        loaded_v2.vm.input_policy,
        InputPolicy::default(),
        "WOLF 2.x/3.1x 220 Load must NOT overwrite live InputPolicy with Save-Menu's 0x00 lock"
    );
    // Verify player can immediately walk right on the loaded map (no soft-lock!)
    let start_x = loaded_v2.scene.as_ref().unwrap().player.position[0];
    loaded_v2
        .step_tick(&dir_input(6), &mut assets_v2, &mut saves_v2)
        .unwrap();
    assert!(
        loaded_v2.scene.as_ref().unwrap().player.position[0] > start_x,
        "player must walk freely after WOLF 2.x 220 Load"
    );

    // 2. WOLF 3.14 UTF-8 (`is_utf8=true`, `string_count=13`, `cfg_len=35`, decoy `word[15]=10000`,
    //    true `word[18]=317 < 330`): MUST NOT persist locked `126` InputPolicy across `220` Load!
    let mut assets_v314 = MemoryAssets::synthetic_game();
    let mut saves_v314 = InMemorySaveStore::new();
    let mut eng_v314 =
        WolfEngine::boot(&mut assets_v314, &mut saves_v314, EngineConfig::default()).unwrap();
    let set_word = |words: &mut [u8], idx: usize, val: i16| {
        words[idx * 2..idx * 2 + 2].copy_from_slice(&val.to_le_bytes());
    };
    eng_v314.game_config.is_utf8 = true;
    eng_v314.game_config.string_count = 13;
    eng_v314.game_config.configuration.truncate(35);
    set_word(&mut eng_v314.game_config.unknown_words, 15, 10_000);
    set_word(&mut eng_v314.game_config.unknown_words, 18, 317);
    assert_eq!(eng_v314.game_config.native_version_word(), Some(317));
    assert!(
        !eng_v314.persists_input_policy_in_saves(),
        "WOLF 3.14 (word[18]=317 < 330, decoy word[15]=10000) must NOT persist 126 InputPolicy"
    );
    eng_v314.vm.input_policy.update(0x2F7); // lock all inputs as Save Book CE does before 220 Save
    let snap_v314 = eng_v314.create_snapshot();

    let mut loaded_v314 =
        WolfEngine::boot(&mut assets_v314, &mut saves_v314, EngineConfig::default()).unwrap();
    loaded_v314.game_config.is_utf8 = true;
    loaded_v314.game_config.string_count = 13;
    loaded_v314.game_config.configuration.truncate(35);
    set_word(&mut loaded_v314.game_config.unknown_words, 15, 10_000);
    set_word(&mut loaded_v314.game_config.unknown_words, 18, 317);
    loaded_v314.restore_snapshot(snap_v314).unwrap();
    assert_eq!(
        loaded_v314.vm.input_policy,
        InputPolicy::default(),
        "WOLF 3.14 220 Load must preserve live unlocked InputPolicy instead of Save-Book 0x00 lock"
    );

    // 3. WOLF 3.50 (`is_utf8=true`, `string_count=14`, `cfg_len=41`, decoy `word[15]=229`,
    //    true `word[18]=369 >= 330`): `save_ver >= 0x8D` DOES persist `126` InputPolicy, reports
    //    `Sys[115]=369` / `SysS[71]="369"`, and does NOT apply `< 230` tile-gap shifting!
    let mut assets_v35 = MemoryAssets::synthetic_game();
    let mut saves_v35 = InMemorySaveStore::new();
    let mut eng_v35 =
        WolfEngine::boot(&mut assets_v35, &mut saves_v35, EngineConfig::default()).unwrap();
    assert_eq!(eng_v35.world.systems.number(115), 369);
    assert_eq!(eng_v35.world.systems.string(71), "369");
    assert_eq!(eng_v35.scene.as_ref().unwrap().external_tile_number(40), 40);
    eng_v35.game_config.is_utf8 = true;
    eng_v35.game_config.string_count = 14;
    eng_v35.game_config.configuration.resize(41, 0);
    assert!(eng_v35.persists_input_policy_in_saves());
    eng_v35.vm.input_policy.update(0x202); // disable cancel (0x02)
    let saved_policy = eng_v35.vm.input_policy;
    let snap_v35 = eng_v35.create_snapshot();

    let mut loaded_v35 =
        WolfEngine::boot(&mut assets_v35, &mut saves_v35, EngineConfig::default()).unwrap();
    loaded_v35.game_config.is_utf8 = true;
    loaded_v35.game_config.string_count = 14;
    loaded_v35.game_config.configuration.resize(41, 0);
    loaded_v35.restore_snapshot(snap_v35).unwrap();
    assert_eq!(
        loaded_v35.vm.input_policy, saved_policy,
        "WOLF 3.30+ (save_ver >= 0x8D) 220 Load must preserve saved 126 InputPolicy"
    );
}

#[test]
fn wave4_e2e_sys10_opening_wait_hides_premature_101_text_until_custom_box_fades_in() {
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;
    use wolf_data::{RawCommand, Span};

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Configure PARANOIAC-style custom dialogue window position (`Sys[1]=20, Sys[2]=178`)
    // and `Sys[10]=10` opening wait (`Sys[9]=120` = 4 units/tick).
    eng.world.systems.set_number(1, 20);
    eng.world.systems.set_number(2, 178);
    eng.world.systems.set_number(10, 10);

    let msg_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 101,
        args: vec![],
        indent: 0,
        strings: vec![wolf_data::WolfString {
            span: Span::new(0, 0),
            raw: b"(...Hm...?)\nIn coat pocket.".to_vec(),
            text: "(...Hm...?)\nIn coat pocket.".into(),
            encoding: wolf_data::TextEncoding::Utf8,
        }],
        terminator: 0,
        movement: None,
        extension: None,
    };
    eng.library.register_program(
        ProgramId::Named("custom_msg".into()),
        "custom_msg",
        vec![msg_cmd],
    );
    // Replace initial map autorun with our direct custom_msg fiber
    eng.vm.clear_for_game_load();
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("custom_msg".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();

    let empty = InputState::default();
    // Ticks 1..=10 (open tick + 9 wait ticks): Sys[12]==1 so a parallel CE can fade in its custom
    // crimson dialogue box, while 101 emits ZERO premature naked text quads/overlays!
    for step in 1..=10 {
        let out = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
        assert_eq!(eng.world.systems.number(12), 1);
        assert!(
            out.render_scene
                .text_overlays
                .iter()
                .all(|o| o.picture_id != MESSAGE_OVERLAY_PICTURE_ID),
            "tick {step}: 101 must emit zero text overlays during Sys[10]=10 opening wait"
        );
        assert!(
            out.render_scene.quads.iter().all(|q| {
                !matches!(
                    q.texture,
                    TextureRef::DynamicText {
                        picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                        ..
                    }
                )
            }),
            "tick {step}: 101 must emit zero text quads during Sys[10]=10 opening wait"
        );
    }

    // Tick 11: opening wait finished -> progressive typewriter begins at 4 units/tick ("(...").
    let out11 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    let ov11 = out11
        .render_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == MESSAGE_OVERLAY_PICTURE_ID)
        .expect("tick 11 must begin progressive 101 reveal");
    assert_eq!(ov11.text, "(...");
}

#[test]
fn wave5_e2e_p0c_event_touch_hands_off_to_auto_common_without_starvation() {
    use wolf_core::scene::MapScene;
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_data::common::{CommonCondition, CommonEvent, CommonMetadata};
    use wolf_data::map::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement,
    };
    use wolf_data::{RawCommand, RouteCommand, Span, TextEncoding, WolfString};

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    eng.vm.clear_for_game_load();

    let mk_cmd = |opcode: u32, args: Vec<i32>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let mk_str = |s: &str| WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.into(),
        encoding: TextEncoding::Utf8,
    };
    let mk_page = |trigger: u8,
                   cond0: PageCondition,
                   move_type: u8,
                   flags: u8,
                   routes: Vec<RouteCommand>,
                   commands: Vec<RawCommand>| {
        let mut conds = [PageCondition {
            op: 0,
            var: 0,
            value: 0,
        }; 4];
        conds[0] = cond0;
        Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: mk_str("CharaChip/hero.png"),
                direction: 6,
                frame: 0,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions {
                trigger,
                conditions: conds,
                raw: vec![0; 37],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 0,
                move_type,
            },
            flags,
            route_flags: 0x03, // Repeat + Skip
            routes,
            commands,
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        }
    };

    // Build a hallway map mirroring the PARANOIAC Remake Map003 Shadow chase:
    // - ev=1 (lower ID): empty `trigger == 4` event overlapping player — must NOT shadow ev=4!
    // - ev=4 (Shadow): `move_type == 1` `[opcode 17]` Approach Player, Repeat+Skip, `freq == 0`,
    //   `trigger == 4`, starting 2 tiles left of a 100% stationary player, executing a 1-command
    //   `V[42] = 1` script on contact.
    // - ev=5 (Post-GameOver Auto Map): `trigger == 1` activated when `V[44] == 1`, sets `V[45] = 777`
    //   and clears `V[44] = 0` (proving Step 0 reselect + Auto Map priority over ev=4!).
    let no_cond = PageCondition {
        op: 0,
        var: 0,
        value: 0,
    };
    let ev1_page = mk_page(4, no_cond, 0, 0x08, vec![], vec![]);
    let ev4_page = mk_page(
        4,
        no_cond,
        1,    // Custom Route
        0x00, // solid
        vec![RouteCommand {
            span: Span::new(0, 0),
            opcode: 17, // Approach Player
            args: vec![],
        }],
        vec![
            // V[42] = 1 (1-tick script that finishes immediately while ev=4 keeps bumping!)
            mk_cmd(121, vec![2_000_042, 1, 0, 0]),
        ],
    );
    let ev5_page = mk_page(
        1, // Auto Map
        PageCondition {
            op: 0x21, // enabled (0x01) + op=2 (`==`)
            var: 2_000_044,
            value: 1,
        },
        0,
        0x08,
        vec![],
        vec![
            mk_cmd(121, vec![2_000_045, 777, 0, 0]),
            mk_cmd(121, vec![2_000_044, 0, 0, 0]),
        ],
    );

    let map_id = 3u32;
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: mk_str("ChaseHallway"),
        tileset: 0,
        width: 12,
        height: 8,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 12 * 8]),
        tiles_span: Span::new(0, 0),
        events: vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 1,
                name: mk_str("EmptyTouchDummy"),
                x: 6,
                y: 4,
                pages: vec![ev1_page],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 4,
                name: mk_str("Shadow"),
                x: 4, // 2 tiles left of player at (6, 4)
                y: 4,
                pages: vec![ev4_page],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 5,
                name: mk_str("PostDeathAutoMap"),
                x: 0,
                y: 0,
                pages: vec![ev5_page],
            },
        ],
    };

    // Register CE#80 ("Game Over"): Auto Common (`trigger_mode == 1`) when `V[42] == 1`.
    let ce80 = CommonEvent {
        span: Span::new(0, 0),
        id: 80,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: 0x21, // op == 2 (`==`), trigger_mode == 1 (Auto Common)
            encoded_lhs: 2_000_042,
            raw_rhs: 1,
            remaining: [0, 0],
        },
        name: mk_str("Game Over"),
        commands: vec![
            mk_cmd(121, vec![2_000_043, 999, 0, 0]),
            mk_cmd(180, vec![10]), // Wait 10 frames (death animation)
            mk_cmd(121, vec![2_000_042, 0, 0, 0]),
            mk_cmd(121, vec![2_000_044, 1, 0, 0]),
        ],
        metadata: CommonMetadata {
            unknown11: mk_str(""),
            description: mk_str(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x91,
            tail: None,
        },
    };
    eng.library.register_common_event(&ce80);
    eng.library.register_map_events(map_id, &map);
    let tileset = eng.tilesets.tilesets[0].clone();
    eng.scene = Some(
        MapScene::load(
            map_id,
            &map,
            tileset,
            Some(&eng.game_config),
            [6, 4], // player stationary at full tile (6, 4) -> half-tile [12, 8]
            &eng.world,
        )
        .unwrap(),
    );

    // Step with ZERO player input: Shadow must walk 2 tiles right, bump stationary player,
    // fire ev=4 (`V[42]=1`), and immediately hand off Main to Auto Common CE#80 without starvation!
    let idle = InputState::default();
    let mut v42_set_tick = None;
    let mut ce80_claimed_tick = None;
    for tick in 1..=120 {
        eng.step_tick(&idle, &mut assets, &mut saves).unwrap();
        if v42_set_tick.is_none() && eng.world.globals.number(42) == 1 {
            v42_set_tick = Some(tick);
        }
        let main_is_ce80 = eng.vm.fibers().iter().any(|f| {
            f.kind == FiberKind::Main
                && f.stack
                    .last()
                    .is_some_and(|fr| fr.program == ProgramId::Common(80))
        });
        if ce80_claimed_tick.is_none() && main_is_ce80 {
            ce80_claimed_tick = Some(tick);
        }
        if eng.world.globals.number(45) == 777 {
            break;
        }
    }

    let touch_tick = v42_set_tick.expect("Shadow must catch stationary player and set V[42]=1");
    let ce_tick = ce80_claimed_tick.expect(
        "Auto Common CE#80 must claim Main immediately after Event Touch without starvation",
    );
    assert_eq!(
        ce_tick,
        touch_tick + 1,
        "CE#80 must claim Main on the very next tick after ev=4 sets V[42]=1"
    );
    assert_eq!(
        eng.world.globals.number(43),
        999,
        "CE#80 Game Over handler must execute its body"
    );
    assert_eq!(
        eng.world.globals.number(45),
        777,
        "Auto Map event activated by CE#80 must also claim Main ahead of persistent trigger==4 bumps"
    );
}

#[test]
fn wave6_e2e_misao_three_bucket_order_op230_cutscene_lock_and_op270_falling_hide() {
    use wolf_core::scene::MapScene;
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;
    use wolf_data::map::{
        Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement,
    };
    use wolf_data::{RawCommand, RouteCommand, Span, TextEncoding, WolfString};

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    eng.vm.clear_for_game_load();

    let mk_str = |s: &str| WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.into(),
        encoding: TextEncoding::Utf8,
    };
    let mk_cmd = |opcode: u32, args: Vec<i32>, strs: Vec<&str>| RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strs.into_iter().map(mk_str).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };
    let mk_page = |graphic: &str,
                   flags: u8,
                   move_type: u8,
                   routes: Vec<RouteCommand>,
                   trigger: u8,
                   commands: Vec<RawCommand>| Page {
        span: Span::new(0, 0),
        graphic: PageGraphic {
            tile_id: -1,
            name: mk_str(graphic),
            direction: 2,
            frame: 1,
            opacity: 255,
            render_mode: 0,
        },
        conditions: PageConditions {
            trigger,
            conditions: [PageCondition {
                op: 0,
                var: 0,
                value: 0,
            }; 4],
            raw: vec![0; 37],
        },
        movement: PageMovement {
            animation_speed: 2,
            move_speed: 4,
            move_frequency: 0,
            move_type,
        },
        flags,
        route_flags: 0x03,
        routes,
        commands,
        features_count: 4,
        shadow_graphic: 0,
        collision_width: 0,
        collision_height: 0,
        page_transfer: None,
        extra_features: vec![],
    };

    // Map with:
    // - ev=4 (`through=true`, `!above_player`): fire extinguisher on player's tile (4, 4) -> Bucket 0
    // - ev=5 (`!through`, `!above_player`, `trig=0` decide): normal event at (4, 4) -> Bucket 1 (behind Player)
    // - ev=6 (`above_player=true`): overhead sprite at (4, 4) -> Bucket 2 (above Player)
    // - ev=7 (`move_type=1`, stepping right): verifies op=230 vs op=231 autonomous NPC movement
    let map = Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: mk_str("Wave6Room"),
        tileset: 0,
        width: 12,
        height: 8,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 12 * 8]),
        tiles_span: Span::new(0, 0),
        events: vec![
            MapEvent {
                span: Span::new(0, 0),
                id: 4,
                name: mk_str("ExtinguisherThrough"),
                x: 4,
                y: 4,
                pages: vec![mk_page("CharaChip/ext.png", 0x08, 0, vec![], 0, vec![])],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 5,
                name: mk_str("NormalSameTile"),
                x: 4,
                y: 4,
                pages: vec![mk_page(
                    "CharaChip/npc.png",
                    0x00,
                    0,
                    vec![],
                    0,
                    vec![mk_cmd(121, vec![2_000_090, 1, 0, 0], vec![])],
                )],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 6,
                name: mk_str("OverheadAbove"),
                x: 4,
                y: 4,
                pages: vec![mk_page("CharaChip/above.png", 0x10, 0, vec![], 0, vec![])],
            },
            MapEvent {
                span: Span::new(0, 0),
                id: 7,
                name: mk_str("AutonomousWalker"),
                x: 1,
                y: 2,
                pages: vec![mk_page(
                    "CharaChip/walker.png",
                    0x00,
                    1,
                    vec![RouteCommand {
                        span: Span::new(0, 0),
                        opcode: 2, // right
                        args: vec![],
                    }],
                    0,
                    vec![],
                )],
            },
        ],
    };
    eng.library.register_map_events(5, &map);
    let tileset = eng.tilesets.tilesets[0].clone();
    eng.scene =
        Some(MapScene::load(5, &map, tileset, Some(&eng.game_config), [4, 4], &eng.world).unwrap());
    assets.dims.insert("CharaChip/ext.png".into(), [96, 128]);
    assets.dims.insert("CharaChip/npc.png".into(), [96, 128]);
    assets.dims.insert("CharaChip/above.png".into(), [96, 128]);
    assets.dims.insert("CharaChip/walker.png".into(), [96, 128]);

    // 1. Verify native 3-bucket actor draw order at equal tile (4, 4):
    //    Extinguisher (through -> Bucket 0) < Normal NPC (Bucket 1) < Player (Bucket 1, last!) < Overhead (Bucket 2)
    let idle = InputState::default();
    let frame0 = eng.step_tick(&idle, &mut assets, &mut saves).unwrap();
    let tile_actor_order: Vec<&str> = frame0
        .render_scene
        .quads
        .iter()
        .filter_map(|q| match &q.texture {
            TextureRef::ImagePath(p)
                if matches!(
                    p.as_str(),
                    "CharaChip/ext.png"
                        | "CharaChip/npc.png"
                        | "CharaChip/hero.png"
                        | "CharaChip/above.png"
                ) =>
            {
                Some(p.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        tile_actor_order,
        vec![
            "CharaChip/ext.png",
            "CharaChip/npc.png",
            "CharaChip/hero.png",
            "CharaChip/above.png",
        ],
        "3-bucket actor render order must draw through behind Player, Player over equal-Y normal events, and above_player on top"
    );

    // 2. Cutscene with `op=230` (MoveDuringEventOn): player keyboard input & Decide must remain
    //    UNCONDITIONALLY locked (zero movement, zero facing/frame morphing!), while autonomous ev=7 moves!
    eng.library.register_program(
        ProgramId::Named("cutscene_230".into()),
        "cutscene_230",
        vec![
            mk_cmd(230, vec![], vec![]),   // MoveDuringEventOn
            mk_cmd(180, vec![12], vec![]), // Wait 12 frames while user hammers directions + Confirm
            mk_cmd(231, vec![], vec![]),   // MoveDuringEventOff
            mk_cmd(180, vec![12], vec![]), // Wait 12 frames: autonomous NPC must now pause too
        ],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("cutscene_230".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();
    {
        let sc = eng.scene.as_mut().unwrap();
        sc.player.direction = 2; // lying-down pose row
        sc.player.frame = 1;
        sc.player.standing_frame = 1;
    }

    let mut mash = InputState::default();
    mash.logical.directions[0] = 6; // Right
    mash.logical.directions[5] = 1;
    mash.logical.buttons = 0x01; // Confirm
    let start_pos = eng.scene.as_ref().unwrap().player.position;
    let walker_x_before_230 = eng.scene.as_ref().unwrap().events[&7].actor.position[0];

    // Step through the `op=230` phase (12 ticks)
    for _ in 0..12 {
        eng.step_tick(&mash, &mut assets, &mut saves).unwrap();
        let sc = eng.scene.as_ref().unwrap();
        assert_eq!(
            sc.player.position, start_pos,
            "op=230 cutscene must block player movement"
        );
        assert_eq!(
            sc.player.direction, 2,
            "op=230 cutscene must not rotate player facing into other sheet poses"
        );
        assert_eq!(
            sc.player.frame, 1,
            "op=230 cutscene must not advance player walk frame"
        );
        assert_eq!(
            eng.world.globals.number(90),
            0,
            "op=230 cutscene must block Decide trigger"
        );
    }
    let walker_x_after_230 = eng.scene.as_ref().unwrap().events[&7].actor.position[0];
    assert!(
        walker_x_after_230 > walker_x_before_230,
        "autonomous NPC must keep moving during Main cutscene when op=230 is active"
    );

    // Step through the `op=231` phase (finish wait; allow any already-in-flight step to settle then verify paused)
    for _ in 0..14 {
        eng.step_tick(&mash, &mut assets, &mut saves).unwrap();
    }
    assert!(!eng.vm.is_main_active(), "cutscene must complete cleanly");

    // 3. `op=270` falling cutscene: add ghost follower -> remove by graphic (`270 [3]`) -> hide all
    //    party (`270 [84]` = 0x54) -> verify ZERO player/follower quads emit -> transfer map ->
    //    still hidden -> show all party (`270 [100]` = 0x64) -> Player visible again!
    eng.library.register_program(
        ProgramId::Named("falling_270".into()),
        "falling_270",
        vec![
            mk_cmd(270, vec![2, 2], vec!["CharaChip/npc.png"]), // add ghost follower slot 2
            mk_cmd(270, vec![52], vec![]),                      // caterpillar ON
            mk_cmd(270, vec![3], vec!["CharaChip/npc.png"]),    // remove ghost follower by graphic
            mk_cmd(270, vec![68], vec![]),                      // caterpillar OFF
            mk_cmd(270, vec![84], vec![]),                      // 0x54: hide ALL 6 party actors!
        ],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("falling_270".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();
    let hidden_frame = eng.step_tick(&idle, &mut assets, &mut saves).unwrap();
    let sc_hidden = eng.scene.as_ref().unwrap();
    assert_eq!(sc_hidden.actor(-3).unwrap().graphic, "");
    assert_eq!(sc_hidden.player.opacity, 0);
    assert!(
        hidden_frame
            .render_scene
            .quads
            .iter()
            .all(|q| q.texture != TextureRef::ImagePath("CharaChip/hero.png".into())),
        "270 [84] (0x54) must suppress Player quad so falling cutscene never shows two characters"
    );

    // Map transfer while hidden preserves opacity=0 until `270 [100]` (0x64) restores opacity=255
    eng.load_map(0, [2, 2], Some(2), &mut assets).unwrap();
    assert_eq!(eng.scene.as_ref().unwrap().player.opacity, 0);
    eng.scene
        .as_mut()
        .unwrap()
        .execute_party_command(
            &mk_cmd(270, vec![100], vec![]),
            &eng.world,
            VarContext::default(),
        )
        .unwrap();
    assert_eq!(eng.scene.as_ref().unwrap().player.opacity, 255);

    // 4. Prepared/active screen transition (`161`/`162`) blocks player keyboard movement even when Main is idle.
    eng.pictures
        .execute(161, &[], &[], "", |_| Ok([32, 32]))
        .unwrap();
    assert!(eng.pictures.transition_blocks_player_control());
    let pos_before_tr = eng.scene.as_ref().unwrap().player.position;
    let mut walk_right = InputState::default();
    walk_right.logical.directions[0] = 6;
    walk_right.logical.directions[5] = 1;
    eng.step_tick(&walk_right, &mut assets, &mut saves).unwrap();
    assert_eq!(
        eng.scene.as_ref().unwrap().player.position,
        pos_before_tr,
        "161 prepared transition must block player keyboard movement even when Main is idle"
    );
}

#[test]
fn wave7_e2e_op130_mode2_black_fade_161_freeze_and_op173_delayed_erase() {
    use wolf_core::vm::ProgramId;
    use wolf_data::RawCommand;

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
    let empty = InputState::default();
    // Advance past synthetic_game's initial Auto intro event so Main is idle for our Wave 7 scripts.
    for _ in 0..3 {
        engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }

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

    // 1. `161 -> 130 (mode 0) -> 162`: screen stays frozen on Tick 1 across map load (zero flash!),
    //    then `162` fades out smoothly and reaches post-transition `V[60] = 1`.
    let prog_161 = ProgramId::Common(910);
    engine.library.register_program(
        prog_161.clone(),
        "wave7_161_130_162",
        vec![
            mk(160, vec![-1, 2]),
            mk(161, vec![]),
            mk(130, vec![-1, 3, 2, 0, 0]),
            mk(162, vec![]),
            mk(121, vec![2_000_060, 1, 0, 0]),
        ],
    );
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::Main,
            prog_161,
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();
    let t1 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(
        t1.render_scene.transition.as_ref().map(|tr| tr.opacity),
        Some(255),
        "161 -> 130 must keep old framebuffer frozen on transfer tick (zero 1-frame flash)"
    );
    assert_eq!(engine.world.globals.number(60), 0);
    let _t2 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(60), 1);
    let _t3 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(!engine.pictures.transition_active());

    // 2. `160 [-1, 2] -> 130 (mode 2 = flags 32)`: 2-phase black fade blocks VM across both
    //    Phase 1 (old -> black) and Phase 2 (black -> new map), then executes post-transfer `V[61] = 9`.
    let prog_mode2 = ProgramId::Common(911);
    engine.library.register_program(
        prog_mode2.clone(),
        "wave7_130_mode2",
        vec![
            mk(160, vec![-1, 2]),
            mk(130, vec![-1, 4, 3, 0, 32]),
            mk(121, vec![2_000_061, 9, 0, 0]),
        ],
    );
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::Main,
            prog_mode2,
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();
    // Tick 1: `130` mode 2 commits map & starts Phase 1 (`black_backdrop = true`, `vm_blocked = true`)
    let m1 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        m1.render_scene
            .transition
            .as_ref()
            .is_some_and(|t| t.black_backdrop)
    );
    assert!(engine.pictures.vm_blocked());
    assert_eq!(engine.world.globals.number(61), 0);
    // Tick 2: Phase 1 -> Phase 2 handoff keeps screen black (`ScreenOverlay(i32::MAX)` opacity 255)
    let m2 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(m2.render_scene.quads.iter().any(|q| {
        q.layer == wolf_core::render_scene::RenderLayer::ScreenOverlay(i32::MAX) && q.opacity == 255
    }));
    assert!(engine.pictures.vm_blocked());
    assert_eq!(engine.world.globals.number(61), 0);
    // Ticks 3..4: Phase 2 fade-in completes and unlocks VM
    let _m3 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    let _m4 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(!engine.pictures.vm_blocked());
    // Tick 5: VM resumes and executes `V[61] = 9`!
    let _m5 = engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(61), 9);

    // 3. `op=173 [ev_id, 3]` delayed erase cancels a running `ParallelMapEvent` fiber on tick 3.
    let map_id = engine.scene.as_ref().unwrap().map_id;
    let first_ev_id = *engine.scene.as_ref().unwrap().events.keys().next().unwrap();
    let active_page_idx = {
        let rt = engine
            .scene
            .as_mut()
            .unwrap()
            .events
            .get_mut(&first_ev_id)
            .unwrap();
        let pidx = rt.actor.active_page.unwrap_or(0);
        rt.event.pages[pidx].conditions.trigger = 2; // Parallel map event
        pidx
    };
    let par_prog = ProgramId::MapPage {
        map_id,
        event_id: first_ev_id,
        page_index: active_page_idx,
    };
    engine.library.register_program(
        par_prog.clone(),
        "wave7_par_counter",
        vec![
            mk(170, vec![]),
            mk(121, vec![2_000_062, 1, 0, 0x100]), // V[62] += 1
            mk(180, vec![1]),
            mk(498, vec![]),
        ],
    );
    let erase_prog = ProgramId::Common(912);
    engine.library.register_program(
        erase_prog.clone(),
        "wave7_delayed_erase",
        vec![mk(173, vec![first_ev_id as i32, 3])],
    );
    engine
        .vm
        .spawn(
            wolf_core::vm::FiberKind::Main,
            erase_prog,
            wolf_core::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();

    // Tick 1: schedules erase (delay=3); parallel event runs (+1)
    engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        !engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    // Tick 2 (rem 3->2): still alive (+1)
    engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        !engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    // Tick 3 (rem 2->1): still alive (+1)
    engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        !engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    let count_before_erase = engine.world.globals.number(62);
    assert!(count_before_erase >= 3);
    // Tick 4 (rem 1->0): erased BEFORE VM runs -> parallel fiber cancelled, V[62] stops incrementing!
    engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        engine.scene.as_ref().unwrap().events[&first_ev_id]
            .actor
            .erased
    );
    let count_at_erase = engine.world.globals.number(62);
    engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(62), count_at_erase);
}

#[test]
fn wave11_e2e_sys8_boot_defaults_sysdb10_window_skin_sys14_hide_and_320x240_cursor_scale() {
    use wolf_core::render_scene::QuadGeometry;
    use wolf_data::Span;
    use wolf_data::database::{Database, DatabaseRow, DatabaseType};
    use wolf_data::encoding::{TextEncoding, WolfString};
    let ws = |s: &str| {
        WolfString::from_raw(
            s.as_bytes().to_vec(),
            Span::new(0, 0),
            TextEncoding::Utf8,
            true,
        )
    };

    // 1. Native `Sys[8]` boot defaults across 320x240 (`12`), 640x480 (`22`), and 800x600 (`28`).
    for ([vw, vh], expected_sys8) in [([320, 240], 12), ([640, 480], 22), ([800, 600], 28)] {
        let mut assets = MemoryAssets::synthetic_game();
        assets.files.insert(
            "BasicData/Game.dat".into(),
            build_game_dat("Sys8Test", vw, vh),
        );
        let mut saves = InMemorySaveStore::new();
        let eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
        assert_eq!(
            eng.world.systems.number(8),
            expected_sys8,
            "viewport {vw}x{vh} must boot Sys[8]={expected_sys8}"
        );
    }

    // 2. `SysDB[10][1]` field 0 provides the default 9-slice window skin (`SystemFile/WindowBase.png`),
    //    `Sys[14] == 0` hides the built-in choice frame, and `150` text picture `\ax[84]` halves
    //    to `42px` on `320x240`!
    let mut assets = MemoryAssets::synthetic_game();
    assets.files.insert(
        "BasicData/Game.dat".into(),
        build_game_dat("W11UI", 320, 240),
    );
    assets
        .dims
        .insert("SystemFile/WindowBase.png".into(), [18, 18]);

    let mut cmds = Vec::new();
    push_cmd(&mut cmds, 121, &[9_000_003, 160, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_004, 130, 0, 0], 0, &[]);
    push_cmd(
        &mut cmds,
        150,
        &[0x20, 30, 0, 1, 1, 1, 255, 10, 10, 100, 0],
        0,
        &["\\f[6]HP\\ax[84]\n<R>100"],
    );
    push_cmd(&mut cmds, 102, &[0x02], 0, &["Start", "Quit"]);
    push_cmd(&mut cmds, 401, &[1], 0, &[]);
    push_cmd(&mut cmds, 401, &[2], 0, &[]);
    push_cmd(&mut cmds, 499, &[], 0, &[]);

    let ev0 = EventBuilder {
        id: 0,
        name: "W11UI".into(),
        x: 0,
        y: 0,
        pages: vec![PageBuilder {
            graphic: String::new(),
            direction: 2,
            trigger: 1,
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 7,
            commands_bytes: cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map000.mps".into(),
        build_map_mps("W11", 8, 8, &[ev0]),
    );

    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    // Inject SysDB type 10 row 1 field 0 = "SystemFile/WindowBase.png"
    let mut sdb_types: Vec<DatabaseType> = (0..=10)
        .map(|tid| DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: vec![2000],
            rows: if tid == 10 {
                vec![
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("")],
                    },
                    DatabaseRow {
                        span: Span::new(0, 0),
                        integers: vec![],
                        strings: vec![ws("SystemFile/WindowBase.png")],
                    },
                ]
            } else {
                vec![]
            },
        })
        .collect();
    // Keep Type 0 row 0 intact for Map000.mps
    sdb_types[0].rows.push(DatabaseRow {
        span: Span::new(0, 0),
        integers: vec![],
        strings: vec![ws("MapData/Map000.mps")],
    });
    let sdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: sdb_types,
        terminator: 0xC4,
    };
    eng.world
        .databases
        .load(wolf_core::arithmetic::DatabaseKind::System, &sdb, None)
        .unwrap();

    let empty = InputState::default();
    let out1 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    // Choice box uses `SystemFile/WindowBase.png` 9-slice AND is centered at `x = 160`!
    let skin_quads: Vec<_> = out1
        .render_scene
        .quads
        .iter()
        .filter(|q| {
            matches!(q.layer, RenderLayer::UiPicture(900_100..=900_108))
                && matches!(&q.texture, TextureRef::ImagePath(p) if p == "SystemFile/WindowBase.png")
        })
        .collect();
    assert_eq!(
        skin_quads.len(),
        9,
        "SysDB[10][1] must skin 102 choice with 9-slice quads"
    );
    let min_x = skin_quads
        .iter()
        .filter_map(|q| match q.geometry {
            QuadGeometry::Rect { x, .. } => Some(x),
            _ => None,
        })
        .fold(f32::INFINITY, f32::min);
    let max_x = skin_quads
        .iter()
        .filter_map(|q| match q.geometry {
            QuadGeometry::Rect { x, width, .. } => Some(x + width),
            _ => None,
        })
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        (((min_x + max_x) * 0.5) - 160.0).abs() < 0.05,
        "Sys[3]=160 choice window must center at x=160, got [{min_x}..{max_x}]"
    );

    // 150 text picture 30 with `\ax[84]` on 320x240 has logical width 42 (not 84)!
    assert_eq!(eng.pictures.picture_dimensions(30).unwrap()[0], 42);

    // Setting `Sys[14] = 0` hides the built-in window skin quads while keeping cursor + text overlays.
    eng.world.systems.set_number(14, 0);
    let out2 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    assert!(
        out2.render_scene
            .quads
            .iter()
            .all(|q| !matches!(q.layer, RenderLayer::UiPicture(900_100..=900_108))),
        "Sys[14]=0 must hide built-in choice box quads"
    );
    assert!(
        out2.render_scene
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::UiPicture(900_109)),
        "Sys[14]=0 must preserve choice cursor bar"
    );
}

#[test]
fn dynamic_make_event_player_touch_without_commands_reports_sel28_to_parallel_ce() {
    use wolf_core::host::LogicalInput;
    use wolf_core::scene::MakeEventParams;
    use wolf_data::{CommonCondition, CommonEvent, CommonMetadata};

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Dismiss Map 0's initial autorun so the player has free control on Map 0.
    eng.world.globals.set_number(1, 1);
    eng.scene
        .as_mut()
        .unwrap()
        .reselect_all_pages(&eng.world, true)
        .unwrap();

    // Place player at tile (2, 2) (half-tile [4, 4]) and dynamically spawn a command-less
    // `<<MAKE_EVENT_X=3/Y=2/TR=2/SHADE=2>>` statue event directly to the player's right (3, 2).
    let dyn_id = {
        let sc = eng.scene.as_mut().unwrap();
        sc.player.position = [4, 4];
        sc.player.render_quarters = [4 * 16 * 2, 4 * 16 * 2];
        let (id, _, _) = sc
            .make_dynamic_event(
                MakeEventParams {
                    x: 3,
                    y: 2,
                    half: false,
                    explicit_id: Some(48),
                    trigger: Some(2), // `/TR=2` -> native PlayerTouch (3)
                    extend: None,
                    copy_from: None, // command-less dynamic event (not in ProgramLibrary!)
                    shade: Some(2),
                    one_by_one: false,
                    graphic: "CharaChip/hero.png".into(),
                },
                &eng.world,
            )
            .unwrap();
        id
    };
    assert_eq!(dyn_id, 48);

    // Parallel Common Event (like Wolfarl CE#217) polls `op=124 0x3000 sel=28` (triggered event ID)
    // and stores it into V[90] whenever >= 0.
    let mk = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let ws = |s: &str| wolf_data::WolfString {
        span: wolf_data::Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: wolf_data::TextEncoding::Utf8,
    };
    let ce_cmds = vec![
        mk(124, vec![2_000_089, 0x3000, 28]), // V[89] = last_triggered_event_id
        mk(111, vec![1, 2_000_089, 0, 1]),    // if V[89] >= 0
        mk(401, vec![1]),
        mk(121, vec![2_000_090, 2_000_089, 0, 0]), // V[90] = V[89]
        mk(499, vec![]),
    ];
    eng.library.register_common_event(&CommonEvent {
        span: wolf_data::Span::new(0, 0),
        id: 60,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: 3, // ParallelAlways (trigger_mode == 3)
            encoded_lhs: 0,
            raw_rhs: 0,
            remaining: [0, 0],
        },
        name: ws("PollPushTouch"),
        commands: ce_cmds,
        metadata: CommonMetadata {
            unknown11: ws(""),
            description: ws(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: None,
        },
    });
    eng.world.globals.set_number(90, -1);

    // Bump right into dynamic event 48 -> parallel CE must observe `sel=28 == 48`!
    let right_input = InputState {
        logical: LogicalInput {
            directions: [6, 6, 0, 0, 0, 6, 0, 6],
            waiting_directions: [0; 8],
            buttons: 0,
            button_repeat: 0,
            repeat_enabled: 0x03,
        },
        ..InputState::default()
    };
    eng.step_tick(&right_input, &mut assets, &mut saves)
        .unwrap();
    assert_eq!(
        eng.world.globals.number(90),
        48,
        "bumping into command-less MAKE_EVENT /TR=2 statue must report its ID via 124 0x3000 sel=28"
    );
}
