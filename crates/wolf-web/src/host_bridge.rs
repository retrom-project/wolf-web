//! Unified browser/headless host bridge tying together `wolf-vfs`, `wolf-media`,
//! `wolf-core` (`WolfEngine`), and `wolf-render` for Retrom's `wolf-host-v1` ABI.

mod assets;
mod audio;
mod fonts;
mod input;
mod lifecycle;
mod scene_render;
mod telemetry;
mod text_raster;
mod video;
#[cfg(test)]
mod video_tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use wolf_core::engine::{EngineError, WolfEngine};
use wolf_core::host::{
    AssetHost, Diagnostic, DiagnosticSeverity, HapticCommand, HostError, InputState, PointerState,
    VideoCommand, push_diagnostic_dedup_deque,
};
use wolf_core::native_sav::{
    DEFAULT_EXPORT_ENCRYPTION_MODE, DEFAULT_EXPORT_SAVE_VERSION, NativeSavExportOptions,
    NativeSavExportResult, decode_native_sav_with_encoding, decrypt_native_sav, encode_native_sav,
    export_snapshot_to_native_sav_with_metadata,
};
use wolf_core::render_scene::{RenderScene, TextureRef};
use wolf_core::save::EngineSnapshot;
use wolf_core::world::DatabaseBank;
use wolf_media::{AudioClip, FontBank, RustySynthMidi, SoftwareMixer, VoiceId};
use wolf_render::software::SoftwareTexture;
use wolf_vfs::{WolfVersionInfo, WolfVfs};

pub use assets::VfsAssetStore;
pub use telemetry::{
    BakedFilterCacheTelemetry, CompatTelemetry, GameMetadataTelemetry, RuntimeTelemetrySnapshot,
    SanitizedDiagnosticEntry, TextureAtlasTelemetry, TextureCacheTelemetry,
};
pub use video::{MAX_VIDEO_CHUNK_BYTES, OGV_STREAMING_THRESHOLD_BYTES};

use crate::error::WebHostError;
use crate::renderer::{RenderBackendKind, WebRenderer};
use crate::sab_source::SharedBlockCache;
use crate::save_store::{
    SaveExport, SaveStatus, WebSaveStore, base64_encode, normalize_save_path, slot_save_path,
};
use audio::{BoundedByteLru, PendingMidiPlayback};

/// Retrom browser host ABI string exported by `platform/web/wolf.mjs` and `wolf-web`.
pub const WOLF_HOST_ABI: &str = "wolf-host-v1";
/// Default decoded short-SE PCM LRU cache budget (`16 MiB`) to keep WASM heap usage bounded.
pub const DEFAULT_AUDIO_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum decoded stereo `f32` PCM size (`1 MiB`, ~= 3 s @ 44.1 kHz) eligible for the SE PCM
/// cache; larger SE clips (and all BGM/BGS tracks) stream directly via `AudioStream`.
pub const MAX_CACHED_SE_PCM_BYTES: usize = 1024 * 1024;
/// Default compressed encoded-audio LRU cache budget (`8 MiB`) for preloaded/streaming tracks.
pub const DEFAULT_ENCODED_AUDIO_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum retained runtime diagnostics in the bounded ring buffer.
const MAX_RETAINED_DIAGNOSTICS: usize = 256;
/// Maximum retained pre-capture [`RenderScene`] snapshots for deterministic GPU screenshots
/// when the active scene references `TextureRef::ScreenCapture` (e.g., menu/transition backdrops).
const MAX_RETAINED_CAPTURE_SCENES: usize = 16;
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

const fn default_can_cancel() -> bool {
    true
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
    #[serde(default = "default_can_cancel")]
    pub can_cancel: bool,
}

/// User response returned from `platform/web/dialogs.mjs` (`text: None` = cancelled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextInputAnswer {
    pub id: u32,
    pub text: Option<String>,
}

