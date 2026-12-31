//! `wasm-bindgen` entry points for `platform/web/wolf-worker.mjs` (`wolf-host-v1` ABI).

use std::sync::{Arc, Once};

use wasm_bindgen::prelude::*;
use web_sys::OffscreenCanvas;
use wolf_core::engine::EngineConfig;
use wolf_core::host::ExecutionMode;

use crate::host_bridge::{ManifestFileEntry, WOLF_HOST_ABI, WebHostBridge};
use crate::renderer::{RendererPreference, WebRenderer};
use crate::sab_source::{JsSabRangeReader, SabRandomAccessSource};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console)]
    fn error(s: &str);
}

static PANIC_HOOK_ONCE: Once = Once::new();

fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let msg = format!("[wolf-web panic] {info}");
            let _ = js_sys::Reflect::set(
                &js_sys::global(),
                &JsValue::from_str("__wolfLastPanic"),
                &JsValue::from_str(&msg),
            );
            error(&msg);
        }));
    });
}

fn to_js_err(err: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&err.to_string())
}

fn current_browser_wall_clock() -> (i64, i32) {
    let now = js_sys::Date::new_0();
    let utc_secs = (now.get_time() / 1000.0).floor() as i64;
    // JS `getTimezoneOffset()` returns minutes west of UTC (e.g. UTC+8 => -480);
    // `WolfEngine::set_wall_clock` expects seconds east of UTC (e.g. UTC+8 => +28800).
    let tz_offset_secs = -(now.get_timezone_offset().round() as i32).saturating_mul(60);
    (utc_secs, tz_offset_secs)
}

/// Return the Retrom host ABI string (`"wolf-host-v1"`).
#[wasm_bindgen]
pub fn host_abi() -> String {
    WOLF_HOST_ABI.to_owned()
}

/// Dedicated-Worker WebAssembly session handle bridging `platform/web/wolf-worker.mjs`
/// to `wolf-vfs`, `wolf-media`, `wolf-render`, and `wolf-core`.
#[wasm_bindgen]
pub struct WolfWebSession {
    bridge: WebHostBridge,
    closed: bool,
}

#[wasm_bindgen]
impl WolfWebSession {
    /// Construct a new session bound to Retrom's content `scope`, audio `sample_rate`,
    /// and optional restored uncompressed `GAME_SAVE` snapshot JSON.
    #[wasm_bindgen(constructor)]
    pub fn new(
        scope: String,
        sample_rate: u32,
        restore_json: Option<String>,
    ) -> Result<WolfWebSession, JsValue> {
        install_panic_hook();
        let _ = js_sys::Reflect::set(
            &js_sys::global(),
            &JsValue::from_str("__wolfLastPanic"),
            &JsValue::NULL,
        );
        let bridge =
            WebHostBridge::with_restored_snapshot_json(scope, sample_rate, restore_json.as_deref())
                .map_err(to_js_err)?;
        Ok(Self {
            bridge,
            closed: false,
        })
    }

    /// Attach a Worker `OffscreenCanvas`, automatically negotiating
    /// `WebGPU -> WebGL2 -> OffscreenCanvas 2D / SoftwareRenderer`.
    /// Returns the selected backend name (`"webgpu"`, `"webgl2"`, or `"software2d"`).
    pub async fn attach_canvas(
        &mut self,
        canvas: OffscreenCanvas,
        width: u32,
        height: u32,
        preference: &str,
    ) -> Result<String, JsValue> {
        let pref = RendererPreference::parse(preference);
        let renderer =
            WebRenderer::attach_offscreen_canvas(canvas, [width.max(1), height.max(1)], pref)
                .await
                .map_err(to_js_err)?;
        let name = renderer.backend_kind().as_str().to_owned();
        self.bridge.set_renderer(renderer);
        Ok(name)
    }

