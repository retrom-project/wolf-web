//! Unified browser/headless host bridge tying together `wolf-vfs`, `wolf-media`,
//! `wolf-core` (`WolfEngine`), and `wolf-render` for Retrom's `wolf-host-v1` ABI.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use wolf_core::engine::{EngineConfig, WolfEngine};
use wolf_core::host::{
    AssetHost, AudioBus, AudioCommand, Diagnostic, DiagnosticSeverity, ExecutionMode, GlyphMetrics,
    HostError, InputState, LogicalInput, PointerState, TextMeasureStyle, TextMetricsProvider,
};
use wolf_core::render_scene::{RenderScene, TextureRef};
use wolf_media::{
    AudioClip, AudioGroup, FontBank, FontId, FontSelector, PlayParams, RasterizedText,
    RustySynthMidi, SoftwareMixer, TextStyle, VoiceId, decode_audio, decode_image, is_midi,
    parse_midi_header, wolf_gain_to_linear, wolf_pitch_percent_to_ratio,
};
use wolf_vfs::{
    MountPriority, RandomAccessSource, WolfVersionInfo, WolfVfs, decrypt_wolfx, is_wolfx,
};

use crate::error::WebHostError;
use crate::renderer::{RenderBackendKind, WebRenderer};
use crate::sab_source::SharedBlockCache;
use crate::save_store::{SaveExport, SaveStatus, WebSaveStore};

/// Retrom browser host ABI string exported by `platform/web/wolf.mjs` and `wolf-web`.
pub const WOLF_HOST_ABI: &str = "wolf-host-v1";
/// Default decoded PCM cache budget (`32 MiB`) to keep WASM heap usage strictly bounded.
pub const DEFAULT_AUDIO_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum retained runtime diagnostics in the bounded ring buffer.
const MAX_RETAINED_DIAGNOSTICS: usize = 256;
/// Default WOLF logical frame rate used to convert fade frame counts into seconds.
const WOLF_FPS: f32 = 60.0;

/// Single file entry passed by Retrom's Content I/O manifest (`files: [{ path, sizeBytes }]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestFileEntry {
    pub path: String,
    pub size_bytes: u64,
}

/// Summary returned after mounting package + overlay sources into [`WolfVfs`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountSummary {
    pub version: WolfVersionInfo,
    pub mounted_files: usize,
    pub overlay_files: usize,
}

/// Summary returned after booting [`WolfEngine`] over the mounted VFS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootSummary {
    pub title: String,
    pub viewport: [u32; 2],
    pub active_map_id: Option<u32>,
    pub loaded_font_faces: usize,
}

/// Summary returned by each [`WebHostBridge::step_engine_tick`] call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepSummary {
    pub frames: u64,
    pub viewport: [u32; 2],
    pub exit_requested: bool,
    pub active_map_id: Option<u32>,
    pub quad_count: usize,
    pub text_overlay_count: usize,
    pub audio_command_count: usize,
    pub diagnostic_count: usize,
}

/// Pending WOLF `122` in-game text input dialog request emitted to `platform/web/dialogs.mjs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextInputRequest {
    pub id: u32,
    pub prompt: String,
    pub initial: String,
    pub max_chars: Option<u32>,
    pub numeric: bool,
}

/// User response returned from `platform/web/dialogs.mjs` (`text: None` = cancelled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextInputAnswer {
    pub id: u32,
    pub text: Option<String>,
}

/// Split-borrowable [`AssetHost`] adapter wrapping [`WolfVfs`] and a bounded image-dimension cache.
#[derive(Default)]
pub struct VfsAssetStore {
    vfs: Option<WolfVfs>,
    image_dim_cache: HashMap<String, [u32; 2]>,
}

impl VfsAssetStore {
    /// Create an empty unmounted [`VfsAssetStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrow the mounted [`WolfVfs`], if any.
    #[inline]
    pub fn vfs(&self) -> Option<&WolfVfs> {
        self.vfs.as_ref()
    }

    /// Replace the mounted [`WolfVfs`] and clear cached image dimensions.
    pub fn set_vfs(&mut self, vfs: WolfVfs) {
        self.vfs = Some(vfs);
        self.image_dim_cache.clear();
    }

    /// Read raw bytes from the mounted VFS.
    pub fn read_vfs_bytes(&self, path: &str) -> Result<Vec<u8>, WebHostError> {
        let vfs = self
            .vfs
            .as_ref()
            .ok_or_else(|| WebHostError::Host(HostError::NotFound(path.to_owned())))?;
        Ok(vfs.read_bytes(path)?)
    }
}

impl AssetHost for VfsAssetStore {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        let vfs = self
            .vfs
            .as_ref()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))?;
        vfs.read_bytes(path).map_err(|err| match err {
            wolf_vfs::VfsError::NotFound(p) => HostError::NotFound(p),
            wolf_vfs::VfsError::BudgetExceeded { .. } => HostError::BudgetExceeded(err.to_string()),
            other => HostError::Io(other.to_string()),
        })
    }

    fn exists(&self, path: &str) -> bool {
        self.vfs.as_ref().is_some_and(|vfs| vfs.exists(path))
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        let key = path.to_ascii_lowercase();
        if let Some(&dims) = self.image_dim_cache.get(&key) {
            return Ok(dims);
        }
        let raw = AssetHost::read_bytes(self, path)?;
        let img = decode_image(&raw).map_err(|err| HostError::Io(err.to_string()))?;
        let dims = [img.width, img.height];
        self.image_dim_cache.insert(key, dims);
        Ok(dims)
    }

    fn list_paths(&self) -> Vec<String> {
        self.vfs
            .as_ref()
            .map(|vfs| vfs.entries().into_iter().map(|e| e.path).collect())
            .unwrap_or_default()
    }
}

/// Combined Retrom browser/headless host bridge driving [`WolfEngine`] over
/// [`crate::SabRandomAccessSource`], [`WolfVfs`], [`WebSaveStore`], [`SoftwareMixer`],
/// [`FontBank`], and [`WebRenderer`].
pub struct WebHostBridge {
    assets: VfsAssetStore,
    sab_cache: Arc<SharedBlockCache>,
    engine: Option<WolfEngine>,
    mixer: SoftwareMixer,
    font_bank: FontBank,
    save_store: WebSaveStore,
    renderer: WebRenderer,
    input: InputState,
    gamepad_dpad_mask: u8,
    paused: bool,
    exit_requested: bool,
    viewport: [u32; 2],
    frames: u64,
    last_active_map_id: Option<u32>,
    last_scene: RenderScene,
    audio_cache: HashMap<String, Arc<AudioClip>>,
    audio_cache_order: VecDeque<String>,
    audio_cache_bytes: usize,
    max_audio_cache_bytes: usize,
    tracked_voices: HashMap<u64, VoiceId>,
    active_midi_voice_id: Option<u64>,
    legacy_group_volumes: [f32; 3],
    pinned_font_slots: BTreeSet<usize>,
    next_dialog_id: u32,
    pending_text_input: Option<TextInputRequest>,
    completed_text_inputs: VecDeque<TextInputAnswer>,
    diagnostics: VecDeque<Diagnostic>,
}

impl WebHostBridge {
    /// Construct a fresh [`WebHostBridge`] with an empty save store and software renderer.
    pub fn new(scope: impl Into<String>, sample_rate: u32) -> Result<Self, WebHostError> {
        let save_store = WebSaveStore::new(scope);
        Self::with_save_store(save_store, sample_rate)
    }

    /// Construct a [`WebHostBridge`] restoring a validated uncompressed `GAME_SAVE` snapshot.
    pub fn with_restored_snapshot_json(
        scope: impl Into<String>,
        sample_rate: u32,
        restore_json: Option<&str>,
    ) -> Result<Self, WebHostError> {
        let save_store = match restore_json {
            Some(json) if !json.trim().is_empty() => WebSaveStore::from_snapshot_json(scope, json)?,
            _ => WebSaveStore::new(scope),
        };
        Self::with_save_store(save_store, sample_rate)
    }

