use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wolf_core::engine::{EngineConfig, WolfEngine};
use wolf_core::host::{
    AssetHost, ExecutionMode, GlyphMetrics, HostError, SaveStore, TextMeasureStyle,
};
use wolf_core::render_scene::{
    DynamicTextOverlay, DynamicTextRunKind, RenderScene, TextureRef, TransitionKind,
};
use wolf_data::GameConfig;
use wolf_media::{decode_image, encode_png, FontBank, FontSelector, RgbaImage, TextStyle};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};
use wolf_vfs::{lookup_key, VfsError, WolfVfs};

use crate::input_script::InputScript;
use crate::mount::mount_game;

const IMAGE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Streaming [`AssetHost`] bridging [`WolfVfs`], bounded [`wolf_media`] image decoding,
/// and real [`FontBank`] text measurement.
pub struct VfsAssetHost<'a> {
    vfs: &'a WolfVfs,
    dim_cache: BTreeMap<String, [u32; 2]>,
    image_cache: BTreeMap<String, SoftwareTexture>,
    image_order: VecDeque<String>,
    image_bytes: usize,
    font_bank: FontBank,
}

impl<'a> VfsAssetHost<'a> {
    pub fn new(vfs: &'a WolfVfs) -> Self {
        Self {
            vfs,
            dim_cache: BTreeMap::new(),
            image_cache: BTreeMap::new(),
            image_order: VecDeque::new(),
            image_bytes: 0,
            font_bank: FontBank::new(),
        }
    }

    pub fn font_bank(&self) -> &FontBank {
        &self.font_bank
    }

    pub fn font_bank_mut(&mut self) -> &mut FontBank {
        &mut self.font_bank
    }

    /// Auto-loads all `.ttf`, `.otf`, `.ttc`, and `.wolfx` font assets from VFS into this host's
    /// internal [`FontBank`].
    pub fn load_vfs_fonts(&mut self) -> usize {
        let mut loaded_faces = 0usize;
        for entry in self.vfs.entries() {
            let lower = entry.path.to_ascii_lowercase();
            let is_font = lower.ends_with(".ttf")
                || lower.ends_with(".otf")
                || lower.ends_with(".ttc")
                || lower.ends_with(".ttf.wolfx")
                || lower.ends_with(".otf.wolfx")
                || lower.ends_with(".ttc.wolfx");
            if !is_font {
                continue;
            }
            if let Ok(bytes) = self.vfs.read_wolfx(&entry.path, &[])
                && let Ok(ids) = self.font_bank.register_font_bytes(bytes)
            {
                loaded_faces += ids.len();
                for id in ids {
                    let _ = self.font_bank.add_fallback(id);
                }
            }
        }
        loaded_faces
    }

    /// Registers an external fallback font file (e.g. from `--font`) at the end of the fallback chain.
    pub fn load_fallback_font(&mut self, path: &Path) -> usize {
        let mut loaded_faces = 0usize;
        if let Ok(bytes) = fs::read(path)
            && let Ok(ids) = self.font_bank.register_font_bytes(bytes)
        {
            loaded_faces += ids.len();
            for id in ids {
                let _ = self.font_bank.add_fallback(id);
            }
        }
        loaded_faces
    }

    /// Binds `Game.dat` primary and fallback font families to slots `0..=N` on exact family match.
    pub fn bind_game_font_slots(&mut self, game_config: &GameConfig) {
        bind_game_font_slots(game_config, &mut self.font_bank);
    }

    pub fn load_software_texture(&mut self, path: &str) -> Result<SoftwareTexture, HostError> {
        let key = lookup_key(path);
        if let Some(tex) = self.image_cache.get(&key) {
            return Ok(tex.clone());
        }
        let raw = self.read_decoded_asset(path)?;
        let decoded = decode_image(&raw)
            .map_err(|e| HostError::Io(format!("image decode failed for '{path}': {e}")))?;
        let dims = [decoded.width, decoded.height];
        let tex = SoftwareTexture::new(decoded.width, decoded.height, decoded.pixels)
            .map_err(|e| HostError::Io(format!("invalid texture for '{path}': {e}")))?;
        self.dim_cache.insert(key.clone(), dims);
        self.insert_cached_texture(key, tex.clone());
        Ok(tex)
    }

    /// Auto-loads all `.ttf`, `.otf`, `.ttc`, and `.wolfx` font assets from VFS into `bank`.
    pub fn load_fonts_into_bank(&self, bank: &mut FontBank) -> usize {
        let mut loaded_faces = 0usize;
        for entry in self.vfs.entries() {
            let lower = entry.path.to_ascii_lowercase();
            let is_font = lower.ends_with(".ttf")
                || lower.ends_with(".otf")
                || lower.ends_with(".ttc")
                || lower.ends_with(".ttf.wolfx")
                || lower.ends_with(".otf.wolfx")
                || lower.ends_with(".ttc.wolfx");
            if !is_font {
                continue;
            }
            if let Ok(bytes) = self.vfs.read_wolfx(&entry.path, &[])
                && let Ok(ids) = bank.register_font_bytes(bytes)
            {
                loaded_faces += ids.len();
                for id in ids {
                    let _ = bank.add_fallback(id);
                }
            }
        }
        loaded_faces
    }

    fn read_decoded_asset(&self, path: &str) -> Result<Vec<u8>, HostError> {
        let bytes = self.vfs.read_bytes(path).map_err(map_vfs_err)?;
        if wolf_vfs::is_wolfx(&bytes) {
            wolf_vfs::decrypt_wolfx(&bytes, &[]).map_err(map_vfs_err)
        } else {
            Ok(bytes)
        }
    }

    fn insert_cached_texture(&mut self, key: String, tex: SoftwareTexture) {
        let bytes = tex.rgba.len();
        if bytes > IMAGE_CACHE_MAX_BYTES {
            return;
        }
        while self.image_bytes + bytes > IMAGE_CACHE_MAX_BYTES {
            let Some(old_key) = self.image_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.image_cache.remove(&old_key) {
                self.image_bytes = self.image_bytes.saturating_sub(removed.rgba.len());
            }
        }
        self.image_bytes += bytes;
        self.image_cache.insert(key.clone(), tex);
        self.image_order.push_back(key);
    }
}

impl AssetHost for VfsAssetHost<'_> {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.vfs.read_bytes(path).map_err(map_vfs_err)
    }

    fn exists(&self, path: &str) -> bool {
        self.vfs.exists(path)
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        let key = lookup_key(path);
        if let Some(&dims) = self.dim_cache.get(&key) {
            return Ok(dims);
        }
        let tex = self.load_software_texture(path)?;
        Ok([tex.width, tex.height])
    }

    fn list_paths(&self) -> Vec<String> {
        self.vfs.entries().into_iter().map(|e| e.path).collect()
    }

    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<Option<GlyphMetrics>, HostError> {
        if self.font_bank.face_count() == 0 {
            return Ok(None);
        }
        let size_px = style.font_size.clamp(2, 999);
        let selector = FontSelector::Slot(usize::from(style.font_face));
        match self.font_bank.measure_text(text, selector, size_px, 0.0) {
            Ok(m) => Ok(Some(GlyphMetrics {
                width: m.advance.ceil().max(1.0) as u32,
                height: m.cell_height.max(size_px),
                advance: m.advance.round() as i32,
                line_height: size_px,
            })),
            Err(_) => Ok(None),
        }
    }
}