    /// Mount Retrom Content I/O manifest entries (`[{ path, sizeBytes }]`) using lazy
    /// [`SabRandomAccessSource`] readers sharing a single 16 MiB 64 KiB block LRU cache.
    ///
    /// Returns a JSON-serialized [`crate::MountSummary`].
    pub fn mount_sab_files(
        &mut self,
        entries_json: &str,
        overlay_roots_json: Option<String>,
    ) -> Result<String, JsValue> {
        let entries: Vec<ManifestFileEntry> =
            serde_json::from_str(entries_json).map_err(to_js_err)?;
        let overlay_roots: Vec<String> = match overlay_roots_json {
            Some(ref raw) if !raw.trim().is_empty() => {
                serde_json::from_str(raw).map_err(to_js_err)?
            }
            _ => Vec::new(),
        };

        let shared_cache = Arc::clone(self.bridge.sab_cache());
        let mut sources = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.into_iter().enumerate() {
            let file_id =
                u32::try_from(idx).map_err(|_| to_js_err("manifest file count overflow"))?;
            let reader: Arc<dyn crate::SyncRangeReader> = Arc::new(JsSabRangeReader::new(file_id));
            let source: Arc<dyn wolf_vfs::RandomAccessSource> =
                Arc::new(SabRandomAccessSource::with_shared_cache(
                    file_id,
                    entry.size_bytes,
                    reader,
                    Arc::clone(&shared_cache),
                ));
            sources.push((entry.path, source));
        }

        let summary = self
            .bridge
            .mount_sources(sources, &overlay_roots)
            .map_err(to_js_err)?;
        serde_json::to_string(&summary).map_err(to_js_err)
    }

    /// Register a `.ttf`, `.otf`, `.ttc`, or encrypted `.wolfx` font blob.
    /// Takes ownership of the transferred byte buffer directly so large CJK fonts
    /// do not trigger a second simultaneous allocation in WASM linear memory.
    /// Returns the number of font faces loaded.
    pub fn register_font(&mut self, bytes: Vec<u8>, slot: Option<u32>) -> Result<usize, JsValue> {
        let ids = self
            .bridge
            .register_font_bytes(bytes, slot.map(|s| s as usize))
            .map_err(to_js_err)?;
        Ok(ids.len())
    }

    /// Return the total number of loaded font faces (host + overlay + bundled VFS fonts).
    pub fn font_face_count(&self) -> usize {
        self.bridge.font_face_count()
    }

    /// Auto-discover and register bundled `.ttf`/`.otf`/`.ttc`/`.wolfx` fonts from the mounted VFS.
    /// Idempotent per mount; returns the number of bundled VFS font faces loaded.
    pub fn autoload_vfs_fonts(&mut self) -> usize {
        self.bridge.autoload_vfs_fonts()
    }

    /// Return `true` when the host fallback font (`font.ttf`) should be loaded on demand
    /// (either zero font faces are loaded, or a glyph lookup missed all registered faces and no
    /// fallback font has been registered yet).
    pub fn needs_fallback_font(&self) -> bool {
        self.bridge.needs_fallback_font()
    }

    /// Return `true` once the host fallback font (`register_font(bytes, None)`) has been registered.
    pub fn is_fallback_font_registered(&self) -> bool {
        self.bridge.is_fallback_font_registered()
    }

    /// Load a compiled `RTXTTHK1` custom translation hook into the session before `boot_game()`.
    pub fn set_text_hook(&mut self, bytes: Vec<u8>) -> Result<(), JsValue> {
        self.bridge.set_text_hook(bytes).map_err(to_js_err)
    }

    /// Return `true` when the active `RTXTTHK1` text hook requests Simplified Chinese font priority.
    pub fn text_hook_font_priority(&self) -> bool {
        self.bridge.text_hook_font_priority()
    }

    /// Return `true` when a MIDI track was requested and no SoundFont2 bank is loaded yet.
    pub fn needs_soundfont(&self) -> bool {
        self.bridge.needs_soundfont()
    }

    /// Register a SoundFont2 (`.sf2`) bank for pure-Rust `RustySynthMidi` MIDI playback.
    pub fn register_soundfont(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        self.bridge
            .configure_soundfont(if bytes.is_empty() { None } else { Some(bytes) })
            .map_err(to_js_err)
    }

