//! Unified browser/headless host bridge tying together `wolf-vfs`, `wolf-media`,
//! `wolf-core` (`WolfEngine`), and `wolf-render` for Retrom's `wolf-host-v1` ABI.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use wolf_core::engine::{EngineConfig, WolfEngine};
use wolf_core::host::{
    AssetHost, AudioBus, AudioCommand, Diagnostic, DiagnosticSeverity, ExecutionMode, GlyphMetrics,
    HostError, InputState, LogicalInput, PointerState, TextMeasureStyle, TextMetricsProvider,
    VideoCommand, push_diagnostic_dedup_deque,
};
use wolf_core::render_scene::{
    DynamicRgbaImage, DynamicTextOverlay, DynamicTextRunKind, RenderScene, ScreenMaskOp, TextureRef,
};
use wolf_media::{
    AudioClip, AudioDecodeLimits, AudioGroup, AudioStream, FontBank, FontId, FontSelector,
    MAX_AUDIO_INPUT_BYTES, MediaError, PlayParams, RasterizedText, RgbaImage, RustySynthMidi,
    SoftwareMixer, TextStyle, VoiceId, decode_audio_with_limits, decode_image, is_midi,
    parse_midi_header, wolf_gain_to_linear, wolf_pitch_percent_to_ratio,
};
use wolf_render::software::{SoftwareSurface, SoftwareTexture};
use wolf_vfs::{
    MountPriority, RandomAccessSource, WolfVersionInfo, WolfVfs, decrypt_wolfx, is_wolfx,
};

use crate::error::WebHostError;
use crate::renderer::{RenderBackendKind, WebRenderer, sample_surface_pixel_rgb};
use crate::sab_source::SharedBlockCache;
use crate::save_store::{SaveExport, SaveStatus, WebSaveStore};

/// Retrom browser host ABI string exported by `platform/web/wolf.mjs` and `wolf-web`.
pub const WOLF_HOST_ABI: &str = "wolf-host-v1";
/// Default decoded short-SE PCM LRU cache budget (`16 MiB`) to keep WASM heap usage bounded.
pub const DEFAULT_AUDIO_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum decoded stereo `f32` PCM size (`1 MiB`, ~= 3 s @ 44.1 kHz) eligible for the SE PCM
/// cache; larger SE clips (and all BGM/BGS tracks) stream directly via [`AudioStream`].
pub const MAX_CACHED_SE_PCM_BYTES: usize = 1024 * 1024;
/// Default compressed encoded-audio LRU cache budget (`8 MiB`) for preloaded/streaming tracks.
pub const DEFAULT_ENCODED_AUDIO_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// Frame ceiling corresponding to [`MAX_CACHED_SE_PCM_BYTES`] (2 channels * 4 bytes/sample).
const MAX_CACHED_SE_PCM_FRAMES: usize = MAX_CACHED_SE_PCM_BYTES / (2 * std::mem::size_of::<f32>());
/// Maximum retained runtime diagnostics in the bounded ring buffer.
const MAX_RETAINED_DIAGNOSTICS: usize = 256;
/// Maximum retained pre-capture [`RenderScene`] snapshots for deterministic GPU screenshots
/// when the active scene references `TextureRef::ScreenCapture` (e.g., menu/transition backdrops).
const MAX_RETAINED_CAPTURE_SCENES: usize = 16;
/// Default WOLF logical frame rate used to convert fade frame counts into seconds.
const WOLF_FPS: f32 = 60.0;
/// Initial hold delay (in 60 Hz ticks, ~400 ms) before wait-mode logical inputs start repeating.
const REPEAT_INITIAL_DELAY_TICKS: u32 = 24;
/// Repeat cadence (in 60 Hz ticks, ~100 ms / 10 Hz) while a directional or button input stays held.
const REPEAT_INTERVAL_TICKS: u32 = 6;
/// Number of WOLF font slots controlled by `Game.dat` and `SysS[62..=65]` + `SysS[67]` (`0..=4`).
const WOLF_FONT_SLOT_COUNT: usize = 5;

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
pub struct VfsAssetStore {
    vfs: Option<WolfVfs>,
    image_dim_cache: HashMap<String, [u32; 2]>,
    last_pixel_surface: Option<Arc<SoftwareSurface>>,
    last_pixel_scale: u32,
}

impl Default for VfsAssetStore {
    fn default() -> Self {
        Self {
            vfs: None,
            image_dim_cache: HashMap::new(),
            last_pixel_surface: None,
            last_pixel_scale: 1,
        }
    }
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
        self.last_pixel_surface = None;
        self.last_pixel_scale = 1;
    }

    /// Update the cached rendered framebuffer used by [`AssetHost::screen_pixel_rgb`].
    pub fn set_pixel_surface(&mut self, surface: Option<Arc<SoftwareSurface>>, render_scale: u32) {
        self.last_pixel_surface = surface;
        self.last_pixel_scale = render_scale.clamp(1, 4);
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
        vfs.read_wolfx(path, &[]).map_err(|err| match err {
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

    fn video_dimensions(&mut self, path: &str) -> Result<Option<[u32; 2]>, HostError> {
        let key = path.to_ascii_lowercase();
        if let Some(&dims) = self.image_dim_cache.get(&key) {
            return Ok(Some(dims));
        }
        let raw = AssetHost::read_bytes(self, path)?;
        if let Some(dims) = wolf_core::video_probe::probe_video_dimensions(&raw) {
            self.image_dim_cache.insert(key, dims);
            return Ok(Some(dims));
        }
        Ok(None)
    }

    fn list_paths(&self) -> Vec<String> {
        self.vfs
            .as_ref()
            .map(|vfs| vfs.entries().into_iter().map(|e| e.path).collect())
            .unwrap_or_default()
    }

    fn decode_image_rgba(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        let plain = if is_wolfx(bytes) {
            decrypt_wolfx(bytes, &[]).map_err(|err| HostError::Io(err.to_string()))?
        } else {
            bytes.to_vec()
        };
        let img = decode_image(&plain).map_err(|err| HostError::Io(err.to_string()))?;
        Ok(Some((img.width, img.height, img.pixels)))
    }

    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        let img = RgbaImage::new(width, height, rgba.to_vec())
            .map_err(|err| HostError::InvalidArgument(err.to_string()))?;
        let png = img
            .encode_png()
            .map_err(|err| HostError::Io(err.to_string()))?;
        Ok(Some(png))
    }

    fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
        let raw = AssetHost::read_bytes(self, path)?;
        let hint = audio_extension_hint(path);
        Ok(wolf_media::audio_duration_ms(&raw, hint).ok())
    }

    fn screen_pixel_rgb(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        let surface = self.last_pixel_surface.as_deref()?;
        sample_surface_pixel_rgb(surface, x, y, self.last_pixel_scale)
    }
}

#[derive(Debug, Clone)]
struct PendingMidiPlayback {
    voice_id: Option<u64>,
    smf_bytes: Vec<u8>,
    looping: bool,
    gain: f32,
    pan: i16,
    tempo_scale: f32,
}

struct CacheEntry<V> {
    value: V,
    size_bytes: usize,
}

/// Strictly byte-bounded LRU cache keyed by lowercase virtual asset path.
struct BoundedByteLru<V> {
    entries: HashMap<String, CacheEntry<V>>,
    order: VecDeque<String>,
    total_bytes: usize,
    max_bytes: usize,
}

impl<V> BoundedByteLru<V> {
    fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_bytes,
        }
    }

    fn get(&mut self, key: &str) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        if self.order.back().is_none_or(|back| back != key) {
            self.order.retain(|k| k != key);
            self.order.push_back(key.to_owned());
        }
        self.entries.get(key).map(|e| &e.value)
    }

    fn insert(&mut self, key: String, value: V, size_bytes: usize) -> bool {
        self.remove(&key);
        if size_bytes > self.max_bytes {
            return false;
        }
        while self.total_bytes.saturating_add(size_bytes) > self.max_bytes {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.size_bytes);
            }
        }
        self.entries
            .insert(key.clone(), CacheEntry { value, size_bytes });
        self.order.push_back(key);
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);
        true
    }

    fn remove(&mut self, key: &str) -> bool {
        let Some(removed) = self.entries.remove(key) else {
            return false;
        };
        self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
        self.order.retain(|k| k != key);
        true
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    #[inline]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[inline]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
        while self.total_bytes > self.max_bytes {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.size_bytes);
            }
        }
    }
}

enum LoadedSeAudio {
    Clip(Arc<AudioClip>),
    Stream(Box<AudioStream>),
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
    /// Live physical keyboard bitmask (as reported by `set_key`).
    live_keys_down: [u64; 4],
    /// Sub-frame newly-pressed keys latched until consumed by `end_input_tick`.
    latched_keys_down: [u64; 4],
    /// Live physical pointer state (as reported by `set_pointer`).
    live_pointer: PointerState,
    /// Sub-frame newly-pressed pointer buttons latched until consumed by `end_input_tick`.
    latched_pointer_buttons: u8,
    /// Logical coordinates and viewport-inside flag captured at the most recent sub-frame button press.
    latched_pointer_press: Option<([f32; 2], bool)>,
    gamepad_dpad_mask: u8,
    live_gamepad_dpad_mask: u8,
    latched_gamepad_dpad_mask: u8,
    live_pad_buttons: u32,
    latched_pad_buttons: u32,
    button_hold_ticks: [u32; 3],
    dir_hold_ticks: u32,
    last_held_dir: i32,
    paused: bool,
    exit_requested: bool,
    viewport: [u32; 2],
    render_scale: u32,
    frames: u64,
    has_rendered_frame: bool,
    last_active_map_id: Option<u32>,
    last_scene: RenderScene,
    captured_scenes: BTreeMap<u64, RenderScene>,
    captured_map_scenes: BTreeMap<u64, RenderScene>,
    gpu_text_textures: BTreeMap<(i32, u64), SoftwareTexture>,
    /// Latest uploaded RGBA video frame per `picture_id` retained for GPU software-replay paths
    /// (`screenshot_png`, `screenshot_jpeg`, `<SCREENSHOT>` / `op=241` pixel readback).
    gpu_video_textures: BTreeMap<i32, SoftwareTexture>,
    /// Last rasterized `<ANIME/...>` inline-image frame steps per `(picture_id, revision)` so
    /// animated rich-text overlays re-rasterize only when an animation frame advances.
    animated_text_steps: BTreeMap<(i32, u64), Vec<u64>>,
    last_logic_us: i32,
    last_draw_us: i32,
    /// Strictly bounded LRU cache of short decoded SE PCM clips (`<= 1 MiB` each, `<= 16 MiB` total).
    se_pcm_cache: BoundedByteLru<Arc<AudioClip>>,
    /// Strictly bounded LRU cache of compressed audio payloads (`<= 8 MiB` total) for streaming & preload.
    encoded_audio_cache: BoundedByteLru<Arc<[u8]>>,
    tracked_voices: HashMap<u64, VoiceId>,
    active_midi_voice_id: Option<u64>,
    soundfont_loaded: bool,
    pending_midi: Option<PendingMidiPlayback>,
    legacy_group_volumes: [f32; 3],
    pinned_font_slots: BTreeSet<usize>,
    /// Cached runtime `SysS[62..=65]` font family overrides synced into `FontBank` slots `0..=3`.
    runtime_font_slot_overrides: [Option<String>; WOLF_FONT_SLOT_COUNT],
    /// Whether the host fallback font (`register_font_bytes(bytes, None)`) has been registered.
    fallback_font_registered: bool,
    /// Set to `true` when text measurement or rasterization misses all currently registered faces.
    glyph_fallback_needed: bool,
    /// Whether bundled VFS fonts have already been autoloaded for the current mount.
    vfs_fonts_autoloaded: bool,
    /// Number of bundled VFS font faces autoloaded for the current mount.
    vfs_autoloaded_font_faces: usize,
    next_dialog_id: u32,
    pending_text_input: Option<TextInputRequest>,
    active_text_input_dialog_id: Option<u32>,
    completed_text_inputs: VecDeque<TextInputAnswer>,
    pending_video_commands: VecDeque<VideoCommand>,
    pending_stuck_reports: VecDeque<wolf_core::stuck::StuckReport>,
    diagnostics: VecDeque<Diagnostic>,
}