fn map_vfs_err(err: VfsError) -> HostError {
    match err {
        VfsError::NotFound(p) => HostError::NotFound(p),
        VfsError::BudgetExceeded {
            kind,
            actual,
            limit,
        } => HostError::BudgetExceeded(format!("{kind}: {actual} > {limit}")),
        other => HostError::Io(other.to_string()),
    }
}

/// Directory-backed virtual `Save/` store implementing [`SaveStore`] with canonical lowercase
/// relative paths matching `wolf-web`'s `WebSaveStore` (`save/savedata01.sav`, etc.).
#[derive(Debug, Default, Clone)]
pub struct DirSaveStore {
    files: BTreeMap<String, Vec<u8>>,
    dirty: BTreeSet<String>,
    deleted: BTreeSet<String>,
}

impl DirSaveStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads any existing virtual save files under `dir` into memory.
    /// If `dir` does not exist yet, returns an empty store cleanly.
    pub fn load_from_dir(dir: &Path) -> Result<Self, String> {
        let mut store = Self::new();
        if !dir.exists() {
            return Ok(store);
        }
        if !dir.is_dir() {
            return Err(format!(
                "save dir path is not a directory: {}",
                dir.display()
            ));
        }
        store.walk_dir(dir, dir)?;
        Ok(store)
    }

    fn walk_dir(&mut self, root: &Path, current: &Path) -> Result<(), String> {
        let mut entries: Vec<PathBuf> = fs::read_dir(current)
            .map_err(|e| format!("failed to read save dir {}: {e}", current.display()))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for path in entries {
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("failed to stat save path {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                self.walk_dir(root, &path)?;
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| format!("failed to relativize {}: {e}", path.display()))?;
                let raw_key = rel.to_string_lossy().replace('\\', "/");
                let key = normalize_save_path(&raw_key)
                    .map_err(|e| format!("invalid save file '{}': {e}", path.display()))?;
                let bytes = fs::read(&path)
                    .map_err(|e| format!("failed to read save file {}: {e}", path.display()))?;
                self.files.insert(key, bytes);
            }
        }
        Ok(())
    }

    /// Writes modified virtual save files and removes deleted files inside `dir`.
    pub fn persist_to_dir(&self, dir: &Path) -> Result<(), String> {
        for key in &self.deleted {
            let path = dir.join(key);
            if path.exists() {
                fs::remove_file(&path)
                    .map_err(|e| format!("failed to remove save file {}: {e}", path.display()))?;
            }
        }
        if self.dirty.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create save dir {}: {e}", dir.display()))?;
        for key in &self.dirty {
            if let Some(bytes) = self.files.get(key) {
                let path = dir.join(key);
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!("failed to create save parent dir {}: {e}", parent.display())
                    })?;
                }
                fs::write(&path, bytes)
                    .map_err(|e| format!("failed to write save file {}: {e}", path.display()))?;
            }
        }
        Ok(())
    }

    /// Returns all currently stored virtual save paths in deterministic sorted order.
    pub fn saved_files(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }

    /// Returns all populated numbered save slot IDs in ascending order.
    pub fn save_slots(&self) -> Vec<u32> {
        self.list_slots().unwrap_or_default()
    }
}

fn slot_save_path(slot: u32) -> String {
    format!("save/savedata{slot:02}.sav")
}

fn parse_slot_number(normalized_path: &str) -> Option<u32> {
    let base = normalized_path
        .rsplit('/')
        .next()
        .unwrap_or(normalized_path);
    let stem = base.strip_prefix("savedata")?.strip_suffix(".sav")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok()
}

fn normalize_save_path(raw: &str) -> Result<String, HostError> {
    if raw.is_empty() || raw.len() > 4096 {
        return Err(HostError::InvalidArgument(
            "save path must be 1..=4096 bytes".into(),
        ));
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7F || b == b':') {
        return Err(HostError::InvalidArgument(format!(
            "save path contains forbidden characters: {raw:?}"
        )));
    }
    let replaced = raw.replace('\\', "/");
    if replaced.starts_with('/') || replaced.ends_with('/') {
        return Err(HostError::InvalidArgument(format!(
            "save path must be relative without leading/trailing slash: {raw:?}"
        )));
    }
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                return Err(HostError::InvalidArgument(format!(
                    "save path contains traversal segment: {raw:?}"
                )));
            }
            other => parts.push(other.to_lowercase()),
        }
    }
    if parts.is_empty() {
        return Err(HostError::InvalidArgument(format!(
            "save path resolves to empty: {raw:?}"
        )));
    }
    let lower = parts.join("/");
    if lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.ends_with(".project")
    {
        return Err(HostError::InvalidArgument(format!(
            "save path targets protected game data: {raw:?}"
        )));
    }
    Ok(lower)
}

impl SaveStore for DirSaveStore {
    fn read_slot(&self, slot: u32) -> Result<Option<Vec<u8>>, HostError> {
        Ok(self.files.get(&slot_save_path(slot)).cloned())
    }

    fn write_slot(&mut self, slot: u32, data: &[u8]) -> Result<(), HostError> {
        let key = slot_save_path(slot);
        self.deleted.remove(&key);
        self.dirty.insert(key.clone());
        self.files.insert(key, data.to_vec());
        Ok(())
    }

    fn delete_slot(&mut self, slot: u32) -> Result<(), HostError> {
        let key = slot_save_path(slot);
        self.files.remove(&key);
        self.dirty.remove(&key);
        self.deleted.insert(key);
        Ok(())
    }

    fn list_slots(&self) -> Result<Vec<u32>, HostError> {
        let mut slots: Vec<u32> = self
            .files
            .keys()
            .filter_map(|key| parse_slot_number(key))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        Ok(slots)
    }

    fn read_named(&self, key: &str) -> Result<Option<Vec<u8>>, HostError> {
        let normalized = normalize_save_path(key)?;
        Ok(self.files.get(&normalized).cloned())
    }

    fn write_named(&mut self, key: &str, data: &[u8]) -> Result<(), HostError> {
        let normalized = normalize_save_path(key)?;
        self.deleted.remove(&normalized);
        self.dirty.insert(normalized.clone());
        self.files.insert(normalized, data.to_vec());
        Ok(())
    }
}

/// Options controlling headless boot execution.
#[derive(Debug, Clone)]
pub struct BootOptions {
    pub ticks: u64,
    pub mode: ExecutionMode,
    pub dump_frame: Option<PathBuf>,
    pub dump_dir: Option<PathBuf>,
    pub dump_ticks: BTreeSet<u64>,
    pub input_script: InputScript,
    pub fallback_font: Option<PathBuf>,
    pub save_dir: Option<PathBuf>,
}

