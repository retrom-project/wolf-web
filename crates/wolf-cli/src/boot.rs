use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wolf_core::engine::{
    CHOICE_OVERLAY_PICTURE_ID_BASE, EngineConfig, MESSAGE_OVERLAY_PICTURE_ID, WolfEngine,
};
use wolf_core::host::{
    AssetHost, ExecutionMode, GlyphMetrics, HostError, InputState, SaveStore, TextMeasureStyle,
};
use wolf_core::render_scene::{
    DrawQuad, DynamicTextOverlay, DynamicTextRunKind, RenderLayer, RenderScene, TextureRef,
    TransitionKind,
};
use wolf_core::scene::MapScene;
use wolf_core::stuck::{DEFAULT_STUCK_DETECT_TICKS, StuckReport};
use wolf_data::GameConfig;
use wolf_media::{FontBank, FontSelector, RgbaImage, TextStyle, decode_image, encode_png};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};
use wolf_vfs::{VfsError, WolfVfs, lookup_key};

use crate::input_script::InputScript;
use crate::mount::mount_game_with_dxa_keys;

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
        self.read_decoded_asset(path)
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
        // Native DxLib `FontCacheCharAdd` (`GamePro.exe` `0x5336d3`): outlined fonts add
        // `2 * EdgeSize` pixels to each glyph's `AddX` advance.
        let edge = style.outline_width.min(wolf_media::MAX_OUTLINE_WIDTH);
        let edge_advance = f32::from(edge) * 2.0;
        match self
            .font_bank
            .measure_text(text, selector, size_px, edge_advance)
        {
            Ok(m) => Ok(Some(GlyphMetrics {
                width: m.advance.ceil().max(1.0) as u32,
                height: m.cell_height.max(size_px),
                advance: m.advance.round() as i32,
                line_height: size_px,
            })),
            Err(_) => Ok(None),
        }
    }

    fn decode_image_rgba(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        let plain = if wolf_vfs::is_wolfx(bytes) {
            wolf_vfs::decrypt_wolfx(bytes, &[]).map_err(map_vfs_err)?
        } else {
            bytes.to_vec()
        };
        let img = wolf_media::decode_image(&plain).map_err(|e| HostError::Io(e.to_string()))?;
        Ok(Some((img.width, img.height, img.pixels)))
    }

    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        let img = wolf_media::RgbaImage::new(width, height, rgba.to_vec())
            .map_err(|e| HostError::InvalidArgument(e.to_string()))?;
        let png = img.encode_png().map_err(|e| HostError::Io(e.to_string()))?;
        Ok(Some(png))
    }

    fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
        let bytes = AssetHost::read_bytes(self, path)?;
        let ext = path.rsplit('.').next();
        match wolf_media::decode_audio_with_hint(&bytes, ext) {
            Ok(clip) => {
                let frames = (clip.samples.len() / 2) as u64;
                let ms = frames
                    .saturating_mul(1000)
                    .checked_div(u64::from(clip.sample_rate))
                    .unwrap_or(0);
                Ok(Some(ms.min(u64::from(u32::MAX)) as u32))
            }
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

    /// Returns `(normalized_path, bytes)` for all files written during this session, sorted by path.
    pub fn written_files(&self) -> Vec<(String, Vec<u8>)> {
        self.dirty
            .iter()
            .filter_map(|k| self.files.get(k).map(|b| (k.clone(), b.clone())))
            .collect()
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
    let in_basic_data = lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.contains("/basicdata/");
    if (in_basic_data && lower.ends_with(".dat")) || lower.ends_with(".project") {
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

/// Default tick budget when `--enter-gameplay` is enabled without an explicit `--ticks`.
pub const DEFAULT_ENTER_GAMEPLAY_TICKS: u64 = 1_800;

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
    pub check_invariants: bool,
    /// Auto-advance past title screens into real Map 1 gameplay and assert Rule 3 hard invariants.
    pub enter_gameplay: bool,
    /// Collect aggregated VM fiber wait-condition diagnostics (`--trace-waits`, #47/#48).
    pub trace_waits: bool,
    /// Consecutive stagnant ticks before emitting a `#56` [`StuckReport`] (`--stuck-ticks`; `0` disables).
    pub stuck_ticks: u64,
    /// Optional JSON output path for full `#56` [`StuckReport`] entries (`--stuck-dump`).
    pub stuck_dump: Option<PathBuf>,
    /// Optional caller-supplied custom DXA v8 key strings (`--dxa-key`).
    pub dxa_keys: Vec<String>,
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
            check_invariants: false,
            enter_gameplay: false,
            trace_waits: false,
            stuck_ticks: DEFAULT_STUCK_DETECT_TICKS,
            stuck_dump: None,
            dxa_keys: Vec::new(),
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
    pub check_invariants: bool,
    /// Auto-advance past title screens into real Map 1 gameplay and assert Rule 3 hard invariants.
    pub enter_gameplay: bool,
    /// Collect aggregated VM fiber wait-condition diagnostics (`--trace-waits`, #47/#48).
    pub trace_waits: bool,
    /// Consecutive stagnant ticks before emitting a `#56` [`StuckReport`] (`--stuck-ticks`; `0` disables).
    pub stuck_ticks: u64,
    /// Optional caller-supplied custom DXA v8 key strings (`--dxa-key`).
    pub dxa_keys: Vec<String>,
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
            check_invariants: false,
            enter_gameplay: false,
            trace_waits: false,
            stuck_ticks: DEFAULT_STUCK_DETECT_TICKS,
            dxa_keys: Vec::new(),
        }
    }
}

/// Single runtime invariant violation captured during headless execution (Audit #2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantViolation {
    pub tick: u64,
    pub detail: String,
}

/// Automated runtime invariant verification summary for one headless boot run (Audit #2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantReport {
    /// `true` when executed with an empty input script (passive 0-input boot).
    pub passive_boot: bool,
    /// Non-settings gameplay-progress save files written during a 0-input passive boot.
    #[serde(default)]
    pub passive_boot_progress_saves: Vec<String>,
    /// Unparsed leading `@\d+` or raw WOLF backslash control tags observed in visible text runs.
    #[serde(default)]
    pub raw_control_code_leaks: Vec<InvariantViolation>,
    /// Non-looping camera positions observed outside clamped viewport bounds.
    #[serde(default)]
    pub camera_bounds_violations: Vec<InvariantViolation>,
    /// Stationary non-`step_anim` map events whose graphic/frame toggled unexpectedly across frames.
    #[serde(default)]
    pub stationary_npc_flickers: Vec<InvariantViolation>,
    /// Built-in `101`/`102` overlay quads or text overlays emitted completely off-screen.
    #[serde(default)]
    pub offscreen_builtin_ui_leaks: Vec<InvariantViolation>,
    /// `true` when `--enter-gameplay` auto-advance verification mode was enabled (Rule 3).
    #[serde(default)]
    pub enter_gameplay_mode: bool,
    /// `true` when the engine transitioned off its initial map during `--enter-gameplay`.
    #[serde(default)]
    pub entered_gameplay_map: bool,
    /// Highest non-black pixel count rendered across settled gameplay samples (Rule 3a).
    #[serde(default)]
    pub gameplay_sample_non_black_pixels: Option<usize>,
    /// Rule 3(a): Black or empty-backdrop Map 1 / gameplay frames during `--enter-gameplay`.
    #[serde(default)]
    pub black_gameplay_frames: Vec<InvariantViolation>,
    /// Rule 3(b): Visible `<NoFile>` or standalone `"no file"` text leaks in UI text overlays.
    #[serde(default)]
    pub no_file_text_leaks: Vec<InvariantViolation>,
    /// Rule 3(b): Fatal VM / missing-asset boot or step aborts.
    #[serde(default)]
    pub fatal_vm_aborts: Vec<InvariantViolation>,
    /// Rule 3(c): Silently missing `\i[n]` inline icons (broken `InlineImage` path or diagnostic).
    #[serde(default)]
    pub missing_inline_icons: Vec<InvariantViolation>,
    /// Rule 3(d): Overlapping UI `DynamicText` lines/runs (intra-overlay or un-occluded inter-overlay).
    #[serde(default)]
    pub overlapping_text_collisions: Vec<InvariantViolation>,
}

impl InvariantReport {
    /// Total number of invariant violations recorded across all checks.
    pub fn total_violations(&self) -> usize {
        self.passive_boot_progress_saves.len()
            + self.raw_control_code_leaks.len()
            + self.camera_bounds_violations.len()
            + self.stationary_npc_flickers.len()
            + self.offscreen_builtin_ui_leaks.len()
            + self.black_gameplay_frames.len()
            + self.no_file_text_leaks.len()
            + self.fatal_vm_aborts.len()
            + self.missing_inline_icons.len()
            + self.overlapping_text_collisions.len()
    }

    /// Returns `true` when every runtime invariant check passed with zero violations.
    pub fn passed(&self) -> bool {
        self.total_violations() == 0
    }
}

const MAX_INVARIANT_VIOLATIONS_PER_KIND: usize = 32;

/// Returns `true` if `normalized_path` (with non-empty `bytes`) represents a gameplay-progress
/// save rather than a global settings/options/boot-baseline file.
///
/// Mirrors `wolf-web`'s `WebSaveStore` (`is_progress_save` / `is_settings_basename`) so headless
/// passive-boot verification enforces the exact same contract as the web persistence layer.
pub fn is_progress_save_path(normalized_path: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if wolf_core::save::inspect_variable_patch_only(bytes).unwrap_or(false) {
        return false;
    }
    let normalized = normalized_path.replace('\\', "/").to_ascii_lowercase();
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    if is_settings_basename(base) {
        return false;
    }
    if base == "savedata" || base.ends_with(".sav") || base.ends_with(".save") {
        return true;
    }
    if let Some(stem) = base.strip_suffix(".dat") {
        if let Some(rest) = stem.strip_prefix("save")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        return stem.starts_with("qsave") || stem.starts_with("quick") || stem.starts_with("auto");
    }
    false
}

fn is_settings_basename(base: &str) -> bool {
    matches!(
        base,
        "common.sav"
            | "common.save"
            | "commondata.sav"
            | "commondata.save"
            | "game.ini"
            | "config.ini"
            | "config.dat"
            | "config.sav"
            | "config.save"
            | "system.dat"
            | "system.sav"
            | "system.save"
            | "systemdata.sav"
            | "systemdata.save"
            | "sys.dat"
            | "sys.sav"
            | "sys.save"
            | "settings.dat"
            | "settings.sav"
            | "settings.save"
            | "options.dat"
            | "options.sav"
            | "options.save"
            | "global.sav"
            | "global.save"
            | "ver.sav"
            | "ver.save"
            | "version.sav"
            | "version.save"
            | "savedata99.sav"
            | "savedata99.save"
    ) || ((base.starts_with("option") || base.starts_with("opption"))
        && (base.ends_with(".sav") || base.ends_with(".save") || base.ends_with(".dat")))
}

/// Scans rendered visible text for unparsed WOLF control codes:
/// - Leading `@<digits>` speaker/face prefix lines (or whole-line `@-<digits>`)
/// - Raw WOLF backslash markup tags (`\E`, `\f[`, `\c[`, `\v[`, `\s[`, `\cself[`, `\self[`,
///   `\sys[`, `\i[`, `\imgS[`).
pub fn find_raw_control_code_leak(text: &str) -> Option<&'static str> {
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(after_at) = trimmed.strip_prefix('@') {
            if after_at.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                return Some("@<digits>");
            }
            if let Some(neg) = after_at.strip_prefix('-')
                && !neg.is_empty()
                && neg.trim_end().bytes().all(|b| b.is_ascii_digit())
            {
                return Some("@-<digits>");
            }
        }
    }

    if text.contains("\\E") {
        return Some("\\E");
    }
    let lower = text.to_ascii_lowercase();
    for (needle, label) in [
        ("\\cself[", "\\cself["),
        ("\\self[", "\\self["),
        ("\\sys[", "\\sys["),
        ("\\imgs[", "\\imgS["),
        ("\\f[", "\\f["),
        ("\\c[", "\\c["),
        ("\\v[", "\\v["),
        ("\\s[", "\\s["),
        ("\\i[", "\\i["),
    ] {
        // Require a matching closing `]` after the opening `[` so unclosed mid-typewriter
        // prefixes (e.g. `NG魔王` slicing `\c[4]...` into `\c[|` / `\c[4|`) do not false-positive
        // while any actually leaked complete tag (`\c[4]`, `\f[20]`, `\v[10]`) is still flagged.
        let mut rest = lower.as_str();
        while let Some(pos) = rest.find(needle) {
            let after = &rest[pos + needle.len()..];
            if after.contains(']') {
                return Some(label);
            }
            rest = after;
        }
    }
    None
}