impl WebHostBridge {
    /// Construct a fresh [`WebHostBridge`] with an empty save store and software renderer.
    pub fn new(scope: impl Into<String>, sample_rate: u32) -> Result<Self, WebHostError> {
        let mut save_store = WebSaveStore::new(scope);
        save_store.set_boot_baseline_phase(true);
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
            _ => {
                let mut store = WebSaveStore::new(scope);
                store.set_boot_baseline_phase(true);
                store
            }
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
            live_keys_down: [0; 4],
            latched_keys_down: [0; 4],
            live_pointer: PointerState::default(),
            latched_pointer_buttons: 0,
            latched_pointer_press: None,
            gamepad_dpad_mask: 0,
            live_gamepad_dpad_mask: 0,
            latched_gamepad_dpad_mask: 0,
            live_pad_buttons: 0,
            latched_pad_buttons: 0,
            button_hold_ticks: [0; 3],
            dir_hold_ticks: 0,
            last_held_dir: 0,
            paused: false,
            exit_requested: false,
            viewport: [640, 480],
            render_scale: 1,
            frames: 0,
            has_rendered_frame: false,
            last_active_map_id: None,
            last_scene: RenderScene::new(640, 480),
            captured_scenes: BTreeMap::new(),
            captured_map_scenes: BTreeMap::new(),
            gpu_text_textures: BTreeMap::new(),
            gpu_video_textures: BTreeMap::new(),
            animated_text_steps: BTreeMap::new(),
            last_logic_us: 0,
            last_draw_us: 0,
            se_pcm_cache: BoundedByteLru::new(DEFAULT_AUDIO_CACHE_BYTES),
            encoded_audio_cache: BoundedByteLru::new(DEFAULT_ENCODED_AUDIO_CACHE_BYTES),
            tracked_voices: HashMap::new(),
            active_midi_voice_id: None,
            soundfont_loaded: false,
            pending_midi: None,
            legacy_group_volumes: [1.0, 1.0, 1.0],
            pinned_font_slots: BTreeSet::new(),
            runtime_font_slot_overrides: std::array::from_fn(|_| None),
            fallback_font_registered: false,
            glyph_fallback_needed: false,
            vfs_fonts_autoloaded: false,
            vfs_autoloaded_font_faces: 0,
            next_dialog_id: 1,
            pending_text_input: None,
            active_text_input_dialog_id: None,
            completed_text_inputs: VecDeque::new(),
            pending_video_commands: VecDeque::new(),
            pending_stuck_reports: VecDeque::new(),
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

    /// Drain pending host video playback commands emitted by [`WolfEngine`].
    pub fn drain_video_commands(&mut self) -> Vec<VideoCommand> {
        self.pending_video_commands.drain(..).collect()
    }

    /// Drain pending `#56` stuck/soft-lock diagnostic reports generated since the last poll.
    pub fn drain_stuck_reports(&mut self) -> Vec<wolf_core::stuck::StuckReport> {
        self.pending_stuck_reports.drain(..).collect()
    }

    /// Read raw file bytes from the mounted VFS (used by the browser Worker to feed `<video>` blobs).
    pub fn read_vfs_bytes(&self, path: &str) -> Result<Vec<u8>, WebHostError> {
        self.assets.read_vfs_bytes(path)
    }

    /// Upload a freshly decoded RGBA8 video frame for `picture_id` and update its logical dimensions.
    ///
    /// Returns `Ok(true)` if the frame was accepted, or `Ok(false)` if `picture_id` is no longer an
    /// active video picture (stale in-flight frame from the browser main thread).
    pub fn upload_video_frame(
        &mut self,
        picture_id: i32,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<bool, WebHostError> {
        if width == 0 || height == 0 {
            return Ok(false);
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| {
                WebHostError::Host(HostError::InvalidArgument(
                    "video frame dimensions overflow".into(),
                ))
            })?;
        if rgba.len() != expected {
            return Err(WebHostError::Host(HostError::InvalidArgument(format!(
                "video frame RGBA length {} != {} ({width}x{height}x4)",
                rgba.len(),
                expected
            ))));
        }
        let Some(frame_index) = self
            .engine
            .as_mut()
            .and_then(|engine| engine.update_video_frame(picture_id, [width, height]))
        else {
            return Ok(false);
        };
        self.renderer.upload_rgba_texture(
            TextureRef::Video {
                picture_id,
                frame_index,
            },
            width,
            height,
            rgba,
        )?;
        if self.renderer.backend_kind() != RenderBackendKind::Software2d {
            self.gpu_video_textures.insert(
                picture_id,
                SoftwareTexture {
                    width,
                    height,
                    rgba: rgba.to_vec(),
                },
            );
        }
        Ok(true)
    }

    /// Record a non-fatal structured diagnostic when the browser `<video>` decoder fails to decode
    /// a video container/codec (e.g., unsupported `.wmv` or `.avi`).
    pub fn report_video_error(&mut self, picture_id: i32, code: &str, detail: &str) {
        self.push_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Warning,
            if code.is_empty() {
                "UNSUPPORTED_VIDEO_CODEC".to_owned()
            } else {
                code.to_owned()
            },
            detail.to_owned(),
            Some(format!("video_picture:{picture_id}")),
        ));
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

    /// Return `true` if the mounted VFS contains `BasicData/Game.dat` or a parseable 1.x root `Game.dat`.
    #[inline]
    pub fn has_game_dat(&self) -> bool {
        if self.assets.exists("BasicData/Game.dat") {
            return true;
        }
        if !self.assets.exists("Game.dat") {
            return false;
        }
        self.assets
            .vfs()
            .and_then(|vfs| vfs.read_bytes("Game.dat").ok())
            .and_then(|raw| {
                wolf_vfs::unprotect_basic_data(&raw, wolf_vfs::BasicDataKind::GameDat).ok()
            })
            .and_then(|bytes| {
                wolf_data::parse_game(&bytes, &wolf_data::ParseOptions::default()).ok()
            })
            .is_some()
    }

    /// Return `true` if the mounted VFS lacks a parseable `Game.dat` and contains alpha/pre-2.0
    /// WOLF RPG Editor markers (unparseable root `Game.dat` or `BasicData/SysDataBaseBasic.dat`).
    #[inline]
    pub fn has_legacy_alpha_layout(&self) -> bool {
        !self.has_game_dat()
            && (self.assets.exists("Game.dat")
                || self.assets.exists("BasicData/SysDataBaseBasic.dat")
                || self.assets.exists("BasicData/SysDataBaseBasic.project"))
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

    /// Return `true` when the OS mouse cursor should be shown over the canvas (`Sys[74] != 0`).
    #[inline]
    pub fn cursor_visible(&self) -> bool {
        self.last_scene.cursor_visible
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

    /// Internal HiDPI backing framebuffer scale factor (`1` or `2`).
    #[inline]
    pub fn render_scale(&self) -> u32 {
        self.render_scale
    }

    /// Target host tick rate from `Game.dat cfg[4]` (`15..=60`, default `60`).
    #[inline]
    pub fn target_fps(&self) -> u32 {
        self.engine.as_ref().map_or(60, WolfEngine::target_fps)
    }

    /// Physical backing framebuffer dimensions `[width, height]` (`viewport * render_scale`).
    #[inline]
    pub fn backing_viewport(&self) -> [u32; 2] {
        let scale = self.render_scale.clamp(1, 4);
        [
            self.viewport[0].max(1).saturating_mul(scale),
            self.viewport[1].max(1).saturating_mul(scale),
        ]
    }

    /// Total frames presented so far.
    #[inline]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Most recently measured `(logic_us, draw_us)` frame processing timings in microseconds.
    #[inline]
    pub fn last_frame_timings_us(&self) -> (i32, i32) {
        (self.last_logic_us, self.last_draw_us)
    }

    /// Explicitly update previous-frame `(logic_us, draw_us)` timings on the booted [`WolfEngine`]
    /// (`124 0x3000 sel 34/35`).
    pub fn set_prev_frame_timings_us(&mut self, logic_us: i32, draw_us: i32) {
        let l = logic_us.max(0);
        let d = draw_us.max(0);
        self.last_logic_us = l;
        self.last_draw_us = d;
        if let Some(engine) = self.engine.as_mut() {
            engine.set_prev_frame_timings_us(l, d);
        }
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

    /// Return `true` when the game has requested MIDI playback and no SoundFont2 bank is loaded yet.
    #[inline]
    pub fn needs_soundfont(&self) -> bool {
        !self.soundfont_loaded && self.pending_midi.is_some()
    }

    /// Return `true` once a SoundFont2 bank has been attached to the MIDI synthesizer.
    #[inline]
    pub fn is_soundfont_loaded(&self) -> bool {
        self.soundfont_loaded
    }

    /// Attach a `RustySynthMidi` SoundFont2 backend (or fallback `NullMidiSynth` when `None`).
    ///
    /// When a MIDI track was queued before the SoundFont arrived (lazy load), immediately starts
    /// playback on the newly attached synthesizer with the latest tracked gain, pan, and tempo.
    pub fn configure_soundfont(&mut self, sf2_bytes: Option<&[u8]>) -> Result<(), WebHostError> {
        let synth = RustySynthMidi::from_optional_sf2(sf2_bytes, self.mixer.sample_rate())?;
        self.mixer.set_midi_synth(Some(synth));
        self.soundfont_loaded = sf2_bytes.is_some();
        if self.soundfont_loaded {
            if let Some(pending) = self.pending_midi.take() {
                if let Some(midi) = self.mixer.midi_synth_mut() {
                    midi.load_smf(&pending.smf_bytes, pending.looping)?;
                    midi.set_gain(pending.gain);
                    midi.set_pan(pending.pan);
                    midi.set_tempo_scale(pending.tempo_scale);
                }
                self.active_midi_voice_id = pending.voice_id;
            }
        } else {
            self.active_midi_voice_id = None;
            self.pending_midi = None;
        }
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
        self.render_scale = 1;
        self.runtime_font_slot_overrides = std::array::from_fn(|_| None);
        self.glyph_fallback_needed = false;
        self.vfs_fonts_autoloaded = false;
        self.vfs_autoloaded_font_faces = 0;
        self.exit_requested = false;
        self.last_active_map_id = None;
        self.se_pcm_cache.clear();
        self.encoded_audio_cache.clear();
        self.tracked_voices.clear();
        self.active_midi_voice_id = None;
        self.pending_midi = None;
        self.mixer.stop_all();
        self.renderer.reset_captures();
        self.captured_scenes.clear();
        self.captured_map_scenes.clear();
        self.gpu_text_textures.clear();
        self.animated_text_steps.clear();
        self.assets.set_pixel_surface(None, 1);
        self.has_rendered_frame = false;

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
        let render_scale = engine.render_scale.clamp(1, 4);
        let title = engine.game_identity.clone();
        let active_map_id = engine.scene.as_ref().map(|s| s.map_id);
        self.viewport = viewport;
        self.render_scale = render_scale;
        self.last_active_map_id = active_map_id;
        let mut initial_scene = RenderScene::new(viewport[0], viewport[1]);
        initial_scene.render_scale = render_scale;
        self.last_scene = initial_scene;
        self.renderer.reset_captures();
        self.captured_scenes.clear();
        self.captured_map_scenes.clear();
        self.gpu_text_textures.clear();
        self.animated_text_steps.clear();
        self.assets.set_pixel_surface(None, render_scale);
        self.has_rendered_frame = false;
        self.exit_requested = false;
        self.glyph_fallback_needed = false;
        self.runtime_font_slot_overrides = std::array::from_fn(|_| None);
        self.engine = Some(engine);
        self.sync_runtime_font_slots();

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

        if self.input.pad_connected {
            self.recompute_logical_input();
        }
        self.prepare_input_repeat_for_tick();
        if self.engine.is_none() {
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
        }

        let logic_clock = FrameClock::now();
        self.sync_runtime_font_slots();
        let text_answer = self.completed_text_inputs.pop_front();
        if text_answer.is_some() {
            self.active_text_input_dialog_id = None;
        }
        let input = self.input;
        let (mode, tick_out, active_text_input) = {
            let engine = self.engine.as_mut().expect("checked engine presence above");
            if let Some(ans) = text_answer {
                engine.submit_text_input(ans.text);
            }
            let mode = engine.config.execution_mode;
            let render_scale = engine.render_scale.clamp(1, 4);
            let mut font_metrics = FontBankTextMetrics {
                font_bank: &mut self.font_bank,
                render_scale,
                glyph_fallback_needed: (!self.fallback_font_registered)
                    .then_some(&mut self.glyph_fallback_needed),
            };
            let mut tick_assets = TickAssetHost {
                assets: &mut self.assets,
                has_rendered_frame: self.has_rendered_frame,
                last_scene: &self.last_scene,
                captured_scenes: &self.captured_scenes,
                captured_map_scenes: &self.captured_map_scenes,
                gpu_text_textures: &self.gpu_text_textures,
                gpu_video_textures: &self.gpu_video_textures,
                lazy_surface: RefCell::new(None),
            };
            let tick_out = engine.step_tick_with_metrics(
                &input,
                &mut tick_assets,
                &mut self.save_store,
                Some(&mut font_metrics),
            )?;
            let active_text_input = engine.active_text_input();
            (mode, tick_out, active_text_input)
        };
        if let Some(req) = active_text_input {
            if self.active_text_input_dialog_id.is_none() {
                let dialog = self.request_text_input(
                    "",
                    req.current,
                    Some(req.max_chars.min(u32::MAX as usize) as u32),
                    false,
                );
                self.active_text_input_dialog_id = Some(dialog.id);
            }
        } else {
            self.active_text_input_dialog_id = None;
        }
        self.end_input_tick();
        self.sync_runtime_font_slots();

        let diagnostic_count = tick_out.diagnostics.len();
        for diag in tick_out.diagnostics {
            self.push_diagnostic(diag);
        }
        if let Some(stuck) = tick_out.stuck_report {
            if self.pending_stuck_reports.len() >= 16 {
                self.pending_stuck_reports.pop_front();
            }
            self.pending_stuck_reports.push_back(stuck);
        }

        // Defer GPU video texture eviction until AFTER `render_scene_with_mode` completes so a
        // same-tick `op=150 Erase(video_pic)` + `op=150 Show("<SCREENSHOT>")` transition (e.g.
        // ChronoDomino Stage 1 battle entry) still has `last_scene`'s video frame resident when
        // `materialize_offscreen_scene(&self.last_scene)` snapshots the prior frame.
        let mut closed_video_ids: BTreeSet<i32> = BTreeSet::new();
        for cmd in tick_out.video_commands {
            match &cmd {
                VideoCommand::Close { picture_id } => {
                    closed_video_ids.insert(*picture_id);
                }
                VideoCommand::Open { picture_id, .. } => {
                    closed_video_ids.remove(picture_id);
                }
                _ => {}
            }
            self.pending_video_commands.push_back(cmd);
        }

        let audio_command_count = tick_out.audio_commands.len();
        if !tick_out.exit_requested && !tick_out.return_to_title_requested {
            for cmd in &tick_out.audio_commands {
                if let Err(err) = self.apply_audio_command(cmd) {
                    match mode {
                        ExecutionMode::Strict => return Err(err),
                        ExecutionMode::Compat => self.push_diagnostic(Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "audio_command_failed",
                            err.to_string(),
                            None,
                        )),
                    }
                }
            }
        }

        if tick_out.exit_requested {
            self.exit_requested = true;
            self.release_all_input();
            self.pending_text_input = None;
            self.active_text_input_dialog_id = None;
            self.completed_text_inputs.clear();
            self.active_midi_voice_id = None;
            self.pending_midi = None;
            self.tracked_voices.clear();
            self.mixer.stop_all();
        } else if tick_out.return_to_title_requested {
            self.release_all_input();
            self.pending_text_input = None;
            self.active_text_input_dialog_id = None;
            self.completed_text_inputs.clear();
            self.active_midi_voice_id = None;
            self.pending_midi = None;
            self.tracked_voices.clear();
            self.mixer.stop_all();
            self.renderer.reset_captures();
            for pid in closed_video_ids {
                self.renderer.remove_video_texture(pid);
            }
            self.captured_scenes.clear();
            self.captured_map_scenes.clear();
            self.gpu_text_textures.clear();
            self.gpu_video_textures.clear();
            self.animated_text_steps.clear();
            self.assets.set_pixel_surface(None, 1);
            self.has_rendered_frame = false;
            if let Some(engine) = self.engine.as_mut() {
                engine.reset_to_title(&mut self.assets, &mut self.save_store)?;
                self.viewport = engine.viewport;
                self.render_scale = engine.render_scale.clamp(1, 4);
                self.last_active_map_id = engine.scene.as_ref().map(|s| s.map_id);
                let mut reset_scene = RenderScene::new(self.viewport[0], self.viewport[1]);
                reset_scene.render_scale = self.render_scale;
                self.last_scene = reset_scene;
            }
            self.sync_runtime_font_slots();
            return Ok(StepSummary {
                frames: self.frames,
                viewport: self.viewport,
                exit_requested: false,
                active_map_id: self.last_active_map_id,
                quad_count: 0,
                text_overlay_count: 0,
                audio_command_count,
                diagnostic_count,
            });
        }

        let logic_us = logic_clock.elapsed_us();
        self.last_active_map_id = tick_out.active_map_id;
        let quad_count = tick_out.render_scene.quads.len();
        let text_overlay_count = tick_out.render_scene.text_overlays.len();

        let draw_clock = FrameClock::now();
        self.render_scene_with_mode(tick_out.render_scene, mode)?;
        if !closed_video_ids.is_empty() {
            self.evict_closed_video_textures(&closed_video_ids);
        }
        let draw_us = draw_clock.elapsed_us();
        self.set_prev_frame_timings_us(logic_us, draw_us);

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

    /// Evicts renderer video textures for closed video pictures after frame capture completes,
    /// retaining CPU shadow copies still referenced by frozen `<SCREENSHOT>` / `<MAP_SCREENSHOT>`
    /// scenes so subsequent software save-thumbnail renders still have those frames.
    fn evict_closed_video_textures(&mut self, closed_video_ids: &BTreeSet<i32>) {
        for &pid in closed_video_ids {
            self.renderer.remove_video_texture(pid);
        }
        if !self.gpu_video_textures.is_empty() {
            let mut retained_video_ids: BTreeSet<i32> = BTreeSet::new();
            for prev in self
                .captured_scenes
                .values()
                .chain(self.captured_map_scenes.values())
            {
                for q in &prev.quads {
                    if let TextureRef::Video { picture_id, .. } = q.texture {
                        retained_video_ids.insert(picture_id);
                    }
                }
            }
            for pid in closed_video_ids {
                if !retained_video_ids.contains(pid) {
                    self.gpu_video_textures.remove(pid);
                }
            }
        }
    }

    /// Returns the number of loaded font faces in [`FontBank`].
    pub fn font_face_count(&self) -> usize {
        self.font_bank.face_count()
    }

    /// Returns `true` when the host fallback font (`font.ttf`) should be fetched and registered:
    /// either zero font faces are loaded at all, or a text measurement/rasterization lookup missed
    /// all currently registered font faces and no host fallback font has been registered yet.
    #[inline]
    pub fn needs_fallback_font(&self) -> bool {
        !self.fallback_font_registered
            && (self.font_bank.face_count() == 0 || self.glyph_fallback_needed)
    }

    /// Returns `true` once a host fallback font (`register_font_bytes(bytes, None)`) has been
    /// registered.
    #[inline]
    pub fn is_fallback_font_registered(&self) -> bool {
        self.fallback_font_registered
    }

    /// Register a `.ttf`, `.otf`, `.ttc`, or encrypted `.wolfx` font into [`FontBank`].
    ///
    /// Automatically decrypts `WOLFX` font containers via `wolf_vfs::decrypt_wolfx` before
    /// loading all faces into `FontBank`. When `slot` is `Some(slot_idx)`, binds the first
    /// loaded face to `slot_idx` and pins that slot so `Game.dat` auto-binding does not override
    /// an explicit host/overlay font; all loaded faces are appended to the glyph fallback chain.
    ///
    /// Passing `slot = None` marks the host fallback font as registered and clears cached text
    /// textures and glyph bitmaps so any previously missing glyphs re-rasterize cleanly on the
    /// next rendered frame.
    pub fn register_font_bytes(
        &mut self,
        bytes: Vec<u8>,
        slot: Option<usize>,
    ) -> Result<Vec<FontId>, WebHostError> {
        self.register_font_bytes_internal(bytes, slot, slot.is_none())
    }

    fn register_font_bytes_internal(
        &mut self,
        bytes: Vec<u8>,
        slot: Option<usize>,
        is_host_fallback: bool,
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
        if !ids.is_empty() {
            if is_host_fallback {
                self.fallback_font_registered = true;
                self.glyph_fallback_needed = false;
            }
            // Invalidate cached glyph coverages and rasterized DynamicText textures so dynamic
            // post-boot font arrivals immediately re-render previously missing glyphs cleanly.
            self.font_bank.clear_cache();
            self.gpu_text_textures.clear();
            self.animated_text_steps.clear();
            self.renderer.invalidate_dynamic_text();

            // Bind any still-unbound Game.dat primary/fallback slots if the newly loaded face
            // matches the exact requested family name (never overriding pinned or bound slots).
            if let Some(engine) = self.engine.as_ref() {
                let primary_name = engine.game_config.font.as_str().trim();
                if !primary_name.is_empty()
                    && !self.pinned_font_slots.contains(&0)
                    && self.font_bank.slot_font(0).is_none()
                    && let Some(id) = self.font_bank.find_family(primary_name)
                {
                    let _ = self.font_bank.bind_slot(0, id);
                }
                for (idx, fb) in engine.game_config.fallback_fonts.iter().enumerate() {
                    let fb_slot = idx + 1;
                    let name = fb.as_str().trim();
                    if !name.is_empty()
                        && !self.pinned_font_slots.contains(&fb_slot)
                        && self.font_bank.slot_font(fb_slot).is_none()
                        && let Some(id) = self.font_bank.find_family(name)
                    {
                        let _ = self.font_bank.bind_slot(fb_slot, id);
                    }
                }
            }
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
        if !self.fallback_font_registered
            && !self.glyph_fallback_needed
            && self.font_bank.has_missing_glyphs(text)
        {
            self.glyph_fallback_needed = true;
        }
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

    #[inline]
    fn inline_anime_tick(&self) -> u64 {
        self.engine.as_ref().map_or(self.frames, |e| e.tick_count)
    }

    /// Ensure all `TextureRef::ImagePath` textures, dynamic RGBA images, transition masks,
    /// and `DynamicTextOverlay`s referenced by `scene` are decoded/rasterized and uploaded to
    /// the active renderer.
    pub fn prepare_scene_textures(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        let anime_tick = self.inline_anime_tick();
        let gpu_cache = if self.renderer.backend_kind() != RenderBackendKind::Software2d {
            Some(&mut self.gpu_text_textures)
        } else {
            None
        };
        let glyph_fallback_needed =
            (!self.fallback_font_registered).then_some(&mut self.glyph_fallback_needed);
        populate_scene_textures(
            self.assets.vfs.as_ref(),
            &mut self.font_bank,
            &mut self.assets.image_dim_cache,
            scene,
            &mut self.renderer,
            ExecutionMode::Strict,
            &mut self.diagnostics,
            gpu_cache,
            glyph_fallback_needed,
            anime_tick,
            Some(&mut self.animated_text_steps),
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
        // 1. Freeze full-screen `<SCREENSHOT>` / transition captures BEFORE map captures or
        //    dynamic-image eviction so `last_scene`'s exact prior pixels & resources are intact.
        let screen_capture_ids = collect_scene_capture_ids(&scene);
        if self.has_rendered_frame && !screen_capture_ids.is_empty() {
            let mut need_gpu_offscreen = false;
            for &capture_id in &screen_capture_ids {
                if !self.captured_scenes.contains_key(&capture_id) {
                    need_gpu_offscreen = true;
                    self.captured_scenes
                        .insert(capture_id, self.last_scene.clone());
                    while self.captured_scenes.len() > MAX_RETAINED_CAPTURE_SCENES {
                        let _ = self.captured_scenes.pop_first();
                    }
                }
            }
            if need_gpu_offscreen && self.renderer.needs_offscreen_for_capture() {
                self.renderer
                    .materialize_offscreen_scene(&self.last_scene)?;
            }
            for capture_id in screen_capture_ids {
                self.renderer.capture_screen(capture_id)?;
            }
        }

        // 2. Freeze `<MAP_SCREENSHOT>` (`TextureRef::MapCapture`) snapshots on first sight:
        //    renders `self.last_scene.map_only_clone()` into offscreen and freezes it with ZERO
        //    overhead on normal frames.
        for capture_id in collect_scene_map_capture_ids(&scene) {
            if !self
                .renderer
                .has_texture(&TextureRef::MapCapture { capture_id })
            {
                let map_scene = self.last_scene.map_only_clone();
                self.captured_map_scenes
                    .insert(capture_id, map_scene.clone());
                while self.captured_map_scenes.len() > MAX_RETAINED_CAPTURE_SCENES {
                    let _ = self.captured_map_scenes.pop_first();
                }
                self.renderer.capture_map_scene(capture_id, &map_scene)?;
            }
        }

        // 3. Populate static images, `<XY_IMAGE>` dynamic RGBA textures (evicting stale IDs),
        //    and `DynamicTextOverlay`s (honoring `Sys[125]` `scene.font_weight`).
        let anime_tick = self.inline_anime_tick();
        let is_gpu = self.renderer.backend_kind() != RenderBackendKind::Software2d;
        let gpu_cache = is_gpu.then_some(&mut self.gpu_text_textures);
        let glyph_fallback_needed =
            (!self.fallback_font_registered).then_some(&mut self.glyph_fallback_needed);
        populate_scene_textures(
            self.assets.vfs.as_ref(),
            &mut self.font_bank,
            &mut self.assets.image_dim_cache,
            &scene,
            &mut self.renderer,
            mode,
            &mut self.diagnostics,
            gpu_cache,
            glyph_fallback_needed,
            anime_tick,
            Some(&mut self.animated_text_steps),
        )?;
        if (is_gpu && !self.gpu_text_textures.is_empty()) || !self.animated_text_steps.is_empty() {
            let mut active_text_keys: BTreeSet<(i32, u64)> = scene
                .text_overlays
                .iter()
                .map(|o| (o.picture_id, o.revision))
                .collect();
            for prev in self
                .captured_scenes
                .values()
                .chain(self.captured_map_scenes.values())
            {
                for o in &prev.text_overlays {
                    active_text_keys.insert((o.picture_id, o.revision));
                }
            }
            if is_gpu {
                self.gpu_text_textures
                    .retain(|k, _| active_text_keys.contains(k));
            }
            self.animated_text_steps
                .retain(|k, _| active_text_keys.contains(k));
        }

        self.renderer.render_scene(&scene)?;
        let render_scale = scene.effective_render_scale();
        self.assets
            .set_pixel_surface(self.renderer.last_software_surface_arc(), render_scale);
        self.viewport = scene.viewport;
        self.render_scale = render_scale;
        self.last_scene = scene;
        self.has_rendered_frame = true;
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
                    if self
                        .pending_midi
                        .as_ref()
                        .is_some_and(|p| p.voice_id == Some(*voice_id))
                    {
                        self.pending_midi = None;
                    }
                }
                let raw = self.load_encoded_audio(path)?;
                if is_midi(&raw) {
                    let _ = parse_midi_header(&raw)?;
                    let linear_gain = wolf_gain_to_linear(*gain);
                    let tempo_scale = wolf_pitch_percent_to_ratio(*pitch);
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.load_smf(&raw, *looping)?;
                        midi.set_gain(linear_gain);
                        midi.set_pan(*pan);
                        midi.set_tempo_scale(tempo_scale);
                        self.active_midi_voice_id = Some(*voice_id);
                    }
                    self.pending_midi = if self.soundfont_loaded {
                        None
                    } else {
                        Some(PendingMidiPlayback {
                            voice_id: Some(*voice_id),
                            smf_bytes: raw.to_vec(),
                            looping: *looping,
                            gain: linear_gain,
                            pan: *pan,
                            tempo_scale,
                        })
                    };
                    return Ok(());
                }
                let group = bus_to_group(*bus);
                // `AudioController` premultiplies Sys[100..=102] master volume into `gain`;
                // keep SoftwareMixer group gains at 1.0 to avoid double attenuation.
                let mut params = PlayParams {
                    group,
                    gain: wolf_gain_to_linear(*gain),
                    pan: *pan,
                    pitch: wolf_pitch_percent_to_ratio(*pitch),
                    looping: *looping,
                    ..PlayParams::default()
                };
                let mixer_id = if group == AudioGroup::Se {
                    match self.load_se_clip_or_stream(path, Some(raw))? {
                        LoadedSeAudio::Clip(clip) => {
                            params.start_frame =
                                f64::from(*seek_ms) * f64::from(clip.sample_rate) / 1000.0;
                            if *loop_start_ms > 0 {
                                params.loop_start_frames = Some(
                                    u64::from(*loop_start_ms) * u64::from(clip.sample_rate) / 1000,
                                );
                            }
                            self.mixer.play(clip, params)?
                        }
                        LoadedSeAudio::Stream(stream) => {
                            params.start_frame =
                                f64::from(*seek_ms) * f64::from(stream.sample_rate()) / 1000.0;
                            if *loop_start_ms > 0 {
                                params.loop_start_frames = Some(
                                    u64::from(*loop_start_ms) * u64::from(stream.sample_rate())
                                        / 1000,
                                );
                            }
                            self.mixer.play_stream(*stream, params)?
                        }
                    }
                } else {
                    let stream = AudioStream::open(
                        raw,
                        audio_extension_hint(path),
                        AudioDecodeLimits::default(),
                    )?;
                    params.start_frame =
                        f64::from(*seek_ms) * f64::from(stream.sample_rate()) / 1000.0;
                    if *loop_start_ms > 0 {
                        params.loop_start_frames = Some(
                            u64::from(*loop_start_ms) * u64::from(stream.sample_rate()) / 1000,
                        );
                    }
                    self.mixer.play_stream(stream, params)?
                };
                self.tracked_voices.insert(*voice_id, mixer_id);
            }
            AudioCommand::UpdateVoice {
                voice_id,
                gain,
                pan,
                pitch,
            } => {
                if self.active_midi_voice_id == Some(*voice_id) {
                    let linear_gain = wolf_gain_to_linear(*gain);
                    let tempo_scale = wolf_pitch_percent_to_ratio(*pitch);
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.set_gain(linear_gain);
                        midi.set_pan(*pan);
                        midi.set_tempo_scale(tempo_scale);
                    }
                    if let Some(pending) = self.pending_midi.as_mut()
                        && pending.voice_id == Some(*voice_id)
                    {
                        pending.gain = linear_gain;
                        pending.pan = *pan;
                        pending.tempo_scale = tempo_scale;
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
                    if self
                        .pending_midi
                        .as_ref()
                        .is_some_and(|p| p.voice_id == Some(*voice_id))
                    {
                        self.pending_midi = None;
                    }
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
                self.pending_midi = None;
                let bgm_scale = self.legacy_group_volumes[0];
                let raw = self.load_encoded_audio(path)?;
                if is_midi(&raw) {
                    let _ = parse_midi_header(&raw)?;
                    let linear_gain = ((f32::from(*volume) / 100.0) * bgm_scale).clamp(0.0, 2.0);
                    let tempo_scale = wolf_pitch_percent_to_ratio(u32::from(*pitch));
                    if let Some(midi) = self.mixer.midi_synth_mut() {
                        midi.load_smf(&raw, true)?;
                        midi.set_gain(linear_gain);
                        midi.set_pan(0);
                        midi.set_tempo_scale(tempo_scale);
                    }
                    if !self.soundfont_loaded {
                        self.pending_midi = Some(PendingMidiPlayback {
                            voice_id: None,
                            smf_bytes: raw.to_vec(),
                            looping: true,
                            gain: linear_gain,
                            pan: 0,
                            tempo_scale,
                        });
                    }
                    return Ok(());
                }
                let stream = AudioStream::open(
                    raw,
                    audio_extension_hint(path),
                    AudioDecodeLimits::default(),
                )?;
                let mut params = PlayParams::bgm()
                    .with_gain(((f32::from(*volume) / 100.0) * bgm_scale).clamp(0.0, 2.0))
                    .with_pitch(wolf_pitch_percent_to_ratio(u32::from(*pitch)))
                    .with_fade_in(*fade_frames as f32 / WOLF_FPS);
                if let Some(ms) = loop_start_ms
                    && *ms > 0
                {
                    params.loop_start_frames =
                        Some(u64::from(*ms) * u64::from(stream.sample_rate()) / 1000);
                }
                self.mixer.play_stream(stream, params)?;
            }
            AudioCommand::StopBgm { fade_frames } => {
                self.mixer.fade_group(
                    AudioGroup::Bgm,
                    0.0,
                    *fade_frames as f32 / WOLF_FPS,
                    true,
                )?;
                if let Some(midi) = self.mixer.midi_synth_mut() {
                    midi.stop();
                }
                self.active_midi_voice_id = None;
                self.pending_midi = None;
            }
            AudioCommand::PlayBgs {
                path,
                volume,
                pitch,
                fade_frames,
            } => {
                self.mixer.stop_group(AudioGroup::Bgs);
                let bgs_scale = self.legacy_group_volumes[1];
                let raw = self.load_encoded_audio(path)?;
                let stream = AudioStream::open(
                    raw,
                    audio_extension_hint(path),
                    AudioDecodeLimits::default(),
                )?;
                let params = PlayParams::bgs()
                    .with_gain(((f32::from(*volume) / 100.0) * bgs_scale).clamp(0.0, 2.0))
                    .with_pitch(wolf_pitch_percent_to_ratio(u32::from(*pitch)))
                    .with_fade_in(*fade_frames as f32 / WOLF_FPS);
                self.mixer.play_stream(stream, params)?;
            }
            AudioCommand::StopBgs { fade_frames } => {
                self.mixer.fade_group(
                    AudioGroup::Bgs,
                    0.0,
                    *fade_frames as f32 / WOLF_FPS,
                    true,
                )?;
            }
            AudioCommand::PlaySe {
                path,
                volume,
                pitch,
                channel: _,
            } => {
                let se_scale = self.legacy_group_volumes[2];
                let params = PlayParams::se()
                    .with_gain(((f32::from(*volume) / 100.0) * se_scale).clamp(0.0, 2.0))
                    .with_pitch(wolf_pitch_percent_to_ratio(u32::from(*pitch)));
                match self.load_se_clip_or_stream(path, None)? {
                    LoadedSeAudio::Clip(clip) => {
                        self.mixer.play(clip, params)?;
                    }
                    LoadedSeAudio::Stream(stream) => {
                        self.mixer.play_stream(*stream, params)?;
                    }
                }
            }
            AudioCommand::StopAllSe => {
                self.mixer.stop_group(AudioGroup::Se);
            }
            AudioCommand::Preload { path } => {
                let raw = self.load_encoded_audio(path)?;
                if is_midi(&raw) {
                    let _ = parse_midi_header(&raw)?;
                } else {
                    // Validate stream header and first packet without expanding full-track PCM.
                    let _ = AudioStream::open(
                        raw,
                        audio_extension_hint(path),
                        AudioDecodeLimits::default(),
                    )?;
                }
            }
            AudioCommand::Release { path } => {
                let key = path.to_ascii_lowercase();
                self.se_pcm_cache.remove(&key);
                self.encoded_audio_cache.remove(&key);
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
    ///
    /// Newly pressed keys are latched until consumed by [`Self::end_input_tick`] so sub-frame
    /// key taps (`keydown` + `keyup` within `< 16ms`) are never dropped between 60 Hz ticks.
    pub fn set_key(&mut self, key_index: u8, down: bool) {
        let word = usize::from(key_index / 64);
        let bit = 1u64 << (key_index % 64);
        if down {
            self.save_store.note_user_interaction();
            if (self.live_keys_down[word] & bit) == 0 {
                self.latched_keys_down[word] |= bit;
            }
            self.live_keys_down[word] |= bit;
        } else {
            self.live_keys_down[word] &= !bit;
        }
        self.sync_effective_input();
    }

    /// Update mouse/pointer state in logical viewport coordinates.
    ///
    /// Newly pressed buttons (and their press coordinates) are latched until consumed by
    /// [`Self::end_input_tick`] so fast trackpad taps and quick clicks (`pointerdown` +
    /// `pointerup` within `< 16ms`) are never lost between 60 Hz ticks; wheel deltas accumulate
    /// across sub-frame events until consumed.
    pub fn set_pointer(&mut self, x: f32, y: f32, buttons: u8, wheel_delta: i16, inside: bool) {
        if buttons != 0 {
            self.save_store.note_user_interaction();
        }
        let newly_pressed = buttons & !self.live_pointer.buttons;
        if newly_pressed != 0 {
            self.latched_pointer_buttons |= newly_pressed;
            self.latched_pointer_press = Some(([x, y], inside));
        }
        self.live_pointer = PointerState {
            position: [x, y],
            buttons,
            wheel_delta: self.live_pointer.wheel_delta.saturating_add(wheel_delta),
            inside_viewport: inside,
        };
        self.sync_effective_input();
    }

    /// Update standard-gamepad state (`dpad_mask`: bit0=up, bit1=down, bit2=left, bit3=right;
    /// `pad_buttons`: WOLF gamepad bitmask where `301..=315` occupy bits `4..=18`).
    ///
    /// Keeps keyboard and pointer coordinates completely independent of gamepad polling.
    pub fn set_gamepad(&mut self, connected: bool, dpad_mask: u8, pad_buttons: u32) {
        if connected && ((dpad_mask & 0x0F) != 0 || pad_buttons != 0) {
            self.save_store.note_user_interaction();
        }
        self.input.pad_connected = connected;
        if connected {
            let masked_dpad = dpad_mask & 0x0F;
            self.latched_gamepad_dpad_mask |= masked_dpad & !self.live_gamepad_dpad_mask;
            self.latched_pad_buttons |= pad_buttons & !self.live_pad_buttons;
            self.live_gamepad_dpad_mask = masked_dpad;
            self.live_pad_buttons = pad_buttons;
        } else {
            self.live_gamepad_dpad_mask = 0;
            self.latched_gamepad_dpad_mask = 0;
            self.live_pad_buttons = 0;
            self.latched_pad_buttons = 0;
        }
        self.sync_effective_input();
    }

    /// Clear all held keys, pointer buttons, wheel delta, and gamepad buttons (on pause/blur/dialog/exit).
    pub fn release_all_input(&mut self) {
        self.live_keys_down = [0; 4];
        self.latched_keys_down = [0; 4];
        self.live_pointer.buttons = 0;
        self.live_pointer.wheel_delta = 0;
        self.latched_pointer_buttons = 0;
        self.latched_pointer_press = None;
        self.live_gamepad_dpad_mask = 0;
        self.latched_gamepad_dpad_mask = 0;
        self.live_pad_buttons = 0;
        self.latched_pad_buttons = 0;
        self.input.keys_down = [0; 4];
        self.input.pad_buttons = 0;
        self.gamepad_dpad_mask = 0;
        self.button_hold_ticks = [0; 3];
        self.dir_hold_ticks = 0;
        self.last_held_dir = 0;
        self.input.logical = LogicalInput::default();
        self.input.pointer.buttons = 0;
        self.input.pointer.wheel_delta = 0;
    }

    /// Clear one-shot per-tick input deltas and consumed sub-frame latches after stepping a tick.
    pub fn end_input_tick(&mut self) {
        self.latched_keys_down = [0; 4];
        self.latched_pointer_buttons = 0;
        self.latched_pointer_press = None;
        self.live_pointer.wheel_delta = 0;
        self.latched_gamepad_dpad_mask = 0;
        self.latched_pad_buttons = 0;
        self.sync_effective_input();
        self.input.pointer.wheel_delta = 0;
        self.input.logical.waiting_directions = [0; 8];
        self.input.logical.button_repeat = 0;
    }

    fn sync_effective_input(&mut self) {
        for i in 0..4 {
            self.input.keys_down[i] = self.live_keys_down[i] | self.latched_keys_down[i];
        }
        let effective_buttons = self.live_pointer.buttons | self.latched_pointer_buttons;
        let (position, inside_viewport) = if self.latched_pointer_buttons != 0
            && let Some((click_pos, click_inside)) = self.latched_pointer_press
        {
            (click_pos, click_inside)
        } else {
            (
                self.live_pointer.position,
                self.live_pointer.inside_viewport,
            )
        };
        self.input.pointer = PointerState {
            position,
            buttons: effective_buttons,
            wheel_delta: self.live_pointer.wheel_delta,
            inside_viewport,
        };
        if self.input.pad_connected {
            self.gamepad_dpad_mask = self.live_gamepad_dpad_mask | self.latched_gamepad_dpad_mask;
            self.input.pad_buttons = self.live_pad_buttons | self.latched_pad_buttons;
        } else {
            self.gamepad_dpad_mask = 0;
            self.input.pad_buttons = 0;
        }
        self.recompute_logical_input();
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
        self.save_store.note_user_interaction();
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

    /// Auto-discover and register bundled `.ttf`/`.otf`/`.ttc`/`.wolfx` fonts from the mounted VFS.
    ///
    /// Idempotent per mount (re-calling after fonts were already autoloaded for the current VFS
    /// returns the cached face count without re-reading or duplicating faces). Bundled VFS fonts
    /// do not set `fallback_font_registered`, so missing glyphs (e.g. CJK characters absent from a
    /// bundled Latin-only font) can still trigger lazy host fallback loading.
    pub fn autoload_vfs_fonts(&mut self) -> usize {
        if self.vfs_fonts_autoloaded {
            return self.vfs_autoloaded_font_faces;
        }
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
            match self.register_font_bytes_internal(raw, None, false) {
                Ok(ids) => loaded += ids.len(),
                Err(err) => self.push_diagnostic(Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "font_autoload_skipped",
                    format!("{path}: {err}"),
                    None,
                )),
            }
        }
        self.vfs_fonts_autoloaded = true;
        self.vfs_autoloaded_font_faces = loaded;
        loaded
    }

    /// Synchronize WOLF Pro runtime font overrides (`SysS[62..=65]` + `SysS[67]`) into
    /// [`FontBank`] slots `0..=4`.
    ///
    /// Host-pinned slots (e.g., Retrom's `overlayFont` pinned to slot `0`) are never overwritten.
    /// When the overrides have not changed since the previous tick, this performs zero heap
    /// allocations and zero `FontBank` lookups.
    fn sync_runtime_font_slots(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let overrides = engine.font_slot_overrides_all();
        for (slot, current) in overrides.into_iter().enumerate() {
            if self.runtime_font_slot_overrides[slot].as_deref() == current {
                continue;
            }
            self.runtime_font_slot_overrides[slot] = current.map(str::to_owned);
            if self.pinned_font_slots.contains(&slot) {
                continue;
            }
            let target_family = current.or_else(|| {
                let default_name = if slot == 0 {
                    engine.game_config.font.as_str().trim()
                } else {
                    engine
                        .game_config
                        .fallback_fonts
                        .get(slot - 1)
                        .map_or("", |s| s.as_str().trim())
                };
                (!default_name.is_empty()).then_some(default_name)
            });
            if let Some(family) = target_family
                && let Some(id) = self.font_bank.find_family(family)
            {
                let _ = self.font_bank.bind_slot(slot, id);
            }
        }
    }

    fn push_diagnostic(&mut self, diag: Diagnostic) {
        push_diagnostic_dedup_deque(&mut self.diagnostics, diag, MAX_RETAINED_DIAGNOSTICS);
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
        let mut scratch_diagnostics = VecDeque::new();

        // Replay any transitive `ScreenCapture` and `MapCapture` backdrops captured on prior frames
        // so GPU screenshots preserve frozen `<SCREENSHOT>` and `<MAP_SCREENSHOT>` layers faithfully.
        let mut visited_captures = BTreeSet::new();
        let mut replay_order = Vec::new();
        collect_capture_replay_order(
            &scene,
            &self.captured_scenes,
            &self.captured_map_scenes,
            &mut visited_captures,
            &mut replay_order,
        );
        let upload_cached_videos =
            |sw: &mut crate::renderer::SoftwareTarget,
             s: &RenderScene,
             cache: &BTreeMap<i32, SoftwareTexture>| {
                for quad in &s.quads {
                    if let TextureRef::Video { picture_id, .. } = &quad.texture
                        && !sw.has_texture(&quad.texture)
                        && let Some(tex) = cache.get(picture_id)
                    {
                        let _ = sw.upload_rgba_texture(
                            quad.texture.clone(),
                            tex.width,
                            tex.height,
                            &tex.rgba,
                        );
                    }
                }
            };
        let anime_tick = self.inline_anime_tick();
        for cap_key in replay_order {
            match cap_key {
                CaptureKey::Screen(capture_id) => {
                    if let Some(prev_scene) = self.captured_scenes.get(&capture_id).cloned() {
                        upload_cached_videos(&mut sw, &prev_scene, &self.gpu_video_textures);
                        populate_scene_textures(
                            self.assets.vfs.as_ref(),
                            &mut self.font_bank,
                            &mut self.assets.image_dim_cache,
                            &prev_scene,
                            &mut sw,
                            mode,
                            &mut scratch_diagnostics,
                            None,
                            None,
                            anime_tick,
                            None,
                        )?;
                        sw.render_scene(&prev_scene)?;
                        sw.capture_screen(capture_id)?;
                    }
                }
                CaptureKey::Map(capture_id) => {
                    if let Some(map_scene) = self.captured_map_scenes.get(&capture_id).cloned() {
                        upload_cached_videos(&mut sw, &map_scene, &self.gpu_video_textures);
                        populate_scene_textures(
                            self.assets.vfs.as_ref(),
                            &mut self.font_bank,
                            &mut self.assets.image_dim_cache,
                            &map_scene,
                            &mut sw,
                            mode,
                            &mut scratch_diagnostics,
                            None,
                            None,
                            anime_tick,
                            None,
                        )?;
                        sw.capture_map_scene(capture_id, &map_scene)?;
                    }
                }
            }
        }

        upload_cached_videos(&mut sw, &scene, &self.gpu_video_textures);
        populate_scene_textures(
            self.assets.vfs.as_ref(),
            &mut self.font_bank,
            &mut self.assets.image_dim_cache,
            &scene,
            &mut sw,
            mode,
            &mut scratch_diagnostics,
            None,
            None,
            anime_tick,
            None,
        )?;
        Ok(sw.render_scene(&scene)?.clone())
    }

    /// Current decoded short-SE PCM cache memory usage in bytes.
    #[inline]
    pub fn se_pcm_cache_bytes(&self) -> usize {
        self.se_pcm_cache.total_bytes()
    }

    /// Number of short SE clips currently cached as decoded PCM.
    #[inline]
    pub fn se_pcm_cache_entries(&self) -> usize {
        self.se_pcm_cache.len()
    }

    /// Current compressed encoded-audio cache memory usage in bytes.
    #[inline]
    pub fn encoded_audio_cache_bytes(&self) -> usize {
        self.encoded_audio_cache.total_bytes()
    }

    /// Adjust the maximum decoded short-SE PCM cache budget in bytes, evicting LRU entries if needed.
    pub fn set_max_se_pcm_cache_bytes(&mut self, max_bytes: usize) {
        self.se_pcm_cache.set_max_bytes(max_bytes);
    }

    fn load_encoded_audio(&mut self, path: &str) -> Result<Arc<[u8]>, WebHostError> {
        let key = path.to_ascii_lowercase();
        if let Some(cached) = self.encoded_audio_cache.get(&key) {
            return Ok(Arc::clone(cached));
        }
        let raw = self.assets.read_vfs_bytes(path)?;
        let len = raw.len();
        let arc: Arc<[u8]> = Arc::from(raw);
        self.encoded_audio_cache.insert(key, Arc::clone(&arc), len);
        Ok(arc)
    }

    fn load_se_clip_or_stream(
        &mut self,
        path: &str,
        prefetched: Option<Arc<[u8]>>,
    ) -> Result<LoadedSeAudio, WebHostError> {
        let key = path.to_ascii_lowercase();
        if let Some(cached) = self.se_pcm_cache.get(&key) {
            return Ok(LoadedSeAudio::Clip(Arc::clone(cached)));
        }
        let encoded = match prefetched {
            Some(arc) => arc,
            None => self.load_encoded_audio(path)?,
        };
        let hint_ext = audio_extension_hint(path);
        if encoded.len() <= MAX_CACHED_SE_PCM_BYTES {
            let se_limits = AudioDecodeLimits {
                max_input_bytes: MAX_AUDIO_INPUT_BYTES,
                max_frames: MAX_CACHED_SE_PCM_FRAMES,
            };
            match decode_audio_with_limits(&encoded, hint_ext, se_limits) {
                Ok(clip) => {
                    let clip_bytes = clip.samples.len() * std::mem::size_of::<f32>();
                    let arc = Arc::new(clip);
                    if clip_bytes <= MAX_CACHED_SE_PCM_BYTES {
                        self.se_pcm_cache.insert(key, Arc::clone(&arc), clip_bytes);
                    }
                    return Ok(LoadedSeAudio::Clip(arc));
                }
                Err(MediaError::AudioFrameLimitExceeded { .. }) => {
                    // Long SE / voice clip (> 1 MiB decoded PCM): fall back cleanly to streaming.
                }
                Err(err) => return Err(err.into()),
            }
        }
        let stream = AudioStream::open(encoded, hint_ext, AudioDecodeLimits::default())?;
        Ok(LoadedSeAudio::Stream(Box::new(stream)))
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

        let pov_mask = self.input.pad_pov_dpad();
        let lstick_mask = self.input.pad_lstick_dpad();
        let (pov_enabled, lstick_enabled) = self.engine.as_ref().map_or((true, true), |engine| {
            (
                engine.world.systems.number(134) != 0,
                engine.world.systems.number(135) != 0,
            )
        });
        let effective_pad_dpad = if pov_mask != 0 || lstick_mask != 0 {
            (if pov_enabled { pov_mask } else { 0 })
                | (if lstick_enabled { lstick_mask } else { 0 })
        } else if !pov_enabled && !lstick_enabled {
            0
        } else {
            self.gamepad_dpad_mask
        };

        let k = |code: u8| self.input.is_key_down(code);
        let up = k(DIK_UP) || k(DIK_NUMPAD8) || (effective_pad_dpad & 0x01) != 0;
        let down = k(DIK_DOWN) || k(DIK_NUMPAD2) || (effective_pad_dpad & 0x02) != 0;
        let left = k(DIK_LEFT) || k(DIK_NUMPAD4) || (effective_pad_dpad & 0x04) != 0;
        let right = k(DIK_RIGHT) || k(DIK_NUMPAD6) || (effective_pad_dpad & 0x08) != 0;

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
        let cancel =
            k(DIK_X) || k(DIK_ESCAPE) || k(DIK_BACKSPACE) || self.input.is_pad_button_down(302);
        let sub = k(DIK_C) || k(DIK_LSHIFT) || k(DIK_RSHIFT) || self.input.is_pad_button_down(303);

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
            if up { 8 } else { 0 },
            if down { 2 } else { 0 },
            if left { 4 } else { 0 },
            if right { 6 } else { 0 },
            vert,
            horiz,
        ];
        for (b, hold_ticks) in self.button_hold_ticks.iter_mut().enumerate() {
            if (buttons & (1 << b)) == 0 {
                *hold_ticks = 0;
            }
        }
        let active_dir = if dir8 != 0 { dir8 } else { dir4 };
        if active_dir == 0 {
            self.dir_hold_ticks = 0;
            self.last_held_dir = 0;
        }
        // Keep one-shot wait-mode repeat pulses cleared until `prepare_input_repeat_for_tick`
        // evaluates the hold-repeat cadence on each 60 Hz tick.
        self.input.logical = LogicalInput {
            directions,
            waiting_directions: [0; 8],
            buttons,
            button_repeat: 0,
            repeat_enabled: 0x03,
        };
    }

    /// Advance 60 Hz hold timers and emit one-shot `waiting_directions` / `button_repeat`
    /// pulses only on the configured hold-repeat cadence (not on every held frame).
    fn prepare_input_repeat_for_tick(&mut self) {
        let buttons = self.input.logical.buttons;
        let mut button_repeat = 0u8;
        for (bit, counter) in self.button_hold_ticks.iter_mut().enumerate() {
            let mask = 1u8 << bit;
            if (buttons & mask) != 0 {
                *counter = counter.saturating_add(1);
                if *counter >= REPEAT_INITIAL_DELAY_TICKS
                    && (*counter - REPEAT_INITIAL_DELAY_TICKS).is_multiple_of(REPEAT_INTERVAL_TICKS)
                {
                    button_repeat |= mask;
                }
            } else {
                *counter = 0;
            }
        }

        let directions = self.input.logical.directions;
        let active_dir = if directions[1] != 0 {
            directions[1]
        } else {
            directions[0]
        };
        let waiting_directions = if active_dir != 0 {
            if active_dir != self.last_held_dir {
                self.last_held_dir = active_dir;
                self.dir_hold_ticks = 1;
            } else {
                self.dir_hold_ticks = self.dir_hold_ticks.saturating_add(1);
            }
            if self.dir_hold_ticks >= REPEAT_INITIAL_DELAY_TICKS
                && (self.dir_hold_ticks - REPEAT_INITIAL_DELAY_TICKS)
                    .is_multiple_of(REPEAT_INTERVAL_TICKS)
            {
                directions
            } else {
                [0; 8]
            }
        } else {
            self.last_held_dir = 0;
            self.dir_hold_ticks = 0;
            [0; 8]
        };

        self.input.logical.button_repeat = button_repeat;
        self.input.logical.waiting_directions = waiting_directions;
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

    fn video_dimensions(&mut self, path: &str) -> Result<Option<[u32; 2]>, HostError> {
        self.assets.video_dimensions(path)
    }

    fn list_paths(&self) -> Vec<String> {
        self.assets.list_paths()
    }

    fn decode_image_rgba(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        self.assets.decode_image_rgba(bytes)
    }

    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        self.assets.encode_png_rgba(width, height, rgba)
    }

    fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
        self.assets.audio_duration_ms(path)
    }

    fn screen_pixel_rgb(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        self.assets
            .screen_pixel_rgb(x, y)
            .or_else(|| self.renderer.screen_pixel_rgb(x, y, self.render_scale))
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct FrameClock(std::time::Instant);

#[cfg(not(target_arch = "wasm32"))]
impl FrameClock {
    #[inline]
    fn now() -> Self {
        Self(std::time::Instant::now())
    }

    #[inline]
    fn elapsed_us(&self) -> i32 {
        self.0.elapsed().as_micros().min(i32::MAX as u128) as i32
    }
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn wasm_performance_now_ms() -> f64;
}

#[cfg(target_arch = "wasm32")]
struct FrameClock(f64);

#[cfg(target_arch = "wasm32")]
impl FrameClock {
    #[inline]
    fn now() -> Self {
        Self(wasm_performance_now_ms())
    }

    #[inline]
    fn elapsed_us(&self) -> i32 {
        let delta_ms = (wasm_performance_now_ms() - self.0).max(0.0);
        let us = (delta_ms * 1000.0).round();
        if !us.is_finite() || us <= 0.0 {
            0
        } else if us >= i32::MAX as f64 {
            i32::MAX
        } else {
            us as i32
        }
    }
}

struct TickAssetHost<'a> {
    assets: &'a mut VfsAssetStore,
    has_rendered_frame: bool,
    last_scene: &'a RenderScene,
    captured_scenes: &'a BTreeMap<u64, RenderScene>,
    captured_map_scenes: &'a BTreeMap<u64, RenderScene>,
    gpu_text_textures: &'a BTreeMap<(i32, u64), SoftwareTexture>,
    gpu_video_textures: &'a BTreeMap<i32, SoftwareTexture>,
    lazy_surface: RefCell<Option<Arc<SoftwareSurface>>>,
}

impl TickAssetHost<'_> {
    fn render_lazy_pixel_surface(&self) -> Option<Arc<SoftwareSurface>> {
        let mut sw = crate::renderer::SoftwareTarget::new();
        let vfs = self.assets.vfs();
        let populate_static = |sw: &mut crate::renderer::SoftwareTarget, scene: &RenderScene| {
            let _ = sw.sync_dynamic_images(&scene.dynamic_images);
            for (key, tex) in self.gpu_text_textures {
                let tex_ref = TextureRef::DynamicText {
                    picture_id: key.0,
                    revision: key.1,
                };
                let _ = sw.upload_rgba_texture(tex_ref, tex.width, tex.height, &tex.rgba);
            }
            let mut upload_if_needed = |tex_ref: &TextureRef| match tex_ref {
                TextureRef::ImagePath(path) if !sw.has_texture(tex_ref) => {
                    if let Some(raw) = vfs.and_then(|v| v.read_bytes(path).ok())
                        && let Ok(img) = decode_image(&raw)
                    {
                        let _ = sw.upload_rgba_texture(
                            tex_ref.clone(),
                            img.width,
                            img.height,
                            img.as_bytes(),
                        );
                    } else {
                        let _ = sw.upload_rgba_texture(tex_ref.clone(), 1, 1, &[0, 0, 0, 0]);
                    }
                }
                TextureRef::Video { picture_id, .. } if !sw.has_texture(tex_ref) => {
                    if let Some(tex) = self.gpu_video_textures.get(picture_id) {
                        let _ = sw.upload_rgba_texture(
                            tex_ref.clone(),
                            tex.width,
                            tex.height,
                            &tex.rgba,
                        );
                    } else {
                        let _ = sw.upload_rgba_texture(tex_ref.clone(), 1, 1, &[0, 0, 0, 255]);
                    }
                }
                TextureRef::DynamicText { .. } if !sw.has_texture(tex_ref) => {
                    let _ = sw.upload_rgba_texture(tex_ref.clone(), 1, 1, &[0, 0, 0, 0]);
                }
                _ => {}
            };
            for quad in &scene.quads {
                upload_if_needed(&quad.texture);
            }
            if let Some(tr) = &scene.transition {
                upload_if_needed(&tr.captured);
                if let wolf_core::render_scene::TransitionKind::Mask { texture } = &tr.kind {
                    upload_if_needed(texture);
                }
            }
            for op in &scene.screen_mask_ops {
                if let ScreenMaskOp::AndImage { texture, .. }
                | ScreenMaskOp::OrImage { texture, .. } = op
                {
                    upload_if_needed(texture);
                }
            }
        };

        let mut visited = BTreeSet::new();
        let mut replay_order = Vec::new();
        collect_capture_replay_order(
            self.last_scene,
            self.captured_scenes,
            self.captured_map_scenes,
            &mut visited,
            &mut replay_order,
        );
        for cap_key in replay_order {
            match cap_key {
                CaptureKey::Screen(capture_id) => {
                    if let Some(prev) = self.captured_scenes.get(&capture_id) {
                        populate_static(&mut sw, prev);
                        if sw.render_scene(prev).is_ok() {
                            let _ = sw.capture_screen(capture_id);
                        }
                    }
                }
                CaptureKey::Map(capture_id) => {
                    if let Some(prev) = self.captured_map_scenes.get(&capture_id) {
                        populate_static(&mut sw, prev);
                        let _ = sw.capture_map_scene(capture_id, prev);
                    }
                }
            }
        }
        populate_static(&mut sw, self.last_scene);
        for id in collect_scene_capture_ids(self.last_scene) {
            if !sw.has_texture(&TextureRef::ScreenCapture { capture_id: id }) {
                let _ = sw.capture_screen(id);
            }
        }
        for id in collect_scene_map_capture_ids(self.last_scene) {
            if !sw.has_texture(&TextureRef::MapCapture { capture_id: id }) {
                let _ = sw.upload_rgba_texture(
                    TextureRef::MapCapture { capture_id: id },
                    1,
                    1,
                    &[0, 0, 0, 255],
                );
            }
        }
        sw.render_scene(self.last_scene).ok()?;
        sw.last_surface_arc()
    }
}

impl AssetHost for TickAssetHost<'_> {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.assets.read_bytes(path)
    }

    fn exists(&self, path: &str) -> bool {
        self.assets.exists(path)
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        self.assets.image_dimensions(path)
    }

    fn video_dimensions(&mut self, path: &str) -> Result<Option<[u32; 2]>, HostError> {
        self.assets.video_dimensions(path)
    }

    fn list_paths(&self) -> Vec<String> {
        self.assets.list_paths()
    }

    fn decode_image_rgba(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        self.assets.decode_image_rgba(bytes)
    }

    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        self.assets.encode_png_rgba(width, height, rgba)
    }

    fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
        self.assets.audio_duration_ms(path)
    }