impl Default for BootOptions {
    fn default() -> Self {
        Self {
            ticks: 300,
            mode: ExecutionMode::Compat,
            dump_frame: None,
            dump_dir: None,
            dump_ticks: BTreeSet::new(),
            input_script: InputScript::default(),
            fallback_font: None,
            save_dir: None,
        }
    }
}

/// Options controlling corpus-wide headless boot execution.
#[derive(Debug, Clone)]
pub struct BootCorpusOptions {
    pub ticks: u64,
    pub mode: ExecutionMode,
    pub dump_dir: Option<PathBuf>,
    pub dump_ticks: BTreeSet<u64>,
    pub input_script: InputScript,
    pub fallback_font: Option<PathBuf>,
}

impl Default for BootCorpusOptions {
    fn default() -> Self {
        Self {
            ticks: 300,
            mode: ExecutionMode::Compat,
            dump_dir: None,
            dump_ticks: BTreeSet::new(),
            input_script: InputScript::default(),
            fallback_font: None,
        }
    }
}

/// Summary for an intermediate frame dumped via `--dump-ticks`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TickFrameReport {
    pub tick: u64,
    pub active_map_id: Option<u32>,
    #[serde(default)]
    pub player_tile: Option<[i32; 2]>,
    pub quad_count: usize,
    pub text_overlay_count: usize,
    pub picture_count: usize,
    pub dumped_frame: Option<String>,
    pub non_black_pixels: Option<usize>,
    pub render_warnings: Vec<String>,
}

/// Headless boot & tick verification report for one game.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootReport {
    pub label: String,
    pub mode: ExecutionMode,
    pub vfs_hint: String,
    pub boot_ok: bool,
    pub boot_error: Option<String>,
    pub ticks_requested: u64,
    pub ticks_completed: u64,
    pub step_error: Option<String>,
    pub exit_requested: bool,
    pub viewport: Option<[u32; 2]>,
    pub active_map_id: Option<u32>,
    #[serde(default)]
    pub player_tile: Option<[i32; 2]>,
    pub final_quad_count: usize,
    pub max_quad_count: usize,
    pub final_text_overlay_count: usize,
    pub final_picture_count: usize,
    pub total_audio_commands: usize,
    pub total_diagnostics: usize,
    /// Grouped diagnostic counts keyed by `"[code] message"`.
    pub diagnostic_counts: BTreeMap<String, usize>,
    pub fonts_loaded: usize,
    pub dumped_frame: Option<String>,
    pub frame_non_black_pixels: Option<usize>,
    pub frame_render_warnings: Vec<String>,
    #[serde(default)]
    pub tick_frames: Vec<TickFrameReport>,
    #[serde(default)]
    pub saved_files: Vec<String>,
    #[serde(default)]
    pub save_slots: Vec<u32>,
    pub streamed_bytes: u64,
    pub total_wolf_bytes: u64,
}

impl BootReport {
    pub fn completed_cleanly(&self) -> bool {
        self.boot_ok
            && self.step_error.is_none()
            && (self.ticks_completed == self.ticks_requested || self.exit_requested)
    }
}

/// Aggregated blocker/diagnostic ranking across a corpus boot run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockerSummary {
    pub kind: String,
    pub code: String,
    pub sample_message: String,
    pub games_affected: usize,
    pub total_occurrences: usize,
    pub affected_games: Vec<String>,
}

/// Aggregated headless boot & fault matrix across all games in a corpus directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootCorpusReport {
    pub root: String,
    pub mode: ExecutionMode,
    pub ticks_requested: u64,
    pub games: Vec<BootReport>,
    pub boot_ok_count: usize,
    pub full_ticks_ok_count: usize,
    pub blockers: Vec<BlockerSummary>,
}

/// Boot and step a single game directory or `.zip` package headlessly.
pub fn boot_game(path: &Path, options: &BootOptions) -> Result<BootReport, String> {
    let mounted = mount_game(path)?;
    let vfs_hint = format!("{:?}", mounted.vfs.detect_wolf_version().primary_hint);
    let mut host = VfsAssetHost::new(&mounted.vfs);
    let mut fonts_loaded = host.load_vfs_fonts();
    if let Some(ref fb_path) = options.fallback_font {
        fonts_loaded += host.load_fallback_font(fb_path);
    }
    let mut saves = match options.save_dir {
        Some(ref dir) => DirSaveStore::load_from_dir(dir)?,
        None => DirSaveStore::new(),
    };

    let engine_cfg = EngineConfig {
        execution_mode: options.mode,
        ..EngineConfig::default()
    };

    let mut engine = match WolfEngine::boot(&mut host, &mut saves, engine_cfg) {
        Ok(engine) => engine,
        Err(err) => {
            return Ok(BootReport {
                label: mounted.label,
                mode: options.mode,
                vfs_hint,
                boot_ok: false,
                boot_error: Some(err.to_string()),
                ticks_requested: options.ticks,
                ticks_completed: 0,
                step_error: None,
                exit_requested: false,
                viewport: None,
                active_map_id: None,
                player_tile: None,
                final_quad_count: 0,
                max_quad_count: 0,
                final_text_overlay_count: 0,
                final_picture_count: 0,
                total_audio_commands: 0,
                total_diagnostics: 0,
                diagnostic_counts: BTreeMap::new(),
                fonts_loaded,
                dumped_frame: None,
                frame_non_black_pixels: None,
                frame_render_warnings: Vec::new(),
                tick_frames: Vec::new(),
                saved_files: saves.saved_files(),
                save_slots: saves.save_slots(),
                streamed_bytes: mounted.io_stats.bytes(),
                total_wolf_bytes: mounted.total_wolf_bytes,
            });
        }
    };

    host.bind_game_font_slots(&engine.game_config);

    let viewport = engine.viewport;
    let mut input_sampler = options.input_script.sampler();
    let mut ticks_completed = 0u64;
    let mut step_error = None;
    let mut exit_requested = false;
    let mut active_map_id = engine.scene.as_ref().map(|s| s.map_id);
    let mut player_tile = engine
        .scene
        .as_ref()
        .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]);
    let mut final_scene: Option<RenderScene> = None;
    let mut max_quad_count = 0usize;
    let mut total_audio_commands = 0usize;
    let mut total_diagnostics = 0usize;
    let mut diagnostic_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tick_frames = Vec::new();

    for tick_idx in 0..options.ticks {
        let input = input_sampler.sample_tick(tick_idx);
        match engine.step_tick(&input, &mut host, &mut saves) {
            Ok(out) => {
                ticks_completed += 1;
                active_map_id = out.active_map_id;
                player_tile = engine
                    .scene
                    .as_ref()
                    .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]);
                max_quad_count = max_quad_count.max(out.render_scene.quads.len());
                total_audio_commands += out.audio_commands.len();
                total_diagnostics += out.diagnostics.len();
                for diag in out.diagnostics {
                    let key = format!("[{}] {}", diag.code, normalize_diag_msg(&diag.message));
                    *diagnostic_counts.entry(key).or_insert(0) += 1;
                }
                if options.dump_ticks.contains(&ticks_completed)
                    && let Some(tick_path) =
                        resolve_tick_dump_path(&mounted.label, ticks_completed, options)
                {
                    let (dumped, non_black, warnings) =
                        dump_scene_png(&tick_path, &out.render_scene, &mut host);
                    tick_frames.push(TickFrameReport {
                        tick: ticks_completed,
                        active_map_id: out.active_map_id,
                        player_tile,
                        quad_count: out.render_scene.quads.len(),
                        text_overlay_count: out.render_scene.text_overlays.len(),
                        picture_count: engine.pictures.picture_count(),
                        dumped_frame: dumped,
                        non_black_pixels: non_black,
                        render_warnings: warnings,
                    });
                }
                final_scene = Some(out.render_scene);
                if out.exit_requested {
                    exit_requested = true;
                    break;
                }
            }
            Err(err) => {
                step_error = Some(err.to_string());
                break;
            }
        }
    }

    if let Some(ref save_dir) = options.save_dir {
        saves.persist_to_dir(save_dir)?;
    }
    let saved_files = saves.saved_files();
    let save_slots = saves.save_slots();

    let final_quad_count = final_scene.as_ref().map_or(0, |s| s.quads.len());
    let final_text_overlay_count = final_scene.as_ref().map_or(0, |s| s.text_overlays.len());
    let final_picture_count = engine.pictures.picture_count();

    let mut dumped_frame = None;
    let mut frame_non_black_pixels = None;
    let mut frame_render_warnings = Vec::new();

    if let (Some(dump_path), Some(scene)) = (&options.dump_frame, &final_scene) {
        let (dumped, non_black, warnings) = dump_scene_png(dump_path, scene, &mut host);
        dumped_frame = dumped;
        frame_non_black_pixels = non_black;
        frame_render_warnings = warnings;
    }

    Ok(BootReport {
        label: mounted.label,
        mode: options.mode,
        vfs_hint,
        boot_ok: true,
        boot_error: None,
        ticks_requested: options.ticks,
        ticks_completed,
        step_error,
        exit_requested,
        viewport: Some(viewport),
        active_map_id,
        player_tile,
        final_quad_count,
        max_quad_count,
        final_text_overlay_count,
        final_picture_count,
        total_audio_commands,
        total_diagnostics,
        diagnostic_counts,
        fonts_loaded,
        dumped_frame,
        frame_non_black_pixels,
        frame_render_warnings,
        tick_frames,
        saved_files,
        save_slots,
        streamed_bytes: mounted.io_stats.bytes(),
        total_wolf_bytes: mounted.total_wolf_bytes,
    })
}

