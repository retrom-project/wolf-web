use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wolf_core::engine::{EngineConfig, WolfEngine};
use wolf_core::host::{AssetHost, ExecutionMode, HostError, InMemorySaveStore, InputState};
use wolf_core::render_scene::{DynamicTextOverlay, RenderScene, TextureRef, TransitionKind};
use wolf_media::{decode_image, encode_png, FontBank, FontSelector, RgbaImage, TextStyle};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};
use wolf_vfs::{lookup_key, VfsError, WolfVfs};

use crate::mount::mount_game;

const IMAGE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Streaming [`AssetHost`] bridging [`WolfVfs`] and bounded [`wolf_media`] image decoding.
pub struct VfsAssetHost<'a> {
    vfs: &'a WolfVfs,
    dim_cache: BTreeMap<String, [u32; 2]>,
    image_cache: BTreeMap<String, SoftwareTexture>,
    image_order: VecDeque<String>,
    image_bytes: usize,
}

impl<'a> VfsAssetHost<'a> {
    pub fn new(vfs: &'a WolfVfs) -> Self {
        Self {
            vfs,
            dim_cache: BTreeMap::new(),
            image_cache: BTreeMap::new(),
            image_order: VecDeque::new(),
            image_bytes: 0,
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

/// Options controlling headless boot execution.
#[derive(Debug, Clone)]
pub struct BootOptions {
    pub ticks: u64,
    pub mode: ExecutionMode,
    pub dump_frame: Option<PathBuf>,
}

impl Default for BootOptions {
    fn default() -> Self {
        Self {
            ticks: 300,
            mode: ExecutionMode::Compat,
            dump_frame: None,
        }
    }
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
    let mut saves = InMemorySaveStore::new();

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
                streamed_bytes: mounted.io_stats.bytes(),
                total_wolf_bytes: mounted.total_wolf_bytes,
            });
        }
    };

    let viewport = engine.viewport;
    let input = InputState::default();
    let mut ticks_completed = 0u64;
    let mut step_error = None;
    let mut exit_requested = false;
    let mut active_map_id = engine.scene.as_ref().map(|s| s.map_id);
    let mut final_scene: Option<RenderScene> = None;
    let mut max_quad_count = 0usize;
    let mut total_audio_commands = 0usize;
    let mut total_diagnostics = 0usize;
    let mut diagnostic_counts: BTreeMap<String, usize> = BTreeMap::new();

    for _ in 0..options.ticks {
        match engine.step_tick(&input, &mut host, &mut saves) {
            Ok(out) => {
                ticks_completed += 1;
                active_map_id = out.active_map_id;
                max_quad_count = max_quad_count.max(out.render_scene.quads.len());
                total_audio_commands += out.audio_commands.len();
                total_diagnostics += out.diagnostics.len();
                for diag in out.diagnostics {
                    let key = format!("[{}] {}", diag.code, normalize_diag_msg(&diag.message));
                    *diagnostic_counts.entry(key).or_insert(0) += 1;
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

    let final_quad_count = final_scene.as_ref().map_or(0, |s| s.quads.len());
    let final_text_overlay_count = final_scene.as_ref().map_or(0, |s| s.text_overlays.len());
    let final_picture_count = engine.pictures.picture_count();

    let mut fonts_loaded = 0usize;
    let mut dumped_frame = None;
    let mut frame_non_black_pixels = None;
    let mut frame_render_warnings = Vec::new();

    if let (Some(dump_path), Some(scene)) = (&options.dump_frame, &final_scene) {
        let mut font_bank = FontBank::new();
        fonts_loaded = host.load_fonts_into_bank(&mut font_bank);
        match render_scene_to_surface(scene, &mut host, &mut font_bank, &mut frame_render_warnings)
        {
            Ok(surface) => {
                let non_black = surface
                    .rgba
                    .chunks_exact(4)
                    .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                    .count();
                frame_non_black_pixels = Some(non_black);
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
                            frame_render_warnings.push(format!("write png failed: {err}"));
                        } else {
                            dumped_frame = Some(dump_path.display().to_string());
                        }
                    }
                    Err(err) => frame_render_warnings.push(format!("encode png failed: {err}")),
                }
            }
            Err(err) => frame_render_warnings.push(format!("software render failed: {err}")),
        }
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
        streamed_bytes: mounted.io_stats.bytes(),
        total_wolf_bytes: mounted.total_wolf_bytes,
    })
}