    fn screen_pixel_rgb(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        if self.assets.last_pixel_surface.is_some() {
            return self.assets.screen_pixel_rgb(x, y);
        }
        if !self.has_rendered_frame {
            return None;
        }
        let [vw, vh] = self.last_scene.viewport;
        if x < 0 || y < 0 || x >= vw as i32 || y >= vh as i32 {
            return None;
        }
        let scale = self.last_scene.effective_render_scale();
        let mut slot = self.lazy_surface.borrow_mut();
        if slot.is_none() {
            *slot = self.render_lazy_pixel_surface();
        }
        let surface = slot.as_deref()?;
        sample_surface_pixel_rgb(surface, x, y, scale)
    }
}

struct FontBankTextMetrics<'a> {
    font_bank: &'a mut FontBank,
    render_scale: u32,
    glyph_fallback_needed: Option<&'a mut bool>,
}

impl TextMetricsProvider for FontBankTextMetrics<'_> {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        if self.font_bank.face_count() == 0 {
            if let Some(flag) = self.glyph_fallback_needed.as_deref_mut()
                && self.font_bank.has_missing_glyphs(text)
            {
                *flag = true;
            }
            return Err(HostError::Unsupported("no font registered".into()));
        }
        if let Some(flag) = self.glyph_fallback_needed.as_deref_mut()
            && !*flag
            && self.font_bank.has_missing_glyphs(text)
        {
            *flag = true;
        }
        let size = style.font_size.clamp(2, 999);
        let scale = self.render_scale.clamp(1, 4);
        let scaled_size = size.saturating_mul(scale).clamp(2, 999);
        let effective_scale = scaled_size as f32 / size as f32;
        let selector = FontSelector::Slot(usize::from(style.font_face));
        // Native `GamePro.exe` `0x45989e` + DxLib `FontCacheCharAdd` `0x5336d3`/`0x53224a`:
        // `CreateFontToHandle` receives unscaled `EdgeSize` in backbuffer pixels and adds
        // `2 * EdgeSize` to every glyph's `AddX` advance.
        let edge = style.outline_width.min(wolf_media::MAX_OUTLINE_WIDTH);
        let edge_advance = f32::from(edge) * 2.0;
        let metrics = self
            .font_bank
            .measure_text(text, selector, scaled_size, edge_advance)
            .map_err(|err| HostError::Io(err.to_string()))?;
        let logical_advance = metrics.advance / effective_scale;
        let logical_cell_height = ((metrics.cell_height as f32) / effective_scale)
            .ceil()
            .max(size as f32) as u32;
        Ok(GlyphMetrics {
            width: logical_advance.ceil().max(1.0) as u32,
            height: logical_cell_height,
            advance: logical_advance.round() as i32,
            line_height: size,
        })
    }

    fn measure_inline_image(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
        // Delegate inline image dimension queries to `AssetHost::image_dimensions`.
        Err(HostError::Unsupported("delegate to AssetHost".into()))
    }
}