    /// Lazily attach SoundFont2 (`.sf2`) bytes and replay any pending MIDI track.
    pub fn load_soundfont(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        self.register_soundfont(bytes)
    }

    /// Return `true` if `BasicData/Game.dat` is present in the mounted VFS.
    pub fn has_game_dat(&self) -> bool {
        self.bridge.has_game_dat()
    }

    /// Return `true` if the mounted VFS lacks `BasicData/Game.dat` and matches pre-2.0 alpha layout.
    pub fn has_legacy_alpha_layout(&self) -> bool {
        self.bridge.has_legacy_alpha_layout()
    }

    /// Configure the text encoding override applied on `boot_game`.
    /// Accepts `"auto"`, `"utf8"` / `"utf-8"`, `"cp932"`, `"gbk"`, `"big5"`, or `"cp1252"`.
    pub fn set_text_encoding(&mut self, encoding: &str) -> Result<(), JsValue> {
        self.bridge.set_text_encoding(encoding).map_err(to_js_err)
    }

    /// Boot `wolf_core::WolfEngine` over the mounted SAB VFS and restored `WebSaveStore`.
    /// `mode` accepts `"strict"` or `"compat"` (defaults to `"compat"`).
    /// Returns a JSON-serialized [`crate::BootSummary`].
    pub fn boot_game(&mut self, mode: Option<String>) -> Result<String, JsValue> {
        let execution_mode = match mode.as_deref().map(str::trim) {
            Some(m) if m.eq_ignore_ascii_case("strict") => ExecutionMode::Strict,
            _ => ExecutionMode::Compat,
        };
        let config = EngineConfig {
            execution_mode,
            text_encoding: self.bridge.text_encoding(),
            ..EngineConfig::default()
        };
        let (utc_secs, tz_offset_secs) = current_browser_wall_clock();
        self.bridge.set_wall_clock(utc_secs, tz_offset_secs);
        let summary = self.bridge.boot_engine(config).map_err(to_js_err)?;
        serde_json::to_string(&summary).map_err(to_js_err)
    }

    /// Update a WOLF/DirectInput keyboard scancode (`0..=255`).
    pub fn set_key(&mut self, key_index: u8, down: bool) {
        if !self.closed {
            self.bridge.set_key(key_index, down);
        }
    }

    /// Update mouse/pointer state in logical viewport coordinates.
    pub fn set_pointer(&mut self, x: f32, y: f32, buttons: u8, wheel_delta: i16, inside: bool) {
        if !self.closed {
            self.bridge.set_pointer(x, y, buttons, wheel_delta, inside);
        }
    }

    /// Update active touch contacts as flat `[id0, x0, y0, ...]` triples in logical coordinates (`#109`).
    pub fn set_touches(&mut self, packed: &[f32]) {
        if self.closed {
            return;
        }
        let mut points =
            [wolf_core::host::TouchPoint::default(); wolf_core::host::MAX_TOUCH_POINTS];
        let mut count = 0usize;
        for &[raw_id, x, y] in packed.as_chunks::<3>().0 {
            if count >= points.len() {
                break;
            }
            let id = raw_id.round() as i32;
            if id < 0 {
                continue;
            }
            points[count] = wolf_core::host::TouchPoint { id, x, y };
            count += 1;
        }
        self.bridge.set_touches(&points[..count]);
    }

    /// Update standard gamepad state independently of pointer input.
    ///
    /// `pad_buttons` bits `4..=18` carry WOLF gamepad buttons `301..=315`; optional upper bits
    /// `20..=23` carry separated POV/D-pad directions (`Sys[134]`) and bits `24..=27` carry
    /// separated left-stick directions (`Sys[135]`).
    pub fn set_gamepad(&mut self, connected: bool, dpad_mask: u8, pad_buttons: u32) {
        if !self.closed {
            self.bridge.set_gamepad(connected, dpad_mask, pad_buttons);
        }
    }