    fn with_save_store(save_store: WebSaveStore, sample_rate: u32) -> Result<Self, WebHostError> {
        let mut mixer = SoftwareMixer::new(sample_rate)?;
        mixer.set_midi_synth(Some(RustySynthMidi::from_optional_sf2(None, sample_rate)?));
        Ok(Self {
            assets: VfsAssetStore::new(),
            sab_cache: Arc::new(SharedBlockCache::default()),
            engine: None,
            mixer,
            font_bank: FontBank::new(),
            save_store,
            renderer: WebRenderer::new_software(),
            input: InputState::default(),
            gamepad_dpad_mask: 0,
            paused: false,
            exit_requested: false,
            viewport: [640, 480],
            frames: 0,
            last_active_map_id: None,
            last_scene: RenderScene::new(640, 480),
            audio_cache: HashMap::new(),
            audio_cache_order: VecDeque::new(),
            audio_cache_bytes: 0,
            max_audio_cache_bytes: DEFAULT_AUDIO_CACHE_BYTES,
            tracked_voices: HashMap::new(),
            active_midi_voice_id: None,
            legacy_group_volumes: [1.0, 1.0, 1.0],
            pinned_font_slots: BTreeSet::new(),
            next_dialog_id: 1,
            pending_text_input: None,
            completed_text_inputs: VecDeque::new(),
            diagnostics: VecDeque::new(),
        })
    }

    /// Shared 16 MiB 64 KiB block cache backing all mounted SAB random-access files.
    #[inline]
    pub fn sab_cache(&self) -> &Arc<SharedBlockCache> {
        &self.sab_cache
    }

    /// Active rendering backend (`WebGpu`, `WebGl2`, or `Software2d`).
    #[inline]
    pub fn backend_kind(&self) -> RenderBackendKind {
        self.renderer.backend_kind()
    }

    /// Replace the active [`WebRenderer`] (e.g., after async WebGPU/WebGL2 `OffscreenCanvas` attach).
    pub fn set_renderer(&mut self, renderer: WebRenderer) {
        self.renderer = renderer;
    }

    /// Borrow the active [`WebRenderer`].
    #[inline]
    pub fn renderer(&self) -> &WebRenderer {
        &self.renderer
    }

    /// Mutably borrow the active [`WebRenderer`].
    #[inline]
    pub fn renderer_mut(&mut self) -> &mut WebRenderer {
        &mut self.renderer
    }

    /// Borrow the mounted [`WolfVfs`], if mounted.
    #[inline]
    pub fn vfs(&self) -> Option<&WolfVfs> {
        self.assets.vfs()
    }

    /// Return `true` if the mounted VFS contains `BasicData/Game.dat`.
    #[inline]
    pub fn has_game_dat(&self) -> bool {
        self.assets.exists("BasicData/Game.dat")
    }

    /// Borrow the booted [`WolfEngine`], if booted.
    #[inline]
    pub fn engine(&self) -> Option<&WolfEngine> {
        self.engine.as_ref()
    }

    /// Mutably borrow the booted [`WolfEngine`], if booted.
    #[inline]
    pub fn engine_mut(&mut self) -> Option<&mut WolfEngine> {
        self.engine.as_mut()
    }

    /// Return `true` once the running game has requested exit (e.g., WOLF opcode `175`).
    #[inline]
    pub fn exit_requested(&self) -> bool {
        self.exit_requested
    }

    /// Borrow the [`SoftwareMixer`].
    #[inline]
    pub fn mixer(&self) -> &SoftwareMixer {
        &self.mixer
    }

    /// Mutably borrow the [`SoftwareMixer`].
    #[inline]
    pub fn mixer_mut(&mut self) -> &mut SoftwareMixer {
        &mut self.mixer
    }

    /// Borrow the [`FontBank`].
    #[inline]
    pub fn font_bank(&self) -> &FontBank {
        &self.font_bank
    }

    /// Mutably borrow the [`FontBank`].
    #[inline]
    pub fn font_bank_mut(&mut self) -> &mut FontBank {
        &mut self.font_bank
    }

    /// Borrow the [`WebSaveStore`].
    #[inline]
    pub fn save_store(&self) -> &WebSaveStore {
        &self.save_store
    }

    /// Mutably borrow the [`WebSaveStore`].
    #[inline]
    pub fn save_store_mut(&mut self) -> &mut WebSaveStore {
        &mut self.save_store
    }

    /// Borrow recent runtime diagnostics recorded in Compat mode.
    #[inline]
    pub fn diagnostics(&self) -> &VecDeque<Diagnostic> {
        &self.diagnostics
    }

    /// Drain retained diagnostics into a `Vec`.
    pub fn drain_diagnostics(&mut self) -> Vec<Diagnostic> {
        self.diagnostics.drain(..).collect()
    }

    /// Current logical viewport `[width, height]`.
    #[inline]
    pub fn viewport(&self) -> [u32; 2] {
        self.viewport
    }

    /// Total frames presented so far.
    #[inline]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Current tick-boundary [`InputState`].
    #[inline]
    pub fn input_state(&self) -> InputState {
        self.input
    }