impl TextMetricsProvider for WebHostBridge {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        let mut metrics = FontBankTextMetrics {
            font_bank: &mut self.font_bank,
            render_scale: self.render_scale,
            glyph_fallback_needed: (!self.fallback_font_registered)
                .then_some(&mut self.glyph_fallback_needed),
        };
        metrics.measure_text(text, style)
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        let spec = wolf_core::rich_text::parse_inline_image_spec(path);
        self.image_dimensions(&spec.path)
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

fn audio_extension_hint(path: &str) -> Option<&'static str> {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let bytes = base.as_bytes();
    let stripped = if bytes.len() > 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".wolfx") {
        &base[..bytes.len() - 6]
    } else {
        base
    };
    if !stripped.contains('.') {
        return None;
    }
    wolf_media::normalize_audio_extension_hint(stripped)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CaptureKey {
    Screen(u64),
    Map(u64),
}

fn collect_scene_capture_ids(scene: &RenderScene) -> Vec<u64> {
    let mut ids = Vec::new();
    let mut push = |tex: &TextureRef| {
        if let TextureRef::ScreenCapture { capture_id } = tex
            && !ids.contains(capture_id)
        {
            ids.push(*capture_id);
        }
    };
    for quad in &scene.quads {
        push(&quad.texture);
    }
    if let Some(transition) = &scene.transition {
        push(&transition.captured);
        if let wolf_core::render_scene::TransitionKind::Mask { texture } = &transition.kind {
            push(texture);
        }
    }
    for op in &scene.screen_mask_ops {
        match op {
            ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } => {
                push(texture);
            }
            ScreenMaskOp::Clear | ScreenMaskOp::Fill => {}
        }
    }
    ids
}

fn collect_scene_map_capture_ids(scene: &RenderScene) -> Vec<u64> {
    let mut ids = Vec::new();
    let mut push = |tex: &TextureRef| {
        if let TextureRef::MapCapture { capture_id } = tex
            && !ids.contains(capture_id)
        {
            ids.push(*capture_id);
        }
    };
    for quad in &scene.quads {
        push(&quad.texture);
    }
    if let Some(transition) = &scene.transition {
        push(&transition.captured);
        if let wolf_core::render_scene::TransitionKind::Mask { texture } = &transition.kind {
            push(texture);
        }
    }
    for op in &scene.screen_mask_ops {
        match op {
            ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } => {
                push(texture);
            }
            ScreenMaskOp::Clear | ScreenMaskOp::Fill => {}
        }
    }
    ids
}

fn collect_capture_replay_order(
    scene: &RenderScene,
    captured_scenes: &BTreeMap<u64, RenderScene>,
    captured_map_scenes: &BTreeMap<u64, RenderScene>,
    visited: &mut BTreeSet<CaptureKey>,
    order: &mut Vec<CaptureKey>,
) {
    for capture_id in collect_scene_capture_ids(scene) {
        let key = CaptureKey::Screen(capture_id);
        if !visited.insert(key) {
            continue;
        }
        if let Some(prev_scene) = captured_scenes.get(&capture_id) {
            collect_capture_replay_order(
                prev_scene,
                captured_scenes,
                captured_map_scenes,
                visited,
                order,
            );
            order.push(key);
        }
    }
    for capture_id in collect_scene_map_capture_ids(scene) {
        let key = CaptureKey::Map(capture_id);
        if !visited.insert(key) {
            continue;
        }
        if let Some(prev_scene) = captured_map_scenes.get(&capture_id) {
            collect_capture_replay_order(
                prev_scene,
                captured_scenes,
                captured_map_scenes,
                visited,
                order,
            );
            order.push(key);
        }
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
    fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError>;
    fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError>;
    fn sync_font_weight(&mut self, font_weight: u8);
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

    fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError> {
        WebRenderer::capture_screen(self, capture_id)
    }

    fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        WebRenderer::sync_dynamic_images(self, dynamic_images)
    }

    fn sync_font_weight(&mut self, font_weight: u8) {
        WebRenderer::sync_font_weight(self, font_weight);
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

    fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError> {
        crate::renderer::SoftwareTarget::capture_screen(self, capture_id)
    }

    fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        crate::renderer::SoftwareTarget::sync_dynamic_images(self, dynamic_images)
    }

    fn sync_font_weight(&mut self, font_weight: u8) {
        crate::renderer::SoftwareTarget::sync_font_weight(self, font_weight);
    }
}

#[allow(clippy::too_many_arguments)]
fn populate_scene_textures<T: TextureUploadTarget>(
    vfs: Option<&WolfVfs>,
    font_bank: &mut FontBank,
    image_dim_cache: &mut HashMap<String, [u32; 2]>,
    scene: &RenderScene,
    target: &mut T,
    mode: ExecutionMode,
    diagnostics: &mut VecDeque<Diagnostic>,
    mut text_cache_out: Option<&mut BTreeMap<(i32, u64), SoftwareTexture>>,
    mut glyph_fallback_needed: Option<&mut bool>,
    anime_tick: u64,
    mut animated_text_steps: Option<&mut BTreeMap<(i32, u64), Vec<u64>>>,
) -> Result<(), WebHostError> {
    target.sync_font_weight(scene.font_weight);
    if let Err(err) = target.sync_dynamic_images(&scene.dynamic_images) {
        match mode {
            ExecutionMode::Strict => return Err(err),
            ExecutionMode::Compat => {
                push_diagnostic_dedup_deque(
                    diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "invalid_dynamic_rgba_image",
                        err.to_string(),
                        None,
                    ),
                    MAX_RETAINED_DIAGNOSTICS,
                );
            }
        }
    }

    let mut missing_paths: Vec<String> = Vec::new();
    let mut capture_ids: Vec<u64> = Vec::new();
    let mut missing_map_captures: Vec<u64> = Vec::new();
    let mut missing_dynamic_rgba: Vec<u64> = Vec::new();
    let mut video_keys: Vec<TextureRef> = Vec::new();
    let mut collect_tex = |tex: &TextureRef| match tex {
        TextureRef::ImagePath(path) => {
            if !target.has_tex(tex) && !missing_paths.iter().any(|p| p == path) {
                missing_paths.push(path.clone());
            }
        }
        TextureRef::ScreenCapture { capture_id } => {
            if !capture_ids.contains(capture_id) {
                capture_ids.push(*capture_id);
            }
        }
        TextureRef::MapCapture { capture_id } => {
            if !target.has_tex(tex) && !missing_map_captures.contains(capture_id) {
                missing_map_captures.push(*capture_id);
            }
        }
        TextureRef::DynamicRgba { image_id } => {
            if !target.has_tex(tex) && !missing_dynamic_rgba.contains(image_id) {
                missing_dynamic_rgba.push(*image_id);
            }
        }
        TextureRef::Video { .. } => {
            if !target.has_tex(tex) && !video_keys.contains(tex) {
                video_keys.push(tex.clone());
            }
        }
        TextureRef::SolidWhite | TextureRef::Gradient(_) | TextureRef::DynamicText { .. } => {}
    };

    for quad in &scene.quads {
        collect_tex(&quad.texture);
    }
    if let Some(transition) = &scene.transition {
        collect_tex(&transition.captured);
        if let wolf_core::render_scene::TransitionKind::Mask { texture } = &transition.kind {
            collect_tex(texture);
        }
    }
    for op in &scene.screen_mask_ops {
        match op {
            ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } => {
                collect_tex(texture);
            }
            ScreenMaskOp::Clear | ScreenMaskOp::Fill => {}
        }
    }

    for capture_id in capture_ids {
        target.capture_screen(capture_id)?;
    }

    for capture_id in missing_map_captures {
        target.upload_tex(TextureRef::MapCapture { capture_id }, 1, 1, &[0, 0, 0, 255])?;
    }

    for image_id in missing_dynamic_rgba {
        match mode {
            ExecutionMode::Strict => {
                return Err(WebHostError::Render(
                    wolf_render::RenderError::MissingTexture(format!(
                        "DynamicRgba {{ image_id: {image_id} }}"
                    )),
                ));
            }
            ExecutionMode::Compat => {
                push_diagnostic_dedup_deque(
                    diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "missing_dynamic_rgba_image",
                        format!("missing DynamicRgba image_id={image_id}"),
                        None,
                    ),
                    MAX_RETAINED_DIAGNOSTICS,
                );
                target.upload_tex(TextureRef::DynamicRgba { image_id }, 1, 1, &[0, 0, 0, 0])?;
            }
        }
    }

    for video_key in video_keys {
        target.upload_tex(video_key, 1, 1, &[0, 0, 0, 255])?;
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
                    push_diagnostic_dedup_deque(
                        diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "missing_or_invalid_texture",
                            format!("{path}: {err}"),
                            None,
                        ),
                        MAX_RETAINED_DIAGNOSTICS,
                    );
                    target.upload_tex(TextureRef::ImagePath(path), 1, 1, &[0, 0, 0, 0])?;
                }
            },
        }
    }

    // Rasterize structured `DynamicTextOverlay` entries (both `150` variant-2 text pictures and
    // built-in `101`/`102` overlays) with real `FontBank` spans, colors, outlines, `Sys[125]`
    // font weight, and inline images.
    let render_scale = scene.effective_render_scale();
    let font_weight = scene.font_weight;
    for overlay in &scene.text_overlays {
        let key = TextureRef::DynamicText {
            picture_id: overlay.picture_id,
            revision: overlay.revision,
        };
        let overlay_key = (overlay.picture_id, overlay.revision);
        let anime_steps = collect_overlay_anime_steps(overlay, anime_tick);
        if target.has_tex(&key) {
            match (&anime_steps, animated_text_steps.as_deref()) {
                (None, _) => continue,
                (Some(steps), Some(cache)) if cache.get(&overlay_key) == Some(steps) => continue,
                _ => {}
            }
        }
        let img = rasterize_dynamic_text_overlay(
            overlay,
            vfs,
            font_bank,
            render_scale,
            font_weight,
            mode,
            diagnostics,
            glyph_fallback_needed.as_deref_mut(),
            anime_tick,
        )?;
        target.upload_tex(key, img.width, img.height, img.as_bytes())?;
        if let (Some(steps), Some(cache)) = (anime_steps, animated_text_steps.as_deref_mut()) {
            cache.insert(overlay_key, steps);
        }
        if let Some(cache) = text_cache_out.as_deref_mut()
            && let Ok(tex) = SoftwareTexture::new(img.width, img.height, img.pixels)
        {
            cache.insert(overlay_key, tex);
        }
    }

    Ok(())
}

/// Returns `Some(steps)` when `overlay` contains one or more animated `<ANIME/...>` inline images,
/// collecting each run's `animation_step(tick)` bucket; returns `None` (zero allocations) for
/// static overlays so normal text caches skip re-rasterization on every tick.
fn collect_overlay_anime_steps(overlay: &DynamicTextOverlay, tick: u64) -> Option<Vec<u64>> {
    let mut steps: Option<Vec<u64>> = None;
    for run in &overlay.runs {
        if let DynamicTextRunKind::InlineImage { path } = &run.kind
            && path.starts_with('<')
        {
            let spec = wolf_core::rich_text::parse_inline_image_spec(path);
            if let Some(step) = spec.animation_step(tick) {
                steps.get_or_insert_with(Vec::new).push(step);
            }
        }
    }
    steps
}

fn crop_rgba_subrect(img: RgbaImage, rect: [u32; 4]) -> Result<Option<RgbaImage>, WebHostError> {
    let [sx, sy, sw, sh] = rect;
    if sw == 0 || sh == 0 {
        return Ok(None);
    }
    if sx == 0 && sy == 0 && sw == img.width && sh == img.height {
        return Ok(Some(img));
    }
    let src_w = img.width as usize;
    let dst_w = sw as usize;
    let dst_h = sh as usize;
    let row_bytes = dst_w.saturating_mul(4);
    let mut cropped = vec![0u8; row_bytes.saturating_mul(dst_h)];
    let src_bytes = img.as_bytes();
    for row in 0..dst_h {
        let src_off = ((sy as usize + row) * src_w + sx as usize) * 4;
        let dst_off = row * row_bytes;
        if let Some(slice) = src_bytes.get(src_off..src_off + row_bytes) {
            cropped[dst_off..dst_off + row_bytes].copy_from_slice(slice);
        }
    }
    Ok(Some(RgbaImage::new(sw, sh, cropped)?))
}

#[allow(clippy::too_many_arguments)]
fn rasterize_dynamic_text_overlay(
    overlay: &DynamicTextOverlay,
    vfs: Option<&WolfVfs>,
    font_bank: &mut FontBank,
    render_scale: u32,
    font_weight: u8,
    mode: ExecutionMode,
    diagnostics: &mut VecDeque<Diagnostic>,
    mut glyph_fallback_needed: Option<&mut bool>,
    anime_tick: u64,
) -> Result<RgbaImage, WebHostError> {
    let cw_logical = if overlay.canvas_size[0] > 0 {
        overlay.canvas_size[0]
    } else {
        overlay.rect[2].ceil().max(1.0) as u32
    }
    .clamp(1, 8192);
    let ch_logical = if overlay.canvas_size[1] > 0 {
        overlay.canvas_size[1]
    } else {
        overlay.rect[3].ceil().max(1.0) as u32
    }
    .clamp(1, 8192);

    if overlay.runs.is_empty() && overlay.text.is_empty() {
        return Ok(RgbaImage::blank(1, 1)?);
    }

    // Clamp supersample factor so oversized text pictures stay cleanly within RgbaImage limits.
    let mut scale = render_scale.clamp(1, 4);
    while scale > 1
        && (cw_logical.saturating_mul(scale) > 8192
            || ch_logical.saturating_mul(scale) > 8192
            || u64::from(cw_logical.saturating_mul(scale))
                .saturating_mul(u64::from(ch_logical.saturating_mul(scale)))
                > 16_000_000)
    {
        scale -= 1;
    }
    let scale_i32 = scale as i32;
    let cw = cw_logical.saturating_mul(scale).clamp(1, 8192);
    let ch = ch_logical.saturating_mul(scale).clamp(1, 8192);

    let mut canvas = RgbaImage::blank(cw, ch)?;
    if !overlay.runs.is_empty() {
        let mut prepared: Vec<(RgbaImage, i32, i32, u32, u32)> =
            Vec::with_capacity(overlay.runs.len());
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
                    if text.is_empty() {
                        continue;
                    }
                    if let Some(flag) = glyph_fallback_needed.as_deref_mut()
                        && !*flag
                        && font_bank.has_missing_glyphs(text)
                    {
                        *flag = true;
                    }
                    if font_bank.face_count() == 0 {
                        continue;
                    }
                    let scaled_font_size = font_size.saturating_mul(scale).clamp(2, 999);
                    // Native `GamePro.exe` `0x45989e`/`0x45f57c` + DxLib `0x5336d3`:
                    // `EdgeSize` is passed unscaled in backbuffer pixels (NOT multiplied by
                    // `render_scale`), and DxLib adds `2 * EdgeSize` to every glyph's `AddX`.
                    let edge = (*outline_width).min(wolf_media::MAX_OUTLINE_WIDTH);
                    let edge_advance = f32::from(edge) * 2.0;
                    let scaled_spacing = edge_advance - ((*letter_spacing as f32) * (scale as f32));
                    let style = TextStyle::new(scaled_font_size, *color_rgb)
                        .with_outline(edge, *outline_color_rgb)
                        .with_letter_spacing(scaled_spacing)
                        .with_antialias(*antialias)
                        .with_font_weight(font_weight);
                    let selector = FontSelector::Slot(usize::from(*font_slot));
                    let raster = font_bank.rasterize_text(text, selector, style)?;
                    let dst_x = run
                        .x
                        .saturating_mul(scale_i32)
                        .saturating_add(run.backbuffer_offset[0])
                        .saturating_add(raster.offset_x);
                    let dst_y = run
                        .y
                        .saturating_mul(scale_i32)
                        .saturating_add(run.backbuffer_offset[1])
                        .saturating_add(raster.offset_y);
                    let target_w = raster.image.width;
                    let target_h = raster.image.height;
                    min_dst_y = min_dst_y.min(dst_y);
                    prepared.push((raster.image, dst_x, dst_y, target_w, target_h));
                }
                DynamicTextRunKind::InlineImage { path } => {
                    let spec = wolf_core::rich_text::parse_inline_image_spec(path);
                    let decoded = vfs
                        .ok_or_else(|| WebHostError::Host(HostError::NotFound(spec.path.clone())))
                        .and_then(|v| Ok(v.read_bytes(&spec.path)?))
                        .and_then(|raw| Ok(decode_image(&raw)?));
                    match decoded {
                        Ok(img) => {
                            let rect = spec.resolve_rect([img.width, img.height], anime_tick);
                            if let Some(sliced) = crop_rgba_subrect(img, rect)? {
                                let dst_x = run.x.saturating_mul(scale_i32);
                                let dst_y = run.y.saturating_mul(scale_i32);
                                let target_w = if run.width > 0 {
                                    run.width
                                } else {
                                    sliced.width
                                }
                                .saturating_mul(scale)
                                .clamp(1, 8192);
                                let target_h = if run.height > 0 {
                                    run.height
                                } else {
                                    sliced.height
                                }
                                .saturating_mul(scale)
                                .clamp(1, 8192);
                                min_dst_y = min_dst_y.min(dst_y);
                                prepared.push((sliced, dst_x, dst_y, target_w, target_h));
                            }
                        }
                        Err(err) => match mode {
                            ExecutionMode::Strict => return Err(err),
                            ExecutionMode::Compat => {
                                push_diagnostic_dedup_deque(
                                    diagnostics,
                                    Diagnostic::new(
                                        DiagnosticSeverity::Warning,
                                        "missing_inline_text_image",
                                        format!("{}: {err}", spec.path),
                                        None,
                                    ),
                                    MAX_RETAINED_DIAGNOSTICS,
                                );
                            }
                        },
                    }
                }
            }
        }
        // Preserve top pixels of overhanging display/accented glyphs uniformly across the overlay
        // so glyphs whose vertical bearing reaches above `y = 0` are never clipped at `dy < 0`.
        let top_shift = (-min_dst_y).max(0);
        for (img, dst_x, dst_y, target_w, target_h) in prepared {
            blit_rgba_over_rect(
                &mut canvas,
                &img,
                dst_x,
                dst_y.saturating_add(top_shift),
                target_w,
                target_h,
            );
        }
        return Ok(canvas);
    }

    // Plain-text fallback when an overlay has `text` populated but no structured `runs`.
    if let Some(flag) = glyph_fallback_needed
        && !*flag
        && font_bank.has_missing_glyphs(&overlay.text)
    {
        *flag = true;
    }
    if font_bank.face_count() == 0 {
        return Ok(canvas);
    }
    let style = TextStyle::new(
        overlay.font_size.saturating_mul(scale).clamp(2, 999),
        [overlay.color[0], overlay.color[1], overlay.color[2]],
    )
    .with_outline((scale as u8).min(9), [0, 0, 0])
    .with_font_weight(font_weight);
    let raster = font_bank.rasterize_text(&overlay.text, FontSelector::Default, style)?;
    blit_rgba_over(
        &mut canvas,
        &raster.image,
        scale_i32.saturating_add(raster.offset_x).max(0),
        scale_i32.saturating_add(raster.offset_y).max(0),
    );
    Ok(canvas)
}