fn bind_game_font_slots(game_config: &GameConfig, font_bank: &mut FontBank) {
    let primary = game_config.font.as_str().trim();
    if !primary.is_empty()
        && let Some(id) = font_bank.find_family(primary)
    {
        let _ = font_bank.bind_slot(0, id);
    }
    for (idx, fb) in game_config.fallback_fonts.iter().enumerate() {
        let name = fb.as_str().trim();
        if !name.is_empty()
            && let Some(id) = font_bank.find_family(name)
        {
            let _ = font_bank.bind_slot(idx + 1, id);
        }
    }
}

fn resolve_tick_dump_path(label: &str, tick: u64, options: &BootOptions) -> Option<PathBuf> {
    if let Some(ref dump_frame) = options.dump_frame {
        let stem = dump_frame
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("frame");
        let ext = dump_frame
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("png");
        let file_name = format!("{stem}_t{tick:04}.{ext}");
        return Some(match dump_frame.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
            _ => PathBuf::from(file_name),
        });
    }
    if let Some(ref dump_dir) = options.dump_dir {
        let stem = Path::new(label)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("game");
        return Some(dump_dir.join(format!("{}_t{tick:04}.png", sanitize_filename(stem))));
    }
    None
}

fn dump_scene_png(
    dump_path: &Path,
    scene: &RenderScene,
    host: &mut VfsAssetHost<'_>,
) -> (Option<String>, Option<usize>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut dumped_frame = None;
    let mut non_black_pixels = None;

    match render_scene_to_surface(scene, host, &mut warnings) {
        Ok(surface) => {
            let non_black = surface
                .rgba
                .chunks_exact(4)
                .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                .count();
            non_black_pixels = Some(non_black);
            if let Some(parent) = dump_path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = fs::create_dir_all(parent);
            }
            let img = RgbaImage {
                width: surface.width,
                height: surface.height,
                pixels: surface.rgba,
            };
            match encode_png(&img) {
                Ok(png_bytes) => {
                    if let Err(err) = fs::write(dump_path, png_bytes) {
                        warnings.push(format!("write png failed: {err}"));
                    } else {
                        dumped_frame = Some(dump_path.display().to_string());
                    }
                }
                Err(err) => warnings.push(format!("encode png failed: {err}")),
            }
        }
        Err(err) => warnings.push(format!("software render failed: {err}")),
    }

    (dumped_frame, non_black_pixels, warnings)
}

/// Boot and step every `.zip` game package (or game directory) inside `dir`.
pub fn boot_corpus(
    dir: &Path,
    ticks: u64,
    mode: ExecutionMode,
    dump_dir: Option<&Path>,
) -> Result<BootCorpusReport, String> {
    boot_corpus_with_options(
        dir,
        &BootCorpusOptions {
            ticks,
            mode,
            dump_dir: dump_dir.map(Path::to_path_buf),
            ..BootCorpusOptions::default()
        },
    )
}