    /// Whether playback is currently paused.
    #[inline]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Pause or resume the host bridge. Pausing releases all held inputs cleanly.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            self.release_all_input();
        }
    }

    /// Set master software mixer gain (`0.0..=2.0`, typically clamped `0.0..=1.0` from UI).
    pub fn set_master_volume(&mut self, volume: f32) -> Result<(), WebHostError> {
        self.mixer.set_master_gain(volume.clamp(0.0, 2.0))?;
        Ok(())
    }

    /// Attach a `RustySynthMidi` SoundFont2 backend (or fallback `NullMidiSynth` when `None`).
    pub fn configure_soundfont(&mut self, sf2_bytes: Option<&[u8]>) -> Result<(), WebHostError> {
        let synth = RustySynthMidi::from_optional_sf2(sf2_bytes, self.mixer.sample_rate())?;
        self.mixer.set_midi_synth(Some(synth));
        self.active_midi_voice_id = None;
        Ok(())
    }

    /// Mount lazy [`RandomAccessSource`] files (base package + optional Retrom patch overlays)
    /// into [`WolfVfs`] without materializing archives into memory.
    pub fn mount_sources(
        &mut self,
        sources: Vec<(String, Arc<dyn RandomAccessSource>)>,
        overlay_roots: &[String],
    ) -> Result<MountSummary, WebHostError> {
        let norm_overlays: Vec<String> = overlay_roots
            .iter()
            .filter_map(|root| {
                let cleaned = root.trim().replace('\\', "/");
                let cleaned = cleaned.trim_matches('/');
                if cleaned.is_empty() {
                    None
                } else {
                    Some(cleaned.to_owned())
                }
            })
            .collect();
        let overlay_prefixes: Vec<String> = norm_overlays
            .iter()
            .map(|r| format!("{}/", r.to_ascii_lowercase()))
            .collect();

        let mut base_entries = Vec::new();
        let mut overlay_buckets: Vec<Vec<(String, Arc<dyn RandomAccessSource>)>> =
            vec![Vec::new(); norm_overlays.len()];

        for (raw_path, src) in sources {
            let normalized = raw_path.trim().replace('\\', "/");
            let trimmed = normalized.trim_start_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            let mut matched_tier = None;
            for (tier, prefix) in overlay_prefixes.iter().enumerate() {
                if lower.starts_with(prefix) {
                    let rel = &trimmed[prefix.len()..];
                    if !rel.is_empty() {
                        overlay_buckets[tier].push((rel.to_owned(), Arc::clone(&src)));
                    }
                    matched_tier = Some(tier);
                    break;
                }
            }
            if matched_tier.is_some() {
                continue;
            }
            // Exclude unselected `.retrom/` internal metadata files from the game VFS.
            if lower == ".retrom" || lower.starts_with(".retrom/") {
                continue;
            }
            base_entries.push((trimmed.to_owned(), src));
        }

        let mounted_files = base_entries.len();
        let mut overlay_files = 0usize;

        let mut vfs = WolfVfs::new();
        vfs.mount_package_sources(base_entries)?;

        for (tier, entries) in overlay_buckets.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            overlay_files += entries.len();
            let mount_name = format!("overlay:{}", norm_overlays[tier]);
            let mut loose_overlay = Vec::new();
            for (path, src) in entries {
                let lower = path.to_ascii_lowercase();
                if lower == "data.wolf" {
                    vfs.mount_archive_source(&mount_name, None, src, MountPriority::PatchOverlay)?;
                } else if let Some(rest) = lower.strip_prefix("data/")
                    && rest.ends_with(".wolf")
                    && !rest.contains('/')
                {
                    let stem_len = path.len() - "data/".len() - ".wolf".len();
                    let stem = &path["data/".len().."data/".len() + stem_len];
                    vfs.mount_archive_source(
                        &mount_name,
                        Some(stem),
                        src,
                        MountPriority::PatchOverlay,
                    )?;
                } else {
                    loose_overlay.push((path, src));
                }
            }
            if !loose_overlay.is_empty() {
                vfs.mount_patch_sources(mount_name, loose_overlay)?;
            }
        }

        let version = vfs.detect_wolf_version();
        self.assets.set_vfs(vfs);
        self.engine = None;
        self.exit_requested = false;
        self.last_active_map_id = None;
        self.audio_cache.clear();
        self.audio_cache_order.clear();
        self.audio_cache_bytes = 0;
        self.tracked_voices.clear();
        self.active_midi_voice_id = None;
        self.mixer.stop_all();

        Ok(MountSummary {
            version,
            mounted_files,
            overlay_files,
        })
    }

    /// Boot [`WolfEngine`] over the mounted [`WolfVfs`] and [`WebSaveStore`].
    ///
    /// Auto-discovers and registers game-bundled `.ttf`/`.otf`/`.ttc`/`.wolfx` fonts into
    /// [`FontBank`], binds `Game.dat` primary/fallback family names to font slots `0..4` when
    /// matched, and initializes the logical viewport from `Game.dat`.
    pub fn boot_engine(&mut self, config: EngineConfig) -> Result<BootSummary, WebHostError> {
        let loaded_font_faces = self.autoload_vfs_fonts();
        let engine = WolfEngine::boot(&mut self.assets, &mut self.save_store, config)?;

        // Bind Game.dat primary and fallback font names into FontBank slots 0..N only on exact
        // family match, and never overwrite a slot explicitly pinned by the host (e.g. overlayFont).
        let primary_name = engine.game_config.font.as_str().trim();
        if !primary_name.is_empty()
            && !self.pinned_font_slots.contains(&0)
            && let Some(id) = self.font_bank.find_family(primary_name)
        {
            let _ = self.font_bank.bind_slot(0, id);
        }
        for (idx, fb) in engine.game_config.fallback_fonts.iter().enumerate() {
            let slot = idx + 1;
            let name = fb.as_str().trim();
            if !name.is_empty()
                && !self.pinned_font_slots.contains(&slot)
                && let Some(id) = self.font_bank.find_family(name)
            {
                let _ = self.font_bank.bind_slot(slot, id);
            }
        }

        let viewport = engine.viewport;
        let title = engine.game_identity.clone();
        let active_map_id = engine.scene.as_ref().map(|s| s.map_id);
        self.viewport = viewport;
        self.last_active_map_id = active_map_id;
        self.last_scene = RenderScene::new(viewport[0], viewport[1]);
        self.exit_requested = false;
        self.engine = Some(engine);

        Ok(BootSummary {
            title,
            viewport,
            active_map_id,
            loaded_font_faces,
        })
    }

    /// Execute one deterministic 60 Hz frame tick through the booted [`WolfEngine`],
    /// dispatching emitted [`AudioCommand`]s to [`SoftwareMixer`] and rendering the
    /// emitted [`RenderScene`] (including `DynamicTextOverlay`s) onto [`WebRenderer`].
    ///
    /// If no engine has been booted yet, presents the current scene as an idle frame.
    pub fn step_engine_tick(&mut self) -> Result<StepSummary, WebHostError> {
        if self.paused || self.exit_requested {
            return Ok(StepSummary {
                frames: self.frames,
                viewport: self.viewport,
                exit_requested: self.exit_requested,
                active_map_id: self.last_active_map_id,
                quad_count: self.last_scene.quads.len(),
                text_overlay_count: self.last_scene.text_overlays.len(),
                audio_command_count: 0,
                diagnostic_count: 0,
            });
        }

        let Some(engine) = self.engine.as_mut() else {
            self.present_current_scene()?;
            self.end_input_tick();
            return Ok(StepSummary {
                frames: self.frames,
                viewport: self.viewport,
                exit_requested: false,
                active_map_id: None,
                quad_count: self.last_scene.quads.len(),
                text_overlay_count: self.last_scene.text_overlays.len(),
                audio_command_count: 0,
                diagnostic_count: 0,
            });
        };

        let mode = engine.config.execution_mode;
        let input = self.input;
        let tick_out = engine.step_tick(&input, &mut self.assets, &mut self.save_store)?;
        self.end_input_tick();

        let diagnostic_count = tick_out.diagnostics.len();
        for diag in tick_out.diagnostics {
            self.push_diagnostic(diag);
        }

        let audio_command_count = tick_out.audio_commands.len();
        for cmd in &tick_out.audio_commands {
            if let Err(err) = self.apply_audio_command(cmd) {
                match mode {
                    ExecutionMode::Strict => return Err(err),
                    ExecutionMode::Compat => self.push_diagnostic(Diagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: "audio_command_failed".into(),
                        message: err.to_string(),
                        source_context: None,
                    }),
                }
            }
        }

        if tick_out.exit_requested {
            self.exit_requested = true;
            self.release_all_input();
            self.active_midi_voice_id = None;
            self.tracked_voices.clear();
            self.mixer.stop_all();
        }

        self.last_active_map_id = tick_out.active_map_id;
        let quad_count = tick_out.render_scene.quads.len();
        let text_overlay_count = tick_out.render_scene.text_overlays.len();

        self.render_scene_with_mode(tick_out.render_scene, mode)?;

        Ok(StepSummary {
            frames: self.frames,
            viewport: self.viewport,
            exit_requested: self.exit_requested,
            active_map_id: self.last_active_map_id,
            quad_count,
            text_overlay_count,
            audio_command_count,
            diagnostic_count,
        })
    }

    /// Register a `.ttf`, `.otf`, `.ttc`, or encrypted `.wolfx` font into [`FontBank`].
    ///
    /// Automatically decrypts `WOLFX` font containers via `wolf_vfs::decrypt_wolfx` before
    /// loading all faces into `FontBank`. When `slot` is `Some(slot_idx)`, binds the first
    /// loaded face to `slot_idx` and pins that slot so `Game.dat` auto-binding does not override
    /// an explicit host/overlay font; all loaded faces are appended to the glyph fallback chain.
    pub fn register_font_bytes(
        &mut self,
        bytes: Vec<u8>,
        slot: Option<usize>,
    ) -> Result<Vec<FontId>, WebHostError> {
        let plain = if is_wolfx(&bytes) {
            decrypt_wolfx(&bytes, &[])?
        } else {
            bytes
        };
        let ids = self.font_bank.register_font_bytes(plain)?;
        if let Some(slot_idx) = slot
            && let Some(&first) = ids.first()
        {
            self.font_bank.bind_slot(slot_idx, first)?;
            self.pinned_font_slots.insert(slot_idx);
        }
        for &id in &ids {
            self.font_bank.add_fallback(id)?;
        }
        Ok(ids)
    }

    /// Rasterize a dynamic text run using [`FontBank`] and upload it to the active renderer
    /// under `TextureRef::DynamicText { picture_id, revision }`.
    pub fn rasterize_text_texture(
        &mut self,
        picture_id: i32,
        revision: u64,
        text: &str,
        selector: FontSelector<'_>,
        style: TextStyle,
    ) -> Result<RasterizedText, WebHostError> {
        let raster = self.font_bank.rasterize_text(text, selector, style)?;
        self.renderer.upload_rgba_texture(
            TextureRef::DynamicText {
                picture_id,
                revision,
            },
            raster.image.width,
            raster.image.height,
            raster.image.as_bytes(),
        )?;
        Ok(raster)
    }

    /// Ensure all `TextureRef::ImagePath` textures, transition masks, and `DynamicTextOverlay`s
    /// referenced by `scene` are decoded/rasterized and uploaded to the active renderer.
    pub fn prepare_scene_textures(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        populate_scene_textures(
            self.assets.vfs.as_ref(),
            &mut self.font_bank,
            &mut self.assets.image_dim_cache,
            scene,
            &mut self.renderer,
            ExecutionMode::Strict,
            &mut self.diagnostics,
        )
    }

    /// Prepare referenced textures and render `scene` onto the active backend.
    pub fn render_scene(&mut self, scene: RenderScene) -> Result<(), WebHostError> {
        self.render_scene_with_mode(scene, ExecutionMode::Strict)
    }

    fn render_scene_with_mode(
        &mut self,
        scene: RenderScene,
        mode: ExecutionMode,
    ) -> Result<(), WebHostError> {
        populate_scene_textures(
            self.assets.vfs.as_ref(),
            &mut self.font_bank,
            &mut self.assets.image_dim_cache,
            &scene,
            &mut self.renderer,
            mode,
            &mut self.diagnostics,
        )?;
        self.renderer.render_scene(&scene)?;
        self.viewport = scene.viewport;
        self.last_scene = scene;
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    /// Re-render the most recent scene (e.g., idle presentation tick).
    pub fn present_current_scene(&mut self) -> Result<(), WebHostError> {
        let scene = self.last_scene.clone();
        self.render_scene(scene)
    }

    /// Execute a single [`AudioCommand`] emitted by `wolf-core` against [`SoftwareMixer`].
    pub fn apply_audio_command(&mut self, cmd: &AudioCommand) -> Result<(), WebHostError> {
        match cmd {
            AudioCommand::StartVoice {
                voice_id,
                bus,
                path,
                gain,
                pan,
                pitch,
                seek_ms,
                loop_start_ms,
                looping,
            } => {
                if let Some(prev) = self.tracked_voices.remove(voice_id) {
                    self.mixer.stop(prev);
                }
                if self.active_midi_voice_id == Some(*voice_id) {
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.stop();
                    }
                    self.active_midi_voice_id = None;
                }
                let raw = self.assets.read_vfs_bytes(path)?;
                if is_midi(&raw) {
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.load_smf(&raw, *looping)?;
                        midi.set_gain(wolf_gain_to_linear(*gain));
                        midi.set_pan(*pan);
                        midi.set_tempo_scale(wolf_pitch_percent_to_ratio(*pitch));
                        self.active_midi_voice_id = Some(*voice_id);
                    }
                    return Ok(());
                }
                let clip = self.load_or_decode_audio(path, Some(&raw))?;
                let start_frame = f64::from(*seek_ms) * f64::from(clip.sample_rate) / 1000.0;
                // `AudioController` premultiplies Sys[100..=102] master volume into `gain`;
                // keep SoftwareMixer group gains at 1.0 to avoid double attenuation.
                let mut params = PlayParams {
                    group: bus_to_group(*bus),
                    gain: wolf_gain_to_linear(*gain),
                    pan: *pan,
                    pitch: wolf_pitch_percent_to_ratio(*pitch),
                    looping: *looping,
                    start_frame,
                    ..PlayParams::default()
                };
                if *loop_start_ms > 0 {
                    let loop_start =
                        u64::from(*loop_start_ms) * u64::from(clip.sample_rate) / 1000;
                    params.loop_start_frames = Some(loop_start);
                }
                let mixer_id = self.mixer.play(clip, params)?;
                self.tracked_voices.insert(*voice_id, mixer_id);
            }
            AudioCommand::UpdateVoice {
                voice_id,
                gain,
                pan,
                pitch,
            } => {
                if self.active_midi_voice_id == Some(*voice_id) {
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.set_gain(wolf_gain_to_linear(*gain));
                        midi.set_pan(*pan);
                        midi.set_tempo_scale(wolf_pitch_percent_to_ratio(*pitch));
                    }
                } else if let Some(&mixer_id) = self.tracked_voices.get(voice_id)
                    && self.mixer.is_voice_active(mixer_id)
                {
                    self.mixer.set_gain(mixer_id, wolf_gain_to_linear(*gain))?;
                    self.mixer.set_pan(mixer_id, *pan)?;
                    self.mixer
                        .set_pitch(mixer_id, wolf_pitch_percent_to_ratio(*pitch))?;
                }
            }
            AudioCommand::StopVoice { voice_id } => {
                if self.active_midi_voice_id == Some(*voice_id) {
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.stop();
                    }
                    self.active_midi_voice_id = None;
                }
                if let Some(mixer_id) = self.tracked_voices.remove(voice_id) {
                    self.mixer.stop(mixer_id);
                }
            }
            AudioCommand::PlayBgm {
                path,
                volume,
                pitch,
                fade_frames,
                loop_start_ms,
            } => {
                self.mixer.stop_group(AudioGroup::Bgm);
                if let Some(midi) = self.mixer.midi_synth_mut() {
                    midi.stop();
                }
                self.active_midi_voice_id = None;
                let bgm_scale = self.legacy_group_volumes[0];
                let raw = self.assets.read_vfs_bytes(path)?;
                if is_midi(&raw) {
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.load_smf(&raw, true)?;
                        midi.set_gain(((f32::from(*volume) / 100.0) * bgm_scale).clamp(0.0, 2.0));
                        midi.set_pan(0);
                        midi.set_tempo_scale(wolf_pitch_percent_to_ratio(u32::from(*pitch)));
                    }
                    return Ok(());
                }
                let clip = self.load_or_decode_audio(path, Some(&raw))?;
                let mut params = PlayParams::bgm()
                    .with_gain(((f32::from(*volume) / 100.0) * bgm_scale).clamp(0.0, 2.0))
                    .with_pitch(wolf_pitch_percent_to_ratio(u32::from(*pitch)))
                    .with_fade_in(*fade_frames as f32 / WOLF_FPS);
                if let Some(ms) = loop_start_ms
                    && *ms > 0
                {
                    params.loop_start_frames =
                        Some(u64::from(*ms) * u64::from(clip.sample_rate) / 1000);
                }
                self.mixer.play(clip, params)?;
            }
            AudioCommand::StopBgm { fade_frames } => {
                self.mixer
                    .fade_group(AudioGroup::Bgm, 0.0, *fade_frames as f32 / WOLF_FPS, true)?;
                if let Some(midi) = self.mixer.midi_synth_mut() {
                    midi.stop();
                }
                self.active_midi_voice_id = None;
            }
            AudioCommand::PlayBgs {
                path,
                volume,
                pitch,
                fade_frames,
            } => {
                self.mixer.stop_group(AudioGroup::Bgs);
                let bgs_scale = self.legacy_group_volumes[1];
                let clip = self.load_or_decode_audio(path, None)?;
                let params = PlayParams::bgs()
                    .with_gain(((f32::from(*volume) / 100.0) * bgs_scale).clamp(0.0, 2.0))
                    .with_pitch(wolf_pitch_percent_to_ratio(u32::from(*pitch)))
                    .with_fade_in(*fade_frames as f32 / WOLF_FPS);
                self.mixer.play(clip, params)?;
            }
            AudioCommand::StopBgs { fade_frames } => {
                self.mixer
                    .fade_group(AudioGroup::Bgs, 0.0, *fade_frames as f32 / WOLF_FPS, true)?;
            }
            AudioCommand::PlaySe {
                path,
                volume,
                pitch,
                channel: _,
            } => {
                let se_scale = self.legacy_group_volumes[2];
                let clip = self.load_or_decode_audio(path, None)?;
                let params = PlayParams::se()
                    .with_gain(((f32::from(*volume) / 100.0) * se_scale).clamp(0.0, 2.0))
                    .with_pitch(wolf_pitch_percent_to_ratio(u32::from(*pitch)));
                self.mixer.play(clip, params)?;
            }
            AudioCommand::StopAllSe => {
                self.mixer.stop_group(AudioGroup::Se);
            }
            AudioCommand::Preload { path } => {
                let raw = self.assets.read_vfs_bytes(path)?;
                if is_midi(&raw) {
                    let _ = parse_midi_header(&raw)?;
                } else {
                    let _ = self.load_or_decode_audio(path, Some(&raw))?;
                }
            }
            AudioCommand::Release { path } => {
                let key = path.to_ascii_lowercase();
                if let Some(removed) = self.audio_cache.remove(&key) {
                    self.audio_cache_bytes = self
                        .audio_cache_bytes
                        .saturating_sub(removed.samples.len() * 4);
                    self.audio_cache_order.retain(|k| k != &key);
                }
            }
            AudioCommand::SetMasterVolume { bgm, bgs, se } => {
                // Store master volumes for legacy `PlayBgm`/`PlayBgs`/`PlaySe` commands only;
                // `StartVoice`/`UpdateVoice` already carry premultiplied `output_gain` from `wolf-core`.
                self.legacy_group_volumes = [
                    (f32::from(*bgm) / 100.0).clamp(0.0, 2.0),
                    (f32::from(*bgs) / 100.0).clamp(0.0, 2.0),
                    (f32::from(*se) / 100.0).clamp(0.0, 2.0),
                ];
            }
        }
        Ok(())
    }

    /// Render interleaved stereo `f32` PCM into `output` for `AudioWorklet` / host callbacks.
    /// Outputs silence while paused or after exit.
    pub fn render_audio_f32(&mut self, output: &mut [f32]) -> usize {
        if self.paused || self.exit_requested {
            output.fill(0.0);
            return output.len() / 2;
        }
        self.mixer.render_interleaved_f32(output)
    }

    /// Update a single WOLF/DirectInput keyboard scancode (`0..=255`) and recompute logical input.
    pub fn set_key(&mut self, key_index: u8, down: bool) {
        self.input.set_key(key_index, down);
        self.recompute_logical_input();
    }

    /// Update mouse/pointer state in logical viewport coordinates.
    pub fn set_pointer(&mut self, x: f32, y: f32, buttons: u8, wheel_delta: i16, inside: bool) {
        self.input.pointer = PointerState {
            position: [x, y],
            buttons,
            wheel_delta,
            inside_viewport: inside,
        };
    }

    /// Update standard-gamepad state (`dpad_mask`: bit0=up, bit1=down, bit2=left, bit3=right;
    /// `pad_buttons`: WOLF gamepad bitmask where `301..=315` occupy bits `4..=18`).
    ///
    /// Keeps keyboard and pointer coordinates completely independent of gamepad polling.
    pub fn set_gamepad(&mut self, connected: bool, dpad_mask: u8, pad_buttons: u32) {
        self.input.pad_connected = connected;
        self.gamepad_dpad_mask = if connected { dpad_mask & 0x0F } else { 0 };
        self.input.pad_buttons = if connected { pad_buttons } else { 0 };
        self.recompute_logical_input();
    }

    /// Clear all held keys, pointer buttons, wheel delta, and gamepad buttons (on pause/blur/dialog/exit).
    pub fn release_all_input(&mut self) {
        self.input.keys_down = [0; 4];
        self.input.pad_buttons = 0;
        self.gamepad_dpad_mask = 0;
        self.input.logical = LogicalInput::default();
        self.input.pointer.buttons = 0;
        self.input.pointer.wheel_delta = 0;
    }

    /// Clear one-shot per-tick input deltas (e.g., mouse wheel) after stepping a tick.
    pub fn end_input_tick(&mut self) {
        self.input.pointer.wheel_delta = 0;
    }

    /// Queue a WOLF `122` in-game text input dialog for the DOM overlay (`dialogs.mjs`).
    pub fn request_text_input(
        &mut self,
        prompt: impl Into<String>,
        initial: impl Into<String>,
        max_chars: Option<u32>,
        numeric: bool,
    ) -> TextInputRequest {
        let id = self.next_dialog_id;
        self.next_dialog_id = self.next_dialog_id.wrapping_add(1).max(1);
        let req = TextInputRequest {
            id,
            prompt: prompt.into(),
            initial: initial.into(),
            max_chars,
            numeric,
        };
        self.release_all_input();
        self.pending_text_input = Some(req.clone());
        req
    }

    /// Take the currently pending text input request (for the Worker to emit to the main thread).
    pub fn take_pending_text_input(&mut self) -> Option<TextInputRequest> {
        self.pending_text_input.take()
    }

    /// Deliver a completed user response from `platform/web/dialogs.mjs`.
    pub fn submit_text_input(&mut self, id: u32, text: Option<String>) {
        self.completed_text_inputs
            .push_back(TextInputAnswer { id, text });
    }

    /// Pop the next completed user text input response, if any.
    pub fn poll_text_input_answer(&mut self) -> Option<TextInputAnswer> {
        self.completed_text_inputs.pop_front()
    }

    /// Query Retrom `GAME_SAVE` status (`progress`, `revision`, `changed`).
    pub fn save_status(&self) -> SaveStatus {
        self.save_store.status()
    }

    /// Export an uncompressed `GAME_SAVE` snapshot (`wolf-save-files` v1).
    pub fn export_save(&mut self) -> Result<SaveExport, WebHostError> {
        self.save_store.export()
    }

    /// Acknowledge a persisted `GAME_SAVE` revision.
    pub fn acknowledge_save(&mut self, revision: &str) {
        self.save_store.acknowledge(revision);
    }

    /// Capture the current scene as PNG bytes (works on both software and GPU backends).
    pub fn screenshot_png(&mut self) -> Result<Vec<u8>, WebHostError> {
        if let Some(surface) = self.renderer.last_software_surface() {
            return WebRenderer::encode_surface_png(surface);
        }
        let surface = self.render_scene_software_copy()?;
        WebRenderer::encode_surface_png(&surface)
    }

    /// Capture the current scene as JPEG bytes (for WOLF screenshot opcode `1000`).
    pub fn screenshot_jpeg(&mut self, quality: u8) -> Result<Vec<u8>, WebHostError> {
        if let Some(surface) = self.renderer.last_software_surface() {
            return WebRenderer::encode_surface_jpeg(surface, quality);
        }
        let surface = self.render_scene_software_copy()?;
        WebRenderer::encode_surface_jpeg(&surface, quality)
    }

    fn autoload_vfs_fonts(&mut self) -> usize {
        let Some(vfs) = self.assets.vfs() else {
            return 0;
        };
        let mut font_paths: Vec<String> = vfs
            .entries()
            .into_iter()
            .filter(|entry| is_font_asset_path(&entry.path))
            .map(|entry| entry.path)
            .collect();
        font_paths.sort();

        let mut loaded = 0usize;
        for path in font_paths {
            let Ok(raw) = self.assets.read_vfs_bytes(&path) else {
                continue;
            };
            match self.register_font_bytes(raw, None) {
                Ok(ids) => loaded += ids.len(),
                Err(err) => self.push_diagnostic(Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    code: "font_autoload_skipped".into(),
                    message: format!("{path}: {err}"),
                    source_context: None,
                }),
            }
        }
        loaded
    }

    fn push_diagnostic(&mut self, diag: Diagnostic) {
        while self.diagnostics.len() >= MAX_RETAINED_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(diag);
    }

    fn render_scene_software_copy(
        &mut self,
    ) -> Result<wolf_render::software::SoftwareSurface, WebHostError> {
        let scene = self.last_scene.clone();
        let mode = self
            .engine
            .as_ref()
            .map_or(ExecutionMode::Strict, |e| e.config.execution_mode);
        let mut sw = crate::renderer::SoftwareTarget::new();
        populate_scene_textures(
            self.assets.vfs.as_ref(),
            &mut self.font_bank,
            &mut self.assets.image_dim_cache,
            &scene,
            &mut sw,
            mode,
            &mut self.diagnostics,
        )?;
        Ok(sw.render_scene(&scene)?.clone())
    }

    fn load_or_decode_audio(
        &mut self,
        path: &str,
        prefetched: Option<&[u8]>,
    ) -> Result<Arc<AudioClip>, WebHostError> {
        let key = path.to_ascii_lowercase();
        if let Some(cached) = self.audio_cache.get(&key) {
            return Ok(Arc::clone(cached));
        }
        let owned;
        let bytes = match prefetched {
            Some(b) => b,
            None => {
                owned = self.assets.read_vfs_bytes(path)?;
                &owned
            }
        };
        let clip = Arc::new(decode_audio(bytes)?);
        let clip_bytes = clip.samples.len() * 4;
        if clip_bytes <= self.max_audio_cache_bytes {
            while self.audio_cache_bytes + clip_bytes > self.max_audio_cache_bytes {
                let Some(evict_key) = self.audio_cache_order.pop_front() else {
                    break;
                };
                if let Some(old) = self.audio_cache.remove(&evict_key) {
                    self.audio_cache_bytes = self
                        .audio_cache_bytes
                        .saturating_sub(old.samples.len() * 4);
                }
            }
            self.audio_cache.insert(key.clone(), Arc::clone(&clip));
            self.audio_cache_order.push_back(key);
            self.audio_cache_bytes += clip_bytes;
        }
        Ok(clip)
    }

    fn recompute_logical_input(&mut self) {
        // DirectInput / DxLib standard WOLF RPG Editor key codes.
        const DIK_ESCAPE: u8 = 0x01;
        const DIK_BACKSPACE: u8 = 0x0E;
        const DIK_RETURN: u8 = 0x1C;
        const DIK_LSHIFT: u8 = 0x2A;
        const DIK_Z: u8 = 0x2C;
        const DIK_X: u8 = 0x2D;
        const DIK_C: u8 = 0x2E;
        const DIK_RSHIFT: u8 = 0x36;
        const DIK_SPACE: u8 = 0x39;
        const DIK_NUMPAD8: u8 = 0x48;
        const DIK_NUMPAD4: u8 = 0x4B;
        const DIK_NUMPAD6: u8 = 0x4D;
        const DIK_NUMPAD2: u8 = 0x50;
        const DIK_NUMPADENTER: u8 = 0x9C;
        const DIK_UP: u8 = 0xC8;
        const DIK_LEFT: u8 = 0xCB;
        const DIK_RIGHT: u8 = 0xCD;
        const DIK_DOWN: u8 = 0xD0;

        let k = |code: u8| self.input.is_key_down(code);
        let up = k(DIK_UP) || k(DIK_NUMPAD8) || (self.gamepad_dpad_mask & 0x01) != 0;
        let down = k(DIK_DOWN) || k(DIK_NUMPAD2) || (self.gamepad_dpad_mask & 0x02) != 0;
        let left = k(DIK_LEFT) || k(DIK_NUMPAD4) || (self.gamepad_dpad_mask & 0x04) != 0;
        let right = k(DIK_RIGHT) || k(DIK_NUMPAD6) || (self.gamepad_dpad_mask & 0x08) != 0;

        let vert = match (up, down) {
            (true, false) => 8,
            (false, true) => 2,
            _ => 0,
        };
        let horiz = match (left, right) {
            (true, false) => 4,
            (false, true) => 6,
            _ => 0,
        };
        let dir8 = match (vert, horiz) {
            (2, 4) => 1,
            (2, 0) => 2,
            (2, 6) => 3,
            (0, 4) => 4,
            (0, 6) => 6,
            (8, 4) => 7,
            (8, 0) => 8,
            (8, 6) => 9,
            _ => 0,
        };
        let dir4 = if vert != 0 { vert } else { horiz };

        let confirm = k(DIK_Z)
            || k(DIK_RETURN)
            || k(DIK_NUMPADENTER)
            || k(DIK_SPACE)
            || self.input.is_pad_button_down(301);
        let cancel = k(DIK_X)
            || k(DIK_ESCAPE)
            || k(DIK_BACKSPACE)
            || self.input.is_pad_button_down(302);
        let sub = k(DIK_C)
            || k(DIK_LSHIFT)
            || k(DIK_RSHIFT)
            || self.input.is_pad_button_down(303);

        let mut buttons = 0u8;
        if confirm {
            buttons |= 0x01;
        }
        if cancel {
            buttons |= 0x02;
        }
        if sub {
            buttons |= 0x04;
        }

        let directions = [
            dir4,
            dir8,
            if down { 2 } else { 0 },
            if left { 4 } else { 0 },
            if right { 6 } else { 0 },
            if up { 8 } else { 0 },
            vert,
            horiz,
        ];
        self.input.logical = LogicalInput {
            directions,
            waiting_directions: directions,
            buttons,
            button_repeat: buttons,
            repeat_enabled: 0x03,
        };
    }
}