fn blit_rgba_over_rect(
    dst: &mut RgbaImage,
    src: &RgbaImage,
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
) {
    if dst_w == 0 || dst_h == 0 || src.width == 0 || src.height == 0 {
        return;
    }
    if dst_w == src.width && dst_h == src.height {
        blit_rgba_over(dst, src, dst_x, dst_y);
        return;
    }
    let dw = dst.width as i32;
    let dh = dst.height as i32;
    let sw = dst_w.min(i32::MAX as u32) as i32;
    let sh = dst_h.min(i32::MAX as u32) as i32;
    let x_start = (-dst_x).max(0);
    let y_start = (-dst_y).max(0);
    let x_end = sw.min(dw.saturating_sub(dst_x));
    let y_end = sh.min(dh.saturating_sub(dst_y));
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let dst_width = dst.width as usize;
    let src_width = src.width as usize;
    let src_height = src.height as usize;
    let src_w_u64 = u64::from(src.width);
    let src_h_u64 = u64::from(src.height);
    let dst_w_u64 = u64::from(dst_w);
    let dst_h_u64 = u64::from(dst_h);
    let src_bytes = src.as_bytes();
    let dst_bytes = dst.as_bytes_mut();
    for oy in y_start..y_end {
        let dy = (dst_y + oy) as usize;
        let sy = ((oy as u64 * src_h_u64) / dst_h_u64).min((src_height - 1) as u64) as usize;
        let src_row = sy * src_width * 4;
        let dst_row = dy * dst_width * 4;
        for ox in x_start..x_end {
            let sx = ((ox as u64 * src_w_u64) / dst_w_u64).min((src_width - 1) as u64) as usize;
            let sp = src_row + sx * 4;
            let sa = u32::from(src_bytes[sp + 3]);
            if sa == 0 {
                continue;
            }
            let dp = dst_row + ((dst_x + ox) as usize) * 4;
            if sa == 255 || dst_bytes[dp + 3] == 0 {
                dst_bytes[dp..dp + 4].copy_from_slice(&src_bytes[sp..sp + 4]);
                continue;
            }
            let da = u32::from(dst_bytes[dp + 3]);
            let inv_sa = 255 - sa;
            let out_a = sa + (da * inv_sa + 127) / 255;
            if out_a == 0 {
                continue;
            }
            for c in 0..3 {
                let sc = u32::from(src_bytes[sp + c]);
                let dc = u32::from(dst_bytes[dp + c]);
                let num = sc * sa * 255 + dc * da * inv_sa;
                dst_bytes[dp + c] = ((num + out_a * 127) / (out_a * 255)).min(255) as u8;
            }
            dst_bytes[dp + 3] = out_a.min(255) as u8;
        }
    }
}