/// Scans rendered visible text for Rule 3(b) file-load failure sentinels:
/// - WOLF's native `<NoFile>` (`op=122 0x500` failed read sentinel)
/// - Standalone `"no file"` / `"nofile"` fallback lines (without false-positiving on English prose).
pub fn find_no_file_text_leak(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("<nofile>") {
        return Some("<NoFile>");
    }
    for line in lower.lines() {
        let trimmed = line.trim();
        if trimmed == "no file" || trimmed == "nofile" {
            return Some("no file");
        }
    }
    None
}

fn vfs_icon_exists(vfs: &WolfVfs, path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    if vfs.exists(trimmed) {
        return true;
    }
    !trimmed.to_ascii_lowercase().ends_with(".wolfx") && vfs.exists(&format!("{trimmed}.wolfx"))
}

/// Rule 3(c): Returns `(picture_id, missing_path)` for any visible `DynamicTextOverlay` containing
/// an `InlineImage` run whose asset path does not exist in `vfs`.
pub fn find_missing_inline_icon_paths(scene: &RenderScene, vfs: &WolfVfs) -> Vec<(i32, String)> {
    let mut visible_pics: BTreeMap<(i32, u64), u8> = BTreeMap::new();
    for q in &scene.quads {
        if let TextureRef::DynamicText {
            picture_id,
            revision,
        } = q.texture
        {
            visible_pics
                .entry((picture_id, revision))
                .and_modify(|op| *op = (*op).max(q.opacity))
                .or_insert(q.opacity);
        }
    }

    let mut missing = Vec::new();
    for overlay in &scene.text_overlays {
        if let Some(&opacity) = visible_pics.get(&(overlay.picture_id, overlay.revision))
            && opacity == 0
        {
            continue;
        }
        for run in &overlay.runs {
            if let DynamicTextRunKind::InlineImage { path } = &run.kind {
                let spec = wolf_core::rich_text::parse_inline_image_spec(path);
                if !vfs_icon_exists(vfs, &spec.path) {
                    missing.push((overlay.picture_id, path.clone()));
                }
            }
        }
    }
    missing
}

#[derive(Debug, Clone)]
struct RunInkBox {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    label: String,
}

impl RunInkBox {
    fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
}

/// Rule 3(d): Detects overlapping UI `DynamicText` lines/runs both inside a single overlay
/// (e.g., broken `\ay` vertical advancement stacking lines on top of each other) and across
/// distinct un-occluded sibling UI overlays.
pub fn find_overlapping_text_collisions(scene: &RenderScene) -> Vec<String> {
    let vp = scene.viewport;
    struct TextQuadMeta {
        quad_idx: usize,
        aabb: [f32; 4],
        opacity: u8,
        rotation: f32,
    }
    let mut quad_lookup: BTreeMap<(i32, u64), TextQuadMeta> = BTreeMap::new();
    for (idx, quad) in scene.quads.iter().enumerate() {
        if let TextureRef::DynamicText {
            picture_id,
            revision,
        } = quad.texture
        {
            quad_lookup.insert(
                (picture_id, revision),
                TextQuadMeta {
                    quad_idx: idx,
                    aabb: quad_aabb(quad),
                    opacity: quad.opacity,
                    rotation: quad.rotation,
                },
            );
        }
    }

    struct ProjectedOverlay {
        picture_id: i32,
        quad_idx: usize,
        bounds: [f32; 4],
        runs: Vec<RunInkBox>,
    }

    let mut projected: Vec<ProjectedOverlay> = Vec::new();
    let mut violations: Vec<String> = Vec::new();

    for overlay in &scene.text_overlays {
        if overlay.runs.is_empty() {
            continue;
        }
        let Some(meta) = quad_lookup.get(&(overlay.picture_id, overlay.revision)) else {
            continue;
        };
        let quad_idx = meta.quad_idx;
        let qaabb = meta.aabb;
        let opacity = meta.opacity;
        let rotation = meta.rotation;
        if opacity == 0 || rotation.abs() > 0.01 || aabb_is_completely_offscreen(qaabb, vp) {
            continue;
        }
        let qw = qaabb[2] - qaabb[0];
        let qh = qaabb[3] - qaabb[1];
        if qw <= 1.0 || qh <= 1.0 {
            continue;
        }
        let cw = if overlay.canvas_size[0] > 0 {
            overlay.canvas_size[0] as f32
        } else {
            qw
        };
        let ch = if overlay.canvas_size[1] > 0 {
            overlay.canvas_size[1] as f32
        } else {
            qh
        };
        let sx = qw / cw;
        let sy = qh / ch;

        // Extract non-whitespace ink boxes in canvas space (insetting by outline width so
        // adjacent outline strokes do not trigger false positives).
        let mut canvas_runs: Vec<RunInkBox> = Vec::new();
        for run in &overlay.runs {
            if run.width == 0 || run.height == 0 || run.backbuffer_offset != [0, 0] {
                continue;
            }
            match &run.kind {
                DynamicTextRunKind::Text {
                    text,
                    outline_width,
                    ..
                } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let pad = f32::from(*outline_width);
                    let x0 = run.x as f32 + pad;
                    let y0 = run.y as f32 + pad;
                    let x1 = (run.x as f32 + run.width as f32 - pad).max(x0 + 1.0);
                    let y1 = (run.y as f32 + run.height as f32 - pad).max(y0 + 1.0);
                    canvas_runs.push(RunInkBox {
                        x0,
                        y0,
                        x1,
                        y1,
                        label: summarize_text_excerpt(text),
                    });
                }
                DynamicTextRunKind::InlineImage { path } => {
                    let x0 = run.x as f32;
                    let y0 = run.y as f32;
                    let x1 = x0 + run.width as f32;
                    let y1 = y0 + run.height as f32;
                    canvas_runs.push(RunInkBox {
                        x0,
                        y0,
                        x1,
                        y1,
                        label: format!("[img:{path}]"),
                    });
                }
            }
        }

        // Pass 1: Intra-overlay run-to-run overlap (directly catches `\ay` / line-height stacking).
        let mut intra_reported = 0usize;
        for i in 0..canvas_runs.len() {
            if intra_reported >= 4 {
                break;
            }
            for j in (i + 1)..canvas_runs.len() {
                let a = &canvas_runs[i];
                let b = &canvas_runs[j];
                let ix = a.x1.min(b.x1) - a.x0.max(b.x0);
                let iy = a.y1.min(b.y1) - a.y0.max(b.y0);
                let min_w = a.width().min(b.width());
                let min_h = a.height().min(b.height());
                if ix >= 4.0 && iy >= 4.0 && iy >= min_h * 0.25 && ix >= min_w * 0.20 {
                    // Skip intentional drop-shadow duplicates (identical text shifted <= 3px).
                    if a.label == b.label
                        && (a.x0 - b.x0).abs() <= 3.0
                        && (a.y0 - b.y0).abs() <= 3.0
                    {
                        continue;
                    }
                    violations.push(format!(
                        "intra-overlay pic={} runs ({:?} @[{:.0}..{:.0},{:.0}..{:.0}] vs {:?} @[{:.0}..{:.0},{:.0}..{:.0}]) overlap={:.0}x{:.0}",
                        overlay.picture_id,
                        a.label,
                        a.x0,
                        a.x1,
                        a.y0,
                        a.y1,
                        b.label,
                        b.x0,
                        b.x1,
                        b.y0,
                        b.y1,
                        ix,
                        iy,
                    ));
                    intra_reported += 1;
                    if intra_reported >= 4 {
                        break;
                    }
                }
            }
        }

        // Project runs into viewport space for Pass 2 (inter-overlay collision check).
        let vp_runs: Vec<RunInkBox> = canvas_runs
            .into_iter()
            .map(|r| RunInkBox {
                x0: qaabb[0] + r.x0 * sx,
                y0: qaabb[1] + r.y0 * sy,
                x1: qaabb[0] + r.x1 * sx,
                y1: qaabb[1] + r.y1 * sy,
                label: r.label,
            })
            .collect();
        if !vp_runs.is_empty() {
            projected.push(ProjectedOverlay {
                picture_id: overlay.picture_id,
                quad_idx,
                bounds: qaabb,
                runs: vp_runs,
            });
        }
    }

    // Pass 2: Inter-overlay sibling UI text overlap (ignoring overlays occluded by an intervening
    // opaque panel/window quad).
    projected.sort_by_key(|o| o.quad_idx);
    for i in 0..projected.len() {
        for j in (i + 1)..projected.len() {
            let oa = &projected[i];
            let ob = &projected[j];
            if oa.picture_id == ob.picture_id {
                continue;
            }
            // Built-in `op=101`/`op=102` message/choice overlays intentionally render above
            // lower-stage user `MapPicture` title/HUD graphics (even when a game uses a
            // transparent message window). Only flag inter-overlay collisions within the same
            // UI stage (user-vs-user or builtin-vs-builtin, or builtin-vs-UiPicture>=100_000).
            let a_builtin = is_builtin_ui_picture_id(oa.picture_id);
            let b_builtin = is_builtin_ui_picture_id(ob.picture_id);
            if (a_builtin && !b_builtin && ob.picture_id < 100_000)
                || (b_builtin && !a_builtin && oa.picture_id < 100_000)
            {
                continue;
            }
            if oa.bounds[2] <= ob.bounds[0] + 4.0
                || ob.bounds[2] <= oa.bounds[0] + 4.0
                || oa.bounds[3] <= ob.bounds[1] + 4.0
                || ob.bounds[3] <= oa.bounds[1] + 4.0
            {
                continue;
            }
            'pair: for ra in &oa.runs {
                for rb in &ob.runs {
                    let inter_x0 = ra.x0.max(rb.x0);
                    let inter_y0 = ra.y0.max(rb.y0);
                    let inter_x1 = ra.x1.min(rb.x1);
                    let inter_y1 = ra.y1.min(rb.y1);
                    let ix = inter_x1 - inter_x0;
                    let iy = inter_y1 - inter_y0;
                    let min_w = ra.width().min(rb.width());
                    let min_h = ra.height().min(rb.height());
                    if ix < 4.0 || iy < 4.0 || iy < min_h * 0.30 || ix < min_w * 0.25 {
                        continue;
                    }
                    // Skip intentional drop-shadow duplicates across two pictures.
                    if ra.label == rb.label
                        && (ra.x0 - rb.x0).abs() <= 3.0
                        && (ra.y0 - rb.y0).abs() <= 3.0
                    {
                        continue;
                    }
                    // Check if any intervening opaque non-text quad (e.g., modal window skin or
                    // backdrop) covers the overlapping region between oa and ob.
                    let occluded = scene.quads[(oa.quad_idx + 1)..ob.quad_idx].iter().any(|q| {
                        if q.opacity < 180 || matches!(q.texture, TextureRef::DynamicText { .. }) {
                            return false;
                        }
                        let qb = quad_aabb(q);
                        qb[0] <= inter_x0 + 1.0
                            && qb[1] <= inter_y0 + 1.0
                            && qb[2] >= inter_x1 - 1.0
                            && qb[3] >= inter_y1 - 1.0
                    });
                    if occluded {
                        continue;
                    }
                    violations.push(format!(
                        "inter-overlay pic={} ({:?}) vs pic={} ({:?}) @[{:.0}..{:.0},{:.0}..{:.0}] overlap={:.0}x{:.0}",
                        oa.picture_id,
                        ra.label,
                        ob.picture_id,
                        rb.label,
                        inter_x0,
                        inter_x1,
                        inter_y0,
                        inter_y1,
                        ix,
                        iy,
                    ));
                    break 'pair;
                }
            }
        }
    }

    violations
}