/// Boot and step every `.zip` game package (or game directory) inside `dir` with full options.
pub fn boot_corpus_with_options(
    dir: &Path,
    options: &BootCorpusOptions,
) -> Result<BootCorpusReport, String> {
    if !dir.is_dir() {
        return Err(format!("corpus path is not a directory: {}", dir.display()));
    }

    if let Some(ref d) = options.dump_dir {
        fs::create_dir_all(d)
            .map_err(|e| format!("failed to create dump dir {}: {e}", d.display()))?;
    }

    let mut targets: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("failed to read {}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| {
            p.is_dir()
                || p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
        })
        .collect();
    targets.sort();

    let mut games = Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().enumerate() {
        let stem = target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("game");
        let mode_tag = match options.mode {
            ExecutionMode::Strict => "strict",
            ExecutionMode::Compat => "compat",
        };
        let dump_frame = options.dump_dir.as_ref().map(|d| {
            d.join(format!("{:02}_{}_{}.png", idx + 1, sanitize_filename(stem), mode_tag))
        });
        let opts = BootOptions {
            ticks: options.ticks,
            mode: options.mode,
            dump_frame,
            dump_dir: options.dump_dir.clone(),
            dump_ticks: options.dump_ticks.clone(),
            input_script: options.input_script.clone(),
            fallback_font: options.fallback_font.clone(),
            save_dir: None,
        };
        let report = match boot_game(target, &opts) {
            Ok(r) => r,
            Err(err) => BootReport {
                label: target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("<unknown>")
                    .to_owned(),
                mode: options.mode,
                vfs_hint: "Unknown".into(),
                boot_ok: false,
                boot_error: Some(format!("mount error: {err}")),
                ticks_requested: options.ticks,
                ticks_completed: 0,
                step_error: None,
                exit_requested: false,
                viewport: None,
                active_map_id: None,
                player_tile: None,
                final_quad_count: 0,
                max_quad_count: 0,
                final_text_overlay_count: 0,
                final_picture_count: 0,
                total_audio_commands: 0,
                total_diagnostics: 0,
                diagnostic_counts: BTreeMap::new(),
                fonts_loaded: 0,
                dumped_frame: None,
                frame_non_black_pixels: None,
                frame_render_warnings: Vec::new(),
                tick_frames: Vec::new(),
                saved_files: Vec::new(),
                save_slots: Vec::new(),
                streamed_bytes: 0,
                total_wolf_bytes: 0,
            },
        };
        games.push(report);
    }

    let boot_ok_count = games.iter().filter(|g| g.boot_ok).count();
    let full_ticks_ok_count = games.iter().filter(|g| g.completed_cleanly()).count();
    let blockers = aggregate_blockers(&games);

    Ok(BootCorpusReport {
        root: dir.display().to_string(),
        mode: options.mode,
        ticks_requested: options.ticks,
        games,
        boot_ok_count,
        full_ticks_ok_count,
        blockers,
    })
}

fn render_scene_to_surface(
    scene: &RenderScene,
    host: &mut VfsAssetHost<'_>,
    warnings: &mut Vec<String>,
) -> Result<SoftwareSurface, String> {
    let mut store = SoftwareTextureStore::new();
    let fallback_blank =
        SoftwareTexture::solid(1, 1, [0, 0, 0, 0]).map_err(|e| e.to_string())?;
    let fallback_black =
        SoftwareTexture::solid(1, 1, [0, 0, 0, 255]).map_err(|e| e.to_string())?;

    let mut seen_paths: BTreeSet<String> = BTreeSet::new();
    for quad in &scene.quads {
        match &quad.texture {
            TextureRef::ImagePath(path) => {
                if seen_paths.insert(path.clone()) {
                    match host.load_software_texture(path) {
                        Ok(tex) => store.insert_image(path.clone(), tex),
                        Err(err) => {
                            warnings.push(format!("texture '{path}': {err}"));
                            store.insert_image(path.clone(), fallback_blank.clone());
                        }
                    }
                }
            }
            TextureRef::ScreenCapture { capture_id } => {
                store.insert_capture(*capture_id, fallback_black.clone());
            }
            TextureRef::Video {
                picture_id,
                frame_index,
            } => {
                store.insert(
                    TextureRef::Video {
                        picture_id: *picture_id,
                        frame_index: *frame_index,
                    },
                    fallback_black.clone(),
                );
            }
            TextureRef::SolidWhite | TextureRef::Gradient(_) | TextureRef::DynamicText { .. } => {}
        }
    }

    if let Some(tr) = &scene.transition {
        if let TextureRef::ScreenCapture { capture_id } = tr.captured {
            store.insert_capture(capture_id, fallback_black.clone());
        }
        if let TransitionKind::Mask {
            texture: TextureRef::ImagePath(path),
        } = &tr.kind
            && seen_paths.insert(path.clone())
        {
            match host.load_software_texture(path) {
                Ok(tex) => store.insert_image(path.clone(), tex),
                Err(err) => {
                    warnings.push(format!("transition mask '{path}': {err}"));
                    store.insert_image(path.clone(), fallback_black.clone());
                }
            }
        }
    }

    for overlay in &scene.text_overlays {
        let tex = rasterize_overlay(overlay, host, warnings);
        store.insert(
            TextureRef::DynamicText {
                picture_id: overlay.picture_id,
                revision: overlay.revision,
            },
            tex,
        );
    }

    // Ensure any DynamicText quad lacking a matching overlay still resolves cleanly.
    for quad in &scene.quads {
        if let TextureRef::DynamicText {
            picture_id,
            revision,
        } = quad.texture
        {
            let key = TextureRef::DynamicText {
                picture_id,
                revision,
            };
            if store.resolve(&key).is_err() {
                store.insert(key, fallback_blank.clone());
            }
        }
    }

    SoftwareRenderer::new()
        .render_scene(scene, &store)
        .map_err(|e| e.to_string())
}