/// Request parameters for exporting a PC native WOLF `.sav` binary from [`WebHostBridge`].
///
/// When both `slot` and `path` are `None`, exports the live booted engine state. When `slot` or
/// `path` is set, reads that entry from [`WebSaveStore`] and converts `WLFWEB01` snapshots (or
/// returns/re-encodes existing native `.sav` files) into a PC native `.sav` binary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSavHostExportRequest {
    /// Optional numbered save slot (`0..=99`) inside `WebSaveStore` (`Save/SaveDataNN.sav`).
    #[serde(default)]
    pub slot: Option<u32>,
    /// Optional virtual save path inside `WebSaveStore` (e.g. `"save/savedata01.sav"`).
    #[serde(default)]
    pub path: Option<String>,
    /// Optional WOLF `.sav` schema version override (inferred from booted game when omitted).
    #[serde(default)]
    pub save_version: Option<u16>,
    /// Optional encryption mode override (`0..=3`; inferred from booted game when omitted).
    #[serde(default)]
    pub encryption_mode: Option<u8>,
    /// Optional UTF-8 flag override (inferred from booted game when omitted).
    #[serde(default)]
    pub is_utf8: Option<bool>,
    /// Optional `.sav` header title override.
    #[serde(default)]
    pub title: Option<String>,
}