impl AssetHost for WebHostBridge {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.assets.read_bytes(path)
    }

    fn exists(&self, path: &str) -> bool {
        self.assets.exists(path)
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        self.assets.image_dimensions(path)
    }

    fn list_paths(&self) -> Vec<String> {
        self.assets.list_paths()
    }
}

impl TextMetricsProvider for WebHostBridge {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        let size = style.font_size.clamp(2, 999);
        let selector = FontSelector::Slot(usize::from(style.font_face));
        let metrics = self
            .font_bank
            .measure_text(text, selector, size, 0.0)
            .map_err(|err| HostError::Io(err.to_string()))?;
        Ok(GlyphMetrics {
            width: metrics.advance.ceil().max(0.0) as u32,
            height: metrics.cell_height,
            advance: metrics.advance.round() as i32,
            line_height: metrics.line_height,
        })
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        self.image_dimensions(path)
    }
}

fn is_font_asset_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".ttc")
        || lower.ends_with(".ttf.wolfx")
        || lower.ends_with(".otf.wolfx")
        || lower.ends_with(".ttc.wolfx")
}

fn bus_to_group(bus: AudioBus) -> AudioGroup {
    match bus {
        AudioBus::Bgm => AudioGroup::Bgm,
        AudioBus::Bgs => AudioGroup::Bgs,
        AudioBus::Se => AudioGroup::Se,
    }
}