fn rasterize_overlay(
    overlay: &DynamicTextOverlay,
    host: &mut VfsAssetHost<'_>,
    warnings: &mut Vec<String>,
) -> SoftwareTexture {
    let [cw, ch] = overlay.canvas_size;
    let w = if cw > 0 {
        cw
    } else {
        overlay.rect[2].round().max(1.0) as u32
    }
    .clamp(1, 4096);
    let h = if ch > 0 {
        ch
    } else {
        overlay.rect[3].round().max(1.0) as u32
    }
    .clamp(1, 4096);
    let mut canvas = vec![0u8; (w as usize) * (h as usize) * 4];

    if !overlay.runs.is_empty() {
        for run in &overlay.runs {
            match &run.kind {
                DynamicTextRunKind::Text {
                    text,
                    font_size,
                    font_slot,
                    color_rgb,
                    outline_width,
                    outline_color_rgb,
                    letter_spacing,
                } => {
                    if text.is_empty() || host.font_bank.face_count() == 0 {
                        continue;
                    }
                    let size_px = (*font_size).clamp(2, 999);
                    let edge = (*outline_width).min(wolf_media::MAX_OUTLINE_WIDTH);
                    let style = TextStyle::new(size_px, *color_rgb)
                        .with_outline(edge, *outline_color_rgb)
                        .with_letter_spacing(-(*letter_spacing as f32));
                    let selector = FontSelector::Slot(usize::from(*font_slot));
                    if let Ok(rast) = host.font_bank.rasterize_text(text, selector, style) {
                        let ox = run.x.saturating_add(rast.offset_x);
                        let oy = run.y.saturating_add(rast.offset_y);
                        blit_rgba_over(
                            &mut canvas,
                            w,
                            h,
                            &rast.image.pixels,
                            rast.image.width,
                            rast.image.height,
                            ox,
                            oy,
                        );
                    }
                }
                DynamicTextRunKind::InlineImage { path } => {
                    match host.load_software_texture(path) {
                        Ok(tex) => {
                            blit_rgba_over(
                                &mut canvas,
                                w,
                                h,
                                &tex.rgba,
                                tex.width,
                                tex.height,
                                run.x,
                                run.y,
                            );
                        }
                        Err(err) => {
                            warnings.push(format!("inline text image '{path}': {err}"));
                        }
                    }
                }
            }
        }
        return SoftwareTexture {
            width: w,
            height: h,
            rgba: canvas,
        };
    }

    if host.font_bank.face_count() == 0 || overlay.text.is_empty() {
        return SoftwareTexture {
            width: w,
            height: h,
            rgba: canvas,
        };
    }

    let size_px = overlay.font_size.clamp(2, 999);
    let style = TextStyle::new(
        size_px,
        [overlay.color[0], overlay.color[1], overlay.color[2]],
    )
    .with_outline(1, [0, 0, 0]);

    let mut cursor_y: i32 = 1;
    for line in overlay.text.lines() {
        if cursor_y >= h as i32 {
            break;
        }
        if !line.is_empty()
            && let Ok(rast) = host.font_bank.rasterize_text(line, FontSelector::Default, style)
        {
            blit_rgba_over(
                &mut canvas,
                w,
                h,
                &rast.image.pixels,
                rast.image.width,
                rast.image.height,
                1i32.saturating_add(rast.offset_x),
                cursor_y.saturating_add(rast.offset_y),
            );
        }
        cursor_y = cursor_y.saturating_add(size_px as i32 + 4);
    }

    SoftwareTexture {
        width: w,
        height: h,
        rgba: canvas,
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_rgba_over(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    ox: i32,
    oy: i32,
) {
    for sy in 0..src_h {
        let dy = oy + sy as i32;
        if dy < 0 || dy >= dst_h as i32 {
            continue;
        }
        for sx in 0..src_w {
            let dx = ox + sx as i32;
            if dx < 0 || dx >= dst_w as i32 {
                continue;
            }
            let s_idx = (sy as usize * src_w as usize + sx as usize) * 4;
            let sa = u32::from(src[s_idx + 3]);
            if sa == 0 {
                continue;
            }
            let d_idx = (dy as usize * dst_w as usize + dx as usize) * 4;
            let da = u32::from(dst[d_idx + 3]);
            let out_a = sa + (da * (255 - sa) + 127) / 255;
            if out_a == 0 {
                continue;
            }
            for c in 0..3 {
                let s = u32::from(src[s_idx + c]);
                let d = u32::from(dst[d_idx + c]);
                let num = s * sa * 255 + d * da * (255 - sa);
                let den = out_a * 255;
                dst[d_idx + c] = ((num + den / 2) / den).min(255) as u8;
            }
            dst[d_idx + 3] = out_a.min(255) as u8;
        }
    }
}

fn aggregate_blockers(games: &[BootReport]) -> Vec<BlockerSummary> {
    struct Accum {
        kind: String,
        code: String,
        sample_message: String,
        games: BTreeSet<String>,
        total: usize,
    }

    let mut map: BTreeMap<(String, String), Accum> = BTreeMap::new();

    for g in games {
        if let Some(ref err) = g.boot_error {
            let (code, norm) = classify_error(err);
            let entry = map
                .entry(("boot_error".into(), code.clone()))
                .or_insert_with(|| Accum {
                    kind: "boot_error".into(),
                    code,
                    sample_message: norm,
                    games: BTreeSet::new(),
                    total: 0,
                });
            entry.games.insert(g.label.clone());
            entry.total += 1;
        }
        if let Some(ref err) = g.step_error {
            let (code, norm) = classify_error(err);
            let entry = map
                .entry(("step_error".into(), code.clone()))
                .or_insert_with(|| Accum {
                    kind: "step_error".into(),
                    code,
                    sample_message: norm,
                    games: BTreeSet::new(),
                    total: 0,
                });
            entry.games.insert(g.label.clone());
            entry.total += 1;
        }
        for (diag_key, &count) in &g.diagnostic_counts {
            let (code, msg) = split_diag_key(diag_key);
            let entry = map
                .entry(("diagnostic".into(), format!("{code}:{msg}")))
                .or_insert_with(|| Accum {
                    kind: "diagnostic".into(),
                    code,
                    sample_message: msg,
                    games: BTreeSet::new(),
                    total: 0,
                });
            entry.games.insert(g.label.clone());
            entry.total += count;
        }
    }

    let mut items: Vec<BlockerSummary> = map
        .into_values()
        .map(|a| BlockerSummary {
            kind: a.kind,
            code: a.code,
            sample_message: a.sample_message,
            games_affected: a.games.len(),
            total_occurrences: a.total,
            affected_games: a.games.into_iter().collect(),
        })
        .collect();
    items.sort_by(|a, b| {
        b.games_affected
            .cmp(&a.games_affected)
            .then_with(|| b.total_occurrences.cmp(&a.total_occurrences))
            .then_with(|| a.code.cmp(&b.code))
    });
    items
}

fn classify_error(err: &str) -> (String, String) {
    let trimmed = err.trim();
    if let Some(idx) = trimmed.find("opcode ") {
        let rest = &trimmed[idx + 7..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return (format!("opcode_{digits}"), trimmed.to_owned());
        }
    }
    if trimmed.contains("150 unexpected argument count") {
        return ("pic_150_arg_count".into(), trimmed.to_owned());
    }
    if trimmed.contains("unsupported generated gradient spec") {
        return ("pic_150_shape_spec".into(), trimmed.to_owned());
    }
    if trimmed.contains("asset dimension lookup failed") {
        return ("pic_150_asset_path".into(), trimmed.to_owned());
    }
    if trimmed.contains("save slot ") && trimmed.contains("is missing") {
        return ("save_missing_slot".into(), trimmed.to_owned());
    }
    if trimmed.contains("actor ") && trimmed.contains("not found") {
        return ("scene_actor_not_found".into(), trimmed.to_owned());
    }
    if trimmed.contains("unresolved variable address") {
        return ("var_unresolved_addr".into(), trimmed.to_owned());
    }
    if let Some(start) = trimmed.find('(')
        && let Some(end) = trimmed[start + 1..].find(')')
    {
        let code = &trimmed[start + 1..start + 1 + end];
        if !code.is_empty() && code.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
            return (code.to_owned(), trimmed.to_owned());
        }
    }
    let prefix = trimmed.split(':').take(2).collect::<Vec<_>>().join(":");
    (prefix, trimmed.to_owned())
}

fn split_diag_key(key: &str) -> (String, String) {
    if let Some(rest) = key.strip_prefix('[')
        && let Some((code, msg)) = rest.split_once("] ")
    {
        return (code.to_owned(), msg.to_owned());
    }
    ("diag".into(), key.to_owned())
}

fn normalize_diag_msg(msg: &str) -> String {
    msg.trim().to_owned()
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn format_boot_report_human(r: &BootReport) -> String {
    let mut out = String::new();
    let status = if r.completed_cleanly() {
        "OK"
    } else if r.boot_ok {
        "STEP_ERR"
    } else {
        "BOOT_ERR"
    };
    let vp = r
        .viewport
        .map(|[w, h]| format!("{w}x{h}"))
        .unwrap_or_else(|| "-".into());
    out.push_str(&format!(
        "Boot: {} [{}] mode={:?} vfs={} vp={} map={:?} tile={:?} ticks={}/{} quads={} (max={}) pics={} texts={} aud={} diags={} save_slots={:?} saved_files={:?}\n",
        r.label,
        status,
        r.mode,
        r.vfs_hint,
        vp,
        r.active_map_id,
        r.player_tile,
        r.ticks_completed,
        r.ticks_requested,
        r.final_quad_count,
        r.max_quad_count,
        r.final_picture_count,
        r.final_text_overlay_count,
        r.total_audio_commands,
        r.total_diagnostics,
        r.save_slots,
        r.saved_files,
    ));
    if let Some(ref err) = r.boot_error {
        out.push_str(&format!("  boot_error: {err}\n"));
    }
    if let Some(ref err) = r.step_error {
        out.push_str(&format!("  step_error: {err}\n"));
    }
    if let Some(ref frame) = r.dumped_frame {
        out.push_str(&format!(
            "  frame: {} (non_black_px={:?}, fonts={}, warnings={})\n",
            frame,
            r.frame_non_black_pixels,
            r.fonts_loaded,
            r.frame_render_warnings.len()
        ));
    }
    for tf in &r.tick_frames {
        out.push_str(&format!(
            "  tick_frame[t={}]: map={:?} tile={:?} quads={} pics={} texts={} non_black_px={:?} path={:?} warnings={}\n",
            tf.tick,
            tf.active_map_id,
            tf.player_tile,
            tf.quad_count,
            tf.picture_count,
            tf.text_overlay_count,
            tf.non_black_pixels,
            tf.dumped_frame,
            tf.render_warnings.len()
        ));
    }
    if !r.diagnostic_counts.is_empty() {
        out.push_str("  diagnostics:\n");
        for (k, v) in r.diagnostic_counts.iter().take(10) {
            out.push_str(&format!("    - ({v}x) {k}\n"));
        }
        if r.diagnostic_counts.len() > 10 {
            out.push_str(&format!(
                "    ... and {} more unique diagnostics\n",
                r.diagnostic_counts.len() - 10
            ));
        }
    }
    out
}

pub fn format_boot_corpus_report_human(report: &BootCorpusReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "=== WOLF Boot Corpus Report: {} (mode={:?}, ticks={}, boot_ok={}/{}, full_ticks_ok={}/{}) ===\n\n",
        report.root,
        report.mode,
        report.ticks_requested,
        report.boot_ok_count,
        report.games.len(),
        report.full_ticks_ok_count,
        report.games.len(),
    ));
    for g in &report.games {
        out.push_str(&format_boot_report_human(g));
    }
    out.push_str("\n=== Ranked Blockers & Diagnostics (by games affected) ===\n");
    if report.blockers.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for b in &report.blockers {
            out.push_str(&format!(
                "  {:>2} games ({:>6} hits) [{:<10}] {:<24} {}\n",
                b.games_affected, b.total_occurrences, b.kind, b.code, b.sample_message
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wolf_vfs::{MemorySource, RandomAccessSource};

    #[test]
    fn vfs_asset_host_list_paths_returns_mounted_entries() {
        let mut vfs = WolfVfs::new();
        let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![
            (
                "Data/BasicData/Game.dat".to_owned(),
                Arc::new(MemorySource::new(vec![1, 2, 3])),
            ),
            (
                "Data/Picture/title.png".to_owned(),
                Arc::new(MemorySource::new(vec![4, 5, 6])),
            ),
        ];
        vfs.mount_package_sources(sources)
            .expect("mount package sources");
        let host = VfsAssetHost::new(&vfs);
        let mut paths = host.list_paths();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "Data/BasicData/Game.dat".to_owned(),
                "Data/Picture/title.png".to_owned(),
            ]
        );
    }

    #[test]
    fn vfs_asset_host_measures_text_and_rasterizes_rich_runs_with_inline_image() {
        use wolf_core::render_scene::DynamicTextRun;
        use wolf_core::rich_text::TextAlign;

        let icon_png = encode_png(&RgbaImage {
            width: 4,
            height: 4,
            pixels: [20, 220, 40, 255].repeat(16),
        })
        .expect("encode icon png");

        let mut vfs = WolfVfs::new();
        let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![
            (
                "Data/Font/test.ttf".to_owned(),
                Arc::new(MemorySource::new(synthetic_test_ttf("CliTestFont", 'A'))),
            ),
            (
                "Data/Picture/icon.png".to_owned(),
                Arc::new(MemorySource::new(icon_png)),
            ),
        ];
        vfs.mount_package_sources(sources).expect("mount sources");

        let mut host = VfsAssetHost::new(&vfs);
        assert!(host
            .measure_text("AA", &TextMeasureStyle::default())
            .expect("measure empty")
            .is_none());

        assert_eq!(host.load_vfs_fonts(), 1);
        let style = TextMeasureStyle {
            font_size: 24,
            font_face: 0,
            ..TextMeasureStyle::default()
        };
        let metrics = host
            .measure_text("AA", &style)
            .expect("measure loaded")
            .expect("some metrics");
        assert!(metrics.width >= 20, "width={}", metrics.width);
        assert!(metrics.height >= 24, "height={}", metrics.height);

        let overlay = DynamicTextOverlay {
            picture_id: 10,
            revision: 1,
            text: "A".to_owned(),
            rect: [0.0, 0.0, 48.0, 32.0],
            canvas_size: [48, 32],
            font_size: 20,
            color: [255, 255, 255, 255],
            runs: vec![
                DynamicTextRun {
                    kind: DynamicTextRunKind::Text {
                        text: "A".to_owned(),
                        font_size: 20,
                        font_slot: 0,
                        color_rgb: [255, 40, 40],
                        outline_width: 1,
                        outline_color_rgb: [0, 0, 200],
                        letter_spacing: 0,
                    },
                    x: 2,
                    y: 2,
                    width: 16,
                    height: 20,
                    align: TextAlign::Left,
                },
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "Picture/icon.png".to_owned(),
                    },
                    x: 30,
                    y: 4,
                    width: 4,
                    height: 4,
                    align: TextAlign::Left,
                },
            ],
        };

        let mut warnings = Vec::new();
        let tex = rasterize_overlay(&overlay, &mut host, &mut warnings);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        assert_eq!((tex.width, tex.height), (48, 32));
        let red_pixels = tex
            .rgba
            .chunks_exact(4)
            .filter(|px| px[3] > 128 && px[0] > 200 && px[1] < 80)
            .count();
        assert!(red_pixels > 0, "expected styled red glyph pixels");
        let icon_idx = (4 * 48 + 30) * 4;
        assert_eq!(&tex.rgba[icon_idx..icon_idx + 4], &[20, 220, 40, 255]);
    }

    #[test]
    fn dir_save_store_persists_and_reloads_slots_and_named_files() {
        let dir = std::env::temp_dir().join(format!(
            "wolf_cli_dir_save_store_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);

        // First boot: non-existent directory starts empty cleanly.
        let mut store = DirSaveStore::load_from_dir(&dir).expect("load missing dir");
        assert!(store.saved_files().is_empty());
        assert!(store.save_slots().is_empty());

        store.write_slot(1, b"WLFWEB01_SLOT1").expect("write slot 1");
        store.write_slot(3, b"WLFWEB01_SLOT3").expect("write slot 3");
        store
            .write_named("Save\\CommonData.sav", b"COMMON")
            .expect("write named");
        assert!(store.write_named("../escape.sav", b"bad").is_err());
        assert!(store.write_named("BasicData/Game.dat", b"bad").is_err());

        store.persist_to_dir(&dir).expect("persist first session");

        // Second boot: fresh store reloads persisted files and resolves case-insensitively.
        let mut reloaded = DirSaveStore::load_from_dir(&dir).expect("reload dir");
        assert_eq!(reloaded.save_slots(), vec![1, 3]);
        assert_eq!(
            reloaded.saved_files(),
            vec![
                "save/commondata.sav".to_owned(),
                "save/savedata01.sav".to_owned(),
                "save/savedata03.sav".to_owned(),
            ]
        );
        assert_eq!(
            reloaded.read_slot(1).expect("read slot 1").as_deref(),
            Some(&b"WLFWEB01_SLOT1"[..])
        );
        assert_eq!(
            reloaded
                .read_named("Save/SaveData01.sav")
                .expect("read slot 1 via named")
                .as_deref(),
            Some(&b"WLFWEB01_SLOT1"[..])
        );
        assert_eq!(
            reloaded
                .read_named("Save/CommonData.sav")
                .expect("read common")
                .as_deref(),
            Some(&b"COMMON"[..])
        );

        // Delete slot 3 and persist deletion.
        reloaded.delete_slot(3).expect("delete slot 3");
        reloaded.persist_to_dir(&dir).expect("persist deletion");

        let third = DirSaveStore::load_from_dir(&dir).expect("reload after delete");
        assert_eq!(third.save_slots(), vec![1]);
        assert_eq!(third.read_slot(3).expect("read deleted slot"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    fn synthetic_test_ttf(family: &str, mapped_char: char) -> Vec<u8> {
        let cp = u16::try_from(mapped_char as u32).expect("BMP char");
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
        head[40..42].copy_from_slice(&700i16.to_be_bytes());
        head[42..44].copy_from_slice(&800i16.to_be_bytes());
        head[50..52].copy_from_slice(&1i16.to_be_bytes());

        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
        hhea[10..12].copy_from_slice(&700u16.to_be_bytes());
        hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

        let mut maxp = vec![0u8; 32];
        maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&3u16.to_be_bytes());
        maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
        maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

        let mut hmtx = Vec::new();
        for &(adv, lsb) in &[(600u16, 0i16), (400u16, 0i16), (700u16, 100i16)] {
            hmtx.extend_from_slice(&adv.to_be_bytes());
            hmtx.extend_from_slice(&lsb.to_be_bytes());
        }

        let mut glyf = Vec::new();
        for v in [1i16, 100, 0, 600, 700] {
            glyf.extend_from_slice(&v.to_be_bytes());
        }
        glyf.extend_from_slice(&3u16.to_be_bytes());
        glyf.extend_from_slice(&0u16.to_be_bytes());
        glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        for dx in [100i16, 0, 500, 0] {
            glyf.extend_from_slice(&dx.to_be_bytes());
        }
        for dy in [0i16, 700, 0, -700] {
            glyf.extend_from_slice(&dy.to_be_bytes());
        }
        while !glyf.len().is_multiple_of(4) {
            glyf.push(0);
        }

        let mut loca = Vec::new();
        for off in [0u32, 0, 0, glyf.len() as u32] {
            loca.extend_from_slice(&off.to_be_bytes());
        }

        let mut entries = vec![(0x0020u16, 1u16), (cp, 2u16)];
        entries.sort_by_key(|&(c, _)| c);
        let seg_count = (entries.len() + 1) as u16;
        let seg_count_x2 = seg_count * 2;
        let mut f4 = Vec::new();
        f4.extend_from_slice(&4u16.to_be_bytes());
        let len_pos = f4.len();
        f4.extend_from_slice(&0u16.to_be_bytes());
        f4.extend_from_slice(&0u16.to_be_bytes());
        f4.extend_from_slice(&seg_count_x2.to_be_bytes());
        f4.extend_from_slice(&4u16.to_be_bytes());
        f4.extend_from_slice(&1u16.to_be_bytes());
        f4.extend_from_slice(&(seg_count_x2.saturating_sub(4)).to_be_bytes());
        for &(c, _) in &entries {
            f4.extend_from_slice(&c.to_be_bytes());
        }
        f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
        f4.extend_from_slice(&0u16.to_be_bytes());
        for &(c, _) in &entries {
            f4.extend_from_slice(&c.to_be_bytes());
        }
        f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
        for &(c, gid) in &entries {
            f4.extend_from_slice(&(gid.wrapping_sub(c) as i16).to_be_bytes());
        }
        f4.extend_from_slice(&1i16.to_be_bytes());
        for _ in 0..seg_count {
            f4.extend_from_slice(&0u16.to_be_bytes());
        }
        let f4_len = f4.len() as u16;
        f4[len_pos..len_pos + 2].copy_from_slice(&f4_len.to_be_bytes());

        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        cmap.extend_from_slice(&f4);

        let utf16: Vec<u8> = family
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        let mut name = Vec::new();
        for v in [0u16, 1, 18, 3, 1, 0x0409, 1, utf16.len() as u16, 0] {
            name.extend_from_slice(&v.to_be_bytes());
        }
        name.extend_from_slice(&utf16);

        let mut tables = vec![
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
            (*b"name", name),
        ];
        tables.sort_by_key(|(tag, _)| *tag);

        let mut cursor = 12 + tables.len() * 16;
        let mut records = Vec::with_capacity(tables.len());
        let mut payloads = Vec::new();
        for (tag, data) in &tables {
            while !cursor.is_multiple_of(4) {
                payloads.push(0);
                cursor += 1;
            }
            let mut sum = 0u32;
            for chunk in data.chunks(4) {
                let mut b = [0u8; 4];
                b[..chunk.len()].copy_from_slice(chunk);
                sum = sum.wrapping_add(u32::from_be_bytes(b));
            }
            records.push((*tag, sum, cursor as u32, data.len() as u32));
            payloads.extend_from_slice(data);
            cursor += data.len();
        }

        let mut out = Vec::with_capacity(cursor);
        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        for v in [8u16, 128, 3, 0] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        for (tag, csum, off, len) in records {
            out.extend_from_slice(&tag);
            out.extend_from_slice(&csum.to_be_bytes());
            out.extend_from_slice(&off.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
        }
        out.extend_from_slice(&payloads);
        out
    }
}