    /// Update analog stick axes (`lx`, `ly`, `rx`, `ry` in WOLF `-1000..=1000` units).
    pub fn set_gamepad_sticks(&mut self, lx: i16, ly: i16, rx: i16, ry: i16) {
        if !self.closed {
            self.bridge.set_gamepad_sticks(lx, ly, rx, ry);
        }
    }

    /// Explicitly update previous-frame `(logic_us, draw_us)` timings in microseconds
    /// (`124 0x3000 sel 34/35`). `step_frame` measures and updates these automatically.
    pub fn set_prev_frame_timings_us(&mut self, logic_us: i32, draw_us: i32) {
        if !self.closed {
            self.bridge.set_prev_frame_timings_us(logic_us, draw_us);
        }
    }

    /// Release all held keyboard, pointer, and gamepad inputs.
    pub fn release_input(&mut self) {
        self.bridge.release_all_input();
    }

    /// Pause or resume the session (pausing releases held inputs and silences audio).
    pub fn set_paused(&mut self, paused: bool) {
        self.bridge.set_paused(paused);
    }

    /// Set master software mixer volume (`0.0..=1.0`).
    pub fn set_volume(&mut self, volume: f32) -> Result<(), JsValue> {
        self.bridge.set_master_volume(volume).map_err(to_js_err)
    }

    /// Deliver a completed user response from `platform/web/dialogs.mjs`.
    pub fn submit_text_input(&mut self, dialog_id: u32, text: Option<String>) {
        self.bridge.submit_text_input(dialog_id, text);
    }

    /// Poll a pending WOLF `122` text input dialog request as JSON, if any.
    pub fn poll_text_input_json(&mut self) -> Option<String> {
        let req = self.bridge.take_pending_text_input()?;
        serde_json::to_string(&req).ok()
    }

    /// Render interleaved stereo `f32` audio frames directly into `output` for `AudioWorklet`.
    pub fn render_audio(&mut self, output: &mut [f32]) -> usize {
        if self.closed {
            output.fill(0.0);
            return output.len() / 2;
        }
        self.bridge.render_audio_f32(output)
    }

    /// Step one deterministic 60 Hz frame through `WolfEngine`, apply audio commands, and
    /// render the resulting `RenderScene` onto the attached canvas. Returns cumulative frames.
    pub fn step_frame(&mut self, _now_ms: f64) -> Result<u64, JsValue> {
        if self.closed || self.bridge.is_paused() {
            return Ok(self.bridge.frames());
        }
        let (utc_secs, tz_offset_secs) = current_browser_wall_clock();
        self.bridge.set_wall_clock(utc_secs, tz_offset_secs);
        let step = self.bridge.step_engine_tick().map_err(to_js_err)?;
        Ok(step.frames)
    }

    /// Drain pending host video playback commands as a JSON array, or `None` when none are queued.
    pub fn take_video_commands_json(&mut self) -> Option<String> {
        let cmds = self.bridge.drain_video_commands();
        if cmds.is_empty() {
            return None;
        }
        serde_json::to_string(&cmds).ok()
    }

    /// Drain pending gamepad haptic vibration commands (`op=1000 sub=9`) as a JSON array.
    pub fn take_haptic_commands_json(&mut self) -> Option<String> {
        let cmds = self.bridge.drain_haptic_commands();
        if cmds.is_empty() {
            return None;
        }
        serde_json::to_string(&cmds).ok()
    }

    /// Drain pending `#56` stuck/soft-lock diagnostic reports as a JSON array, or `None` when none are queued.
    pub fn take_stuck_reports_json(&mut self) -> Option<String> {
        let reports = self.bridge.drain_stuck_reports();
        if reports.is_empty() {
            return None;
        }
        serde_json::to_string(&reports).ok()
    }

    /// Read raw asset bytes from the mounted VFS (supports encrypted DXA and loose/overlay files).
    pub fn read_vfs_file(&self, path: &str) -> Result<Vec<u8>, JsValue> {
        self.bridge.read_vfs_bytes(path).map_err(to_js_err)
    }