trait TextureUploadTarget {
    fn has_tex(&self, key: &TextureRef) -> bool;
    fn upload_tex(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError>;
}

impl TextureUploadTarget for WebRenderer {
    fn has_tex(&self, key: &TextureRef) -> bool {
        self.has_texture(key)
    }

    fn upload_tex(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        self.upload_rgba_texture(key, width, height, rgba)
    }
}

impl TextureUploadTarget for crate::renderer::SoftwareTarget {
    fn has_tex(&self, key: &TextureRef) -> bool {
        self.has_texture(key)
    }

    fn upload_tex(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        self.upload_rgba_texture(key, width, height, rgba)
    }
}

fn populate_scene_textures<T: TextureUploadTarget>(
    vfs: Option<&WolfVfs>,
    font_bank: &mut FontBank,
    image_dim_cache: &mut HashMap<String, [u32; 2]>,
    scene: &RenderScene,
    target: &mut T,
    mode: ExecutionMode,
    diagnostics: &mut VecDeque<Diagnostic>,
) -> Result<(), WebHostError> {
    let mut missing_paths: Vec<String> = Vec::new();
    let mut collect_image = |tex: &TextureRef| {
        if let TextureRef::ImagePath(path) = tex
            && !target.has_tex(tex)
            && !missing_paths.iter().any(|p| p == path)
        {
            missing_paths.push(path.clone());
        }
    };

    for quad in &scene.quads {
        collect_image(&quad.texture);
    }
    if let Some(transition) = &scene.transition {
        collect_image(&transition.captured);
        if let wolf_core::render_scene::TransitionKind::Mask { texture } = &transition.kind {
            collect_image(texture);
        }
    }

    for path in missing_paths {
        let decode_result = vfs
            .ok_or_else(|| WebHostError::Host(HostError::NotFound(path.clone())))
            .and_then(|v| Ok(v.read_bytes(&path)?))
            .and_then(|raw| Ok(decode_image(&raw)?));
        match decode_result {
            Ok(img) => {
                image_dim_cache.insert(path.to_ascii_lowercase(), [img.width, img.height]);
                target.upload_tex(
                    TextureRef::ImagePath(path),
                    img.width,
                    img.height,
                    img.as_bytes(),
                )?;
            }
            Err(err) => match mode {
                ExecutionMode::Strict => return Err(err),
                ExecutionMode::Compat => {
                    while diagnostics.len() >= MAX_RETAINED_DIAGNOSTICS {
                        diagnostics.pop_front();
                    }
                    diagnostics.push_back(Diagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: "missing_or_invalid_texture".into(),
                        message: format!("{path}: {err}"),
                        source_context: None,
                    });
                    target.upload_tex(TextureRef::ImagePath(path), 1, 1, &[0, 0, 0, 0])?;
                }
            },
        }
    }

