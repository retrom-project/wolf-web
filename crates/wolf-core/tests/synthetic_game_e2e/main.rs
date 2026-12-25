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

    fn list_paths(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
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

#[cfg(test)]
mod suite_01;
#[cfg(test)]
mod suite_02;
#[cfg(test)]
mod suite_03;
#[cfg(test)]
mod suite_04;