/// Returns `true` if `scene` emits any visible map backdrop (tiles, parallax, background picture,
/// or a picture covering at least 20% of the viewport area).
pub fn has_map_backdrop_quads(scene: &RenderScene) -> bool {
    let vp_area = (scene.viewport[0] as f32) * (scene.viewport[1] as f32);
    for quad in &scene.quads {
        if quad.opacity == 0 {
            continue;
        }
        match quad.layer {
            RenderLayer::MapParallax
            | RenderLayer::MapTilePriority0
            | RenderLayer::MapTilePriority2
            | RenderLayer::BackgroundPicture(_) => return true,
            RenderLayer::MapFloorPicture(_)
            | RenderLayer::MapAttachedPicture(_)
            | RenderLayer::MapPicture(_)
            | RenderLayer::UiPicture(_)
                if vp_area > 0.0 =>
            {
                let b = quad_aabb(quad);
                let area = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
                if area >= vp_area * 0.20 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Generic zero-hardcoding auto-advance input driver for `--enter-gameplay` (Permanent Audit Rule 3).
///
/// Waits for boot/title settle, then periodically taps Confirm (`DIK_Z` / `DIK_RETURN` + logical
/// Confirm) to advance title screens and opening dialogue into real Map 1 gameplay, stopping once
/// free map gameplay is reached.
#[derive(Debug, Clone)]
pub struct EnterGameplayDriver {
    initial_map_id: Option<u32>,
    map_changed: bool,
    free_ticks_after_map_change: u64,
    settled_in_gameplay: bool,
}

impl EnterGameplayDriver {
    pub fn new(initial_map_id: Option<u32>) -> Self {
        Self {
            initial_map_id,
            map_changed: false,
            free_ticks_after_map_change: 0,
            settled_in_gameplay: false,
        }
    }

    pub fn map_changed(&self) -> bool {
        self.map_changed
    }

    pub fn next_input(
        &mut self,
        tick: u64,
        total_ticks: u64,
        cur_map_id: Option<u32>,
        main_active: bool,
        has_prompt: bool,
        trans_blocks: bool,
    ) -> InputState {
        if cur_map_id.is_some()
            && self.initial_map_id.is_some()
            && cur_map_id != self.initial_map_id
        {
            self.map_changed = true;
        }

        if self.map_changed {
            if !main_active && !has_prompt && !trans_blocks {
                self.free_ticks_after_map_change += 1;
                if self.free_ticks_after_map_change >= 20 {
                    self.settled_in_gameplay = true;
                }
            } else {
                self.free_ticks_after_map_change = 0;
            }
        }

        // Once settled in free Map 1 gameplay (or during initial/final settle windows), release inputs.
        if self.settled_in_gameplay {
            return InputState::default();
        }
        if tick < 45 {
            return InputState::default();
        }
        if total_ticks >= 120 && tick >= total_ticks.saturating_sub(45) && !has_prompt {
            return InputState::default();
        }

        let phase = tick - 45;
        // Phase 1 (`tick < 450`, or after map change, or when an active 101/102 prompt is open):
        // periodically pulse Confirm to select cursor-0 "New Game" and advance opening dialogue.
        if self.map_changed || has_prompt || tick < 450 {
            let pulse_idx = phase / 24;
            if phase % 24 < 2 {
                return Self::confirm_input(pulse_idx);
            }
            return InputState::default();
        }

        // Phase 2 (`tick >= 450` and still on `initial_map_id` with no active built-in prompt):
        // generically handles title screens whose default cursor index 0 is "Continue" / "Load"
        // (either a no-op on empty saves or opening a Load submenu) or 2D grid title menus:
        // Cancel -> move Down (even cycles) or Right (odd cycles) -> pulse Confirm.
        let rescue = tick - 450;
        let cycle = rescue / 240;
        let offset = rescue % 240;
        if offset < 2 {
            // Cancel (DIK_X = 45, logical Cancel bit 0x02) to exit any Load submenu.
            let mut input = InputState::default();
            input.set_key(45, true);
            input.logical.buttons |= 0x02;
            input.logical.repeat_enabled = 0x03;
            input
        } else if (24..26).contains(&offset) {
            let mut input = InputState::default();
            if cycle.is_multiple_of(2) {
                // Down (DIK_DOWN = 208 -> selector 4 = directions[3] = 2)
                input.set_key(208, true);
                input.logical.directions = [2, 2, 0, 2, 0, 0, 2, 0];
            } else {
                // Right (DIK_RIGHT = 205 -> selector 6 = directions[5] = 6)
                input.set_key(205, true);
                input.logical.directions = [6, 6, 0, 0, 0, 6, 0, 6];
            }
            input.logical.repeat_enabled = 0x03;
            input
        } else if offset >= 48 && (offset - 48) % 24 < 2 {
            Self::confirm_input((offset - 48) / 24 + cycle)
        } else {
            InputState::default()
        }
    }

    fn confirm_input(pulse_idx: u64) -> InputState {
        let mut input = InputState::default();
        // Alternate Z (44) and Return (28) while setting logical Confirm bit 0x01 so games
        // polling logical Confirm or raw DirectInput keys all advance cleanly.
        let dik = if pulse_idx.is_multiple_of(2) { 44 } else { 28 };
        input.set_key(dik, true);
        input.logical.buttons |= 0x01;
        input.logical.repeat_enabled = 0x03;
        input
    }
}

fn is_builtin_ui_picture_id(picture_id: i32) -> bool {
    picture_id == MESSAGE_OVERLAY_PICTURE_ID
        || ((CHOICE_OVERLAY_PICTURE_ID_BASE - 999)..=CHOICE_OVERLAY_PICTURE_ID_BASE)
            .contains(&picture_id)
}

fn is_builtin_ui_quad(quad: &DrawQuad) -> bool {
    matches!(quad.layer, RenderLayer::UiPicture(id) if (900_000..=900_199).contains(&id))
        || matches!(
            quad.texture,
            TextureRef::DynamicText { picture_id, .. } if is_builtin_ui_picture_id(picture_id)
        )
}

fn aabb_is_completely_offscreen(bounds: [f32; 4], viewport: [u32; 2]) -> bool {
    let [vw, vh] = viewport;
    if vw == 0 || vh == 0 {
        return false;
    }
    let [min_x, min_y, max_x, max_y] = bounds;
    max_x <= 0.0 || min_x >= vw as f32 || max_y <= 0.0 || min_y >= vh as f32
}

fn quad_aabb(quad: &DrawQuad) -> [f32; 4] {
    let corners = quad.geometry.to_corners(quad.rotation);
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for [x, y] in corners {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    [min_x, min_y, max_x, max_y]
}

fn rect_aabb(rect: [f32; 4]) -> [f32; 4] {
    let [x, y, w, h] = rect;
    [x.min(x + w), y.min(y + h), x.max(x + w), y.max(y + h)]
}

fn summarize_text_excerpt(text: &str) -> String {
    let cleaned = text.replace('\r', "").replace('\n', "\\n");
    let mut out = String::new();
    for (idx, ch) in cleaned.chars().enumerate() {
        if idx >= 64 {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StationaryActorSnapshot {
    active_page: Option<usize>,
    position: [i32; 2],
    render_quarters: [i32; 2],
    direction: i16,
    graphic: String,
    tile_id: i32,
    frame: i16,
    standing_frame: i16,
    forced_cell: Option<u32>,
    stationary: bool,
}

#[derive(Debug, Default)]
struct InvariantTracker {
    report: InvariantReport,
    seen_control_leaks: BTreeSet<String>,
    seen_camera_bounds: BTreeSet<String>,
    seen_npc_flickers: BTreeSet<String>,
    seen_offscreen_ui: BTreeSet<String>,
    seen_no_file_leaks: BTreeSet<String>,
    seen_missing_icons: BTreeSet<String>,
    seen_text_overlaps: BTreeSet<String>,
    prev_map_id: Option<u32>,
    prev_events: BTreeMap<u32, StationaryActorSnapshot>,
}

impl InvariantTracker {
    fn new(passive_boot: bool, enter_gameplay_mode: bool) -> Self {
        Self {
            report: InvariantReport {
                passive_boot,
                enter_gameplay_mode,
                ..InvariantReport::default()
            },
            ..Self::default()
        }
    }

    fn observe_tick(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        map_scene: Option<&MapScene>,
        viewport: [u32; 2],
        vfs: &WolfVfs,
    ) {
        self.check_text_overlays(tick, render_scene, vfs);
        self.check_offscreen_builtin_ui(tick, render_scene, viewport);
        if let Some(scene) = map_scene {
            self.check_camera_bounds(tick, scene, viewport);
            self.check_stationary_npcs(tick, scene);
        } else {
            self.prev_map_id = None;
            self.prev_events.clear();
        }
    }

    fn observe_diagnostic(&mut self, tick: u64, code: &str, message: &str) {
        if matches!(code, "MISSING_INLINE_ICON" | "MISSING_INLINE_IMAGE") {
            let key = format!("diag:{code}:{message}");
            if self.seen_missing_icons.insert(key)
                && self.report.missing_inline_icons.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
            {
                self.report.missing_inline_icons.push(InvariantViolation {
                    tick,
                    detail: format!("[{code}] {message}"),
                });
            }
        }
    }

    fn record_fatal_abort(&mut self, tick: u64, stage: &str, err: &str) {
        if self.report.fatal_vm_aborts.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND {
            self.report.fatal_vm_aborts.push(InvariantViolation {
                tick,
                detail: format!("{stage}: {err}"),
            });
        }
    }

    fn check_text_overlays(&mut self, tick: u64, render_scene: &RenderScene, vfs: &WolfVfs) {
        let mut visible_pics: BTreeMap<(i32, u64), u8> = BTreeMap::new();
        for q in &render_scene.quads {
            if let TextureRef::DynamicText {
                picture_id,
                revision,
            } = q.texture
            {
                visible_pics
                    .entry((picture_id, revision))
                    .and_modify(|op| *op = (*op).max(q.opacity))
                    .or_insert(q.opacity);
            }
        }

        for overlay in &render_scene.text_overlays {
            let is_hidden = visible_pics
                .get(&(overlay.picture_id, overlay.revision))
                .is_some_and(|&op| op == 0);
            if !overlay.runs.is_empty() {
                for run in &overlay.runs {
                    if let DynamicTextRunKind::Text { text, .. } = &run.kind {
                        if let Some(token) = find_raw_control_code_leak(text) {
                            self.record_control_leak(tick, overlay.picture_id, "run", token, text);
                        }
                        if !is_hidden && let Some(token) = find_no_file_text_leak(text) {
                            self.record_no_file_leak(tick, overlay.picture_id, "run", token, text);
                        }
                    }
                }
            }
            if let Some(token) = find_raw_control_code_leak(&overlay.text) {
                self.record_control_leak(tick, overlay.picture_id, "text", token, &overlay.text);
            }
            if !is_hidden && let Some(token) = find_no_file_text_leak(&overlay.text) {
                self.record_no_file_leak(tick, overlay.picture_id, "text", token, &overlay.text);
            }
        }

        // Rule 3(c): Check all visible InlineImage runs resolve in VFS.
        for (pic_id, path) in find_missing_inline_icon_paths(render_scene, vfs) {
            let key = format!("icon:{pic_id}:{path}");
            if self.seen_missing_icons.insert(key)
                && self.report.missing_inline_icons.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
            {
                self.report.missing_inline_icons.push(InvariantViolation {
                    tick,
                    detail: format!("pic={pic_id} inline icon missing in VFS: {path:?}"),
                });
            }
        }

        // Rule 3(d): Overlapping UI DynamicText line/run collision check.
        for detail in find_overlapping_text_collisions(render_scene) {
            if self.seen_text_overlaps.insert(detail.clone())
                && self.report.overlapping_text_collisions.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
            {
                self.report
                    .overlapping_text_collisions
                    .push(InvariantViolation { tick, detail });
            }
        }
    }

    fn record_no_file_leak(
        &mut self,
        tick: u64,
        picture_id: i32,
        source: &str,
        token: &str,
        sample: &str,
    ) {
        let excerpt = summarize_text_excerpt(sample);
        let key = format!("{picture_id}:{token}:{excerpt}");
        if self.seen_no_file_leaks.insert(key)
            && self.report.no_file_text_leaks.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
        {
            self.report.no_file_text_leaks.push(InvariantViolation {
                tick,
                detail: format!("pic={picture_id} ({source}) leaked {token} in \"{excerpt}\""),
            });
        }
    }

    fn record_control_leak(
        &mut self,
        tick: u64,
        picture_id: i32,
        source: &str,
        token: &str,
        sample: &str,
    ) {
        let excerpt = summarize_text_excerpt(sample);
        let key = format!("{picture_id}:{token}:{excerpt}");
        if self.seen_control_leaks.insert(key)
            && self.report.raw_control_code_leaks.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
        {
            self.report.raw_control_code_leaks.push(InvariantViolation {
                tick,
                detail: format!("pic={picture_id} ({source}) leaked {token} in \"{excerpt}\""),
            });
        }
    }

    fn check_camera_bounds(&mut self, tick: u64, scene: &MapScene, viewport: [u32; 2]) {
        if scene.width == 0 || scene.height == 0 || scene.tile_px == 0 {
            return;
        }
        let dims = [scene.width, scene.height];
        let axis_names = ['X', 'Y'];
        for axis in 0..2 {
            if scene.loop_axes[axis] {
                continue;
            }
            let map_px = (dims[axis] as i32).saturating_mul(scene.tile_px as i32);
            let (min_b, max_b) = MapScene::zoomed_camera_axis_bounds(
                map_px,
                viewport[axis] as i32,
                scene.last_scene_zoom(),
                axis,
            );
            let pos = scene.camera.position[axis];
            if pos < min_b || pos > max_b {
                let key = format!(
                    "{}:{}:{pos}:{min_b}..{max_b}",
                    scene.map_id, axis_names[axis]
                );
                if self.seen_camera_bounds.insert(key)
                    && self.report.camera_bounds_violations.len()
                        < MAX_INVARIANT_VIOLATIONS_PER_KIND
                {
                    self.report
                        .camera_bounds_violations
                        .push(InvariantViolation {
                            tick,
                            detail: format!(
                                "map={} axis={} camera={} outside [{}..={}] (map_tiles={}, tile_px={}, vp={})",
                                scene.map_id,
                                axis_names[axis],
                                pos,
                                min_b,
                                max_b,
                                dims[axis],
                                scene.tile_px,
                                viewport[axis],
                            ),
                        });
                }
            }
        }
    }

    fn check_stationary_npcs(&mut self, tick: u64, scene: &MapScene) {
        let same_map = self.prev_map_id == Some(scene.map_id);
        let mut current = BTreeMap::new();
        for (&event_id, entry) in &scene.events {
            let actor = &entry.actor;
            let visible = !actor.erased
                && actor.active_page.is_some()
                && (actor.tile_id >= 0 || !actor.graphic.is_empty());
            let stationary = visible
                && !actor.moved_this_tick
                && !actor.step_anim
                && actor.route.is_none()
                && actor.step.is_none()
                && actor.jump.is_none();
            let snap = StationaryActorSnapshot {
                active_page: actor.active_page,
                position: actor.position,
                render_quarters: actor.render_quarters,
                direction: actor.direction,
                graphic: actor.graphic.clone(),
                tile_id: actor.tile_id,
                frame: actor.frame,
                standing_frame: actor.standing_frame,
                forced_cell: actor.forced_cell,
                stationary,
            };
            if same_map
                && snap.stationary
                && let Some(prev) = self.prev_events.get(&event_id)
                && prev.stationary
                && prev.active_page == snap.active_page
                && prev.position == snap.position
                && prev.render_quarters == snap.render_quarters
                && prev.direction == snap.direction
                && prev.forced_cell == snap.forced_cell
            {
                // Returning once from a walk-step leg pose (`prev.frame != standing_frame`) back
                // to `standing_frame` on post-step idle settle is authentic WOLF behavior; flag
                // frame changes away from `standing_frame` or between non-standing frames.
                let unexpected_frame = prev.frame != snap.frame
                    && prev.standing_frame == snap.standing_frame
                    && snap.frame != snap.standing_frame;
                let graphic_changed = prev.graphic != snap.graphic || prev.tile_id != snap.tile_id;
                if unexpected_frame || graphic_changed {
                    let key = format!(
                        "{}:{}:{}:{}:{}:{}:{}:{}",
                        scene.map_id,
                        event_id,
                        prev.graphic,
                        snap.graphic,
                        prev.tile_id,
                        snap.tile_id,
                        prev.frame,
                        snap.frame
                    );
                    if self.seen_npc_flickers.insert(key)
                        && self.report.stationary_npc_flickers.len()
                            < MAX_INVARIANT_VIOLATIONS_PER_KIND
                    {
                        self.report
                            .stationary_npc_flickers
                            .push(InvariantViolation {
                                tick,
                                detail: format!(
                                    "map={} event={} page={:?} stationary sprite changed: graphic={:?}->{:?} tile_id={}->{} frame={}->{} (standing_frame={})",
                                    scene.map_id,
                                    event_id,
                                    snap.active_page,
                                    prev.graphic,
                                    snap.graphic,
                                    prev.tile_id,
                                    snap.tile_id,
                                    prev.frame,
                                    snap.frame,
                                    snap.standing_frame,
                                ),
                            });
                    }
                }
            }
            current.insert(event_id, snap);
        }
        self.prev_map_id = Some(scene.map_id);
        self.prev_events = current;
    }

    fn check_offscreen_builtin_ui(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        viewport: [u32; 2],
    ) {
        let vp = if render_scene.viewport[0] > 0 && render_scene.viewport[1] > 0 {
            render_scene.viewport
        } else {
            viewport
        };
        for quad in &render_scene.quads {
            if !is_builtin_ui_quad(quad) {
                continue;
            }
            let aabb = quad_aabb(quad);
            if aabb_is_completely_offscreen(aabb, vp) {
                let key = format!(
                    "quad:{:?}:{:.0},{:.0},{:.0},{:.0}",
                    quad.layer, aabb[0], aabb[1], aabb[2], aabb[3]
                );
                if self.seen_offscreen_ui.insert(key)
                    && self.report.offscreen_builtin_ui_leaks.len()
                        < MAX_INVARIANT_VIOLATIONS_PER_KIND
                {
                    self.report
                        .offscreen_builtin_ui_leaks
                        .push(InvariantViolation {
                            tick,
                            detail: format!(
                                "off-screen built-in UI quad layer={:?} aabb=[{:.1}, {:.1}, {:.1}, {:.1}] vp={}x{}",
                                quad.layer, aabb[0], aabb[1], aabb[2], aabb[3], vp[0], vp[1]
                            ),
                        });
                }
            }
        }
        for overlay in &render_scene.text_overlays {
            if !is_builtin_ui_picture_id(overlay.picture_id) {
                continue;
            }
            let aabb = rect_aabb(overlay.rect);
            if aabb_is_completely_offscreen(aabb, vp) {
                let key = format!(
                    "overlay:{}:{:.0},{:.0},{:.0},{:.0}",
                    overlay.picture_id, aabb[0], aabb[1], aabb[2], aabb[3]
                );
                if self.seen_offscreen_ui.insert(key)
                    && self.report.offscreen_builtin_ui_leaks.len()
                        < MAX_INVARIANT_VIOLATIONS_PER_KIND
                {
                    self.report
                        .offscreen_builtin_ui_leaks
                        .push(InvariantViolation {
                            tick,
                            detail: format!(
                                "off-screen built-in DynamicTextOverlay pic={} rect={:?} vp={}x{}",
                                overlay.picture_id, overlay.rect, vp[0], vp[1]
                            ),
                        });
                }
            }
        }
    }

    fn check_passive_saves(&mut self, written: &[(String, Vec<u8>)]) {
        if !self.report.passive_boot {
            return;
        }
        for (path, bytes) in written {
            if is_progress_save_path(path, bytes) {
                self.report.passive_boot_progress_saves.push(path.clone());
            }
        }
        self.report.passive_boot_progress_saves.sort();
        self.report.passive_boot_progress_saves.dedup();
    }

    fn finish(self) -> InvariantReport {
        self.report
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

/// Aggregated VM fiber wait-condition trace entry produced when `--trace-waits` is enabled (#47/#48).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitTraceSummary {
    pub kind: String,
    pub program: String,
    pub pc: usize,
    pub wait_reason: String,
    pub ticks: u64,
    pub first_tick: u64,
    pub last_tick: u64,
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
    #[serde(default)]
    pub return_to_title_count: usize,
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
    #[serde(default)]
    pub wait_summary: Vec<WaitTraceSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stuck_reports: Vec<StuckReport>,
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
    #[serde(default)]
    pub invariants: InvariantReport,
    pub streamed_bytes: u64,
    pub total_wolf_bytes: u64,
}

impl BootReport {
    pub fn completed_cleanly(&self) -> bool {
        self.boot_ok
            && self.step_error.is_none()
            && (self.ticks_completed == self.ticks_requested || self.exit_requested)
    }

    pub fn passed_gate(&self, check_invariants: bool) -> bool {
        self.completed_cleanly() && (!check_invariants || self.invariants.passed())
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
    #[serde(default)]
    pub invariants_checked: bool,
    #[serde(default)]
    pub invariants_ok_count: usize,
    pub blockers: Vec<BlockerSummary>,
}

/// Boot and step a single game directory or `.zip` package headlessly.
pub fn boot_game(path: &Path, options: &BootOptions) -> Result<BootReport, String> {
    let mounted = mount_game_with_dxa_keys(path, &options.dxa_keys)?;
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

    let passive_boot = options.input_script.events.is_empty() && !options.enter_gameplay;
    let mut invariants = InvariantTracker::new(passive_boot, options.enter_gameplay);

    let engine_cfg = EngineConfig {
        execution_mode: options.mode,
        stuck_detect_ticks: options.stuck_ticks,
        ..EngineConfig::default()
    };

    let mut engine = match WolfEngine::boot(&mut host, &mut saves, engine_cfg) {
        Ok(engine) => engine,
        Err(err) => {
            invariants.record_fatal_abort(0, "boot", &err.to_string());
            invariants.check_passive_saves(&saves.written_files());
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
                return_to_title_count: 0,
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
                wait_summary: Vec::new(),
                stuck_reports: Vec::new(),
                fonts_loaded,
                dumped_frame: None,
                frame_non_black_pixels: None,
                frame_render_warnings: Vec::new(),
                tick_frames: Vec::new(),
                saved_files: saves.saved_files(),
                save_slots: saves.save_slots(),
                invariants: invariants.finish(),
                streamed_bytes: mounted.io_stats.bytes(),
                total_wolf_bytes: mounted.total_wolf_bytes,
            });
        }
    };

    host.bind_game_font_slots(&engine.game_config);

    let viewport = engine.viewport;
    let initial_map_id = engine.scene.as_ref().map(|s| s.map_id);
    let mut gameplay_driver = options
        .enter_gameplay
        .then(|| EnterGameplayDriver::new(initial_map_id));
    let mut input_sampler = options.input_script.sampler();
    let has_explicit_script = !input_sampler.is_empty();
    let mut ticks_completed = 0u64;
    let mut step_error = None;
    let mut exit_requested = false;
    let mut return_to_title_count = 0usize;
    type WaitTraceKey = (String, String, usize, String);
    let mut wait_trace_map: BTreeMap<WaitTraceKey, (u64, u64, u64)> = BTreeMap::new();
    let mut active_map_id = initial_map_id;
    let mut player_tile = engine
        .scene
        .as_ref()
        .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]);
    let mut final_scene: Option<RenderScene> = None;
    let mut gameplay_samples: Vec<(u64, Option<u32>, RenderScene)> = Vec::new();
    let mut ticks_since_map_change = 0u64;
    let mut max_quad_count = 0usize;
    let mut max_text_overlay_count = 0usize;
    let mut total_audio_commands = 0usize;
    let mut total_diagnostics = 0usize;
    let mut diagnostic_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut stuck_reports: Vec<StuckReport> = Vec::new();
    let mut tick_frames = Vec::new();

    for tick_idx in 0..options.ticks {
        if let Some(typed) = input_sampler.sample_typed_text(tick_idx) {
            engine.push_typed_text(&typed);
        }
        let input = if has_explicit_script {
            input_sampler.sample_tick(tick_idx)
        } else if let Some(ref mut driver) = gameplay_driver {
            let cur_map = engine.scene.as_ref().map(|s| s.map_id);
            let main_active = engine.vm.is_main_active();
            let has_prompt =
                engine.vm.active_message().is_some() || engine.vm.active_choice().is_some();
            let trans_blocks = engine.pictures.transition_blocks_player_control();
            driver.next_input(
                tick_idx,
                options.ticks,
                cur_map,
                main_active,
                has_prompt,
                trans_blocks,
            )
        } else {
            input_sampler.sample_tick(tick_idx)
        };
        match engine.step_tick(&input, &mut host, &mut saves) {
            Ok(out) => {
                ticks_completed += 1;
                active_map_id = out.active_map_id;
                player_tile = engine
                    .scene
                    .as_ref()
                    .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]);
                invariants.observe_tick(
                    ticks_completed,
                    &out.render_scene,
                    engine.scene.as_ref(),
                    engine.viewport,
                    &mounted.vfs,
                );
                max_quad_count = max_quad_count.max(out.render_scene.quads.len());
                max_text_overlay_count =
                    max_text_overlay_count.max(out.render_scene.text_overlays.len());
                total_audio_commands += out.audio_commands.len();
                for diag in out.diagnostics {
                    let hits = diag.count.max(1) as usize;
                    total_diagnostics += hits;
                    invariants.observe_diagnostic(ticks_completed, &diag.code, &diag.message);
                    let key = format!("[{}] {}", diag.code, normalize_diag_msg(&diag.message));
                    *diagnostic_counts.entry(key).or_insert(0) += hits;
                }
                if let Some(stuck) = out.stuck_report {
                    stuck_reports.push(stuck);
                }
                if options.enter_gameplay {
                    let on_new_map = active_map_id.is_some() && active_map_id != initial_map_id;
                    if on_new_map {
                        ticks_since_map_change += 1;
                    }
                    let tone = out.render_scene.screen_tone;
                    let is_black_tone = tone[0] <= -240 && tone[1] <= -240 && tone[2] <= -240;
                    let settled = out.render_scene.transition.is_none() && !is_black_tone;
                    if settled {
                        if on_new_map
                            && (ticks_since_map_change == 15
                                || ticks_since_map_change == 120
                                || ticks_completed == options.ticks)
                        {
                            if gameplay_samples.len() >= 4 {
                                gameplay_samples.remove(0);
                            }
                            gameplay_samples.push((
                                ticks_completed,
                                active_map_id,
                                out.render_scene.clone(),
                            ));
                        } else if !on_new_map
                            && (ticks_completed == options.ticks.min(300)
                                || ticks_completed == options.ticks)
                            && gameplay_samples.is_empty()
                        {
                            gameplay_samples.push((
                                ticks_completed,
                                active_map_id,
                                out.render_scene.clone(),
                            ));
                        }
                    }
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
                if options.trace_waits {
                    for wt in engine.wait_trace_snapshot() {
                        let key = (wt.kind, wt.program, wt.pc, wt.wait_reason);
                        wait_trace_map
                            .entry(key)
                            .and_modify(|(cnt, _, last)| {
                                *cnt += 1;
                                *last = ticks_completed;
                            })
                            .or_insert((1, ticks_completed, ticks_completed));
                    }
                }
                if out.exit_requested {
                    exit_requested = true;
                    break;
                }
                if out.return_to_title_requested {
                    return_to_title_count += 1;
                    if let Err(err) = engine.reset_to_title(&mut host, &mut saves) {
                        let err_str = err.to_string();
                        invariants.record_fatal_abort(ticks_completed, "reset_to_title", &err_str);
                        step_error = Some(err_str);
                        break;
                    }
                    active_map_id = engine.scene.as_ref().map(|s| s.map_id);
                    player_tile = engine
                        .scene
                        .as_ref()
                        .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]);
                }
            }
            Err(err) => {
                let err_str = err.to_string();
                invariants.record_fatal_abort(ticks_completed + 1, "step", &err_str);
                step_error = Some(err_str);
                break;
            }
        }
    }

    if let Some(ref driver) = gameplay_driver {
        invariants.report.entered_gameplay_map = driver.map_changed();
    }

    if let Some(ref save_dir) = options.save_dir {
        saves.persist_to_dir(save_dir)?;
    }
    invariants.check_passive_saves(&saves.written_files());
    let saved_files = saves.saved_files();
    let save_slots = saves.save_slots();

    let final_quad_count = final_scene.as_ref().map_or(0, |s| s.quads.len());
    let final_text_overlay_count = final_scene.as_ref().map_or(0, |s| s.text_overlays.len());
    let final_picture_count = engine.pictures.picture_count();
    if fonts_loaded == 0 && max_text_overlay_count > 0 {
        let key =
            "[MISSING_FONT] no fonts loaded; text overlays rendered blank (pass --font <path.ttf>)"
                .to_owned();
        *diagnostic_counts.entry(key).or_insert(0) += 1;
        total_diagnostics += 1;
    }

    let mut dumped_frame = None;
    let mut frame_non_black_pixels = None;
    let mut frame_render_warnings = Vec::new();

    if let (Some(dump_path), Some(scene)) = (&options.dump_frame, &final_scene) {
        let (dumped, non_black, warnings) = dump_scene_png(dump_path, scene, &mut host);
        dumped_frame = dumped;
        frame_non_black_pixels = non_black;
        frame_render_warnings = warnings;
    }

    // Rule 3(a): Verify non-black Map 1 / gameplay render during `--enter-gameplay`.
    if options.enter_gameplay && step_error.is_none() {
        if gameplay_samples.is_empty()
            && let Some(ref scene) = final_scene
        {
            gameplay_samples.push((ticks_completed, active_map_id, scene.clone()));
        }
        evaluate_gameplay_render_samples(
            &gameplay_samples,
            &mut host,
            &mut invariants.report,
            &mut frame_non_black_pixels,
        );
    }

    let mut wait_summary: Vec<WaitTraceSummary> = wait_trace_map
        .into_iter()
        .map(
            |((kind, program, pc, wait_reason), (ticks, first_tick, last_tick))| WaitTraceSummary {
                kind,
                program,
                pc,
                wait_reason,
                ticks,
                first_tick,
                last_tick,
            },
        )
        .collect();
    wait_summary.sort_by(|a, b| {
        b.ticks
            .cmp(&a.ticks)
            .then_with(|| a.first_tick.cmp(&b.first_tick))
    });

    if let Some(ref dump_path) = options.stuck_dump {
        if let Some(parent) = dump_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(&stuck_reports)
            .map_err(|e| format!("serialize stuck dump: {e}"))?;
        fs::write(dump_path, json)
            .map_err(|e| format!("write stuck dump '{}': {e}", dump_path.display()))?;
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
        return_to_title_count,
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
        wait_summary,
        stuck_reports,
        fonts_loaded,
        dumped_frame,
        frame_non_black_pixels,
        frame_render_warnings,
        tick_frames,
        saved_files,
        save_slots,
        invariants: invariants.finish(),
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

    if host.font_bank().face_count() == 0 && !scene.text_overlays.is_empty() {
        warnings.push(
            "no fonts loaded; text overlays rendered blank (pass --font <path.ttf>)".to_owned(),
        );
    }

    match render_scene_to_surface(scene, host, &mut warnings) {
        Ok(surface) => {
            let non_black = surface
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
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

/// Renders sampled gameplay frames (latest first) to verify Rule 3(a): non-black Map 1 / gameplay
/// rendering and presence of map tiles/parallax/backdrop quads.
pub(crate) fn evaluate_gameplay_render_samples(
    samples: &[(u64, Option<u32>, RenderScene)],
    host: &mut VfsAssetHost<'_>,
    report: &mut InvariantReport,
    frame_non_black_pixels: &mut Option<usize>,
) {
    let mut best_non_black: Option<usize> = None;
    let mut any_backdrop = false;
    let mut last_sample_info: Option<(u64, Option<u32>, usize, [u32; 2])> = None;

    for (tick, map_id, scene) in samples.iter().rev() {
        let mut warnings = Vec::new();
        let non_black = match render_scene_to_surface(scene, host, &mut warnings) {
            Ok(surface) => surface
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                .count(),
            Err(_) => 0,
        };
        if has_map_backdrop_quads(scene) {
            any_backdrop = true;
        }
        best_non_black = Some(best_non_black.map_or(non_black, |prev| prev.max(non_black)));
        if last_sample_info.is_none() {
            last_sample_info = Some((*tick, *map_id, scene.quads.len(), scene.viewport));
        }
        if non_black > 0 && any_backdrop {
            break;
        }
    }

    report.gameplay_sample_non_black_pixels = best_non_black;
    if frame_non_black_pixels.is_none() {
        *frame_non_black_pixels = best_non_black;
    }

    if let Some((tick, map_id, quad_count, vp)) = last_sample_info {
        let px = best_non_black.unwrap_or(0);
        let vp_px = (vp[0] as usize).saturating_mul(vp[1] as usize);
        if px == 0 {
            report.black_gameplay_frames.push(InvariantViolation {
                tick,
                detail: format!(
                    "gameplay render produced 0 non-black pixels (map={map_id:?}, quads={quad_count}, vp={}x{})",
                    vp[0], vp[1]
                ),
            });
        } else if map_id.is_some() && !any_backdrop && px < (vp_px / 100).max(1) {
            report.black_gameplay_frames.push(InvariantViolation {
                tick,
                detail: format!(
                    "map={map_id:?} rendered without map tiles/parallax/backdrop (non_black_px={px}/{vp_px}, quads={quad_count})"
                ),
            });
        }
    }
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
            d.join(format!(
                "{:02}_{}_{}.png",
                idx + 1,
                sanitize_filename(stem),
                mode_tag
            ))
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
            check_invariants: options.check_invariants,
            enter_gameplay: options.enter_gameplay,
            trace_waits: options.trace_waits,
            stuck_ticks: options.stuck_ticks,
            stuck_dump: None,
            dxa_keys: options.dxa_keys.clone(),
        };
        let passive_boot = options.input_script.events.is_empty() && !options.enter_gameplay;
        let report = match boot_game(target, &opts) {
            Ok(r) => r,
            Err(err) => {
                let mut invariants = InvariantTracker::new(passive_boot, options.enter_gameplay);
                invariants.record_fatal_abort(0, "mount", &err);
                BootReport {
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
                    return_to_title_count: 0,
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
                    wait_summary: Vec::new(),
                    stuck_reports: Vec::new(),
                    fonts_loaded: 0,
                    dumped_frame: None,
                    frame_non_black_pixels: None,
                    frame_render_warnings: Vec::new(),
                    tick_frames: Vec::new(),
                    saved_files: Vec::new(),
                    save_slots: Vec::new(),
                    invariants: invariants.finish(),
                    streamed_bytes: 0,
                    total_wolf_bytes: 0,
                }
            }
        };
        games.push(report);
    }

    let boot_ok_count = games.iter().filter(|g| g.boot_ok).count();
    let full_ticks_ok_count = games.iter().filter(|g| g.completed_cleanly()).count();
    let invariants_ok_count = games
        .iter()
        .filter(|g| g.completed_cleanly() && g.invariants.passed())
        .count();
    let blockers = aggregate_blockers(&games);

    Ok(BootCorpusReport {
        root: dir.display().to_string(),
        mode: options.mode,
        ticks_requested: options.ticks,
        games,
        boot_ok_count,
        full_ticks_ok_count,
        invariants_checked: options.check_invariants,
        invariants_ok_count,
        blockers,
    })
}

fn render_scene_to_surface(
    scene: &RenderScene,
    host: &mut VfsAssetHost<'_>,
    warnings: &mut Vec<String>,
) -> Result<SoftwareSurface, String> {
    let mut store = SoftwareTextureStore::new();
    let fallback_blank = SoftwareTexture::solid(1, 1, [0, 0, 0, 0]).map_err(|e| e.to_string())?;
    let fallback_black = SoftwareTexture::solid(1, 1, [0, 0, 0, 255]).map_err(|e| e.to_string())?;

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
            TextureRef::MapCapture { capture_id } => {
                store.insert(
                    TextureRef::MapCapture {
                        capture_id: *capture_id,
                    },
                    fallback_black.clone(),
                );
            }
            TextureRef::DynamicRgba { image_id } => {
                if let Some(img) = scene.dynamic_images.get(image_id)
                    && let Ok(tex) = SoftwareTexture::new(img.width, img.height, img.rgba.clone())
                {
                    store.insert(
                        TextureRef::DynamicRgba {
                            image_id: *image_id,
                        },
                        tex,
                    );
                } else {
                    store.insert(
                        TextureRef::DynamicRgba {
                            image_id: *image_id,
                        },
                        fallback_blank.clone(),
                    );
                }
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

    // Preload `op=290` ScreenMask image/capture textures (`#41`: missing mask textures must never
    // fail the entire CLI software frame dump).
    for op in &scene.screen_mask_ops {
        let tex_ref = match op {
            wolf_core::render_scene::ScreenMaskOp::AndImage { texture, .. }
            | wolf_core::render_scene::ScreenMaskOp::OrImage { texture, .. } => Some(texture),
            wolf_core::render_scene::ScreenMaskOp::Clear
            | wolf_core::render_scene::ScreenMaskOp::Fill => None,
        };
        match tex_ref {
            Some(TextureRef::ImagePath(path)) if seen_paths.insert(path.clone()) => {
                match host.load_software_texture(path) {
                    Ok(tex) => store.insert_image(path.clone(), tex),
                    Err(err) => {
                        warnings.push(format!("screen mask '{path}': {err}"));
                        store.insert_image(path.clone(), fallback_black.clone());
                    }
                }
            }
            Some(TextureRef::ScreenCapture { capture_id }) => {
                store.insert_capture(*capture_id, fallback_black.clone());
            }
            Some(TextureRef::Video {
                picture_id,
                frame_index,
            }) => {
                store.insert(
                    TextureRef::Video {
                        picture_id: *picture_id,
                        frame_index: *frame_index,
                    },
                    fallback_black.clone(),
                );
            }
            _ => {}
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

    let render_scale = scene.effective_render_scale();
    let font_weight = scene.font_weight;
    for overlay in &scene.text_overlays {
        let tex = rasterize_overlay(overlay, host, render_scale, font_weight, warnings);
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
    render_scale: u32,
    font_weight: u8,
    warnings: &mut Vec<String>,
) -> SoftwareTexture {
    let [cw, ch] = overlay.canvas_size;
    let cw_logical = if cw > 0 {
        cw
    } else {
        overlay.rect[2].ceil().max(1.0) as u32
    }
    .clamp(1, 4096);
    let ch_logical = if ch > 0 {
        ch
    } else {
        overlay.rect[3].ceil().max(1.0) as u32
    }
    .clamp(1, 4096);

    let mut scale = render_scale.clamp(1, 4);
    while scale > 1
        && (cw_logical.saturating_mul(scale) > 4096
            || ch_logical.saturating_mul(scale) > 4096
            || u64::from(cw_logical.saturating_mul(scale))
                .saturating_mul(u64::from(ch_logical.saturating_mul(scale)))
                > 16_000_000)
    {
        scale -= 1;
    }
    let scale_i32 = scale as i32;
    let w = cw_logical.saturating_mul(scale).clamp(1, 4096);
    let h = ch_logical.saturating_mul(scale).clamp(1, 4096);
    let mut canvas = vec![0u8; (w as usize) * (h as usize) * 4];

    if !overlay.runs.is_empty() {
        struct PreparedOverlayBlit {
            pixels: Vec<u8>,
            src_w: u32,
            src_h: u32,
            ox: i32,
            oy: i32,
            target_w: u32,
            target_h: u32,
        }
        let mut prepared: Vec<PreparedOverlayBlit> = Vec::with_capacity(overlay.runs.len());
        let mut min_dst_y = 0i32;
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
                    antialias,
                } => {
                    if text.is_empty() || host.font_bank.face_count() == 0 {
                        continue;
                    }
                    let size_px = font_size.saturating_mul(scale).clamp(2, 999);
                    let edge = (*outline_width).min(wolf_media::MAX_OUTLINE_WIDTH);
                    let edge_advance = f32::from(edge) * 2.0;
                    let scaled_spacing = edge_advance - ((*letter_spacing as f32) * (scale as f32));
                    let style = TextStyle::new(size_px, *color_rgb)
                        .with_outline(edge, *outline_color_rgb)
                        .with_letter_spacing(scaled_spacing)
                        .with_antialias(*antialias)
                        .with_font_weight(font_weight);
                    let selector = FontSelector::Slot(usize::from(*font_slot));
                    if let Ok(rast) = host.font_bank.rasterize_text(text, selector, style) {
                        let ox = run
                            .x
                            .saturating_mul(scale_i32)
                            .saturating_add(run.backbuffer_offset[0])
                            .saturating_add(rast.offset_x);
                        let oy = run
                            .y
                            .saturating_mul(scale_i32)
                            .saturating_add(run.backbuffer_offset[1])
                            .saturating_add(rast.offset_y);
                        min_dst_y = min_dst_y.min(oy);
                        let rw = rast.image.width;
                        let rh = rast.image.height;
                        prepared.push(PreparedOverlayBlit {
                            pixels: rast.image.pixels,
                            src_w: rw,
                            src_h: rh,
                            ox,
                            oy,
                            target_w: rw,
                            target_h: rh,
                        });
                    }
                }
                DynamicTextRunKind::InlineImage { path } => {
                    let spec = wolf_core::rich_text::parse_inline_image_spec(path);
                    match host.load_software_texture(&spec.path) {
                        Ok(tex) => {
                            let [sx, sy, sw, sh] = spec.resolve_rect([tex.width, tex.height], 0);
                            if sw > 0 && sh > 0 {
                                let src_pixels =
                                    if sx == 0 && sy == 0 && sw == tex.width && sh == tex.height {
                                        tex.rgba
                                    } else {
                                        let mut cropped =
                                            vec![0u8; (sw as usize) * (sh as usize) * 4];
                                        for row in 0..sh {
                                            let src_row = (((sy + row) as usize)
                                                * (tex.width as usize)
                                                + (sx as usize))
                                                * 4;
                                            let dst_row = (row as usize) * (sw as usize) * 4;
                                            let row_bytes = (sw as usize) * 4;
                                            if let Some(src_slice) =
                                                tex.rgba.get(src_row..src_row + row_bytes)
                                            {
                                                cropped[dst_row..dst_row + row_bytes]
                                                    .copy_from_slice(src_slice);
                                            }
                                        }
                                        cropped
                                    };
                                let ox = run.x.saturating_mul(scale_i32);
                                let oy = run.y.saturating_mul(scale_i32);
                                let target_w = if run.width > 0 { run.width } else { sw }
                                    .saturating_mul(scale)
                                    .clamp(1, 4096);
                                let target_h = if run.height > 0 { run.height } else { sh }
                                    .saturating_mul(scale)
                                    .clamp(1, 4096);
                                min_dst_y = min_dst_y.min(oy);
                                prepared.push(PreparedOverlayBlit {
                                    pixels: src_pixels,
                                    src_w: sw,
                                    src_h: sh,
                                    ox,
                                    oy,
                                    target_w,
                                    target_h,
                                });
                            }
                        }
                        Err(err) => {
                            warnings.push(format!("inline text image '{path}': {err}"));
                        }
                    }
                }
            }
        }
        let top_shift = (-min_dst_y).max(0);
        for item in prepared {
            blit_rgba_over_rect(
                &mut canvas,
                w,
                h,
                &item.pixels,
                item.src_w,
                item.src_h,
                item.ox,
                item.oy.saturating_add(top_shift),
                item.target_w,
                item.target_h,
            );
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

    let size_px = overlay.font_size.saturating_mul(scale).clamp(2, 999);
    let style = TextStyle::new(
        size_px,
        [overlay.color[0], overlay.color[1], overlay.color[2]],
    )
    .with_outline(1, [0, 0, 0])
    .with_font_weight(font_weight);

    let mut cursor_y: i32 = scale_i32;
    for line in overlay.text.lines() {
        if cursor_y >= h as i32 {
            break;
        }
        if !line.is_empty()
            && let Ok(rast) = host
                .font_bank
                .rasterize_text(line, FontSelector::Default, style)
        {
            blit_rgba_over_rect(
                &mut canvas,
                w,
                h,
                &rast.image.pixels,
                rast.image.width,
                rast.image.height,
                scale_i32.saturating_add(rast.offset_x),
                cursor_y.saturating_add(rast.offset_y),
                rast.image.width,
                rast.image.height,
            );
        }
        cursor_y = cursor_y.saturating_add(size_px as i32 + 4 * scale_i32);
    }

    SoftwareTexture {
        width: w,
        height: h,
        rgba: canvas,
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_rgba_over_rect(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    ox: i32,
    oy: i32,
    target_w: u32,
    target_h: u32,
) {
    if src_w == 0 || src_h == 0 || target_w == 0 || target_h == 0 {
        return;
    }
    for ty in 0..target_h {
        let dy = oy + ty as i32;
        if dy < 0 || dy >= dst_h as i32 {
            continue;
        }
        let sy = ((u64::from(ty) * u64::from(src_h)) / u64::from(target_h))
            .min(u64::from(src_h - 1)) as u32;
        for tx in 0..target_w {
            let dx = ox + tx as i32;
            if dx < 0 || dx >= dst_w as i32 {
                continue;
            }
            let sx = ((u64::from(tx) * u64::from(src_w)) / u64::from(target_w))
                .min(u64::from(src_w - 1)) as u32;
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
        if !code.is_empty()
            && code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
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
    let inv_status = if r.invariants.passed() {
        "OK".to_owned()
    } else {
        format!("FAIL({})", r.invariants.total_violations())
    };
    let diag_summary =
        if r.total_diagnostics > r.diagnostic_counts.len() && !r.diagnostic_counts.is_empty() {
            format!(
                "{} ({} hits)",
                r.diagnostic_counts.len(),
                r.total_diagnostics
            )
        } else {
            r.total_diagnostics.to_string()
        };
    out.push_str(&format!(
        "Boot: {} [{}] mode={:?} vfs={} vp={} map={:?} tile={:?} ticks={}/{} quads={} (max={}) pics={} texts={} aud={} diags={} inv={}{} save_slots={:?} saved_files={:?}\n",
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
        diag_summary,
        inv_status,
        if r.invariants.enter_gameplay_mode {
            format!(
                " gp_map={} gp_px={:?}",
                r.invariants.entered_gameplay_map,
                r.invariants.gameplay_sample_non_black_pixels
            )
        } else {
            String::new()
        },
        r.save_slots,
        r.saved_files,
    ));
    if let Some(ref err) = r.boot_error {
        out.push_str(&format!("  boot_error: {err}\n"));
    }
    if let Some(ref err) = r.step_error {
        out.push_str(&format!("  step_error: {err}\n"));
    }
    for stuck in &r.stuck_reports {
        out.push_str(&format!("  {}\n", stuck.summary_line()));
    }
    if !r.invariants.passed() {
        out.push_str(&format!(
            "  invariants: FAIL (passive_saves={}, raw_tags={}, cam_bounds={}, npc_flicker={}, offscreen_ui={}, black_gp={}, no_file={}, aborts={}, miss_icons={}, text_overlap={})\n",
            r.invariants.passive_boot_progress_saves.len(),
            r.invariants.raw_control_code_leaks.len(),
            r.invariants.camera_bounds_violations.len(),
            r.invariants.stationary_npc_flickers.len(),
            r.invariants.offscreen_builtin_ui_leaks.len(),
            r.invariants.black_gameplay_frames.len(),
            r.invariants.no_file_text_leaks.len(),
            r.invariants.fatal_vm_aborts.len(),
            r.invariants.missing_inline_icons.len(),
            r.invariants.overlapping_text_collisions.len(),
        ));
        for path in &r.invariants.passive_boot_progress_saves {
            out.push_str(&format!("    - [passive_save] {path}\n"));
        }
        for v in &r.invariants.raw_control_code_leaks {
            out.push_str(&format!("    - [raw_tag @t={}] {}\n", v.tick, v.detail));
        }
        for v in &r.invariants.camera_bounds_violations {
            out.push_str(&format!("    - [cam_bounds @t={}] {}\n", v.tick, v.detail));
        }
        for v in &r.invariants.stationary_npc_flickers {
            out.push_str(&format!("    - [npc_flicker @t={}] {}\n", v.tick, v.detail));
        }
        for v in &r.invariants.offscreen_builtin_ui_leaks {
            out.push_str(&format!(
                "    - [offscreen_ui @t={}] {}\n",
                v.tick, v.detail
            ));
        }
        for v in &r.invariants.black_gameplay_frames {
            out.push_str(&format!(
                "    - [black_gameplay @t={}] {}\n",
                v.tick, v.detail
            ));
        }
        for v in &r.invariants.no_file_text_leaks {
            out.push_str(&format!("    - [no_file @t={}] {}\n", v.tick, v.detail));
        }
        for v in &r.invariants.fatal_vm_aborts {
            out.push_str(&format!("    - [fatal_abort @t={}] {}\n", v.tick, v.detail));
        }
        for v in &r.invariants.missing_inline_icons {
            out.push_str(&format!(
                "    - [missing_icon @t={}] {}\n",
                v.tick, v.detail
            ));
        }
        for v in &r.invariants.overlapping_text_collisions {
            out.push_str(&format!(
                "    - [text_overlap @t={}] {}\n",
                v.tick, v.detail
            ));
        }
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
    if !r.wait_summary.is_empty() {
        out.push_str("  wait_summary:\n");
        for w in r.wait_summary.iter().take(12) {
            out.push_str(&format!(
                "    - [{}] {}@{} {} ({} ticks, t={}..={})\n",
                w.kind, w.program, w.pc, w.wait_reason, w.ticks, w.first_tick, w.last_tick
            ));
        }
        if r.wait_summary.len() > 12 {
            out.push_str(&format!(
                "    ... and {} more wait entries\n",
                r.wait_summary.len() - 12
            ));
        }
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
        "=== WOLF Boot Corpus Report: {} (mode={:?}, ticks={}, boot_ok={}/{}, full_ticks_ok={}/{}, invariants_ok={}/{}{}) ===\n\n",
        report.root,
        report.mode,
        report.ticks_requested,
        report.boot_ok_count,
        report.games.len(),
        report.full_ticks_ok_count,
        report.games.len(),
        report.invariants_ok_count,
        report.games.len(),
        if report.invariants_checked {
            ", gate=STRICT"
        } else {
            ""
        },
    ));
    for g in &report.games {
        out.push_str(&format_boot_report_human(g));
    }
    let passive_saves_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.passive_boot_progress_saves.len())
        .sum();
    let raw_tags_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.raw_control_code_leaks.len())
        .sum();
    let cam_bounds_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.camera_bounds_violations.len())
        .sum();
    let npc_flicker_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.stationary_npc_flickers.len())
        .sum();
    let offscreen_ui_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.offscreen_builtin_ui_leaks.len())
        .sum();
    let black_gp_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.black_gameplay_frames.len())
        .sum();
    let no_file_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.no_file_text_leaks.len())
        .sum();
    let aborts_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.fatal_vm_aborts.len())
        .sum();
    let miss_icons_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.missing_inline_icons.len())
        .sum();
    let text_overlap_total: usize = report
        .games
        .iter()
        .map(|g| g.invariants.overlapping_text_collisions.len())
        .sum();
    out.push_str(&format!(
        "\n=== Runtime Invariants Summary ({}/{} clean) ===\n  passive_saves={} raw_tags={} cam_bounds={} npc_flicker={} offscreen_ui={} black_gp={} no_file={} aborts={} miss_icons={} text_overlap={}\n",
        report.invariants_ok_count,
        report.games.len(),
        passive_saves_total,
        raw_tags_total,
        cam_bounds_total,
        npc_flicker_total,
        offscreen_ui_total,
        black_gp_total,
        no_file_total,
        aborts_total,
        miss_icons_total,
        text_overlap_total,
    ));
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
pub(crate) fn synthetic_test_ttf_for_tests(family: &str, ch: char) -> Vec<u8> {
    tests::synthetic_test_ttf(family, ch)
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
        assert!(
            host.measure_text("AA", &TextMeasureStyle::default())
                .expect("measure empty")
                .is_none()
        );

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
                        antialias: true,
                    },
                    x: 2,
                    y: 2,
                    backbuffer_offset: [0, 0],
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
                    backbuffer_offset: [0, 0],
                    width: 4,
                    height: 4,
                    align: TextAlign::Left,
                },
            ],
        };

        let mut warnings = Vec::new();
        let tex = rasterize_overlay(
            &overlay,
            &mut host,
            1,
            wolf_media::font::DEFAULT_FONT_WEIGHT,
            &mut warnings,
        );
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        assert_eq!((tex.width, tex.height), (48, 32));
        let red_pixels = tex
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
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

        store
            .write_slot(1, b"WLFWEB01_SLOT1")
            .expect("write slot 1");
        store
            .write_slot(3, b"WLFWEB01_SLOT3")
            .expect("write slot 3");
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
        assert!(third.written_files().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invariant_passive_boot_saves_distinguish_settings_from_progress() {
        for settings in [
            "save/savedata99.sav",
            "save/option.sav",
            "save/opption.sav",
            "save/option2.dat",
            "save/options.dat",
            "save/commondata.sav",
            "save/system.sav",
            "save/systemdata.sav",
            "save/sys.dat",
            "save/global.sav",
            "game.ini",
            "config.dat",
        ] {
            assert!(
                !is_progress_save_path(settings, b"DATA"),
                "settings file should not be flagged: {settings}"
            );
        }
        assert!(!is_progress_save_path("save/savedata01.sav", b""));
        for progress in [
            "save/savedata01.sav",
            "Save\\SaveData00.sav",
            "save/save01.dat",
            "save/qsave1.dat",
            "save/quick01.dat",
            "save/autosave.dat",
            "save/chapter1.sav",
        ] {
            assert!(
                is_progress_save_path(progress, b"WLFWEB01"),
                "progress save should be flagged: {progress}"
            );
        }

        // Passive boot with only settings writes passes.
        let mut store = DirSaveStore::new();
        store.write_named("Save/SaveData99.sav", b"SYS").unwrap();
        store.write_named("Save/Opption.sav", b"OPT").unwrap();
        let mut ok_tracker = InvariantTracker::new(true, false);
        ok_tracker.check_passive_saves(&store.written_files());
        assert!(ok_tracker.finish().passed());

        // Passive boot writing slot 1 fails.
        store.write_slot(1, b"PROGRESS").unwrap();
        let mut bad_tracker = InvariantTracker::new(true, false);
        bad_tracker.check_passive_saves(&store.written_files());
        let bad_report = bad_tracker.finish();
        assert!(!bad_report.passed());
        assert_eq!(
            bad_report.passive_boot_progress_saves,
            vec!["save/savedata01.sav".to_owned()]
        );

        // Active (non-passive) boot writing slot 1 passes.
        let mut active_tracker = InvariantTracker::new(false, false);
        active_tracker.check_passive_saves(&store.written_files());
        assert!(active_tracker.finish().passed());
    }

    #[test]
    fn invariant_raw_control_code_leaks_detected_and_clean_text_passes() {
        use wolf_core::render_scene::DynamicTextRun;
        use wolf_core::rich_text::TextAlign;

        for clean in [
            "Hello world!",
            "Contact hero@example.com or @hero",
            "HP: 100 / 100",
            "Price: 500G",
            // Issue #31: unclosed typewriter prefixes must not false-positive
            "\\c[|",
            "\\c[4|",
            "STAGE1 \\f[12|",
        ] {
            assert_eq!(
                find_raw_control_code_leak(clean),
                None,
                "clean text should not trigger: {clean}"
            );
        }

        for (raw, expected) in [
            ("@1\nHello", "@<digits>"),
            ("  @12Speaker", "@<digits>"),
            ("@-1", "@-<digits>"),
            ("Hello \\Eworld", "\\E"),
            ("Size \\f[20]big", "\\f["),
            ("Red \\c[2]alert", "\\c["),
            ("Var \\v[10]", "\\v["),
            ("Str \\s[3]", "\\s["),
            ("CSelf \\cself[0]", "\\cself["),
            ("Self \\self[5]", "\\self["),
            ("Sys \\sys[9]", "\\sys["),
            ("Icon \\i[4]", "\\i["),
            ("Img \\imgS[Picture/a.png]", "\\imgS["),
        ] {
            assert_eq!(
                find_raw_control_code_leak(raw),
                Some(expected),
                "raw tag should trigger: {raw}"
            );
        }

        let empty_vfs = WolfVfs::new();
        let mut tracker = InvariantTracker::new(true, false);
        let mut clean_scene = RenderScene::new(640, 480);
        clean_scene.text_overlays.push(DynamicTextOverlay::plain(
            1,
            1,
            "Normal dialogue line",
            [10.0, 10.0, 200.0, 40.0],
            18,
            [255, 255, 255, 255],
        ));
        tracker.observe_tick(1, &clean_scene, None, [640, 480], &empty_vfs);
        assert!(tracker.report.raw_control_code_leaks.is_empty());

        let mut dirty_scene = RenderScene::new(640, 480);
        dirty_scene.text_overlays.push(DynamicTextOverlay {
            picture_id: MESSAGE_OVERLAY_PICTURE_ID,
            revision: 2,
            text: "Clean fallback".to_owned(),
            rect: [16.0, 340.0, 600.0, 120.0],
            canvas_size: [600, 120],
            font_size: 20,
            color: [255, 255, 255, 255],
            runs: vec![DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: "\\c[2]Leaked tag".to_owned(),
                    font_size: 20,
                    font_slot: 0,
                    color_rgb: [255, 255, 255],
                    outline_width: 1,
                    outline_color_rgb: [0, 0, 0],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 0,
                y: 0,
                backbuffer_offset: [0, 0],
                width: 100,
                height: 20,
                align: TextAlign::Left,
            }],
        });
        tracker.observe_tick(2, &dirty_scene, None, [640, 480], &empty_vfs);
        let report = tracker.finish();
        assert_eq!(report.raw_control_code_leaks.len(), 1);
        assert_eq!(report.raw_control_code_leaks[0].tick, 2);
        assert!(report.raw_control_code_leaks[0].detail.contains("\\c["));
    }

    fn synthetic_map_scene(
        width: u32,
        height: u32,
        tile_px: u32,
        loop_axes: [bool; 2],
    ) -> MapScene {
        use wolf_core::world::WorldState;
        use wolf_data::{
            Map, MapEvent, Page, PageCondition, PageConditions, PageGraphic, PageMovement, Span,
            TextEncoding, TileSet, WolfString,
        };

        let ws = |s: &str| {
            WolfString::from_raw(
                s.as_bytes().to_vec(),
                Span::new(0, 0),
                TextEncoding::Utf8,
                true,
            )
        };
        let page = Page {
            span: Span::new(0, 0),
            graphic: PageGraphic {
                tile_id: -1,
                name: ws("CharaChip/npc.png"),
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: PageConditions {
                trigger: 0,
                conditions: [PageCondition {
                    op: 0,
                    var: 0,
                    value: 0,
                }; 4],
                raw: vec![0; 37],
            },
            movement: PageMovement {
                animation_speed: 2,
                move_speed: 3,
                move_frequency: 3,
                move_type: 0,
            },
            flags: 0x02, // walk_anim only, step_anim = false
            route_flags: 0,
            routes: vec![],
            commands: vec![],
            features_count: 4,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        };
        let map = Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("TestMap"),
            tileset: 0,
            width,
            height,
            unknown: None,
            layers: 3,
            tiles: Some(vec![0; (width * height * 3) as usize]),
            tiles_span: Span::new(0, 0),
            events: vec![MapEvent {
                span: Span::new(0, 0),
                id: 1,
                name: ws("npc"),
                x: 2,
                y: 2,
                pages: vec![page],
            }],
        };
        let tileset = TileSet {
            span: Span::new(0, 0),
            name: ws("TestSet"),
            images: vec![ws(""); 32],
            tags: vec![0; 512],
            flags_marker: 0,
            flags: vec![0; 512],
        };
        let world = WorldState::new();
        let mut scene = MapScene::load(1, &map, tileset, None, [1, 1], &world).expect("load map");
        scene.tile_px = tile_px;
        scene.loop_axes = loop_axes;
        scene
    }

    #[test]
    fn invariant_camera_bounds_and_stationary_npc_stability() {
        let vp = [320, 240];
        let mut scene = synthetic_map_scene(20, 15, 32, [false, false]);
        // Map is 640x480 -> valid non-looping camera is X in 0..=320, Y in 0..=240.
        scene.camera.position = [100, 100];
        let render = RenderScene::new(vp[0], vp[1]);

        let empty_vfs = WolfVfs::new();
        let mut tracker = InvariantTracker::new(true, false);
        tracker.observe_tick(1, &render, Some(&scene), vp, &empty_vfs);
        tracker.observe_tick(2, &render, Some(&scene), vp, &empty_vfs);
        assert!(tracker.report.passed());

        // Camera overshoot on non-looping X and negative Y must trigger violations.
        scene.camera.position = [321, -1];
        tracker.observe_tick(3, &render, Some(&scene), vp, &empty_vfs);
        assert_eq!(tracker.report.camera_bounds_violations.len(), 2);

        // Looping axes allow arbitrary coordinates cleanly.
        scene.loop_axes = [true, true];
        scene.camera.position = [-500, 9999];
        tracker.observe_tick(4, &render, Some(&scene), vp, &empty_vfs);
        assert_eq!(tracker.report.camera_bounds_violations.len(), 2);

        // Restore valid camera and test stationary NPC sprite stability.
        scene.loop_axes = [false, false];
        scene.camera.position = [0, 0];
        tracker.observe_tick(5, &render, Some(&scene), vp, &empty_vfs);
        assert!(tracker.report.stationary_npc_flickers.is_empty());

        // Rogue frame toggle away from standing_frame triggers flicker violation.
        scene.events.get_mut(&1).unwrap().actor.frame = 2;
        tracker.observe_tick(6, &render, Some(&scene), vp, &empty_vfs);
        assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);
        assert_eq!(tracker.report.stationary_npc_flickers[0].tick, 6);

        // Post-walk idle settle returning back to standing_frame (2 -> 1) does NOT trigger.
        scene.events.get_mut(&1).unwrap().actor.frame = 1;
        tracker.observe_tick(7, &render, Some(&scene), vp, &empty_vfs);
        assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);

        // Explicit standing_frame + frame update (like route 50..52) does NOT trigger.
        {
            let npc = &mut scene.events.get_mut(&1).unwrap().actor;
            npc.standing_frame = 0;
            npc.frame = 0;
        }
        tracker.observe_tick(8, &render, Some(&scene), vp, &empty_vfs);
        assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);

        // Step-anim NPC toggling frame does NOT trigger.
        {
            let npc = &mut scene.events.get_mut(&1).unwrap().actor;
            npc.step_anim = true;
            npc.frame = 1;
        }
        tracker.observe_tick(9, &render, Some(&scene), vp, &empty_vfs);
        assert_eq!(tracker.report.stationary_npc_flickers.len(), 1);
    }

    #[test]
    fn invariant_offscreen_builtin_ui_leak_detection() {
        use wolf_core::render_scene::{BlendMode, QuadGeometry, UvRect};

        let vp = [640, 480];
        let empty_vfs = WolfVfs::new();
        let mut tracker = InvariantTracker::new(true, false);

        // On-screen built-in 101 message + off-screen ordinary user picture -> clean.
        let mut clean = RenderScene::new(vp[0], vp[1]);
        clean.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(900_010),
            texture: TextureRef::DynamicText {
                picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                revision: 1,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 20.0,
                y: 360.0,
                width: 600.0,
                height: 100.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        clean.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_050),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: -1000.0,
                y: -1000.0,
                width: 64.0,
                height: 64.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        clean.text_overlays.push(DynamicTextOverlay::plain(
            MESSAGE_OVERLAY_PICTURE_ID,
            1,
            "On-screen text",
            [20.0, 360.0, 600.0, 100.0],
            20,
            [255, 255, 255, 255],
        ));
        tracker.observe_tick(1, &clean, None, vp, &empty_vfs);
        assert!(tracker.report.offscreen_builtin_ui_leaks.is_empty());

        // Off-screen built-in 102 choice box quad + off-screen choice overlay -> flagged.
        let mut leaky = RenderScene::new(vp[0], vp[1]);
        leaky.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(900_100),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: -1000.0,
                y: -1000.0,
                width: 200.0,
                height: 80.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        leaky.text_overlays.push(DynamicTextOverlay::plain(
            CHOICE_OVERLAY_PICTURE_ID_BASE,
            1,
            "Hidden choice",
            [700.0, 500.0, 120.0, 30.0],
            20,
            [255, 255, 255, 255],
        ));
        tracker.observe_tick(2, &leaky, None, vp, &empty_vfs);
        let report = tracker.finish();
        assert_eq!(report.offscreen_builtin_ui_leaks.len(), 2);
        assert!(!report.passed());
    }

    pub(super) fn synthetic_test_ttf(family: &str, mapped_char: char) -> Vec<u8> {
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

    #[test]
    fn rule3_hard_invariants_catch_black_map_no_file_missing_icon_and_text_overlap() {
        use wolf_core::render_scene::{BlendMode, DynamicTextRun, QuadGeometry, UvRect};
        use wolf_core::rich_text::TextAlign;

        let mut vfs = WolfVfs::new();
        let icon_png = encode_png(&RgbaImage {
            width: 8,
            height: 8,
            pixels: [255, 255, 0, 255].repeat(64),
        })
        .expect("encode icon");
        vfs.mount_package_sources(vec![(
            "Data/BasicData/icon0.png".to_owned(),
            Arc::new(MemorySource::new(icon_png)),
        )])
        .expect("mount");

        // 1. Rule 3(b): <NoFile> and standalone "no file" detection (without prose false positives)
        assert_eq!(find_no_file_text_leak("Result: <NoFile>"), Some("<NoFile>"));
        assert_eq!(find_no_file_text_leak("  no file \n"), Some("no file"));
        assert_eq!(find_no_file_text_leak("NOFILE"), Some("no file"));
        assert_eq!(
            find_no_file_text_leak("There is no file in this desk."),
            None
        );

        // 2. Rule 3(c) & 3(d): Missing inline icon + intra-overlay \ay overlap collision
        let mut scene = RenderScene::new(640, 480);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_001),
            texture: TextureRef::DynamicText {
                picture_id: 100_001,
                revision: 1,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 20.0,
                y: 20.0,
                width: 240.0,
                height: 60.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene.text_overlays.push(DynamicTextOverlay {
            picture_id: 100_001,
            revision: 1,
            text: "Line1\nLine2".to_owned(),
            rect: [20.0, 20.0, 240.0, 60.0],
            canvas_size: [240, 60],
            font_size: 16,
            color: [255, 255, 255, 255],
            runs: vec![
                DynamicTextRun {
                    kind: DynamicTextRunKind::Text {
                        text: "Line 1 HP 100".to_owned(),
                        font_size: 16,
                        font_slot: 0,
                        color_rgb: [255, 255, 255],
                        outline_width: 1,
                        outline_color_rgb: [0, 0, 0],
                        letter_spacing: 0,
                        antialias: true,
                    },
                    x: 2,
                    y: 2,
                    backbuffer_offset: [0, 0],
                    width: 120,
                    height: 18,
                    align: TextAlign::Left,
                },
                // Overlapping line 2 (simulating broken \ay[2] resetting y to 4)
                DynamicTextRun {
                    kind: DynamicTextRunKind::Text {
                        text: "Line 2 MP 50".to_owned(),
                        font_size: 16,
                        font_slot: 0,
                        color_rgb: [255, 255, 255],
                        outline_width: 1,
                        outline_color_rgb: [0, 0, 0],
                        letter_spacing: 0,
                        antialias: true,
                    },
                    x: 2,
                    y: 4,
                    backbuffer_offset: [0, 0],
                    width: 110,
                    height: 18,
                    align: TextAlign::Left,
                },
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "BasicData/icon0.png".to_owned(),
                    },
                    x: 140,
                    y: 2,
                    backbuffer_offset: [0, 0],
                    width: 16,
                    height: 16,
                    align: TextAlign::Left,
                },
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "BasicData/icon999.png".to_owned(),
                    },
                    x: 160,
                    y: 2,
                    backbuffer_offset: [0, 0],
                    width: 16,
                    height: 16,
                    align: TextAlign::Left,
                },
            ],
        });

        let missing_icons = find_missing_inline_icon_paths(&scene, &vfs);
        assert_eq!(
            missing_icons,
            vec![(100_001, "BasicData/icon999.png".to_owned())]
        );

        let collisions = find_overlapping_text_collisions(&scene);
        assert_eq!(
            collisions.len(),
            1,
            "expected 1 overlap, got {collisions:?}"
        );
        assert!(collisions[0].contains("intra-overlay pic=100001"));

        // Fix line 2 y -> 22: zero overlaps!
        scene.text_overlays[0].runs[1].y = 22;
        assert!(find_overlapping_text_collisions(&scene).is_empty());

        // 3. Rule 3(a): Black Map 1 render detection
        let mut host = VfsAssetHost::new(&vfs);
        let black_scene = RenderScene::new(320, 240);
        let mut rep = InvariantReport {
            enter_gameplay_mode: true,
            ..InvariantReport::default()
        };
        let mut px_opt = None;
        evaluate_gameplay_render_samples(
            &[(100, Some(1), black_scene)],
            &mut host,
            &mut rep,
            &mut px_opt,
        );
        assert_eq!(px_opt, Some(0));
        assert_eq!(rep.black_gameplay_frames.len(), 1);
        assert!(!rep.passed());

        // Non-black scene with MapParallax passes cleanly!
        let mut lit_scene = RenderScene::new(320, 240);
        lit_scene.quads.push(DrawQuad {
            layer: RenderLayer::MapParallax,
            texture: TextureRef::ImagePath("BasicData/icon0.png".to_owned()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 320.0,
                height: 240.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let mut rep_ok = InvariantReport {
            enter_gameplay_mode: true,
            ..InvariantReport::default()
        };
        let mut px_ok = None;
        evaluate_gameplay_render_samples(
            &[(100, Some(1), lit_scene)],
            &mut host,
            &mut rep_ok,
            &mut px_ok,
        );
        assert!(px_ok.unwrap_or(0) > 0);
        assert!(rep_ok.black_gameplay_frames.is_empty());
        assert!(rep_ok.passed());
    }

    #[test]
    fn enter_gameplay_driver_pulses_confirm_and_stops_when_settled_on_new_map() {
        let mut driver = EnterGameplayDriver::new(Some(0));
        // Initial settle window (tick < 45) -> neutral
        assert_eq!(
            driver
                .next_input(10, 1800, Some(0), true, false, false)
                .logical
                .buttons,
            0
        );
        // Tick 45 -> Confirm pulse (Z + logical bit 0)
        let inp45 = driver.next_input(45, 1800, Some(0), true, false, false);
        assert_eq!(inp45.logical.buttons & 1, 1);
        assert!(inp45.is_key_down(44));
        // Tick 69 -> next Confirm pulse alternates to Return (28)
        let inp69 = driver.next_input(69, 1800, Some(0), true, false, false);
        assert_eq!(inp69.logical.buttons & 1, 1);
        assert!(inp69.is_key_down(28));
        // Transition to Map 1 with free control for 20 ticks -> driver settles & stops pulsing
        for t in 100..125u64 {
            let _ = driver.next_input(t, 1800, Some(1), false, false, false);
        }
        assert!(driver.map_changed());
        assert_eq!(
            driver
                .next_input(141, 1800, Some(1), false, false, false)
                .logical
                .buttons,
            0
        );
    }

    #[test]
    fn issue41_software_render_preloads_screen_mask_image_and_falls_back_cleanly() {
        use wolf_core::render_scene::{BlendMode, QuadGeometry, ScreenMaskOp, UvRect};
        use wolf_media::{RgbaImage, encode_png};
        use wolf_vfs::MountPriority;

        let mut vfs = WolfVfs::new();
        let img = RgbaImage::new(4, 4, vec![255; 4 * 4 * 4]).unwrap();
        let png = encode_png(&img).unwrap();
        vfs.mount_loose_bytes("Picture/mask_ok.png", png, "test", MountPriority::Loose)
            .unwrap();
        let mut host = VfsAssetHost::new(&vfs);

        let mut scene = RenderScene::new(32, 32);
        scene.screen_mask_ops.push(ScreenMaskOp::OrImage {
            texture: TextureRef::ImagePath("Picture/mask_ok.png".into()),
            x: 0,
            y: 0,
            centered: false,
        });
        scene.screen_mask_ops.push(ScreenMaskOp::OrImage {
            texture: TextureRef::ImagePath("Picture/mask_missing.png".into()),
            x: 0,
            y: 0,
            centered: false,
        });
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });

        let mut warnings = Vec::new();
        let surface = render_scene_to_surface(&scene, &mut host, &mut warnings)
            .expect("screen mask preload must not discard the whole frame");
        let px = surface.pixel(0, 0);
        assert!(px[0] > 0 || px[1] > 0 || px[2] > 0);
        assert!(warnings.iter().any(|w| w.contains("mask_missing.png")));
        assert!(!warnings.iter().any(|w| w.contains("mask_ok.png")));
    }

    #[test]
    fn inline_image_slice_tags_resolve_vfs_and_crop_in_boot_overlay() {
        use wolf_core::render_scene::DynamicTextRun;
        use wolf_core::rich_text::TextAlign;
        use wolf_media::{RgbaImage, encode_png};
        use wolf_vfs::MountPriority;

        // 4x4 sprite sheet split 2x2: TL=red, TR=green, BL=blue, BR=yellow
        let mut rgba = vec![0u8; 4 * 4 * 4];
        for y in 0..4usize {
            for x in 0..4usize {
                let c = match (x >= 2, y >= 2) {
                    (false, false) => [255, 0, 0, 255],
                    (true, false) => [0, 255, 0, 255],
                    (false, true) => [0, 0, 255, 255],
                    (true, true) => [255, 255, 0, 255],
                };
                rgba[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].copy_from_slice(&c);
            }
        }
        let png = encode_png(&RgbaImage::new(4, 4, rgba).unwrap()).unwrap();
        let mut vfs = WolfVfs::new();
        vfs.mount_loose_bytes("Pic/quads.png", png, "test", MountPriority::Loose)
            .unwrap();

        let overlay = DynamicTextOverlay {
            picture_id: 1,
            revision: 1,
            text: String::new(),
            rect: [0.0, 0.0, 8.0, 4.0],
            canvas_size: [8, 4],
            font_size: 16,
            color: [255, 255, 255, 255],
            runs: vec![
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "<DIV/X2/Y2/4>Pic/quads.png".into(),
                    },
                    x: 0,
                    y: 0,
                    backbuffer_offset: [0, 0],
                    width: 2,
                    height: 2,
                    align: TextAlign::Left,
                },
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "<CUT/X2-4/Y0-2>Pic/quads.png".into(),
                    },
                    x: 4,
                    y: 0,
                    backbuffer_offset: [0, 0],
                    width: 2,
                    height: 2,
                    align: TextAlign::Left,
                },
            ],
        };
        let mut scene = RenderScene::new(16, 16);
        scene.text_overlays.push(overlay.clone());

        // Stripped `<DIV>`/`<CUT>` paths exist -> zero missing inline icons!
        assert!(find_missing_inline_icon_paths(&scene, &vfs).is_empty());

        // Rasterizer crops cell 4 (BR=yellow) at (0,0) and CUT TR (green) at (4,0)!
        let mut host = VfsAssetHost::new(&vfs);
        let mut warnings = Vec::new();
        let tex = rasterize_overlay(
            &overlay,
            &mut host,
            1,
            wolf_media::font::DEFAULT_FONT_WEIGHT,
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let px_div = &tex.rgba[0..4];
        let px_cut = &tex.rgba[4 * 4..4 * 4 + 4];
        assert_eq!(px_div, &[255, 255, 0, 255], "DIV cell 4 must be BR yellow");
        assert_eq!(px_cut, &[0, 255, 0, 255], "CUT X2-4/Y0-2 must be TR green");
    }

    #[test]
    fn common_sav_and_variable_patch_only_are_non_progress_in_boot_invariants() {
        let full_save = br#"WLFWEB01{"header":{"tick_count":120,"variable_patch_only":false},"scene":{"map_id":1}}"#;
        let patch_222 =
            br#"WLFWEB01{"header":{"tick_count":0,"variable_patch_only":true},"scene":null}"#;

        assert!(!is_progress_save_path("save/common.sav", full_save));
        assert!(!is_progress_save_path("save/common.save", full_save));
        assert!(!is_progress_save_path("save/ver.save", full_save));
        assert!(!is_progress_save_path("save/savedata01.sav", patch_222));
        assert!(is_progress_save_path("save/savedata01.sav", full_save));
        assert!(is_progress_save_path("save/quick.save", full_save));
    }
}