    // Rasterize built-in 101/102 DynamicTextOverlay entries using FontBank if loaded
    // (or transparent 1x1 fallback in Compat mode when no font is registered yet).
    for overlay in &scene.text_overlays {
        let key = TextureRef::DynamicText {
            picture_id: overlay.picture_id,
            revision: overlay.revision,
        };
        if target.has_tex(&key) {
            continue;
        }
        if font_bank.face_count() == 0 {
            if mode == ExecutionMode::Compat {
                target.upload_tex(key, 1, 1, &[0, 0, 0, 0])?;
            }
            continue;
        }
        let style = TextStyle::new(
            overlay.font_size.clamp(2, 999),
            [overlay.color[0], overlay.color[1], overlay.color[2]],
        )
        .with_outline(1, [0, 0, 0]);
        let raster = font_bank.rasterize_text(&overlay.text, FontSelector::Default, style)?;
        target.upload_tex(
            key,
            raster.image.width,
            raster.image.height,
            raster.image.as_bytes(),
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wolf_core::host::SaveStore;
    use wolf_core::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, UvRect};
    use wolf_media::{RgbaImage, encode_png};
    use wolf_vfs::MemorySource;

    fn make_wav_bytes(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
        let mut data = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            data.extend_from_slice(&s.to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    #[test]
    fn host_bridge_mounts_overlays_decodes_media_renders_and_mixes_audio() {
        let base_png =
            encode_png(&RgbaImage::new(2, 2, [0, 0, 255, 255].repeat(4)).unwrap()).unwrap();
        let patch_png =
            encode_png(&RgbaImage::new(2, 2, [0, 255, 0, 255].repeat(4)).unwrap()).unwrap();
        let se_wav = make_wav_bytes(8000, &[16384; 32]);

        let mut bridge = WebHostBridge::new("scope:demo", 8000).unwrap();
        let summary = bridge
            .mount_sources(
                vec![
                    ("Data/Picture/hero.png".into(), Arc::new(MemorySource::new(base_png))),
                    ("Data/SE/click.wav".into(), Arc::new(MemorySource::new(se_wav))),
                    (".retrom/manifest.json".into(), Arc::new(MemorySource::new(b"{}".to_vec()))),
                    ("patch_zh/Data/Picture/hero.png".into(), Arc::new(MemorySource::new(patch_png))),
                ],
                &["patch_zh".into()],
            )
            .unwrap();
        assert_eq!(summary.mounted_files, 2);
        assert_eq!(summary.overlay_files, 1);
        assert!(!bridge.exists(".retrom/manifest.json"));
        assert_eq!(bridge.image_dimensions("Picture/hero.png").unwrap(), [2, 2]);

        let mut scene = RenderScene::new(4, 4);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_000),
            texture: TextureRef::ImagePath("Picture/hero.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(scene).unwrap();
        assert_eq!(bridge.frames(), 1);
        let shot_png = bridge.screenshot_png().unwrap();
        let decoded_shot = decode_image(&shot_png).unwrap();
        assert_eq!(decoded_shot.pixel(1, 1), Some([0, 255, 0, 255]));

        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 42,
                bus: AudioBus::Se,
                path: "SE/click.wav".into(),
                gain: 256,
                pan: 0,
                pitch: 100,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: false,
            })
            .unwrap();
        let mut pcm = [0.0f32; 8];
        bridge.render_audio_f32(&mut pcm);
        assert!((pcm[0] - 0.5).abs() < 0.01);

        bridge.set_key(0x2C, true);
        assert_eq!(bridge.input_state().logical.buttons & 1, 1);
        bridge.set_paused(true);
        assert_eq!(bridge.input_state().logical.buttons, 0);
        bridge.render_audio_f32(&mut pcm);
        assert_eq!(pcm, [0.0f32; 8]);
    }

    #[test]
    fn gamepad_and_keyboard_merge_without_clobbering_pointer() {
        let mut bridge = WebHostBridge::new("scope:input", 44100).unwrap();
        bridge.set_pointer(123.5, 45.0, 1, 0, true);
        bridge.set_gamepad(true, 0x01 | 0x08, 1u32 << (301 - 297));

        let st = bridge.input_state();
        assert_eq!(st.pointer.position, [123.5, 45.0]);
        assert_eq!(st.pointer.buttons, 1);
        assert_eq!(st.logical.directions[1], 9);
        assert_eq!(st.logical.buttons & 1, 1);
        assert!(st.is_pad_button_down(301));
    }

    #[test]
    fn text_input_dialog_and_save_lifecycle() {
        let mut bridge = WebHostBridge::new("scope:save", 44100).unwrap();
        let req = bridge.request_text_input("Hero name", "Wolf", Some(12), false);
        assert_eq!(bridge.take_pending_text_input(), Some(req.clone()));
        assert_eq!(bridge.take_pending_text_input(), None);
        bridge.submit_text_input(req.id, Some("Aria".into()));
        assert_eq!(
            bridge.poll_text_input_answer(),
            Some(TextInputAnswer {
                id: req.id,
                text: Some("Aria".into()),
            })
        );

        bridge.save_store_mut().write_slot(1, b"save-bytes").unwrap();
        let exported = bridge.export_save().unwrap();
        bridge.acknowledge_save(&exported.revision);
        assert!(!bridge.save_status().changed);
        assert!(bridge.save_status().progress);
    }

    fn build_minimal_ttf(ch: char) -> Vec<u8> {
        let codepoint = u16::try_from(ch as u32).unwrap();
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

        let mut g2 = Vec::new();
        g2.extend_from_slice(&1i16.to_be_bytes());
        g2.extend_from_slice(&100i16.to_be_bytes());
        g2.extend_from_slice(&0i16.to_be_bytes());
        g2.extend_from_slice(&600i16.to_be_bytes());
        g2.extend_from_slice(&700i16.to_be_bytes());
        g2.extend_from_slice(&3u16.to_be_bytes());
        g2.extend_from_slice(&0u16.to_be_bytes());
        g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        for dx in [100i16, 0, 500, 0] {
            g2.extend_from_slice(&dx.to_be_bytes());
        }
        for dy in [0i16, 700, 0, -700] {
            g2.extend_from_slice(&dy.to_be_bytes());
        }
        while !g2.len().is_multiple_of(4) {
            g2.push(0);
        }

        let mut loca = Vec::new();
        for off in [0u32, 0, 0, g2.len() as u32] {
            loca.extend_from_slice(&off.to_be_bytes());
        }

        let entries = [(0x0020u16, 1u16), (codepoint, 2u16)];
        let mut f4 = Vec::new();
        f4.extend_from_slice(&4u16.to_be_bytes());
        let len_pos = f4.len();
        f4.extend_from_slice(&0u16.to_be_bytes());
        f4.extend_from_slice(&0u16.to_be_bytes());
        f4.extend_from_slice(&6u16.to_be_bytes());
        f4.extend_from_slice(&4u16.to_be_bytes());
        f4.extend_from_slice(&1u16.to_be_bytes());
        f4.extend_from_slice(&2u16.to_be_bytes());
        for &(cp, _) in &entries {
            f4.extend_from_slice(&cp.to_be_bytes());
        }
        f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
        f4.extend_from_slice(&0u16.to_be_bytes());
        for &(cp, _) in &entries {
            f4.extend_from_slice(&cp.to_be_bytes());
        }
        f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
        for &(cp, gid) in &entries {
            f4.extend_from_slice(&(gid.wrapping_sub(cp) as i16).to_be_bytes());
        }
        f4.extend_from_slice(&1i16.to_be_bytes());
        for _ in 0..3 {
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

        let mut tables = vec![
            (*b"cmap", cmap),
            (*b"glyf", g2),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];
        tables.sort_by_key(|(tag, _)| *tag);

        let mut cursor = 12 + tables.len() * 16;
        let mut records = Vec::new();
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
        out.extend_from_slice(&(records.len() as u16).to_be_bytes());
        out.extend_from_slice(&64u16.to_be_bytes());
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&((records.len() as u16) * 16 - 64).to_be_bytes());
        for (tag, sum, off, len) in records {
            out.extend_from_slice(&tag);
            out.extend_from_slice(&sum.to_be_bytes());
            out.extend_from_slice(&off.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
        }
        out.extend_from_slice(&payloads);
        out
    }

    #[test]
    fn software_copy_screenshot_includes_dynamic_text_and_mask_transition() {
        use wolf_core::render_scene::{DynamicTextOverlay, TransitionKind, TransitionState};

        let mask_png =
            encode_png(&RgbaImage::new(32, 32, [128, 128, 128, 255].repeat(32 * 32)).unwrap())
                .unwrap();
        let captured_png =
            encode_png(&RgbaImage::new(32, 32, [20, 40, 200, 255].repeat(32 * 32)).unwrap())
                .unwrap();

        let mut bridge = WebHostBridge::new("scope:shot", 44100).unwrap();
        bridge
            .mount_sources(
                vec![
                    (
                        "Data/Picture/mask.png".into(),
                        Arc::new(MemorySource::new(mask_png)),
                    ),
                    (
                        "Data/Picture/old_scene.png".into(),
                        Arc::new(MemorySource::new(captured_png)),
                    ),
                ],
                &[],
            )
            .unwrap();
        bridge.register_font_bytes(build_minimal_ttf('A'), Some(0)).unwrap();

        let mut scene = RenderScene::new(32, 32);
        scene.text_overlays.push(DynamicTextOverlay {
            picture_id: 100_050,
            revision: 7,
            text: "A".into(),
            rect: [4.0, 4.0, 24.0, 24.0],
            font_size: 20,
            color: [255, 255, 0, 255],
        });
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_050),
            texture: TextureRef::DynamicText {
                picture_id: 100_050,
                revision: 7,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 4.0,
                y: 4.0,
                width: 24.0,
                height: 24.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene.transition = Some(TransitionState::from_timers(
            TransitionKind::Mask {
                texture: TextureRef::ImagePath("Picture/mask.png".into()),
            },
            TextureRef::ImagePath("Picture/old_scene.png".into()),
            15,
            30,
            false,
        ));

        bridge.last_scene = scene;
        let surface = bridge.render_scene_software_copy().unwrap();
        assert_eq!((surface.width, surface.height), (32, 32));
        let png = WebRenderer::encode_surface_png(&surface).unwrap();
        let decoded = decode_image(&png).unwrap();
        assert_eq!(decoded.dimensions(), (32, 32));
        let has_text_ink = decoded
            .as_bytes()
            .chunks_exact(4)
            .any(|px| px[0] > 100 && px[1] > 100);
        assert!(
            has_text_ink,
            "expected dynamic text overlay ink in software-copy screenshot"
        );
    }

    #[derive(Debug, Default)]
    struct MidiSpyState {
        load_count: usize,
        stop_count: usize,
        playing: bool,
        looping: bool,
        gain: f32,
        pan: i16,
        tempo_scale: f32,
    }

    struct RecordingMidiSynth {
        state: Arc<std::sync::Mutex<MidiSpyState>>,
    }

    impl wolf_media::MidiSynth for RecordingMidiSynth {
        fn load_smf(&mut self, smf_bytes: &[u8], looping: bool) -> Result<(), wolf_media::MediaError> {
            let _ = parse_midi_header(smf_bytes)?;
            let mut st = self.state.lock().unwrap();
            st.load_count += 1;
            st.playing = true;
            st.looping = looping;
            Ok(())
        }

        fn stop(&mut self) {
            let mut st = self.state.lock().unwrap();
            if st.playing {
                st.stop_count += 1;
            }
            st.playing = false;
        }

        fn set_paused(&mut self, _paused: bool) {}

        fn set_gain(&mut self, gain: f32) {
            self.state.lock().unwrap().gain = gain;
        }

        fn set_pan(&mut self, pan: i16) {
            self.state.lock().unwrap().pan = pan;
        }

        fn set_tempo_scale(&mut self, scale: f32) {
            self.state.lock().unwrap().tempo_scale = scale;
        }

        fn is_playing(&self) -> bool {
            self.state.lock().unwrap().playing
        }

        fn render_interleaved_f32(&mut self, _sample_rate: u32, output: &mut [f32]) {
            output.fill(0.0);
        }
    }

    fn make_minimal_smf() -> Vec<u8> {
        let mut smf = Vec::new();
        smf.extend_from_slice(b"MThd");
        smf.extend_from_slice(&6u32.to_be_bytes());
        smf.extend_from_slice(&0u16.to_be_bytes()); // format 0
        smf.extend_from_slice(&1u16.to_be_bytes()); // 1 track
        smf.extend_from_slice(&480u16.to_be_bytes()); // 480 TPQN
        smf.extend_from_slice(b"MTrk");
        smf.extend_from_slice(&4u32.to_be_bytes());
        smf.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]); // end of track
        smf
    }

