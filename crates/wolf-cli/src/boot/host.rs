use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use wolf_core::host::{
    AssetHost, GlyphMetrics, HostError, SaveStore, TextMeasureStyle, VideoCommand,
};
use wolf_data::GameConfig;
use wolf_media::{FontBank, FontId, FontSelector, RgbaImage, decode_image};
use wolf_render::software::SoftwareTexture;
use wolf_vfs::{VfsError, WolfVfs, lookup_key};

use super::video::HeadlessVideoManager;

const IMAGE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const WOLF_FONT_SLOT_COUNT: usize = 5;

pub(super) fn has_suffix_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn is_vfs_font_path(path: &str) -> bool {
    has_suffix_ci(path, ".ttf")
        || has_suffix_ci(path, ".otf")
        || has_suffix_ci(path, ".ttc")
        || has_suffix_ci(path, ".ttf.wolfx")
        || has_suffix_ci(path, ".otf.wolfx")
        || has_suffix_ci(path, ".ttc.wolfx")
}

/// Streaming [`AssetHost`] bridging [`WolfVfs`], bounded [`wolf_media`] image decoding,
/// and real [`FontBank`] text measurement.
pub struct VfsAssetHost<'a> {
    vfs: &'a WolfVfs,
    dim_cache: BTreeMap<String, [u32; 2]>,
    image_cache: BTreeMap<String, SoftwareTexture>,
    image_order: VecDeque<String>,
    image_bytes: usize,
    pub(super) font_bank: FontBank,
    game_font_defaults: [Option<String>; WOLF_FONT_SLOT_COUNT],
    runtime_font_slot_overrides: [Option<String>; WOLF_FONT_SLOT_COUNT],
    videos: HeadlessVideoManager,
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
            game_font_defaults: std::array::from_fn(|_| None),
            runtime_font_slot_overrides: std::array::from_fn(|_| None),
            videos: HeadlessVideoManager::default(),
        }
    }

    pub(super) fn apply_video_commands(&mut self, commands: &[VideoCommand], dt_ms: f64) {
        self.videos.apply_commands(commands, dt_ms);
    }

    pub(super) fn clear_videos(&mut self) {
        self.videos.clear();
    }

    pub(super) fn load_video_texture(
        &mut self,
        picture_id: i32,
    ) -> Result<SoftwareTexture, String> {
        self.videos.resolve_texture(picture_id, self.vfs)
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
            if !is_vfs_font_path(&entry.path) {
                continue;
            }
            if let Ok(bytes) = self.vfs.read_wolfx(&entry.path, &[])
                && let Ok(ids) = self.font_bank.register_font_bytes(bytes)
            {
                if let Some(&first_id) = ids.first() {
                    register_vfs_font_path_aliases(&mut self.font_bank, &entry.path, first_id);
                }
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

    /// Binds `Game.dat` primary and fallback font families to slots `0..=N` on family or
    /// filename/stem match, and records those defaults for runtime `SysS[62..67]` restoration.
    pub fn bind_game_font_slots(&mut self, game_config: &GameConfig) {
        self.game_font_defaults = std::array::from_fn(|slot| {
            let default_name = if slot == 0 {
                game_config.font.as_str().trim()
            } else {
                game_config
                    .fallback_fonts
                    .get(slot - 1)
                    .map_or("", |s| s.as_str().trim())
            };
            (!default_name.is_empty()).then(|| default_name.to_owned())
        });
        self.runtime_font_slot_overrides = std::array::from_fn(|_| None);
        bind_game_font_slots(game_config, &mut self.font_bank);
    }

    /// Synchronize WOLF Pro runtime font overrides (`SysS[62..=65]` + `SysS[67]`) into
    /// [`FontBank`] slots `0..=4`.
    pub fn sync_runtime_font_slots(&mut self, overrides: [Option<&str>; WOLF_FONT_SLOT_COUNT]) {
        for (slot, current) in overrides.into_iter().enumerate() {
            if self.runtime_font_slot_overrides[slot].as_deref() == current {
                continue;
            }
            self.runtime_font_slot_overrides[slot] = current.map(str::to_owned);
            let target_family = current.or(self.game_font_defaults[slot].as_deref());
            if let Some(family) = target_family
                && let Some(id) = self.font_bank.find_family(family)
            {
                let _ = self.font_bank.bind_slot(slot, id);
            }
        }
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
            if !is_vfs_font_path(&entry.path) {
                continue;
            }
            if let Ok(bytes) = self.vfs.read_wolfx(&entry.path, &[])
                && let Ok(ids) = bank.register_font_bytes(bytes)
            {
                if let Some(&first_id) = ids.first() {
                    register_vfs_font_path_aliases(bank, &entry.path, first_id);
                }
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

    fn sync_font_slot_overrides(&mut self, overrides: [Option<&str>; 5]) {
        self.sync_runtime_font_slots(overrides);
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
        let img = decode_image(&plain).map_err(|e| HostError::Io(e.to_string()))?;
        Ok(Some((img.width, img.height, img.pixels)))
    }

    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        let img = RgbaImage::new(width, height, rgba.to_vec())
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

fn register_vfs_font_path_aliases(font_bank: &mut FontBank, vfs_path: &str, id: FontId) {
    let file_name = vfs_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(vfs_path)
        .trim();
    if file_name.is_empty() {
        return;
    }
    let bytes = file_name.as_bytes();
    let stripped = if bytes.len() > 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".wolfx") {
        &file_name[..bytes.len() - 6]
    } else {
        file_name
    };
    let _ = font_bank.register_family_alias_if_absent(stripped, id);
    if let Some(stem) = Path::new(stripped).file_stem().and_then(|s| s.to_str()) {
        let _ = font_bank.register_family_alias_if_absent(stem, id);
    }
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
            "" | "." => {}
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
    if (in_basic_data && has_suffix_ci(&lower, ".dat")) || has_suffix_ci(&lower, ".project") {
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

    fn delete_named(&mut self, key: &str) -> Result<(), HostError> {
        let normalized = normalize_save_path(key)?;
        self.files.remove(&normalized);
        self.dirty.remove(&normalized);
        self.deleted.insert(normalized);
        Ok(())
    }

    fn list_named(&self) -> Result<Vec<String>, HostError> {
        Ok(self
            .files
            .keys()
            .filter(|key| parse_slot_number(key).is_none())
            .cloned()
            .collect())
    }
}
