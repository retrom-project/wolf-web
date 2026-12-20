use super::*;
use crate::host::{AssetHost, FixedTextMetrics, HostError, InMemorySaveStore, InputState};
use crate::render_scene::{BlendMode, QuadGeometry, RenderLayer, RenderScene, TextureRef};
use crate::scene::MapScene;
use crate::vm::{ChoiceState, ProgramId};
use std::collections::BTreeMap;

fn assert_all_within_viewport(scene: &RenderScene, viewport: [u32; 2]) {
    let vw = viewport[0] as f32;
    let vh = viewport[1] as f32;
    for q in &scene.quads {
        if let QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } = q.geometry
        {
            assert!(
                x >= -0.01 && y >= -0.01 && x + width <= vw + 0.01 && y + height <= vh + 0.01,
                "quad {:?} rect [{x}, {y}, {}x{}] exceeds viewport {viewport:?}",
                q.layer,
                width,
                height
            );
        }
    }
    for ov in &scene.text_overlays {
        let [x, y, w, h] = ov.rect;
        assert!(
            x >= -0.01 && y >= -0.01 && x + w <= vw + 0.01 && y + h <= vh + 0.01,
            "overlay {} rect {:?} exceeds viewport {viewport:?}",
            ov.picture_id,
            ov.rect
        );
    }
}

fn make_choice(opts: &[&str]) -> ChoiceState {
    ChoiceState {
        options: opts.iter().map(|s| (*s).to_owned()).collect(),
        targets: vec![0; opts.len()],
        cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
        exit_pc: 0,
        cursor: 0,
        prev_up: false,
        prev_down: false,
        prev_confirm: false,
        prev_cancel: false,
        left_target: None,
        right_target: None,
        force_exit_target: None,
        prev_left: false,
        prev_right: false,
        attached_message: None,
        latched_sys_pos: None,
    }
}

struct MiniAssets {
    files: BTreeMap<String, Vec<u8>>,
    cursor_skin_dims: Option<[u32; 2]>,
}

impl MiniAssets {
    fn new(files: BTreeMap<String, Vec<u8>>) -> Self {
        Self {
            files,
            cursor_skin_dims: None,
        }
    }
}

impl AssetHost for MiniAssets {
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        if let Some(dims) = self.cursor_skin_dims
            && path.eq_ignore_ascii_case("SystemFile/CursorBase.png")
        {
            return Ok(dims);
        }
        Ok([256, 256])
    }
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_bytes(out: &mut Vec<u8>, b: &[u8]) {
    push_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let mut raw = s.as_bytes().to_vec();
    raw.push(0);
    push_bytes(out, &raw);
}

fn build_game_dat(cfg: &[u8], title: &str, size_w: i16, size_h: i16, version: i16) -> Vec<u8> {
    let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
    push_bytes(&mut game_dat, cfg);
    push_u32(&mut game_dat, 8);
    push_str(&mut game_dat, title);
    push_str(&mut game_dat, "0000-0000");
    push_bytes(&mut game_dat, b"KEY");
    for _ in 0..4 {
        push_str(&mut game_dat, "");
    }
    push_str(&mut game_dat, "CharaChip/hero.png");
    let size_pos = game_dat.len();
    push_u32(&mut game_dat, 0);
    push_u32(&mut game_dat, 0);
    let word_count = 24usize;
    push_u32(&mut game_dat, word_count as u32);
    let mut words = vec![0i16; word_count];
    words[16] = size_w;
    words[17] = size_h;
    words[18] = version;
    for word in words {
        game_dat.extend_from_slice(&word.to_le_bytes());
    }
    push_u32(&mut game_dat, 0);
    push_u32(&mut game_dat, 0);
    let declared = (game_dat.len() - 1) as u32;
    game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    game_dat
}

fn build_empty_db() -> Vec<u8> {
    let mut empty_db = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
    ];
    push_u32(&mut empty_db, 1);
    empty_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut empty_db, 0);
    push_u32(&mut empty_db, 1);
    push_u32(&mut empty_db, 1000);
    push_u32(&mut empty_db, 0);
    empty_db.push(0xC3);
    empty_db
}

fn build_minimal_tilesets() -> Vec<u8> {
    let mut ts_dat = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
    ];
    push_u32(&mut ts_dat, 1);
    push_str(&mut ts_dat, "MainSet");
    push_str(&mut ts_dat, "MapChip/base.png");
    for _ in 1..32 {
        push_str(&mut ts_dat, "");
    }
    ts_dat.push(0xFF);
    push_u32(&mut ts_dat, 32);
    ts_dat.extend(std::iter::repeat_n(0u8, 32));
    ts_dat.push(0xFF);
    push_u32(&mut ts_dat, 32);
    for _ in 0..32 {
        push_i32(&mut ts_dat, 0);
    }
    ts_dat.push(0xD3);
    ts_dat
}

fn build_minimal_boot_files(game_dat: Vec<u8>) -> BTreeMap<String, Vec<u8>> {
    let empty_db = build_empty_db();
    let mut files = BTreeMap::new();
    files.insert("BasicData/Game.dat".into(), game_dat);
    files.insert("BasicData/SysDatabase.dat".into(), empty_db.clone());
    files.insert("BasicData/DataBase.dat".into(), empty_db.clone());
    files.insert("BasicData/CDataBase.dat".into(), empty_db);
    files.insert("BasicData/TileSetData.dat".into(), build_minimal_tilesets());
    files
}

mod suite_01;
mod suite_02;