    /// Open a lazy random-access streaming handle for a video file without materializing its bytes
    /// into WASM linear memory, returning the total stream byte length.
    pub fn open_video_stream(&mut self, picture_id: i32, path: &str) -> Result<f64, JsValue> {
        let len = self
            .bridge
            .open_video_stream(picture_id, path)
            .map_err(to_js_err)?;
        Ok(len as f64)
    }

    /// Read a bounded byte slice at `offset` (up to `max_bytes`, clamped to 1 MiB) from an opened
    /// streaming video source.
    pub fn read_video_chunk(
        &self,
        picture_id: i32,
        offset: f64,
        max_bytes: u32,
    ) -> Result<Vec<u8>, JsValue> {
        if !offset.is_finite() || offset < 0.0 {
            return Err(JsValue::from_str(
                "invalid negative or non-finite video chunk offset",
            ));
        }
        self.bridge
            .read_video_chunk(picture_id, offset.floor() as u64, max_bytes as usize)
            .map_err(to_js_err)
    }

    /// Release the streaming VFS handle associated with `picture_id`.
    pub fn close_video_stream(&mut self, picture_id: i32) {
        self.bridge.close_video_stream(picture_id);
    }

    /// Upload a freshly decoded RGBA8 video frame for `picture_id`.
    pub fn upload_video_frame(
        &mut self,
        picture_id: i32,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<bool, JsValue> {
        self.bridge
            .upload_video_frame(picture_id, width, height, rgba)
            .map_err(to_js_err)
    }

    /// Record a structured non-fatal video decode/codec diagnostic from the browser host.
    pub fn report_video_error(&mut self, picture_id: i32, code: &str, detail: &str) {
        self.bridge.report_video_error(picture_id, code, detail);
    }

    /// Return `true` once the game requested termination (e.g., WOLF opcode `175`).
    pub fn exit_requested(&self) -> bool {
        self.bridge.exit_requested()
    }

    /// Return `true` when the OS mouse cursor should be shown over the canvas (`Sys[74] != 0`).
    pub fn cursor_visible(&self) -> bool {
        self.bridge.cursor_visible()
    }

    /// Return recent Compat-mode diagnostics as a JSON array.
    pub fn diagnostics_json(&self) -> String {
        serde_json::to_string(self.bridge.diagnostics()).unwrap_or_else(|_| "[]".into())
    }

    /// Capture a read-only, privacy-safe runtime telemetry and game binary metadata snapshot on
    /// demand as JSON (zero overhead when not called).
    pub fn telemetry_snapshot_json(&self) -> String {
        serde_json::to_string(&self.bridge.telemetry_snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Query current `GAME_SAVE` status as JSON (`{ progress, revision, changed }`).
    pub fn save_status_json(&self) -> String {
        serde_json::to_string(&self.bridge.save_status())
            .unwrap_or_else(|_| "{\"progress\":false,\"revision\":\"0\",\"changed\":false}".into())
    }

    /// Export uncompressed `GAME_SAVE` snapshot + revision metadata as JSON.
    pub fn export_save_json(&mut self) -> Result<String, JsValue> {
        let exported = self.bridge.export_save().map_err(to_js_err)?;
        serde_json::to_string(&exported).map_err(to_js_err)
    }

    /// Return `true` when the booted engine currently has an active mid-event VM call stack or
    /// blocking event wait that PC native `.sav` export cannot serialize losslessly.
    pub fn has_active_mid_event_stack(&self) -> bool {
        self.bridge.has_active_mid_event_stack()
    }

    /// Export the live booted engine state as an encrypted PC native WOLF `.sav` binary encoded as
    /// JSON (`{ data, byteLength, midEventLossyWarning, filename }`), inferring WOLF 2.x/3.x
    /// schema and encoding defaults from the booted game.
    pub fn export_native_sav_json(&self) -> Result<String, JsValue> {
        let exported = self
            .bridge
            .export_native_sav_with_request(
                &crate::host_bridge::NativeSavHostExportRequest::default(),
            )
            .map_err(to_js_err)?;
        serde_json::to_string(&exported).map_err(to_js_err)
    }

    /// Export either the live booted engine state or a specific `WebSaveStore` slot/path as a PC
    /// native WOLF `.sav` binary encoded as JSON (`{ data, byteLength, midEventLossyWarning, filename }`).
    /// `options_json` accepts an optional camelCase JSON object matching [`crate::host_bridge::NativeSavHostExportRequest`].
    pub fn export_native_sav_with_options_json(
        &self,
        options_json: Option<String>,
    ) -> Result<String, JsValue> {
        let req = match options_json.as_deref().map(str::trim) {
            None | Some("") | Some("null") => {
                crate::host_bridge::NativeSavHostExportRequest::default()
            }
            Some(raw) => {
                serde_json::from_str::<crate::host_bridge::NativeSavHostExportRequest>(raw)
                    .map_err(|err| {
                        JsValue::from_str(&format!("invalid native save options: {err}"))
                    })?
            }
        };
        let exported = self
            .bridge
            .export_native_sav_with_request(&req)
            .map_err(to_js_err)?;
        serde_json::to_string(&exported).map_err(to_js_err)
    }

    /// Acknowledge a persisted `GAME_SAVE` revision.
    pub fn acknowledge_save(&mut self, revision: &str) {
        self.bridge.acknowledge_save(revision);
    }

    /// Capture a PNG screenshot directly from the renderer (`wolf-media::encode_png`).
    pub fn screenshot_png(&mut self) -> Result<Vec<u8>, JsValue> {
        self.bridge.screenshot_png().map_err(to_js_err)
    }

    /// Capture a JPEG screenshot directly from the renderer (`wolf-media::encode_jpeg`).
    /// `quality` is clamped to `1..=100` (`0` defaults to `85`).
    pub fn screenshot_jpeg(&mut self, quality: u8) -> Result<Vec<u8>, JsValue> {
        let clamped = if quality == 0 { 85 } else { quality.min(100) };
        self.bridge.screenshot_jpeg(clamped).map_err(to_js_err)
    }

    /// Update host viewport backing layout dimensions and effective DPR (`wolf-host-v1`),
    /// synchronizing internal `render_scale` (`1..=4`) and renderer backing dimensions.
    pub fn set_viewport_layout(
        &mut self,
        backing_width: u32,
        backing_height: u32,
        effective_dpr: f32,
    ) {
        if !self.closed {
            self.bridge
                .set_viewport_layout(backing_width, backing_height, effective_dpr);
        }
    }

    /// Active renderer backend identifier (`"webgpu"`, `"webgl2"`, or `"software2d"`).
    pub fn backend_name(&self) -> String {
        self.bridge.backend_kind().as_str().to_owned()
    }

    /// Logical viewport width in pixels.
    pub fn viewport_width(&self) -> u32 {
        self.bridge.viewport()[0]
    }

    /// Logical viewport height in pixels.
    pub fn viewport_height(&self) -> u32 {
        self.bridge.viewport()[1]
    }

    /// Target simulation/presentation frame rate (`Game.dat cfg[4]`, `15..=60`, default `60`).
    pub fn target_fps(&self) -> u32 {
        self.bridge.target_fps()
    }

    /// Internal backing framebuffer scale factor (`1` or `2` for HiDPI low-res games).
    pub fn render_scale(&self) -> u32 {
        self.bridge.render_scale()
    }

    /// Physical backing framebuffer width in pixels (`viewport_width * render_scale`).
    pub fn backing_width(&self) -> u32 {
        self.bridge.backing_viewport()[0]
    }

    /// Physical backing framebuffer height in pixels (`viewport_height * render_scale`).
    pub fn backing_height(&self) -> u32 {
        self.bridge.backing_viewport()[1]
    }

    /// Cumulative frames presented.
    pub fn frames(&self) -> u64 {
        self.bridge.frames()
    }

    /// Stop audio, release held inputs, and mark the session closed.
    pub fn close(&mut self) {
        self.closed = true;
        self.bridge.close_all_video_streams();
        self.bridge.set_paused(true);
        self.bridge.mixer_mut().stop_all();
    }
}