/// Boot and step every `.zip` game package (or game directory) inside `dir`.
pub fn boot_corpus(
    dir: &Path,
    ticks: u64,
    mode: ExecutionMode,
    dump_dir: Option<&Path>,
) -> Result<BootCorpusReport, String> {
    if !dir.is_dir() {
        return Err(format!("corpus path is not a directory: {}", dir.display()));
    }

    if let Some(d) = dump_dir {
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
        let mode_tag = match mode {
            ExecutionMode::Strict => "strict",
            ExecutionMode::Compat => "compat",
        };
        let dump_frame = dump_dir.map(|d| {
            d.join(format!("{:02}_{}_{}.png", idx + 1, sanitize_filename(stem), mode_tag))
        });
        let opts = BootOptions {
            ticks,
            mode,
            dump_frame,
        };
        let report = match boot_game(target, &opts) {
            Ok(r) => r,
            Err(err) => BootReport {
                label: target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("<unknown>")
                    .to_owned(),
                mode,
                vfs_hint: "Unknown".into(),
                boot_ok: false,
                boot_error: Some(format!("mount error: {err}")),
                ticks_requested: ticks,
                ticks_completed: 0,
                step_error: None,
                exit_requested: false,
                viewport: None,
                active_map_id: None,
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
        mode,
        ticks_requested: ticks,
        games,
        boot_ok_count,
        full_ticks_ok_count,
        blockers,
    })
}

fn render_scene_to_surface(
    scene: &RenderScene,
    host: &mut VfsAssetHost<'_>,
    font_bank: &mut FontBank,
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
        let tex = rasterize_overlay(overlay, font_bank);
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

fn rasterize_overlay(overlay: &DynamicTextOverlay, font_bank: &mut FontBank) -> SoftwareTexture {
    let w = (overlay.rect[2].round().max(1.0) as u32).min(4096);
    let h = (overlay.rect[3].round().max(1.0) as u32).min(4096);
    let mut canvas = vec![0u8; (w as usize) * (h as usize) * 4];

    if font_bank.face_count() == 0 || overlay.text.is_empty() {
        return SoftwareTexture {
            width: w,
            height: h,
            rgba: canvas,
        };
    }

    let size_px = overlay.font_size.clamp(8, 128);
    let style = TextStyle::new(
        size_px,
        [overlay.color[0], overlay.color[1], overlay.color[2]],
    )
    .with_outline(1, [0, 0, 0]);

    let mut cursor_y: i32 = 0;
    for line in overlay.text.lines() {
        if cursor_y >= h as i32 {
            break;
        }
        if !line.is_empty()
            && let Ok(rast) = font_bank.rasterize_text(line, FontSelector::Default, style)
        {
            blit_rgba_over(
                &mut canvas,
                w,
                h,
                &rast.image.pixels,
                rast.image.width,
                rast.image.height,
                0,
                cursor_y,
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
        "Boot: {} [{}] mode={:?} vfs={} vp={} map={:?} ticks={}/{} quads={} (max={}) pics={} texts={} aud={} diags={}\n",
        r.label,
        status,
        r.mode,
        r.vfs_hint,
        vp,
        r.active_map_id,
        r.ticks_completed,
        r.ticks_requested,
        r.final_quad_count,
        r.max_quad_count,
        r.final_picture_count,
        r.final_text_overlay_count,
        r.total_audio_commands,
        r.total_diagnostics,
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
}