fn blit_rgba_over(dst: &mut RgbaImage, src: &RgbaImage, dst_x: i32, dst_y: i32) {
    let dw = dst.width as i32;
    let dh = dst.height as i32;
    let sw = src.width as i32;
    let sh = src.height as i32;
    let x_start = (-dst_x).max(0);
    let y_start = (-dst_y).max(0);
    let x_end = sw.min(dw.saturating_sub(dst_x));
    let y_end = sh.min(dh.saturating_sub(dst_y));
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let dst_width = dst.width as usize;
    let src_width = src.width as usize;
    let src_bytes = src.as_bytes();
    let dst_bytes = dst.as_bytes_mut();
    for sy in y_start..y_end {
        let dy = (dst_y + sy) as usize;
        let src_row = (sy as usize) * src_width * 4;
        let dst_row = dy * dst_width * 4;
        for sx in x_start..x_end {
            let sp = src_row + (sx as usize) * 4;
            let sa = u32::from(src_bytes[sp + 3]);
            if sa == 0 {
                continue;
            }
            let dp = dst_row + ((dst_x + sx) as usize) * 4;
            if sa == 255 || dst_bytes[dp + 3] == 0 {
                dst_bytes[dp..dp + 4].copy_from_slice(&src_bytes[sp..sp + 4]);
                continue;
            }
            let da = u32::from(dst_bytes[dp + 3]);
            let inv_sa = 255 - sa;
            let out_a = sa + (da * inv_sa + 127) / 255;
            if out_a == 0 {
                continue;
            }
            for c in 0..3 {
                let sc = u32::from(src_bytes[sp + c]);
                let dc = u32::from(dst_bytes[dp + c]);
                let num = sc * sa * 255 + dc * da * inv_sa;
                dst_bytes[dp + c] = ((num + out_a * 127) / (out_a * 255)).min(255) as u8;
            }
            dst_bytes[dp + 3] = out_a.min(255) as u8;
        }
    }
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
                    (
                        "Data/Picture/hero.png".into(),
                        Arc::new(MemorySource::new(base_png)),
                    ),
                    (
                        "Data/SE/click.wav".into(),
                        Arc::new(MemorySource::new(se_wav)),
                    ),
                    (
                        ".retrom/manifest.json".into(),
                        Arc::new(MemorySource::new(b"{}".to_vec())),
                    ),
                    (
                        "patch_zh/Data/Picture/hero.png".into(),
                        Arc::new(MemorySource::new(patch_png)),
                    ),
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
        assert_eq!(st.logical.directions[2], 8); // selector 3 = Up
        assert_eq!(st.logical.directions[3], 0); // selector 4 = Down
        assert_eq!(st.logical.directions[4], 0); // selector 5 = Left
        assert_eq!(st.logical.directions[5], 6); // selector 6 = Right
        assert_eq!(st.logical.buttons & 1, 1);
        assert!(st.is_pad_button_down(301));
    }

    #[test]
    fn logical_directions_match_native_wolf_selectors_3_to_6_up_down_left_right() {
        let mut bridge = WebHostBridge::new("scope:dir-selectors", 44100).unwrap();

        // DIK ArrowUp (0xC8) -> selector 3 (`directions[2] = 8`)
        bridge.set_key(0xC8, true);
        assert_eq!(bridge.input_state().logical.directions[2..=5], [8, 0, 0, 0]);
        bridge.set_key(0xC8, false);
        bridge.end_input_tick();

        // DIK ArrowDown (0xD0) -> selector 4 (`directions[3] = 2`)
        bridge.set_key(0xD0, true);
        assert_eq!(bridge.input_state().logical.directions[2..=5], [0, 2, 0, 0]);
        bridge.set_key(0xD0, false);
        bridge.end_input_tick();

        // DIK ArrowLeft (0xCB) -> selector 5 (`directions[4] = 4`)
        bridge.set_key(0xCB, true);
        assert_eq!(bridge.input_state().logical.directions[2..=5], [0, 0, 4, 0]);
        bridge.set_key(0xCB, false);
        bridge.end_input_tick();

        // DIK ArrowRight (0xCD) -> selector 6 (`directions[5] = 6`)
        bridge.set_key(0xCD, true);
        assert_eq!(bridge.input_state().logical.directions[2..=5], [0, 0, 0, 6]);
        bridge.set_key(0xCD, false);
        bridge.end_input_tick();
    }

    #[test]
    fn cursor_visible_tracks_render_scene_sys74() {
        let mut bridge = WebHostBridge::new("scope:cursor", 44100).unwrap();
        assert!(bridge.cursor_visible());

        let mut hidden_scene = RenderScene::new(640, 480);
        hidden_scene.cursor_visible = false;
        bridge.render_scene(hidden_scene).unwrap();
        assert!(!bridge.cursor_visible());

        let mut shown_scene = RenderScene::new(640, 480);
        shown_scene.cursor_visible = true;
        bridge.render_scene(shown_scene).unwrap();
        assert!(bridge.cursor_visible());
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

        bridge
            .save_store_mut()
            .write_slot(1, b"save-bytes")
            .unwrap();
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
        bridge
            .register_font_bytes(build_minimal_ttf('A'), Some(0))
            .unwrap();

        let mut scene = RenderScene::new(32, 32);
        scene.text_overlays.push(DynamicTextOverlay::plain(
            100_050,
            7,
            "A",
            [4.0, 4.0, 24.0, 24.0],
            20,
            [255, 255, 0, 255],
        ));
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
            .as_chunks::<4>()
            .0
            .iter()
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
        fn load_smf(
            &mut self,
            smf_bytes: &[u8],
            looping: bool,
        ) -> Result<(), wolf_media::MediaError> {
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
        bridge
            .mixer_mut()
            .set_midi_synth(Some(Box::new(RecordingMidiSynth {
                state: Arc::clone(&spy_state),
            })));

        let smf = make_minimal_smf();
        let wav = make_wav_bytes(22050, &[16384; 64]);
        bridge
            .mount_sources(
                vec![
                    (
                        "Data/BGM/theme.mid".into(),
                        Arc::new(MemorySource::new(smf)),
                    ),
                    (
                        "Data/BGM/theme.wav".into(),
                        Arc::new(MemorySource::new(wav)),
                    ),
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

    #[test]
    fn structured_dynamic_text_overlay_renders_styled_runs_and_inline_images() {
        use wolf_core::render_scene::DynamicTextRun;
        use wolf_core::rich_text::TextAlign;

        let icon_png =
            encode_png(&RgbaImage::new(8, 8, [0, 220, 255, 255].repeat(64)).unwrap()).unwrap();
        let mut bridge = WebHostBridge::new("scope:richtext", 44100).unwrap();
        bridge
            .mount_sources(
                vec![(
                    "Data/Picture/icon.png".into(),
                    Arc::new(MemorySource::new(icon_png)),
                )],
                &[],
            )
            .unwrap();
        bridge
            .register_font_bytes(build_minimal_ttf('A'), Some(0))
            .unwrap();

        let overlay = DynamicTextOverlay {
            picture_id: 500,
            revision: 12,
            text: "A".into(),
            rect: [0.0, 0.0, 48.0, 32.0],
            canvas_size: [48, 32],
            font_size: 20,
            color: [255, 255, 255, 255],
            runs: vec![
                DynamicTextRun {
                    kind: DynamicTextRunKind::Text {
                        text: "A".into(),
                        font_size: 20,
                        font_slot: 0,
                        color_rgb: [255, 80, 40],
                        outline_width: 2,
                        outline_color_rgb: [10, 20, 200],
                        letter_spacing: 0,
                        antialias: true,
                    },
                    x: 2,
                    y: 2,
                    backbuffer_offset: [0, 0],
                    width: 18,
                    height: 24,
                    align: TextAlign::Left,
                },
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "Picture/icon.png".into(),
                    },
                    x: 24,
                    y: 8,
                    backbuffer_offset: [0, 0],
                    width: 8,
                    height: 8,
                    align: TextAlign::Left,
                },
            ],
        };

        let mut scene = RenderScene::new(48, 32);
        scene.text_overlays.push(overlay);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(500),
            texture: TextureRef::DynamicText {
                picture_id: 500,
                revision: 12,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 48.0,
                height: 32.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(scene).unwrap();
        let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
        // Verify styled fill color, outline color, and inline icon pixels all rendered inside 48x32!
        let has_fill = shot
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] > 200 && p[1] < 120 && p[2] < 80);
        let has_outline = shot
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] < 40 && p[2] > 140);
        let icon_px = shot.pixel(28, 12);
        assert!(has_fill, "expected orange-red styled fill pixels");
        assert!(has_outline, "expected blue outline pixels");
        assert_eq!(
            icon_px,
            Some([0, 220, 255, 255]),
            "expected cyan inline image pixel"
        );
    }

    #[test]
    fn logical_input_hold_repeat_pulses_on_cadence_not_every_tick() {
        let mut bridge = WebHostBridge::new("scope:repeat", 44100).unwrap();
        // Hold Confirm (DIK_Z = 0x2C) and Down (DIK_DOWN = 0xD0).
        bridge.set_key(0x2C, true);
        bridge.set_key(0xD0, true);
        assert_eq!(bridge.input_state().logical.button_repeat, 0);
        assert_eq!(bridge.input_state().logical.waiting_directions, [0; 8]);

        let mut btn_pulses = Vec::new();
        let mut dir_pulses = Vec::new();
        for tick in 1..=36u32 {
            bridge.prepare_input_repeat_for_tick();
            let logical = bridge.input_state().logical;
            assert_eq!(logical.buttons & 0x01, 0x01);
            assert_eq!(logical.directions[0], 2);
            if (logical.button_repeat & 0x01) != 0 {
                btn_pulses.push(tick);
            }
            if logical.waiting_directions[0] == 2 {
                dir_pulses.push(tick);
            }
            bridge.end_input_tick();
        }
        // Must NEVER fire every tick; repeats strictly at 24, 30, 36 (initial 24, interval 6).
        assert_eq!(btn_pulses, vec![24, 30, 36]);
        assert_eq!(dir_pulses, vec![24, 30, 36]);

        // Releasing resets hold timers cleanly.
        bridge.set_key(0x2C, false);
        bridge.set_key(0xD0, false);
        bridge.prepare_input_repeat_for_tick();
        assert_eq!(bridge.input_state().logical.button_repeat, 0);
        assert_eq!(bridge.input_state().logical.waiting_directions, [0; 8]);
    }

    fn build_synthetic_sf2() -> Vec<u8> {
        fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + data.len() + (data.len() & 1));
            out.extend_from_slice(id);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if data.len() & 1 == 1 {
                out.push(0);
            }
            out
        }
        fn list(kind: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
            let mut body = kind.to_vec();
            for c in chunks {
                body.extend_from_slice(c);
            }
            chunk(b"LIST", &body)
        }
        fn fixed_name(s: &str) -> [u8; 20] {
            let mut buf = [0u8; 20];
            let n = s.len().min(19);
            buf[..n].copy_from_slice(&s.as_bytes()[..n]);
            buf
        }
        let info = list(
            b"INFO",
            &[
                chunk(b"ifil", &[2, 0, 1, 0]),
                chunk(b"isng", b"EMU8000\0"),
                chunk(b"INAM", b"TestSine\0\0"),
            ],
        );
        let mut smpl_bytes = Vec::with_capacity(1024 * 2);
        for i in 0..1024u32 {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 22050.0;
            let val = (phase.sin() * 24000.0).round() as i16;
            smpl_bytes.extend_from_slice(&val.to_le_bytes());
        }
        let sdta = list(b"sdta", &[chunk(b"smpl", &smpl_bytes)]);
        let mut phdr = Vec::new();
        phdr.extend_from_slice(&fixed_name("TestPiano"));
        phdr.extend_from_slice(&0u16.to_le_bytes());
        phdr.extend_from_slice(&0u16.to_le_bytes());
        phdr.extend_from_slice(&0u16.to_le_bytes());
        phdr.extend_from_slice(&[0u8; 12]);
        phdr.extend_from_slice(&fixed_name("EOP"));
        phdr.extend_from_slice(&0u16.to_le_bytes());
        phdr.extend_from_slice(&0u16.to_le_bytes());
        phdr.extend_from_slice(&1u16.to_le_bytes());
        phdr.extend_from_slice(&[0u8; 12]);
        let mut pbag = Vec::new();
        pbag.extend_from_slice(&0u16.to_le_bytes());
        pbag.extend_from_slice(&0u16.to_le_bytes());
        pbag.extend_from_slice(&1u16.to_le_bytes());
        pbag.extend_from_slice(&0u16.to_le_bytes());
        let pmod = vec![0u8; 10];
        let mut pgen = Vec::new();
        pgen.extend_from_slice(&41u16.to_le_bytes());
        pgen.extend_from_slice(&0u16.to_le_bytes());
        pgen.extend_from_slice(&0u32.to_le_bytes());
        let mut inst = Vec::new();
        inst.extend_from_slice(&fixed_name("SineInst"));
        inst.extend_from_slice(&0u16.to_le_bytes());
        inst.extend_from_slice(&fixed_name("EOI"));
        inst.extend_from_slice(&1u16.to_le_bytes());
        let mut ibag = Vec::new();
        ibag.extend_from_slice(&0u16.to_le_bytes());
        ibag.extend_from_slice(&0u16.to_le_bytes());
        ibag.extend_from_slice(&2u16.to_le_bytes());
        ibag.extend_from_slice(&0u16.to_le_bytes());
        let imod = vec![0u8; 10];
        let mut igen = Vec::new();
        igen.extend_from_slice(&54u16.to_le_bytes());
        igen.extend_from_slice(&1u16.to_le_bytes());
        igen.extend_from_slice(&53u16.to_le_bytes());
        igen.extend_from_slice(&0u16.to_le_bytes());
        igen.extend_from_slice(&0u32.to_le_bytes());
        let mut shdr = Vec::new();
        shdr.extend_from_slice(&fixed_name("Sine440"));
        shdr.extend_from_slice(&0u32.to_le_bytes());
        shdr.extend_from_slice(&1000u32.to_le_bytes());
        shdr.extend_from_slice(&0u32.to_le_bytes());
        shdr.extend_from_slice(&500u32.to_le_bytes());
        shdr.extend_from_slice(&22050u32.to_le_bytes());
        shdr.push(69);
        shdr.push(0);
        shdr.extend_from_slice(&0u16.to_le_bytes());
        shdr.extend_from_slice(&1u16.to_le_bytes());
        shdr.extend_from_slice(&fixed_name("EOS"));
        shdr.extend_from_slice(&[0u8; 26]);
        let pdta = list(
            b"pdta",
            &[
                chunk(b"phdr", &phdr),
                chunk(b"pbag", &pbag),
                chunk(b"pmod", &pmod),
                chunk(b"pgen", &pgen),
                chunk(b"inst", &inst),
                chunk(b"ibag", &ibag),
                chunk(b"imod", &imod),
                chunk(b"igen", &igen),
                chunk(b"shdr", &shdr),
            ],
        );
        let mut sfbk = b"sfbk".to_vec();
        sfbk.extend_from_slice(&info);
        sfbk.extend_from_slice(&sdta);
        sfbk.extend_from_slice(&pdta);
        chunk(b"RIFF", &sfbk)
    }

    fn build_note_smf() -> Vec<u8> {
        let track = [
            0x00, 0xC0, 0x00, // Program Change ch 0 -> 0
            0x00, 0x90, 69, 100, // Note On A4
            0x81, 0x70, 0x80, 69, 0, // Note Off A4
            0x00, 0xFF, 0x2F, 0x00, // End of Track
        ];
        let mut smf = Vec::new();
        smf.extend_from_slice(b"MThd");
        smf.extend_from_slice(&6u32.to_be_bytes());
        smf.extend_from_slice(&0u16.to_be_bytes());
        smf.extend_from_slice(&1u16.to_be_bytes());
        smf.extend_from_slice(&480u16.to_be_bytes());
        smf.extend_from_slice(b"MTrk");
        smf.extend_from_slice(&(track.len() as u32).to_be_bytes());
        smf.extend_from_slice(&track);
        smf
    }

    #[test]
    fn lazy_soundfont_triggers_only_on_midi_and_replays_pending_track() {
        let mut bridge = WebHostBridge::new("scope:lazy-sf2", 22050).unwrap();
        let wav = make_wav_bytes(22050, &[8192; 64]);
        let smf = build_note_smf();
        bridge
            .mount_sources(
                vec![
                    (
                        "Data/BGM/non_midi.wav".into(),
                        Arc::new(MemorySource::new(wav)),
                    ),
                    (
                        "Data/BGM/theme.mid".into(),
                        Arc::new(MemorySource::new(smf)),
                    ),
                ],
                &[],
            )
            .unwrap();

        // Non-MIDI playback must NEVER request SoundFont loading.
        assert!(!bridge.needs_soundfont());
        assert!(!bridge.is_soundfont_loaded());
        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 1,
                bus: AudioBus::Bgm,
                path: "BGM/non_midi.wav".into(),
                gain: 256,
                pan: 0,
                pitch: 100,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: true,
            })
            .unwrap();
        assert!(!bridge.needs_soundfont());
        bridge
            .apply_audio_command(&AudioCommand::StopVoice { voice_id: 1 })
            .unwrap();

        // First MIDI playback queues pending track and flips needs_soundfont() == true.
        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 2,
                bus: AudioBus::Bgm,
                path: "BGM/theme.mid".into(),
                gain: 192,
                pan: -32,
                pitch: 105,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: true,
            })
            .unwrap();
        assert!(bridge.needs_soundfont());

        // Stopping MIDI before SF2 arrives clears pending_midi so it won't resurrect.
        bridge
            .apply_audio_command(&AudioCommand::StopVoice { voice_id: 2 })
            .unwrap();
        assert!(!bridge.needs_soundfont());

        // Restart MIDI, update gain, then lazily load SF2 -> replays immediately with live PCM!
        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 3,
                bus: AudioBus::Bgm,
                path: "BGM/theme.mid".into(),
                gain: 128,
                pan: 0,
                pitch: 100,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: true,
            })
            .unwrap();
        bridge
            .apply_audio_command(&AudioCommand::UpdateVoice {
                voice_id: 3,
                gain: 256,
                pan: 0,
                pitch: 100,
            })
            .unwrap();
        assert!(bridge.needs_soundfont());

        let sf2 = build_synthetic_sf2();
        bridge.configure_soundfont(Some(&sf2)).unwrap();
        assert!(!bridge.needs_soundfont());
        assert!(bridge.is_soundfont_loaded());

        let mut pcm = vec![0.0f32; 1024 * 2];
        bridge.render_audio_f32(&mut pcm);
        let peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            peak > 0.05,
            "expected lazy-loaded SF2 to synthesize pending MIDI, got peak {peak}"
        );
    }

    #[test]
    fn screen_capture_freezes_prior_framebuffer_in_quads_and_transitions_and_resets_on_remount() {
        use wolf_core::render_scene::{
            BlendMode, DrawQuad, QuadGeometry, RenderLayer, TransitionKind, TransitionState, UvRect,
        };

        let mut bridge = WebHostBridge::new("capture-test", 48_000).unwrap();

        // 1. Capture before any frame has rendered uses safe opaque black fallback (zero error).
        let mut pre_frame_scene = RenderScene::new(8, 8);
        pre_frame_scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::ScreenCapture { capture_id: 1 },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(pre_frame_scene).unwrap();
        assert_eq!(
            bridge
                .renderer()
                .last_software_surface()
                .unwrap()
                .pixel(4, 4),
            [0, 0, 0, 255]
        );

        // 2. Render a solid red frame (simulating Title screen prior to map transition).
        let mut red_scene = RenderScene::new(8, 8);
        red_scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(2),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, -255, -255],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(red_scene).unwrap();
        assert_eq!(
            bridge
                .renderer()
                .last_software_surface()
                .unwrap()
                .pixel(4, 4),
            [255, 0, 0, 255]
        );

        // 3. First tick referencing capture_id=2 in BOTH a quad and transition.captured freezes
        //    the prior red framebuffer while the new live scene underneath is solid blue.
        let make_transition_scene = |progress_remaining: i32, total: i32, blue_live: bool| {
            let mut s = RenderScene::new(8, 8);
            s.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(3),
                texture: TextureRef::SolidWhite,
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 8.0,
                    height: 8.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: if blue_live {
                    [-255, -255, 0]
                } else {
                    [-255, 0, -255]
                },
                blend: BlendMode::Normal,
                masked: false,
            });
            s.transition = Some(TransitionState::from_timers(
                TransitionKind::Fade,
                TextureRef::ScreenCapture { capture_id: 2 },
                progress_remaining,
                total,
                false,
            ));
            s
        };
        // Full weight on captured frame (remaining == total): must show frozen RED!
        bridge
            .render_scene(make_transition_scene(10, 10, true))
            .unwrap();
        assert_eq!(
            bridge
                .renderer()
                .last_software_surface()
                .unwrap()
                .pixel(4, 4),
            [255, 0, 0, 255]
        );

        // 4. Render a green live frame (no transition), then reference capture_id=2 in a quad:
        //    capture_id=2 MUST remain frozen RED (never overwritten by intermediate ticks!).
        let mut green_scene = RenderScene::new(8, 8);
        green_scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(4),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [-255, 0, -255],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(green_scene).unwrap();
        assert_eq!(
            bridge
                .renderer()
                .last_software_surface()
                .unwrap()
                .pixel(4, 4),
            [0, 255, 0, 255]
        );

        let mut reuse_capture_quad = RenderScene::new(8, 8);
        reuse_capture_quad.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(5),
            texture: TextureRef::ScreenCapture { capture_id: 2 },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(reuse_capture_quad.clone()).unwrap();
        assert_eq!(
            bridge
                .renderer()
                .last_software_surface()
                .unwrap()
                .pixel(4, 4),
            [255, 0, 0, 255],
            "capture_id=2 must stay frozen to original red frame across subsequent ticks"
        );

        // 5. Remounting clears tracked captures so reusing capture_id=2 uses fresh fallback/capture.
        bridge.mount_sources(Vec::new(), &[]).unwrap();
        bridge.render_scene(reuse_capture_quad).unwrap();
        assert_eq!(
            bridge
                .renderer()
                .last_software_surface()
                .unwrap()
                .pixel(4, 4),
            [0, 0, 0, 255],
            "mount_sources must reset tracked ScreenCapture IDs"
        );
    }

    #[test]
    fn passive_boot_system_snapshot_promotes_only_after_user_input() {
        let mut bridge = WebHostBridge::new("scope:passive-sys", 48_000).unwrap();
        let mut boot1 = b"WLFWEB01".to_vec();
        boot1.extend_from_slice(&[b'a'; 80]);
        let mut boot2 = b"WLFWEB01".to_vec();
        boot2.extend_from_slice(&[b'b'; 80]);
        let mut play = b"WLFWEB01".to_vec();
        play.extend_from_slice(&[b'c'; 80]);

        // Multiple passive boot writes before any user input remain non-progress.
        bridge
            .save_store_mut()
            .write_named("Save/System.sav", &boot1)
            .unwrap();
        bridge
            .save_store_mut()
            .write_named("Save/System.sav", &boot2)
            .unwrap();
        assert!(!bridge.save_status().progress);

        // Pointer hover without button press does not end passive boot baseline.
        bridge.set_pointer(10.0, 20.0, 0, 0, true);
        bridge
            .save_store_mut()
            .write_named("Save/System.sav", &boot1)
            .unwrap();
        assert!(!bridge.save_status().progress);

        // Once the user presses a key, the next mutated `WLFWEB01` system write promotes progress.
        bridge.set_key(0x2C, true);
        bridge
            .save_store_mut()
            .write_named("Save/System.sav", &play)
            .unwrap();
        assert!(bridge.save_status().progress);
        assert!(bridge.export_save().is_ok());
    }

    fn make_mono_8bit_wav_bytes(sample_rate: u32, frames: usize) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(frames);
        for i in 0..frames {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (sample_rate as f32);
            pcm.push((128.0 + phase.sin() * 90.0).round() as u8);
        }
        let mut out = Vec::with_capacity(44 + pcm.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // block align
        out.extend_from_slice(&8u16.to_le_bytes()); // bits per sample
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        out.extend_from_slice(&pcm);
        out
    }

    #[test]
    fn streaming_bgm_bgs_preload_and_bounded_se_pcm_lru_cache_work() {
        let mut bridge = WebHostBridge::new("scope:stream-audio", 44_100).unwrap();
        let bgm_wav = make_wav_bytes(22_050, &vec![12_000i16; 2048]);
        let bgs_wav = make_wav_bytes(22_050, &vec![8_000i16; 1024]);
        // Short SE clips: 512 frames each -> 512 * 2 * 4 = 4,096 bytes decoded stereo f32 PCM.
        let se1 = make_wav_bytes(22_050, &vec![10_000i16; 512]);
        let se2 = make_wav_bytes(22_050, &vec![11_000i16; 512]);
        let se3 = make_wav_bytes(22_050, &vec![12_000i16; 512]);
        // Long SE clip: 140,000 mono 8-bit frames (~140 KiB encoded, 1.12 MiB decoded stereo f32 > 1 MiB cap!).
        let long_se = make_mono_8bit_wav_bytes(8_000, 140_000);

        bridge
            .mount_sources(
                vec![
                    (
                        "BGM/theme.wav".into(),
                        Arc::new(MemorySource::new(bgm_wav.clone())),
                    ),
                    ("BGS/wind.wav".into(), Arc::new(MemorySource::new(bgs_wav))),
                    ("SE/step1.wav".into(), Arc::new(MemorySource::new(se1))),
                    ("SE/step2.wav".into(), Arc::new(MemorySource::new(se2))),
                    ("SE/step3.wav".into(), Arc::new(MemorySource::new(se3))),
                    (
                        "SE/long_voice.wav".into(),
                        Arc::new(MemorySource::new(long_se)),
                    ),
                ],
                &[],
            )
            .unwrap();

        // 1. Preload caches ONLY compressed bytes, zero decoded PCM bloat.
        bridge
            .apply_audio_command(&AudioCommand::Preload {
                path: "BGM/theme.wav".into(),
            })
            .unwrap();
        assert_eq!(bridge.se_pcm_cache_bytes(), 0);
        assert_eq!(bridge.encoded_audio_cache_bytes(), bgm_wav.len());

        // 2. StartVoice BGM + PlayBgs stream directly (zero SE PCM cache growth) and render PCM.
        bridge
            .apply_audio_command(&AudioCommand::StartVoice {
                voice_id: 10,
                bus: AudioBus::Bgm,
                path: "BGM/theme.wav".into(),
                gain: 256,
                pan: 0,
                pitch: 100,
                seek_ms: 0,
                loop_start_ms: 0,
                looping: true,
            })
            .unwrap();
        bridge
            .apply_audio_command(&AudioCommand::PlayBgs {
                path: "BGS/wind.wav".into(),
                volume: 100,
                pitch: 100,
                fade_frames: 0,
            })
            .unwrap();
        assert_eq!(bridge.se_pcm_cache_bytes(), 0);
        assert_eq!(bridge.mixer().streaming_voice_count(), 2);

        let mut pcm = vec![0.0f32; 256 * 2];
        bridge.render_audio_f32(&mut pcm);
        let peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            peak > 0.1,
            "expected audible streaming BGM+BGS PCM, got {peak}"
        );

        // Stopping BGM/BGS immediately drops streaming voices.
        bridge
            .apply_audio_command(&AudioCommand::StopVoice { voice_id: 10 })
            .unwrap();
        bridge
            .apply_audio_command(&AudioCommand::StopBgs { fade_frames: 0 })
            .unwrap();
        assert_eq!(bridge.mixer().streaming_voice_count(), 0);

        // 3. Tight bounded SE PCM LRU budget (2 clips = 8,192 bytes): playing 3 short SEs evicts LRU.
        bridge.set_max_se_pcm_cache_bytes(8_192);
        for path in ["SE/step1.wav", "SE/step2.wav"] {
            bridge
                .apply_audio_command(&AudioCommand::PlaySe {
                    path: path.into(),
                    volume: 100,
                    pitch: 100,
                    channel: None,
                })
                .unwrap();
        }
        assert_eq!(bridge.se_pcm_cache_entries(), 2);
        assert_eq!(bridge.se_pcm_cache_bytes(), 8_192);
        assert_eq!(bridge.mixer().streaming_voice_count(), 0);

        // Touch step1 (makes step2 LRU), then play step3 -> step2 evicted, budget stays <= 8,192.
        bridge
            .apply_audio_command(&AudioCommand::PlaySe {
                path: "SE/step1.wav".into(),
                volume: 100,
                pitch: 100,
                channel: None,
            })
            .unwrap();
        bridge
            .apply_audio_command(&AudioCommand::PlaySe {
                path: "SE/step3.wav".into(),
                volume: 100,
                pitch: 100,
                channel: None,
            })
            .unwrap();
        assert_eq!(bridge.se_pcm_cache_entries(), 2);
        assert!(bridge.se_pcm_cache_bytes() <= 8_192);
        assert!(bridge.se_pcm_cache.entries.contains_key("se/step1.wav"));
        assert!(!bridge.se_pcm_cache.entries.contains_key("se/step2.wav"));
        assert!(bridge.se_pcm_cache.entries.contains_key("se/step3.wav"));

        // 4. Long SE (> 1 MiB decoded PCM) falls back cleanly to streaming without touching SE cache.
        bridge
            .apply_audio_command(&AudioCommand::StopAllSe)
            .unwrap();
        let before_se_bytes = bridge.se_pcm_cache_bytes();
        bridge
            .apply_audio_command(&AudioCommand::PlaySe {
                path: "SE/long_voice.wav".into(),
                volume: 100,
                pitch: 100,
                channel: None,
            })
            .unwrap();
        assert_eq!(bridge.se_pcm_cache_bytes(), before_se_bytes);
        assert_eq!(bridge.mixer().streaming_voice_count(), 1);
        pcm.fill(0.0);
        bridge.render_audio_f32(&mut pcm);
        let voice_peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            voice_peak > 0.1,
            "expected audible streaming long SE, got {voice_peak}"
        );

        // 5. Release clears both SE PCM and encoded caches.
        bridge
            .apply_audio_command(&AudioCommand::Release {
                path: "SE/step1.wav".into(),
            })
            .unwrap();
        assert!(!bridge.se_pcm_cache.entries.contains_key("se/step1.wav"));
        assert!(
            !bridge
                .encoded_audio_cache
                .entries
                .contains_key("se/step1.wav")
        );
    }

    #[test]
    fn software_copy_screenshot_replays_captured_screen_backdrops_and_filters() {
        let mut bridge = WebHostBridge::new("scope:screenshot-capture", 48_000).unwrap();
        let bg_png =
            encode_png(&RgbaImage::new(16, 16, [40, 120, 220, 255].repeat(256)).unwrap()).unwrap();
        let mask_png =
            encode_png(&RgbaImage::new(16, 16, [0, 0, 0, 255].repeat(256)).unwrap()).unwrap();
        bridge
            .mount_sources(
                vec![
                    (
                        "Data/Picture/bg.png".into(),
                        Arc::new(MemorySource::new(bg_png)),
                    ),
                    (
                        "Data/Picture/mask.png".into(),
                        Arc::new(MemorySource::new(mask_png)),
                    ),
                ],
                &[],
            )
            .unwrap();

        // Frame 1: colorful map background.
        let mut frame1 = RenderScene::new(16, 16);
        frame1.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("Picture/bg.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 16.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(frame1).unwrap();

        // Frame 2: Save/Pause menu drawing frozen `<SCREENSHOT>` (`capture_id: 1`) with a `290`
        // HSB filter and screen mask op.
        let mut frame2 = RenderScene::new(16, 16);
        frame2.screen_mask_ops.push(ScreenMaskOp::AndImage {
            texture: TextureRef::ImagePath("Picture/mask.png".into()),
            x: 0,
            y: 0,
            centered: false,
        });
        frame2.picture_filters.insert(
            1,
            wolf_core::render_scene::QuadFilter {
                hsb: [0.0, 0.0, 10.0],
                blur_radius: 1,
            },
        );
        frame2.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::ScreenCapture { capture_id: 1 },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 16.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: true,
        });
        bridge.render_scene(frame2).unwrap();

        // `render_scene_software_copy` (the exact GPU screenshot path) must reproduce the blue
        // captured backdrop instead of a solid-black placeholder!
        let copy = bridge.render_scene_software_copy().unwrap();
        let center = copy.pixel(8, 8);
        assert!(
            center[2] > 180 && center[1] > 90,
            "expected non-black replayed ScreenCapture backdrop pixel, got {center:?}"
        );
        let live = bridge.renderer().last_software_surface().unwrap();
        assert_eq!(copy.rgba, live.rgba);
    }

    #[test]
    fn fresh_bridge_suppresses_passive_boot_opption_and_savedata99_writes() {
        let mut bridge = WebHostBridge::new("scope:passive-boot-bridge", 48_000).unwrap();
        // Simulate passive boot writes before any user input arrives.
        bridge
            .save_store_mut()
            .write_named("Save/opption.sav", b"misao-options")
            .unwrap();
        bridge
            .save_store_mut()
            .write_slot(99, b"global-clear-slot-99")
            .unwrap();
        assert!(!bridge.save_status().progress);
        assert!(matches!(
            bridge.export_save(),
            Err(WebHostError::NoProgressSave)
        ));

        // Passive pointer hover (`buttons == 0`) must NOT end boot baseline phase.
        bridge.set_pointer(100.0, 100.0, 0, 0, true);
        bridge
            .save_store_mut()
            .write_named("Save/boot_flag.sav", b"still-passive")
            .unwrap();
        assert!(!bridge.save_status().progress);

        // User presses a key and saves to slot 1 -> progress flips true and exports cleanly.
        bridge.set_key(0x2C, true);
        bridge
            .save_store_mut()
            .write_slot(1, b"WLFWEB01-real-save-slot-1")
            .unwrap();
        assert!(bridge.save_status().progress);
        let exported = bridge.export_save().unwrap();
        assert!(
            exported
                .snapshot
                .files
                .iter()
                .any(|f| f.path == "save/savedata01.sav")
        );
    }

    #[test]
    fn subframe_pointer_clicks_key_taps_and_wheel_are_latched_for_one_tick_then_released() {
        let mut bridge = WebHostBridge::new("scope:subframe-latch", 48_000).unwrap();

        // 1. Sub-frame mouse click (`pointerdown` + `pointerup` + stray hover move before tick):
        //    Tick 1 MUST observe `buttons == 1` at the press position `(225.0, 288.0)`,
        //    and Tick 2 MUST observe `buttons == 0` at the live hover position `(260.0, 300.0)`.
        bridge.set_pointer(225.0, 288.0, 1, 0, true);
        bridge.set_pointer(225.0, 288.0, 0, 0, true);
        bridge.set_pointer(260.0, 300.0, 0, 0, true);
        assert_eq!(bridge.input_state().pointer.buttons, 1);
        assert_eq!(bridge.input_state().pointer.position, [225.0, 288.0]);
        assert!(bridge.input_state().pointer.inside_viewport);

        bridge.step_engine_tick().unwrap();
        assert_eq!(bridge.input_state().pointer.buttons, 0);
        assert_eq!(bridge.input_state().pointer.position, [260.0, 300.0]);

        // 2. Sub-frame key tap (`keydown` + `keyup` before tick):
        //    Tick 1 MUST observe Confirm (`0x2C` / logical bit 0), Tick 2 MUST observe release.
        bridge.set_key(0x2C, true);
        bridge.set_key(0x2C, false);
        assert!(bridge.input_state().is_key_down(0x2C));
        assert_eq!(bridge.input_state().logical.buttons & 0x01, 0x01);

        bridge.step_engine_tick().unwrap();
        assert!(!bridge.input_state().is_key_down(0x2C));
        assert_eq!(bridge.input_state().logical.buttons & 0x01, 0);

        // 3. Sub-frame wheel scroll followed by a pointermove (`wheel == 0`) must NOT clobber wheel.
        bridge.set_pointer(260.0, 300.0, 0, -1, true);
        bridge.set_pointer(265.0, 305.0, 0, 0, true);
        assert_eq!(bridge.input_state().pointer.wheel_delta, -1);

        bridge.step_engine_tick().unwrap();
        assert_eq!(bridge.input_state().pointer.wheel_delta, 0);

        // 4. Held button across Tick 1 releases immediately before Tick 2 without extra lag.
        bridge.set_pointer(100.0, 100.0, 1, 0, true);
        bridge.step_engine_tick().unwrap();
        assert_eq!(bridge.input_state().pointer.buttons, 1);
        bridge.set_pointer(110.0, 100.0, 1, 0, true); // drag move (not newly pressed)
        bridge.set_pointer(110.0, 100.0, 0, 0, true); // release
        assert_eq!(bridge.input_state().pointer.buttons, 0);

        // 5. `release_all_input()` (e.g., blur/pause) clears pending sub-frame latches cleanly.
        bridge.set_key(0x1C, true);
        bridge.set_key(0x1C, false);
        bridge.set_pointer(50.0, 50.0, 1, 0, true);
        bridge.set_pointer(50.0, 50.0, 0, 0, true);
        bridge.release_all_input();
        assert!(!bridge.input_state().is_key_down(0x1C));
        assert_eq!(bridge.input_state().pointer.buttons, 0);
    }

    #[test]
    fn runtime_sys_string_font_overrides_rebind_slots_and_respect_pinned_overlay_font() {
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
            out.push(0);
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
        fn build_db(types: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
            let version: u8 = 0xC3;
            let mut out = vec![
                0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, version,
            ];
            types(&mut out);
            out.push(version);
            out
        }

        let build_minimal_package = || -> Vec<(String, Arc<dyn RandomAccessSource>)> {
            // Game.dat with primary "Aozora Mincho Regular" and slot 3 fallback "ArabicFallback".
            let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
            let mut config = vec![0u8; 40];
            config[0] = 32;
            config[1] = 4;
            config[7] = 3;
            config[8] = 1;
            config[36] = 2;
            push_bytes(&mut game_dat, &config);
            push_u32(&mut game_dat, 8);
            push_str(&mut game_dat, "RuntimeFontTest");
            push_str(&mut game_dat, "0000-0000");
            push_bytes(&mut game_dat, b"KEY");
            push_str(&mut game_dat, "Aozora Mincho Regular");
            push_str(&mut game_dat, "");
            push_str(&mut game_dat, "");
            push_str(&mut game_dat, "ArabicFallback");
            push_str(&mut game_dat, "CharaChip/hero.png");
            let size_pos = game_dat.len();
            push_u32(&mut game_dat, 0);
            push_u32(&mut game_dat, 0);
            let word_count = 24usize;
            push_u32(&mut game_dat, word_count as u32);
            let mut words = vec![0i16; word_count];
            words[15] = 350;
            words[16] = 320;
            words[17] = 240;
            words[22] = 1000;
            for w in words {
                game_dat.extend_from_slice(&w.to_le_bytes());
            }
            push_u32(&mut game_dat, 0);
            push_u32(&mut game_dat, 0);
            let declared = (game_dat.len() - 1) as u32;
            game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

            let sys_db = build_db(|body| {
                push_u32(body, 8);
                push_db_type(
                    body,
                    &[2000, 1000, 1001, 1002, 1003, 2001, 2002],
                    &[(&[0, -1, 0, 0], &["MapData/Map000.mps", "", ""])],
                );
                for _ in 1..=3 {
                    push_db_type(body, &[2000, 1000, 1001, 1002], &[]);
                }
                for _ in 4..=6 {
                    push_db_type(body, &[1000], &[(&[0], &[])]);
                }
                push_db_type(body, &[1000, 1001, 1002], &[(&[0, 1, 1], &[])]);
            });
            let empty_db = build_db(|body| {
                push_u32(body, 1);
                push_db_type(body, &[1000, 2000], &[(&[0], &[""])]);
            });

            let mut tileset = vec![
                0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
            ];
            push_u32(&mut tileset, 1);
            push_str(&mut tileset, "TileSet0");
            push_str(&mut tileset, "MapChip/base.png");
            for _ in 1..32 {
                push_str(&mut tileset, "");
            }
            tileset.push(0xFF);
            push_u32(&mut tileset, 40);
            tileset.extend(std::iter::repeat_n(0u8, 40));
            tileset.push(0xFF);
            push_u32(&mut tileset, 40);
            for _ in 0..40 {
                push_i32(&mut tileset, 0);
            }
            tileset.push(0xD3);

            let mut common = vec![
                0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x43, 0x00, 0x92,
            ];
            push_u32(&mut common, 0);
            common.push(0x92);

            // Autorun map event executes real WOLF `122` string assignments to SysS[62..=64]
            // (matching WOLF Pro language-selector common events) then flips V[1]=1.
            let mut cmds = Vec::new();
            push_cmd(
                &mut cmds,
                122,
                &[9_900_062, 0, 0],
                0,
                &["Source Han Serif TW ExtraLight"],
            );
            push_cmd(
                &mut cmds,
                122,
                &[9_900_063, 0, 0],
                0,
                &["Aozora Mincho Bold"],
            );
            push_cmd(
                &mut cmds,
                122,
                &[9_900_064, 0, 0],
                0,
                &["Mgen+ 1pp regular"],
            );
            push_cmd(&mut cmds, 121, &[2_000_001, 1, 0, 0x04 | 0x08], 0, &[]);

            let mut map = vec![0u8; 10];
            map.extend_from_slice(b"WOLFM\0");
            map.push(0x55);
            map.extend_from_slice(&[0, 0, 0]);
            push_u32(&mut map, 100);
            map.push(0x66);
            push_str(&mut map, "FontMap");
            push_u32(&mut map, 0);
            push_u32(&mut map, 4);
            push_u32(&mut map, 4);
            push_u32(&mut map, 1);
            for _ in 0..16 {
                push_i32(&mut map, 0);
            }
            for _ in 0..32 {
                push_i32(&mut map, 100_000);
            }
            map.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
            push_u32(&mut map, 0);
            push_str(&mut map, "SetFonts");
            push_u32(&mut map, 0);
            push_u32(&mut map, 0);
            push_u32(&mut map, 2);
            map.extend_from_slice(&[0, 0, 0, 0]);
            // Page 0: Autorun
            map.push(0x79);
            push_i32(&mut map, -1);
            push_str(&mut map, "");
            map.extend_from_slice(&[2, 1, 255, 0]);
            let mut cond0 = [0u8; 37];
            cond0[0] = 1;
            map.extend_from_slice(&cond0);
            map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
            push_u32(&mut map, 0);
            push_u32(&mut map, 4);
            map.extend_from_slice(&cmds);
            push_u32(&mut map, 4);
            map.extend_from_slice(&[0, 0, 0, 0]);
            map.push(0x7A);
            // Page 1: Idle when V[1] >= 1
            map.push(0x79);
            push_i32(&mut map, -1);
            push_str(&mut map, "");
            map.extend_from_slice(&[2, 1, 255, 0]);
            let mut cond1 = [0u8; 37];
            cond1[0] = 0;
            cond1[1] = (1 << 4) | 1;
            cond1[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
            cond1[21..25].copy_from_slice(&1i32.to_le_bytes());
            map.extend_from_slice(&cond1);
            map.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
            push_u32(&mut map, 0);
            push_u32(&mut map, 0);
            push_u32(&mut map, 4);
            map.extend_from_slice(&[0, 0, 0, 0]);
            map.push(0x7A);
            map.push(0x70);
            map.push(0x66);

            let tile_png =
                encode_png(&RgbaImage::new(256, 64, [40, 80, 120, 255].repeat(256 * 64)).unwrap())
                    .unwrap();
            let hero_png =
                encode_png(&RgbaImage::new(96, 128, [220, 180, 60, 255].repeat(96 * 128)).unwrap())
                    .unwrap();

            vec![
                (
                    "Data/BasicData/Game.dat".into(),
                    Arc::new(MemorySource::new(game_dat)),
                ),
                (
                    "Data/BasicData/SysDataBase.dat".into(),
                    Arc::new(MemorySource::new(sys_db)),
                ),
                (
                    "Data/BasicData/DataBase.dat".into(),
                    Arc::new(MemorySource::new(empty_db.clone())),
                ),
                (
                    "Data/BasicData/CDataBase.dat".into(),
                    Arc::new(MemorySource::new(empty_db)),
                ),
                (
                    "Data/BasicData/TileSetData.dat".into(),
                    Arc::new(MemorySource::new(tileset)),
                ),
                (
                    "Data/BasicData/CommonEvent.dat".into(),
                    Arc::new(MemorySource::new(common)),
                ),
                (
                    "Data/MapData/Map000.mps".into(),
                    Arc::new(MemorySource::new(map)),
                ),
                (
                    "Data/MapChip/base.png".into(),
                    Arc::new(MemorySource::new(tile_png)),
                ),
                (
                    "Data/CharaChip/hero.png".into(),
                    Arc::new(MemorySource::new(hero_png)),
                ),
            ]
        };

        let register_named_fonts = |bridge: &mut WebHostBridge| {
            let mut ids = Vec::new();
            for (alias, ch) in [
                ("Aozora Mincho Regular", 'A'),
                ("Aozora Mincho Bold", 'B'),
                ("Mgen+ 1pp regular", 'C'),
                ("Source Han Serif TW ExtraLight", 'D'),
                ("ArabicFallback", 'E'),
            ] {
                let id = bridge
                    .register_font_bytes(build_minimal_ttf(ch), None)
                    .unwrap()[0];
                bridge
                    .font_bank_mut()
                    .register_family_alias(alias, id)
                    .unwrap();
                ids.push(id);
            }
            (ids[0], ids[1], ids[2], ids[3], ids[4])
        };

        // Case 1: Unpinned host -> Game.dat binds slots 0 & 3 at boot, then `122` writes to
        // SysS[62..=64] dynamically rebind slots 0..=2 on step_engine_tick().
        let mut bridge = WebHostBridge::new("scope:sys-font-unpinned", 22050).unwrap();
        let (id_regular, id_bold, id_mgen, id_cht, id_arabic) = register_named_fonts(&mut bridge);
        bridge.mount_sources(build_minimal_package(), &[]).unwrap();
        bridge
            .boot_engine(EngineConfig {
                execution_mode: ExecutionMode::Strict,
                ..EngineConfig::default()
            })
            .unwrap();

        assert_eq!(bridge.font_bank().slot_font(0), Some(id_regular));
        assert_eq!(bridge.font_bank().slot_font(1), None);
        assert_eq!(bridge.font_bank().slot_font(2), None);
        assert_eq!(bridge.font_bank().slot_font(3), Some(id_arabic));

        // Step one tick: autorun event runs `122` on SysS[62..=64], dynamically rebinding slots.
        bridge.step_engine_tick().unwrap();
        assert_eq!(bridge.font_bank().slot_font(0), Some(id_cht));
        assert_eq!(bridge.font_bank().slot_font(1), Some(id_bold));
        assert_eq!(bridge.font_bank().slot_font(2), Some(id_mgen));
        assert_eq!(bridge.font_bank().slot_font(3), Some(id_arabic));

        // Unmatched family name leaves existing slot binding intact; clearing SysS[62] restores
        // Game.dat's primary font cleanly; SysS[67] binds the 5th font slot (`\font[4]`) while
        // unrelated SysS[66] does not affect slot 4.
        assert_eq!(bridge.font_bank().slot_font(4), None);
        {
            let engine = bridge.engine_mut().unwrap();
            engine
                .world
                .systems
                .set_string(64, "NonExistentWindowsFont".into())
                .unwrap();
            engine.world.systems.set_string(62, String::new()).unwrap();
            engine
                .world
                .systems
                .set_string(66, "Aozora Mincho Bold".into())
                .unwrap();
            engine
                .world
                .systems
                .set_string(67, "ArabicFallback".into())
                .unwrap();
        }
        bridge.step_engine_tick().unwrap();
        assert_eq!(bridge.font_bank().slot_font(0), Some(id_regular));
        assert_eq!(bridge.font_bank().slot_font(1), Some(id_bold));
        assert_eq!(bridge.font_bank().slot_font(2), Some(id_mgen));
        assert_eq!(bridge.font_bank().slot_font(4), Some(id_arabic));
        assert_eq!(
            bridge.font_bank().resolve_font(FontSelector::Slot(4)),
            Some(id_arabic)
        );

        // Case 2: Retrom host-pinned `overlayFont` on slot 0 MUST NOT be clobbered by SysS[62],
        // while unpinned slots 1 & 2 still dynamically follow SysS[63..=64].
        let mut pinned_bridge = WebHostBridge::new("scope:sys-font-pinned", 22050).unwrap();
        let (_p_reg, p_bold, p_mgen, _p_cht, p_arabic) = register_named_fonts(&mut pinned_bridge);
        let overlay_id = pinned_bridge
            .register_font_bytes(build_minimal_ttf('Z'), Some(0))
            .unwrap()[0];
        pinned_bridge
            .mount_sources(build_minimal_package(), &[])
            .unwrap();
        pinned_bridge
            .boot_engine(EngineConfig {
                execution_mode: ExecutionMode::Strict,
                ..EngineConfig::default()
            })
            .unwrap();
        assert_eq!(pinned_bridge.font_bank().slot_font(0), Some(overlay_id));

        pinned_bridge.step_engine_tick().unwrap();
        assert_eq!(
            pinned_bridge.font_bank().slot_font(0),
            Some(overlay_id),
            "pinned overlayFont on slot 0 must never be clobbered by SysS[62]"
        );
        assert_eq!(pinned_bridge.font_bank().slot_font(1), Some(p_bold));
        assert_eq!(pinned_bridge.font_bank().slot_font(2), Some(p_mgen));
        assert_eq!(pinned_bridge.font_bank().slot_font(3), Some(p_arabic));
    }

    #[test]
    fn hidpi_2x_supersamples_dynamic_text_inline_images_and_screenshots_while_keeping_logical_viewport()
     {
        use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
        use wolf_core::rich_text::TextAlign;

        let mut bridge = WebHostBridge::new("scope:hidpi-2x", 44100).unwrap();
        let icon_png =
            encode_png(&RgbaImage::new(8, 8, [0, 220, 255, 255].repeat(64)).unwrap()).unwrap();
        bridge
            .mount_sources(
                vec![(
                    "Data/Picture/icon.png".into(),
                    Arc::new(MemorySource::new(icon_png)),
                )],
                &[],
            )
            .unwrap();
        bridge
            .register_font_bytes(build_minimal_ttf('A'), Some(0))
            .unwrap();

        let overlay = DynamicTextOverlay {
            picture_id: 501,
            revision: 3,
            text: "A".into(),
            rect: [0.0, 0.0, 48.0, 32.0],
            canvas_size: [48, 32],
            font_size: 10,
            color: [255, 255, 255, 255],
            runs: vec![
                DynamicTextRun {
                    kind: DynamicTextRunKind::Text {
                        text: "A".into(),
                        font_size: 10,
                        font_slot: 0,
                        color_rgb: [255, 80, 40],
                        outline_width: 1,
                        outline_color_rgb: [10, 20, 200],
                        letter_spacing: 0,
                        antialias: true,
                    },
                    x: 2,
                    y: 4,
                    backbuffer_offset: [0, 0],
                    width: 10,
                    height: 12,
                    align: TextAlign::Left,
                },
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "Picture/icon.png".into(),
                    },
                    x: 24,
                    y: 8,
                    backbuffer_offset: [0, 0],
                    width: 8,
                    height: 8,
                    align: TextAlign::Left,
                },
            ],
        };

        let mut scene = RenderScene::new(48, 32);
        scene.render_scale = 2;
        scene.text_overlays.push(overlay);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(501),
            texture: TextureRef::DynamicText {
                picture_id: 501,
                revision: 3,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 48.0,
                height: 32.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(scene).unwrap();

        assert_eq!(bridge.viewport(), [48, 32]);
        assert_eq!(bridge.render_scale(), 2);
        assert_eq!(bridge.backing_viewport(), [96, 64]);

        let shot = decode_image(&bridge.screenshot_png().unwrap()).unwrap();
        assert_eq!(shot.dimensions(), (96, 64));
        // Inline icon at logical (24..32, 8..16) must scale 2x to backing (48..64, 16..32).
        assert_eq!(shot.pixel(48, 16), Some([0, 220, 255, 255]));
        assert_eq!(shot.pixel(63, 31), Some([0, 220, 255, 255]));
        assert_eq!(shot.pixel(64, 31), Some([0, 0, 0, 255]));
        // Styled 2x text fill and outline both rendered cleanly.
        let has_fill = shot
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] > 200 && p[1] < 120 && p[2] < 80);
        let has_outline = shot
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] < 40 && p[2] > 140);
        assert!(has_fill, "expected 2x styled text fill pixels");
        assert!(has_outline, "expected 2x styled text outline pixels");

        // Software-copy screenshot path (used under GPU backends) must match live framebuffer 1:1.
        let copy = bridge.render_scene_software_copy().unwrap();
        assert_eq!((copy.width, copy.height), (96, 64));
        assert_eq!(
            copy.rgba,
            bridge.renderer().last_software_surface().unwrap().rgba
        );
    }

    #[test]
    fn dynamic_text_overlay_applies_uniform_top_shift_to_prevent_top_clipping_on_overhanging_glyphs()
     {
        use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
        use wolf_core::rich_text::TextAlign;

        let mut bridge = WebHostBridge::new("scope:top-overhang", 44100).unwrap();
        // Register a font whose glyph for an accented character (`É`) rises above `ascent=800`
        // (`yMax=1000` -> `raster.offset_y < 0` when drawn at `run.y = 0`).
        let mut ttf = build_minimal_ttf('É');
        // Sanity check: patch `glyf` yMax and second contour dy from 700 to 1000 cleanly by
        // placing an outline run at `run.y = 0` with `outline_width = 2`, which guarantees
        // `raster.offset_y <= -2` and therefore `dst_y = 0 + offset_y < 0`!
        let _ = &mut ttf;
        bridge.register_font_bytes(ttf, Some(0)).unwrap();

        let overlay = DynamicTextOverlay {
            picture_id: 502,
            revision: 1,
            text: "É".into(),
            rect: [0.0, 0.0, 32.0, 32.0],
            canvas_size: [32, 32],
            font_size: 20,
            color: [255, 255, 255, 255],
            runs: vec![DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: "É".into(),
                    font_size: 20,
                    font_slot: 0,
                    color_rgb: [255, 255, 255],
                    outline_width: 3,
                    outline_color_rgb: [255, 0, 0],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 4,
                y: 0, // zero top pad -> `dst_y = 0 + offset_y <= -3` without uniform top_shift!
                backbuffer_offset: [0, 0],
                width: 20,
                height: 24,
                align: TextAlign::Left,
            }],
        };

        let mut diags = VecDeque::new();
        let img = rasterize_dynamic_text_overlay(
            &overlay,
            None,
            bridge.font_bank_mut(),
            1,
            wolf_media::font::DEFAULT_FONT_WEIGHT,
            ExecutionMode::Strict,
            &mut diags,
            None,
            0,
        )
        .unwrap();

        // Topmost outline row MUST be preserved intact at row 0 (red outline above white fill)
        // instead of getting sliced off when `dst_y < 0`.
        let mut first_outline_y = None;
        let mut first_fill_y = None;
        for y in 0..img.height {
            for x in 0..img.width {
                if let Some([r, g, b, a]) = img.pixel(x, y)
                    && a > 0
                {
                    if r > 200 && g < 50 && b < 50 && first_outline_y.is_none() {
                        first_outline_y = Some(y);
                    }
                    if r > 200 && g > 200 && b > 200 && first_fill_y.is_none() {
                        first_fill_y = Some(y);
                    }
                }
            }
        }
        let outline_y = first_outline_y.expect("expected red top outline pixels");
        let fill_y = first_fill_y.expect("expected white fill pixels");
        assert!(
            fill_y >= outline_y + 3,
            "expected full 3px top outline preserved above fill (outline_y={outline_y}, fill_y={fill_y})"
        );
    }

    #[test]
    fn dynamic_text_overlay_scales_inline_images_to_run_dimensions() {
        use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
        use wolf_core::rich_text::TextAlign;

        // 16x16 source icon with distinct left/right halves (red left, green right).
        let mut pixels = vec![0u8; 16 * 16 * 4];
        for y in 0..16 {
            for x in 0..16 {
                let idx = (y * 16 + x) * 4;
                if x < 8 {
                    pixels[idx..idx + 4].copy_from_slice(&[240, 20, 20, 255]);
                } else {
                    pixels[idx..idx + 4].copy_from_slice(&[20, 220, 40, 255]);
                }
            }
        }
        let icon_img = RgbaImage::new(16, 16, pixels).unwrap();
        let icon_png = encode_png(&icon_img).unwrap();

        let mut vfs = WolfVfs::new();
        vfs.mount_loose_bytes("Picture/icon16.png", icon_png, "test", MountPriority::Loose)
            .unwrap();
        let mut font_bank = FontBank::new();

        // Two runs referencing the same 16x16 asset:
        // - Run 0: shrunk to 8x8 (e.g. `\isize[50]`) at (2, 2)
        // - Run 1: stretched to 24x20 (e.g. `\isize[150]` / `\imgS`) at (14, 2)
        let overlay = DynamicTextOverlay {
            picture_id: 503,
            revision: 1,
            text: String::new(),
            rect: [0.0, 0.0, 44.0, 28.0],
            canvas_size: [44, 28],
            font_size: 16,
            color: [255, 255, 255, 255],
            runs: vec![
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "Picture/icon16.png".into(),
                    },
                    x: 2,
                    y: 2,
                    backbuffer_offset: [0, 0],
                    width: 8,
                    height: 8,
                    align: TextAlign::Left,
                },
                DynamicTextRun {
                    kind: DynamicTextRunKind::InlineImage {
                        path: "Picture/icon16.png".into(),
                    },
                    x: 14,
                    y: 2,
                    backbuffer_offset: [0, 0],
                    width: 24,
                    height: 20,
                    align: TextAlign::Left,
                },
            ],
        };

        let mut diags = VecDeque::new();
        let img1x = rasterize_dynamic_text_overlay(
            &overlay,
            Some(&vfs),
            &mut font_bank,
            1,
            wolf_media::font::DEFAULT_FONT_WEIGHT,
            ExecutionMode::Strict,
            &mut diags,
            None,
            0,
        )
        .unwrap();
        assert_eq!(img1x.dimensions(), (44, 28));
        // Run 0 occupies exactly (2..10, 2..10): left half red (2..6), right half green (6..10).
        assert_eq!(img1x.pixel(2, 2), Some([240, 20, 20, 255]));
        assert_eq!(img1x.pixel(5, 9), Some([240, 20, 20, 255]));
        assert_eq!(img1x.pixel(6, 2), Some([20, 220, 40, 255]));
        assert_eq!(img1x.pixel(9, 9), Some([20, 220, 40, 255]));
        assert_eq!(img1x.pixel(10, 5), Some([0, 0, 0, 0]));
        assert_eq!(img1x.pixel(5, 10), Some([0, 0, 0, 0]));
        // Run 1 occupies exactly (14..38, 2..22): left half red (14..26), right half green (26..38).
        assert_eq!(img1x.pixel(14, 2), Some([240, 20, 20, 255]));
        assert_eq!(img1x.pixel(25, 21), Some([240, 20, 20, 255]));
        assert_eq!(img1x.pixel(26, 2), Some([20, 220, 40, 255]));
        assert_eq!(img1x.pixel(37, 21), Some([20, 220, 40, 255]));
        assert_eq!(img1x.pixel(38, 10), Some([0, 0, 0, 0]));
        assert_eq!(img1x.pixel(20, 22), Some([0, 0, 0, 0]));

        // At 2x render_scale, Run 0 occupies (4..20, 4..20) and Run 1 occupies (28..76, 4..44).
        let img2x = rasterize_dynamic_text_overlay(
            &overlay,
            Some(&vfs),
            &mut font_bank,
            2,
            wolf_media::font::DEFAULT_FONT_WEIGHT,
            ExecutionMode::Strict,
            &mut diags,
            None,
            0,
        )
        .unwrap();
        assert_eq!(img2x.dimensions(), (88, 56));
        assert_eq!(img2x.pixel(4, 4), Some([240, 20, 20, 255]));
        assert_eq!(img2x.pixel(19, 19), Some([20, 220, 40, 255]));
        assert_eq!(img2x.pixel(20, 10), Some([0, 0, 0, 0]));
        assert_eq!(img2x.pixel(28, 4), Some([240, 20, 20, 255]));
        assert_eq!(img2x.pixel(75, 43), Some([20, 220, 40, 255]));
        assert_eq!(img2x.pixel(76, 20), Some([0, 0, 0, 0]));
    }

    #[test]
    fn outlined_text_matches_dxlib_unscaled_edge_and_2x_edge_advance_under_compression() {
        use wolf_core::rich_text::{LayoutOptions, layout_rich_text_lenient};

        let mut bridge = WebHostBridge::new("scope:dxlib-edge-advance", 44100).unwrap();
        bridge
            .register_font_bytes(build_minimal_ttf('A'), Some(0))
            .unwrap();
        bridge.render_scale = 2;

        let plain = TextMetricsProvider::measure_text(
            &mut bridge,
            "A",
            &TextMeasureStyle {
                font_size: 14,
                outline_width: 0,
                ..TextMeasureStyle::default()
            },
        )
        .unwrap();
        let outlined = TextMetricsProvider::measure_text(
            &mut bridge,
            "A",
            &TextMeasureStyle {
                font_size: 14,
                outline_width: 3,
                ..TextMeasureStyle::default()
            },
        )
        .unwrap();
        // DxLib `0x5336d3` adds `2 * EdgeSize = 6` backbuffer px (`+3` logical px at 2x scale).
        assert_eq!(
            outlined.advance,
            plain.advance + 3,
            "\\wE[3] at 2x render_scale must add +3 logical (+6 backbuffer) px to glyph advance"
        );

        // Native `Misao HD` `CE#54[8]` (`\\-[2]\\wE[3]\\>`) at 2x scale:
        // `+3` logical px from `\\wE[3]` minus `2` logical px from `\\-[2]` yields `+1` logical px
        // breathing room instead of colliding `-2` logical px into adjacent glyphs.
        let layout = layout_rich_text_lenient(
            r"\-[2]\wE[3]\>AAA",
            LayoutOptions {
                default_font_size: 14,
                cursor_scale: 2,
                ..LayoutOptions::default()
            },
            &mut bridge,
        )
        .unwrap();
        assert_eq!(layout.runs.len(), 3);
        let step01 = layout.runs[1].x - layout.runs[0].x;
        let step12 = layout.runs[2].x - layout.runs[1].x;
        assert_eq!(step01, plain.advance + 1);
        assert_eq!(step12, plain.advance + 1);
    }

    #[test]
    fn issue20_22_legacy_alpha_detection_and_diagnostic_aggregation() {
        let mut bridge = WebHostBridge::new("scope:alpha-and-diag", 44100).unwrap();
        bridge
            .mount_sources(
                vec![
                    (
                        "Game.dat".into(),
                        Arc::new(MemorySource::new(vec![0x33, 0x37, 0x7C, 0x00])),
                    ),
                    (
                        "Data/BasicData/SysDataBaseBasic.dat".into(),
                        Arc::new(MemorySource::new(vec![0x00; 16])),
                    ),
                ],
                &[],
            )
            .unwrap();
        assert!(!bridge.has_game_dat());
        assert!(bridge.has_legacy_alpha_layout());
        let boot_err = bridge.boot_engine(EngineConfig::default()).unwrap_err();
        assert!(
            boot_err.to_string().contains("unsupported legacy format"),
            "unexpected error: {boot_err}"
        );

        // Repeated diagnostics aggregate cleanly inside WebHostBridge without evicting prior entries.
        bridge.report_video_error(1, "VID_A", "first unique error");
        for _ in 0..400 {
            bridge.report_video_error(2, "VID_FLOOD", "repeating frame error");
        }
        assert_eq!(bridge.diagnostics().len(), 2);
        assert_eq!(bridge.diagnostics()[0].code, "VID_A");
        assert_eq!(bridge.diagnostics()[0].count, 1);
        assert_eq!(bridge.diagnostics()[1].code, "VID_FLOOD");
        assert_eq!(bridge.diagnostics()[1].count, 400);
    }

    #[test]
    fn phase2_map_capture_freezes_map_and_tone_excluding_ui_and_replays_screenshot() {
        let mut bridge = WebHostBridge::new("scope:map-capture", 44100).unwrap();
        let mut scene1 = RenderScene::new(8, 8);
        scene1.screen_tone = [0, 60, 0, 0];
        // Red map tile (affected by map tone -> adds green!)
        scene1.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, -255, -255],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Opaque blue UI picture covering the full screen — MUST be excluded from `<MAP_SCREENSHOT>`!
        scene1.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_001),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [-255, -255, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(scene1).unwrap();
        // Frame 1 on screen is pure blue (from UI picture).
        assert_eq!(bridge.screen_pixel_rgb(4, 4), Some([0, 0, 255]));

        // Frame 2 references `TextureRef::MapCapture { capture_id: 7 }` on a UI picture.
        let mut scene2 = RenderScene::new(8, 8);
        scene2.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_002),
            texture: TextureRef::MapCapture { capture_id: 7 },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(scene2).unwrap();
        let px = bridge.screen_pixel_rgb(4, 4).expect("map capture pixel");
        assert!(
            px[0] >= 250,
            "red map tile must survive in MapCapture: {px:?}"
        );
        assert!(
            px[1] >= 50,
            "map screen_tone green shift must be baked into MapCapture: {px:?}"
        );
        assert_eq!(
            px[2], 0,
            "UI picture blue must be excluded from MapCapture: {px:?}"
        );

        // Screenshot replay (`render_scene_software_copy`) must reconstruct the exact same MapCapture pixels!
        let png = bridge.screenshot_png().unwrap();
        let decoded = decode_image(&png).unwrap();
        assert_eq!(decoded.pixel(4, 4), Some([px[0], px[1], px[2], 255]));
    }

    #[test]
    fn phase2_dynamic_rgba_uploads_renders_and_evicts_stale_ids() {
        use wolf_core::render_scene::DynamicRgbaImage;

        let mut bridge = WebHostBridge::new("scope:dynamic-rgba", 44100).unwrap();
        let mut scene1 = RenderScene::new(4, 4);
        scene1.dynamic_images.insert(
            42,
            DynamicRgbaImage {
                width: 2,
                height: 2,
                rgba: [[20u8, 200, 120, 255]; 4].into_iter().flatten().collect(),
            },
        );
        scene1.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::DynamicRgba { image_id: 42 },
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
        bridge.render_scene(scene1).unwrap();
        assert_eq!(bridge.screen_pixel_rgb(2, 2), Some([20, 200, 120]));
        assert!(
            bridge
                .renderer()
                .has_texture(&TextureRef::DynamicRgba { image_id: 42 })
        );

        // Next scene drops `image_id = 42` -> stale dynamic texture is evicted cleanly.
        let scene2 = RenderScene::new(4, 4);
        bridge.render_scene(scene2).unwrap();
        assert!(
            !bridge
                .renderer()
                .has_texture(&TextureRef::DynamicRgba { image_id: 42 })
        );
    }

    #[test]
    fn phase2_screen_pixel_rgb_scales_and_handles_oob() {
        let mut bridge = WebHostBridge::new("scope:pixel-rgb", 44100).unwrap();
        // Before first rendered frame, readback returns None.
        assert_eq!(bridge.screen_pixel_rgb(0, 0), None);
        assert_eq!(AssetHost::screen_pixel_rgb(&bridge, 0, 0), None);

        for render_scale in [1u32, 2u32] {
            let mut scene = RenderScene::new(8, 8);
            scene.render_scale = render_scale;
            // Left half: RGB(210, 30, 40)
            scene.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(1),
                texture: TextureRef::SolidWhite,
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 4.0,
                    height: 8.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [-45, -225, -215],
                blend: BlendMode::Normal,
                masked: false,
            });
            // Right half: RGB(15, 180, 225)
            scene.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(2),
                texture: TextureRef::SolidWhite,
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 4.0,
                    y: 0.0,
                    width: 4.0,
                    height: 8.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [-240, -75, -30],
                blend: BlendMode::Normal,
                masked: false,
            });
            bridge.render_scene(scene).unwrap();
            assert_eq!(bridge.screen_pixel_rgb(1, 2), Some([210, 30, 40]));
            assert_eq!(bridge.screen_pixel_rgb(6, 5), Some([15, 180, 225]));
            assert_eq!(
                AssetHost::screen_pixel_rgb(&bridge, 6, 5),
                Some([15, 180, 225])
            );
            assert_eq!(bridge.screen_pixel_rgb(-1, 0), None);
            assert_eq!(bridge.screen_pixel_rgb(0, -1), None);
            assert_eq!(bridge.screen_pixel_rgb(8, 0), None);
            assert_eq!(bridge.screen_pixel_rgb(0, 8), None);
        }
    }

    #[test]
    fn phase2_video_control_commands_json_contract_and_drain() {
        let mut bridge = WebHostBridge::new("scope:video-cmds", 44100).unwrap();
        let cmds = vec![
            VideoCommand::SetSpeed {
                picture_id: 7,
                speed_pct: 150,
            },
            VideoCommand::SeekMs {
                picture_id: 7,
                time_ms: 2_500,
            },
            VideoCommand::SetVolume {
                picture_id: 7,
                volume_pct: 80,
            },
        ];
        for c in &cmds {
            bridge.pending_video_commands.push_back(c.clone());
        }
        let drained = bridge.drain_video_commands();
        assert_eq!(drained, cmds);
        assert!(bridge.drain_video_commands().is_empty());

        // Verify exact serde externally-tagged JSON shape consumed by `wolf-worker.mjs`.
        let json: serde_json::Value = serde_json::to_value(&drained).unwrap();
        assert_eq!(json[0]["SetSpeed"]["picture_id"], 7);
        assert_eq!(json[0]["SetSpeed"]["speed_pct"], 150);
        assert_eq!(json[1]["SeekMs"]["picture_id"], 7);
        assert_eq!(json[1]["SeekMs"]["time_ms"], 2_500);
        assert_eq!(json[2]["SetVolume"]["picture_id"], 7);
        assert_eq!(json[2]["SetVolume"]["volume_pct"], 80);
    }

    #[test]
    fn phase2_font_weight_timings_and_gamepad_pov_lstick_bits() {
        let mut bridge = WebHostBridge::new("scope:weight-timings-pad", 44100).unwrap();
        bridge
            .register_font_bytes(build_minimal_ttf('A'), Some(0))
            .unwrap();

        let mk_text_scene = |weight: u8| {
            let mut scene = RenderScene::new(32, 32);
            scene.font_weight = weight;
            scene.text_overlays.push(DynamicTextOverlay {
                picture_id: 77,
                revision: 1,
                text: "A".into(),
                rect: [0.0, 0.0, 32.0, 32.0],
                canvas_size: [32, 32],
                font_size: 20,
                color: [255, 255, 255, 255],
                runs: Vec::new(),
            });
            scene.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(77),
                texture: TextureRef::DynamicText {
                    picture_id: 77,
                    revision: 1,
                },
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
            scene
        };

        bridge.render_scene(mk_text_scene(5)).unwrap();
        let ink_w5: u64 = (0..32)
            .flat_map(|y| (0..32).map(move |x| (x, y)))
            .map(|(x, y)| u64::from(bridge.screen_pixel_rgb(x, y).unwrap()[0]))
            .sum();
        bridge.render_scene(mk_text_scene(9)).unwrap();
        let ink_w9: u64 = (0..32)
            .flat_map(|y| (0..32).map(move |x| (x, y)))
            .map(|(x, y)| u64::from(bridge.screen_pixel_rgb(x, y).unwrap()[0]))
            .sum();
        assert!(
            ink_w9 > ink_w5,
            "Sys[125] font_weight=9 must re-rasterize bolder text (ink {ink_w9} > {ink_w5})"
        );

        // Frame timings clamp negatives and persist.
        bridge.set_prev_frame_timings_us(1234, 567);
        assert_eq!(bridge.last_frame_timings_us(), (1234, 567));
        bridge.set_prev_frame_timings_us(-5, -10);
        assert_eq!(bridge.last_frame_timings_us(), (0, 0));

        // Gamepad POV (bits 20..23) & L-stick (bits 24..27) bit-packing survives `set_gamepad`.
        let pov_up: u32 = 0x01 << 20;
        let lstick_right: u32 = 0x08 << 24;
        bridge.set_gamepad(true, 0x01 | 0x08, (1 << 4) | pov_up | lstick_right);
        let input = bridge.input_state();
        assert_eq!(input.pad_pov_dpad(), 0x01);
        assert_eq!(input.pad_lstick_dpad(), 0x08);
        assert!(input.is_pad_button_down(301));
        assert_eq!(
            input.logical.directions[1], 9,
            "Up + Right must resolve to dir8=9"
        );
    }

    #[test]
    fn lazy_fallback_font_triggers_on_empty_or_missing_glyph_and_invalidates_text_cache() {
        // 1. Fresh bridge with zero fonts -> needs_fallback_font() is immediately true.
        let mut bridge = WebHostBridge::new("scope:lazy-font", 44100).unwrap();
        assert_eq!(bridge.font_face_count(), 0);
        assert!(!bridge.is_fallback_font_registered());
        assert!(bridge.needs_fallback_font());

        // 2. Mount VFS containing a bundled Latin-only font ('A') and autoload it.
        //    Bundled VFS fonts must NOT mark `fallback_font_registered` true.
        let bundled_ttf = build_minimal_ttf('A');
        let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![(
            "Data/Fonts/LatinOnly.ttf".to_owned(),
            Arc::new(wolf_vfs::MemorySource::new(bundled_ttf)),
        )];
        bridge.mount_sources(sources, &[]).unwrap();
        assert_eq!(bridge.autoload_vfs_fonts(), 1);
        // Autoload is idempotent per mount.
        assert_eq!(bridge.autoload_vfs_fonts(), 1);
        assert_eq!(bridge.font_face_count(), 1);
        assert!(!bridge.is_fallback_font_registered());
        assert!(
            !bridge.needs_fallback_font(),
            "bundled font satisfies initial boot without downloading fallback font.ttf"
        );

        // 3. Measuring & rendering text covered by the bundled font keeps needs_fallback_font false.
        let style = TextMeasureStyle {
            font_size: 20,
            font_face: 0,
            outline_width: 0,
            ..TextMeasureStyle::default()
        };
        TextMetricsProvider::measure_text(&mut bridge, "A   \n", &style).unwrap();
        assert!(!bridge.needs_fallback_font());

        let mk_scene = |text: &str, rev: u64| {
            let mut scene = RenderScene::new(32, 32);
            scene.text_overlays.push(DynamicTextOverlay {
                picture_id: 91,
                revision: rev,
                text: text.into(),
                rect: [0.0, 0.0, 32.0, 32.0],
                canvas_size: [32, 32],
                font_size: 20,
                color: [255, 255, 255, 255],
                runs: Vec::new(),
            });
            scene.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(91),
                texture: TextureRef::DynamicText {
                    picture_id: 91,
                    revision: rev,
                },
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
            scene
        };
        let sum_ink = |b: &WebHostBridge| -> u64 {
            (0..32)
                .flat_map(|y| (0..32).map(move |x| (x, y)))
                .map(|(x, y)| u64::from(b.screen_pixel_rgb(x, y).unwrap()[0]))
                .sum()
        };

        bridge.render_scene(mk_scene("A", 1)).unwrap();
        assert!(!bridge.needs_fallback_font());
        assert!(sum_ink(&bridge) > 0, "covered glyph 'A' must render ink");

        // 4. Rendering a missing CJK glyph ('漢') flips needs_fallback_font() to true.
        bridge.render_scene(mk_scene("漢", 2)).unwrap();
        assert!(
            bridge.needs_fallback_font(),
            "missing glyph '漢' must flip needs_fallback_font() true"
        );
        let ink_before = sum_ink(&bridge);
        assert_eq!(
            ink_before, 0,
            "missing glyph renders zero ink before fallback arrives"
        );

        // 5. Dynamically register host fallback font (`slot = None`):
        //    clears glyph/DynamicText caches and re-renders the EXACT same revision cleanly!
        bridge
            .register_font_bytes(build_minimal_ttf('漢'), None)
            .unwrap();
        assert!(bridge.is_fallback_font_registered());
        assert!(!bridge.needs_fallback_font());
        assert!(!bridge.renderer().has_texture(&TextureRef::DynamicText {
            picture_id: 91,
            revision: 2,
        }));

        bridge.present_current_scene().unwrap();
        let ink_after = sum_ink(&bridge);
        assert!(
            ink_after > 0,
            "same DynamicText revision must re-rasterize with non-zero ink after fallback font arrives (before={ink_before}, after={ink_after})"
        );

        // 6. Once fallback font is registered, unknown glyphs never re-trigger needs_fallback_font().
        TextMetricsProvider::measure_text(&mut bridge, "龍", &style).unwrap();
        bridge.render_scene(mk_scene("龍", 3)).unwrap();
        assert!(!bridge.needs_fallback_font());
    }

    #[test]
    fn overlay_font_at_slot_zero_defers_fallback_until_glyph_miss_and_keeps_slot_pinned() {
        let mut bridge = WebHostBridge::new("scope:overlay-lazy-font", 44100).unwrap();
        let overlay_ids = bridge
            .register_font_bytes(build_minimal_ttf('A'), Some(0))
            .unwrap();
        assert_eq!(bridge.font_face_count(), 1);
        assert!(!bridge.is_fallback_font_registered());
        assert!(!bridge.needs_fallback_font());

        let style = TextMeasureStyle {
            font_size: 16,
            font_face: 0,
            outline_width: 0,
            ..TextMeasureStyle::default()
        };
        TextMetricsProvider::measure_text(&mut bridge, "A", &style).unwrap();
        assert!(!bridge.needs_fallback_font());

        TextMetricsProvider::measure_text(&mut bridge, "漢", &style).unwrap();
        assert!(bridge.needs_fallback_font());

        bridge
            .register_font_bytes(build_minimal_ttf('漢'), None)
            .unwrap();
        assert!(bridge.is_fallback_font_registered());
        assert!(!bridge.needs_fallback_font());
        assert_eq!(
            bridge.font_bank().slot_font(0),
            Some(overlay_ids[0]),
            "lazy fallback font must never overwrite pinned overlay slot 0"
        );
    }

    #[test]
    fn inline_image_spec_cut_div_and_animated_frame_stepping_in_host_bridge() {
        use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun};
        use wolf_core::rich_text::TextAlign;

        // 4x4 sprite sheet split into 2x2 colored quadrants:
        // cell 1 (TL, 0..2,0..2) = Red   [240, 20, 20, 255]
        // cell 2 (TR, 2..4,0..2) = Green [20, 220, 40, 255]
        // cell 3 (BL, 0..2,2..4) = Blue  [30, 60, 240, 255]
        // cell 4 (BR, 2..4,2..4) = Gold  [240, 210, 30, 255]
        let mut rgba = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let color = match (x >= 2, y >= 2) {
                    (false, false) => [240, 20, 20, 255],
                    (true, false) => [20, 220, 40, 255],
                    (false, true) => [30, 60, 240, 255],
                    (true, true) => [240, 210, 30, 255],
                };
                let off = (y * 4 + x) * 4;
                rgba[off..off + 4].copy_from_slice(&color);
            }
        }
        let png = encode_png(&RgbaImage::new(4, 4, rgba).unwrap()).unwrap();

        let mut bridge = WebHostBridge::new("scope:inline-spec", 44100).unwrap();
        let sources: Vec<(String, Arc<dyn RandomAccessSource>)> = vec![(
            "Data/Pic/quads.png".to_owned(),
            Arc::new(wolf_vfs::MemorySource::new(png)),
        )];
        bridge.mount_sources(sources, &[]).unwrap();

        // `measure_inline_image` strips `<DIV/...>` prefix transparently.
        assert_eq!(
            bridge
                .measure_inline_image("<DIV/X2/Y2/4>Pic/quads.png")
                .unwrap(),
            [4, 4]
        );

        let make_scene = || {
            let mut scene = RenderScene::new(16, 8);
            scene.text_overlays.push(DynamicTextOverlay {
                picture_id: 55,
                revision: 1,
                text: String::new(),
                rect: [0.0, 0.0, 16.0, 8.0],
                canvas_size: [16, 8],
                font_size: 16,
                color: [255, 255, 255, 255],
                runs: vec![
                    // <CUT/X2-4/Y0-2> -> TR Green
                    DynamicTextRun {
                        kind: DynamicTextRunKind::InlineImage {
                            path: "<CUT/X2-4/Y0-2>Pic/quads.png".into(),
                        },
                        x: 0,
                        y: 0,
                        backbuffer_offset: [0, 0],
                        width: 2,
                        height: 2,
                        align: TextAlign::Left,
                    },
                    // <DIV/X2/Y2/4> -> 1-based cell 4 = BR Gold
                    DynamicTextRun {
                        kind: DynamicTextRunKind::InlineImage {
                            path: "<DIV/X2/Y2/4>Pic/quads.png".into(),
                        },
                        x: 4,
                        y: 0,
                        backbuffer_offset: [0, 0],
                        width: 2,
                        height: 2,
                        align: TextAlign::Left,
                    },
                    // <ANIME/X2/Y2/2> -> cycles Red -> Green -> Blue -> Gold every 2 frames
                    DynamicTextRun {
                        kind: DynamicTextRunKind::InlineImage {
                            path: "<ANIME/X2/Y2/2>Pic/quads.png".into(),
                        },
                        x: 8,
                        y: 0,
                        backbuffer_offset: [0, 0],
                        width: 2,
                        height: 2,
                        align: TextAlign::Left,
                    },
                ],
            });
            scene.quads.push(DrawQuad {
                layer: RenderLayer::UiPicture(55),
                texture: TextureRef::DynamicText {
                    picture_id: 55,
                    revision: 1,
                },
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 16.0,
                    height: 8.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            });
            scene
        };

        let expected_anime = [
            [240, 20, 20],  // frame 0: step 0 -> cell 0 (Red)
            [240, 20, 20],  // frame 1: step 0 -> cell 0 (Red, cache hit)
            [20, 220, 40],  // frame 2: step 1 -> cell 1 (Green)
            [20, 220, 40],  // frame 3: step 1 -> cell 1 (Green)
            [30, 60, 240],  // frame 4: step 2 -> cell 2 (Blue)
            [30, 60, 240],  // frame 5: step 2 -> cell 2 (Blue)
            [240, 210, 30], // frame 6: step 3 -> cell 3 (Gold)
            [240, 210, 30], // frame 7: step 3 -> cell 3 (Gold)
            [240, 20, 20],  // frame 8: step 4 -> wraps to cell 0 (Red)
        ];

        for (frame_idx, expected_rgb) in expected_anime.into_iter().enumerate() {
            bridge.render_scene(make_scene()).unwrap();
            assert_eq!(
                bridge.screen_pixel_rgb(0, 0),
                Some([20, 220, 40]),
                "frame {frame_idx}: <CUT> TR must be green"
            );
            assert_eq!(
                bridge.screen_pixel_rgb(4, 0),
                Some([240, 210, 30]),
                "frame {frame_idx}: <DIV/X2/Y2/4> BR must be gold"
            );
            assert_eq!(
                bridge.screen_pixel_rgb(8, 0),
                Some(expected_rgb),
                "frame {frame_idx}: <ANIME/X2/Y2/2> must step with same picture_id/revision"
            );
        }
    }

    #[test]
    fn audio_extension_hint_handles_multibyte_utf8_and_wolfx_suffixes() {
        assert_eq!(audio_extension_hint("SE/光の柱.ogg"), Some("ogg"));
        assert_eq!(audio_extension_hint("BGM/光の柱.flac.WOLFX"), Some("flac"));
        assert_eq!(audio_extension_hint("SE/光.mp3"), Some("mp3"));
        assert_eq!(audio_extension_hint("BGM/曲.opus.wolfx"), Some("opus"));
        assert_eq!(audio_extension_hint("SE/無拡張子"), None);
    }

    #[test]
    fn video_close_deferred_until_after_same_tick_screenshot_capture() {
        // Simulates ChronoDomino's Stage 1 battle transition: tick T-1 draws a video picture
        // (11001), then tick T closes that video picture AND captures `<SCREENSHOT>` on the
        // same tick. Deferred eviction ensures `capture_screen` sees frame 46 cleanly before
        // VRAM cleanup, retains `gpu_video_textures[11001]` for captured-scene replay, and
        // evicts unreferenced closed video pictures (11002).
        let mut bridge = WebHostBridge::new("scope:video-close-screenshot", 44100).unwrap();
        let vid_tex = TextureRef::Video {
            picture_id: 11001,
            frame_index: 46,
        };
        let magenta = [220u8, 40, 200, 255];
        bridge
            .renderer
            .upload_rgba_texture(vid_tex.clone(), 1, 1, &magenta)
            .unwrap();
        bridge.gpu_video_textures.insert(
            11001,
            SoftwareTexture {
                width: 1,
                height: 1,
                rgba: magenta.to_vec(),
            },
        );
        bridge.gpu_video_textures.insert(
            11002,
            SoftwareTexture {
                width: 1,
                height: 1,
                rgba: [10, 20, 30, 255].to_vec(),
            },
        );

        let mut prev_scene = RenderScene::new(16, 16);
        prev_scene.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(11001),
            texture: vid_tex,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 16.0,
            },
            uv: UvRect::FULL,
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(prev_scene).unwrap();
        assert_eq!(bridge.screen_pixel_rgb(4, 4), Some([220, 40, 200]));

        // Tick T: `<SCREENSHOT>` capture references tick T-1 while video 11001 & 11002 close
        // after `render_scene` finishes capturing.
        let mut cap_scene = RenderScene::new(16, 16);
        cap_scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::ScreenCapture { capture_id: 1 },
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 16.0,
            },
            uv: UvRect::FULL,
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        bridge.render_scene(cap_scene).unwrap();
        let closed = BTreeSet::from([11001, 11002]);
        bridge.evict_closed_video_textures(&closed);
        assert_eq!(
            bridge.screen_pixel_rgb(4, 4),
            Some([220, 40, 200]),
            "captured <SCREENSHOT> must preserve tick T-1 video frame before eviction"
        );
        assert!(
            bridge.captured_scenes.contains_key(&1),
            "captured scene must be retained for software screenshot replay"
        );
        assert!(
            bridge.gpu_video_textures.contains_key(&11001),
            "captured video frame must remain in gpu_video_textures for software replay"
        );
        assert!(
            !bridge.gpu_video_textures.contains_key(&11002),
            "unreferenced closed video must be evicted from gpu_video_textures"
        );
    }
}