/// Host payload for exporting a PC native WOLF `.sav` binary, carrying `midEventLossyWarning`
/// so frontends can advise using the in-game save menu (`op=220`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSavHostExport {
    /// Canonical RFC 4648 base64-encoded encrypted PC native `.sav` binary.
    pub data: String,
    /// Unencoded byte length of the encrypted `.sav` binary.
    pub byte_length: usize,
    /// `true` when exported mid-event with an active VM call stack or blocking event wait.
    pub mid_event_lossy_warning: bool,
    /// Suggested PC `.sav` filename (e.g. `"SaveData01.sav"`).
    pub filename: String,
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
    /// Active lazy random-access VFS streams backing chunked `> 2 MiB` `.ogv` playback.
    video_streams: video::VideoStreamStore,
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
    pending_haptic_commands: VecDeque<HapticCommand>,
    pending_stuck_reports: VecDeque<wolf_core::stuck::StuckReport>,
    diagnostics: VecDeque<Diagnostic>,
    /// Binary layout/version metadata detected during the most recent `mount_sources` call.
    mount_version: Option<WolfVersionInfo>,
    /// Cumulative count of completed GPU device-lost recoveries / backend fallbacks.
    device_recovery_count: u32,
    /// Optional host wall clock `(unix_utc_secs, local_tz_offset_secs)` forwarded into `WolfEngine`.
    wall_clock: Option<(i64, i32)>,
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
            video_streams: video::VideoStreamStore::default(),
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
            pending_haptic_commands: VecDeque::new(),
            pending_stuck_reports: VecDeque::new(),
            diagnostics: VecDeque::new(),
            mount_version: None,
            device_recovery_count: 0,
            wall_clock: None,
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

    /// Forward real host wall-clock time (`unix_utc_secs`, `local_tz_offset_secs` east of UTC)
    /// into [`WolfEngine`] so `Sys[77..=82]` reflect local/UTC date and time.
    pub fn set_wall_clock(&mut self, unix_utc_secs: i64, local_tz_offset_secs: i32) {
        self.wall_clock = Some((unix_utc_secs, local_tz_offset_secs));
        if let Some(engine) = self.engine.as_mut() {
            engine.set_wall_clock(unix_utc_secs, local_tz_offset_secs);
        }
    }

    /// Drain pending host video playback commands emitted by [`WolfEngine`].
    pub fn drain_video_commands(&mut self) -> Vec<VideoCommand> {
        let cmds: Vec<VideoCommand> = self.pending_video_commands.drain(..).collect();
        for cmd in &cmds {
            if let VideoCommand::Close { picture_id } = cmd {
                self.video_streams.close(*picture_id);
            }
        }
        cmds
    }

    /// Drain pending gamepad haptic vibration commands (`op=1000 sub=9`) emitted by [`WolfEngine`].
    pub fn drain_haptic_commands(&mut self) -> Vec<HapticCommand> {
        self.pending_haptic_commands.drain(..).collect()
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
            self.pending_haptic_commands.clear();
            self.pending_haptic_commands.push_back(HapticCommand::Stop);
        }
    }

    /// Queue a WOLF `122` in-game text input dialog for the DOM overlay (`dialogs.mjs`).
    pub fn request_text_input(
        &mut self,
        prompt: impl Into<String>,
        initial: impl Into<String>,
        max_chars: Option<u32>,
        numeric: bool,
        can_cancel: bool,
    ) -> TextInputRequest {
        let id = self.next_dialog_id;
        self.next_dialog_id = self.next_dialog_id.wrapping_add(1).max(1);
        let req = TextInputRequest {
            id,
            prompt: prompt.into(),
            initial: initial.into(),
            max_chars,
            numeric,
            can_cancel,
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

    /// Return `true` when the booted engine currently has an active mid-event VM call stack or
    /// blocking event wait that PC native `.sav` export cannot serialize losslessly.
    pub fn has_active_mid_event_stack(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|engine| engine.create_snapshot().has_active_mid_event_stack())
    }

    /// Infer target PC native `.sav` export defaults from the booted game's encoding and version
    /// (`WOLF 2.x` -> `sver=128, mode=0x00, legacy MBCS`; `WOLF 3.x` -> `sver=140/147/158/160`).
    pub fn default_native_sav_export_options(&self) -> NativeSavExportOptions {
        let mut opts = NativeSavExportOptions::default();
        let Some(engine) = self.engine.as_ref() else {
            return opts;
        };
        opts.is_utf8 = engine.world.is_utf8;
        opts.text_encoding = engine.world.text_encoding;
        let ver = engine.game_config.native_version_word().unwrap_or(0);
        let (save_version, encryption_mode) = if !opts.is_utf8 && ver < 300 {
            (128, 0x00)
        } else if ver >= 370 {
            (160, 0x03)
        } else if (300..331).contains(&ver) {
            (140, 0x01)
        } else if (331..350).contains(&ver) {
            (147, 0x02)
        } else {
            (DEFAULT_EXPORT_SAVE_VERSION, DEFAULT_EXPORT_ENCRYPTION_MODE)
        };
        opts.save_version = save_version;
        opts.encryption_mode = encryption_mode;
        opts
    }

    /// Export the live booted engine snapshot as an encrypted PC native WOLF `.sav` binary with
    /// fidelity metadata (`mid_event_lossy_warning`).
    pub fn export_native_sav(
        &self,
        opts: &NativeSavExportOptions,
    ) -> Result<NativeSavExportResult, WebHostError> {
        let Some(engine) = self.engine.as_ref() else {
            return Err(WebHostError::InvalidConfig(
                "wolf engine is not booted".into(),
            ));
        };
        let snapshot = engine.create_snapshot();
        export_snapshot_to_native_sav_with_metadata(&snapshot, opts)
            .map_err(|err| WebHostError::Engine(EngineError::Save(err)))
    }

    /// Export the live booted engine snapshot as a JSON-friendly base64 PC native `.sav` payload
    /// carrying `midEventLossyWarning` metadata for frontend UI banners.
    pub fn export_native_sav_payload(
        &self,
        opts: &NativeSavExportOptions,
    ) -> Result<NativeSavHostExport, WebHostError> {
        let exported = self.export_native_sav(opts)?;
        Ok(NativeSavHostExport {
            byte_length: exported.bytes.len(),
            data: base64_encode(&exported.bytes),
            mid_event_lossy_warning: exported.mid_event_lossy_warning,
            filename: "SaveData01.sav".to_owned(),
        })
    }

    fn resolve_native_export_options(
        &self,
        req: &NativeSavHostExportRequest,
    ) -> Result<(NativeSavExportOptions, bool), WebHostError> {
        let mut opts = self.default_native_sav_export_options();
        let has_override = req.save_version.is_some()
            || req.encryption_mode.is_some()
            || req.is_utf8.is_some()
            || req.title.is_some();
        if let Some(ver) = req.save_version {
            if ver == 0 {
                return Err(WebHostError::InvalidConfig(
                    "saveVersion must be non-zero".into(),
                ));
            }
            opts.save_version = ver;
        }
        if let Some(mode) = req.encryption_mode {
            if mode > 0x03 {
                return Err(WebHostError::InvalidConfig(format!(
                    "unsupported native sav encryptionMode {mode} (expected 0..=3)"
                )));
            }
            opts.encryption_mode = mode;
        }
        if let Some(is_utf8) = req.is_utf8 {
            opts.is_utf8 = is_utf8;
        }
        if let Some(ref title) = req.title {
            opts.title = Some(title.clone());
        }
        Ok((opts, has_override))
    }

    fn resolve_native_export_target(
        req: &NativeSavHostExportRequest,
    ) -> Result<Option<(String, String)>, WebHostError> {
        if req.slot.is_some() && req.path.is_some() {
            return Err(WebHostError::InvalidConfig(
                "exportNativeSave accepts either slot or path, not both".into(),
            ));
        }
        if let Some(slot) = req.slot {
            let filename = if slot == 0 {
                "SaveData.sav".to_owned()
            } else {
                format!("SaveData{slot:02}.sav")
            };
            return Ok(Some((slot_save_path(slot), filename)));
        }
        let Some(ref raw_path) = req.path else {
            return Ok(None);
        };
        let norm = normalize_save_path(raw_path)?;
        let base = raw_path
            .trim()
            .replace('\\', "/")
            .rsplit('/')
            .next()
            .unwrap_or("SaveData01.sav")
            .to_owned();
        let filename = if base.to_ascii_lowercase().ends_with(".sav") {
            base
        } else {
            format!("{base}.sav")
        };
        Ok(Some((norm, filename)))
    }

    /// Export either the live booted engine state or a specific [`WebSaveStore`] slot/path as a
    /// PC native WOLF `.sav` binary using engine-inferred defaults and optional request overrides.
    pub fn export_native_sav_with_request(
        &self,
        req: &NativeSavHostExportRequest,
    ) -> Result<NativeSavHostExport, WebHostError> {
        let target = Self::resolve_native_export_target(req)?;
        let (opts, has_override) = self.resolve_native_export_options(req)?;
        let Some((norm_path, filename)) = target else {
            return self.export_native_sav_payload(&opts);
        };
        let Some(raw) = self.save_store.read_file(&norm_path)? else {
            return Err(WebHostError::InvalidConfig(format!(
                "save entry not found: {norm_path}"
            )));
        };
        if decrypt_native_sav(raw).is_some() {
            let bytes = if has_override {
                let template = self
                    .engine
                    .as_ref()
                    .map_or_else(DatabaseBank::default, |e| e.world.databases.clone());
                let decoded = decode_native_sav_with_encoding(raw, &template, opts.text_encoding)
                    .ok_or_else(|| {
                    WebHostError::InvalidConfig(format!(
                        "failed to decode native sav entry: {norm_path}"
                    ))
                })?;
                encode_native_sav(&decoded, &opts)
                    .map_err(|err| WebHostError::Engine(EngineError::Save(err)))?
            } else {
                raw.to_vec()
            };
            return Ok(NativeSavHostExport {
                byte_length: bytes.len(),
                data: base64_encode(&bytes),
                mid_event_lossy_warning: false,
                filename,
            });
        }
        let snapshot = EngineSnapshot::decode(raw)
            .map_err(|err| WebHostError::Engine(EngineError::Save(err)))?;
        let exported = export_snapshot_to_native_sav_with_metadata(&snapshot, &opts)
            .map_err(|err| WebHostError::Engine(EngineError::Save(err)))?;
        Ok(NativeSavHostExport {
            byte_length: exported.bytes.len(),
            data: base64_encode(&exported.bytes),
            mid_event_lossy_warning: exported.mid_event_lossy_warning,
            filename,
        })
    }

    /// Acknowledge a persisted `GAME_SAVE` revision.
    pub fn acknowledge_save(&mut self, revision: &str) {
        self.save_store.acknowledge(revision);
    }

    fn push_diagnostic(&mut self, diag: Diagnostic) {
        push_diagnostic_dedup_deque(&mut self.diagnostics, diag, MAX_RETAINED_DIAGNOSTICS);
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

    fn is_pro_mode(&self) -> bool {
        self.assets.is_pro_mode()
    }
}

#[cfg(test)]
mod tests;