    #[test]
    fn midi_voice_lifecycle_preload_update_stop_and_play_bgm_exclusivity() {
        let mut bridge = WebHostBridge::new("scope:midi", 22050).unwrap();
        let spy_state = Arc::new(std::sync::Mutex::new(MidiSpyState::default()));
        bridge.mixer_mut().set_midi_synth(Some(Box::new(RecordingMidiSynth {
            state: Arc::clone(&spy_state),
        })));

        let smf = make_minimal_smf();
        let wav = make_wav_bytes(22050, &[16384; 64]);
        bridge
            .mount_sources(
                vec![
                    ("Data/BGM/theme.mid".into(), Arc::new(MemorySource::new(smf))),
                    ("Data/BGM/theme.wav".into(), Arc::new(MemorySource::new(wav))),
                ],
                &[],
            )
            .unwrap();

        // Preload on a MIDI file must succeed without failing with MidiRequiresSynth.
        bridge
            .apply_audio_command(&AudioCommand::Preload {
                path: "BGM/theme.mid".into(),
            })
            .unwrap();

        // StartVoice tracks active_midi_voice_id and sets gain/pan/tempo.
        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 7,
                bus: AudioBus::Bgm,
                path: "BGM/theme.mid".into(),
                gain: 192,
                pan: -64,
                pitch: 120,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: true,
            })
            .unwrap();
        {
            let st = spy_state.lock().unwrap();
            assert!(st.playing);
            assert!(st.looping);
            assert_eq!(st.load_count, 1);
            assert!((st.gain - 0.75).abs() < 0.01);
            assert_eq!(st.pan, -64);
            assert!((st.tempo_scale - 1.2).abs() < 0.01);
        }

        // UpdateVoice with matching voice_id updates MIDI parameters.
        bridge
            .apply_audio_command(&AudioCommand::UpdateVoice {
                voice_id: 7,
                gain: 64,
                pan: 80,
                pitch: 90,
            })
            .unwrap();
        {
            let st = spy_state.lock().unwrap();
            assert!((st.gain - 0.25).abs() < 0.01);
            assert_eq!(st.pan, 80);
            assert!((st.tempo_scale - 0.9).abs() < 0.01);
        }

        // UpdateVoice / StopVoice for an unrelated voice_id must NOT disturb MIDI voice 7.
        bridge
            .apply_audio_command(&AudioCommand::UpdateVoice {
                voice_id: 999,
                gain: 0,
                pan: 0,
                pitch: 100,
            })
            .unwrap();
        bridge
            .apply_audio_command(&AudioCommand::StopVoice { voice_id: 999 })
            .unwrap();
        {
            let st = spy_state.lock().unwrap();
            assert!(st.playing);
            assert!((st.gain - 0.25).abs() < 0.01);
        }

        // StopVoice with matching voice_id stops MIDI.
        bridge
            .apply_audio_command(&AudioCommand::StopVoice { voice_id: 7 })
            .unwrap();
        {
            let st = spy_state.lock().unwrap();
            assert!(!st.playing);
            assert_eq!(st.stop_count, 1);
        }

        // Switching from a MIDI voice to a non-MIDI PlayBgm must stop MIDI first.
        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 8,
                bus: AudioBus::Bgm,
                path: "BGM/theme.mid".into(),
                gain: 256,
                pan: 0,
                pitch: 100,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: true,
            })
            .unwrap();
        assert!(spy_state.lock().unwrap().playing);

        bridge
            .apply_audio_command(&AudioCommand::PlayBgm {
                path: "BGM/theme.wav".into(),
                volume: 100,
                pitch: 100,
                fade_frames: 0,
                loop_start_ms: None,
            })
            .unwrap();
        assert!(!spy_state.lock().unwrap().playing);
        assert_eq!(bridge.mixer().active_voice_count(), 1);
    }

    #[test]
    fn voice_commands_do_not_double_attenuate_after_set_master_volume() {
        let mut bridge = WebHostBridge::new("scope:vol", 8000).unwrap();
        let wav = make_wav_bytes(8000, &[16384; 64]); // 0.5 constant amplitude
        bridge
            .mount_sources(
                vec![("Data/BGM/tone.wav".into(), Arc::new(MemorySource::new(wav)))],
                &[],
            )
            .unwrap();

        // wolf-core emits SetMasterVolume(50) AND premultiplies 50% into StartVoice.gain (= 128).
        bridge
            .apply_audio_command(&AudioCommand::SetMasterVolume {
                bgm: 50,
                bgs: 50,
                se: 50,
            })
            .unwrap();
        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 1,
                bus: AudioBus::Bgm,
                path: "BGM/tone.wav".into(),
                gain: 128,
                pan: 0,
                pitch: 100,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: true,
            })
            .unwrap();

        let mut pcm = [0.0f32; 8];
        bridge.render_audio_f32(&mut pcm);
        // 0.5 sample * (128/256) premultiplied gain = 0.25 (NOT squared 0.125!).
        assert!(
            (pcm[0] - 0.25).abs() < 0.01,
            "expected ~0.25 without double attenuation, got {}",
            pcm[0]
        );

        bridge
            .apply_audio_command(&AudioCommand::UpdateVoice {
                voice_id: 1,
                gain: 64,
                pan: 0,
                pitch: 100,
            })
            .unwrap();
        bridge.render_audio_f32(&mut pcm);
        // 0.5 sample * (64/256) = 0.125 (NOT 0.0625!).
        assert!(
            (pcm[0] - 0.125).abs() < 0.01,
            "expected ~0.125 on UpdateVoice, got {}",
            pcm[0]
        );

        bridge
            .apply_audio_command(&AudioCommand::StopVoice { voice_id: 1 })
            .unwrap();

        // Legacy PlayBgm still respects SetMasterVolume(bgm=50) -> 0.5 * 1.0 * 0.5 = 0.25.
        bridge
            .apply_audio_command(&AudioCommand::PlayBgm {
                path: "BGM/tone.wav".into(),
                volume: 100,
                pitch: 100,
                fade_frames: 0,
                loop_start_ms: None,
            })
            .unwrap();
        bridge.render_audio_f32(&mut pcm);
        assert!(
            (pcm[0] - 0.25).abs() < 0.01,
            "expected legacy PlayBgm to apply SetMasterVolume=50 (~0.25), got {}",
            pcm[0]
        );
    }
}
