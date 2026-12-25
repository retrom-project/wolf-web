//! Platform-agnostic host traits and command/input contracts for `wolf-core`.
//!
//! Contains zero OS filesystem (`std::fs`), windowing (`winit`), audio device (`cpal`),
//! or Win32 dependencies so `wolf-core` compiles cleanly to `wasm32-unknown-unknown`.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use thiserror::Error;

/// Error returned by platform host callbacks.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HostError {
    #[error("asset not found: {0}")]
    NotFound(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("resource budget exceeded: {0}")]
    BudgetExceeded(String),
    #[error("unsupported host operation: {0}")]
    Unsupported(String),
}

/// Execution strictness mode.
///
/// - [`ExecutionMode::Strict`]: faults immediately on unknown opcodes, flags, or unverified
///   branches with full source context (ideal for corpus auditing and regression tests).
/// - [`ExecutionMode::Compat`]: records structured [`Diagnostic`] entries and degrades
///   safely for non-fatal unimplemented features during interactive gameplay.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecutionMode {
    #[default]
    Strict,
    Compat,
}

/// Diagnostic severity emitted in [`ExecutionMode::Compat`] or fault reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

const fn default_diagnostic_count() -> u32 {
    1
}

/// Structured runtime diagnostic with optional WOLF script location and deduplicated hit `count`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub code: String,
    pub message: String,
    pub source_context: Option<String>,
    /// Number of aggregated occurrences of this identical diagnostic (defaults to `1`).
    #[serde(default = "default_diagnostic_count")]
    pub count: u32,
}

impl Diagnostic {
    /// Creates a new diagnostic entry with `count = 1`.
    pub fn new(
        severity: DiagnosticSeverity,
        code: impl Into<String>,
        message: impl Into<String>,
        source_context: Option<String>,
    ) -> Self {
        Self {
            severity,
            code: code.into(),
            message: message.into(),
            source_context,
            count: 1,
        }
    }

    /// Returns `true` when `other` shares the same `(severity, code, message, source_context)` key.
    pub fn same_key(&self, other: &Self) -> bool {
        self.severity == other.severity
            && self.code == other.code
            && self.message == other.message
            && self.source_context == other.source_context
    }
}

/// Pushes `diag` into `list`, aggregating `count` in place if an identical diagnostic is already present.
pub fn push_diagnostic_dedup(list: &mut Vec<Diagnostic>, mut diag: Diagnostic) {
    let add = diag.count.max(1);
    diag.count = add;
    if let Some(existing) = list.iter_mut().find(|d| d.same_key(&diag)) {
        existing.count = existing.count.saturating_add(add);
    } else {
        list.push(diag);
    }
}

/// Pushes `diag` into a bounded `VecDeque`, aggregating `count` in place when an identical entry
/// already exists so noisy parallel events never flood the ring buffer or evict older unique items.
pub fn push_diagnostic_dedup_deque(
    deque: &mut VecDeque<Diagnostic>,
    mut diag: Diagnostic,
    max_len: usize,
) {
    let add = diag.count.max(1);
    diag.count = add;
    if let Some(existing) = deque.iter_mut().find(|d| d.same_key(&diag)) {
        existing.count = existing.count.saturating_add(add);
        return;
    }
    if max_len == 0 {
        return;
    }
    while deque.len() >= max_len {
        deque.pop_front();
    }
    deque.push_back(diag);
}

/// Abstract read-only asset provider backed by `wolf-vfs` or a test fixture store.
pub trait AssetHost {
    /// Reads the raw bytes of a VFS asset path.
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError>;

    /// Returns `true` if the VFS path exists.
    fn exists(&self, path: &str) -> bool;

    /// Returns decoded pixel dimensions `[width, height]` of an image asset without
    /// requiring `wolf-core` to hold full RGBA buffers.
    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError>;

    /// Optional fast probe for video container dimensions `[width, height]`.
    /// Returning `Ok(None)` lets `wolf-core` inspect header bytes via [`Self::read_bytes`]
    /// or fall back to viewport dimensions until the host video decoder reports metadata.
    fn video_dimensions(&mut self, _path: &str) -> Result<Option<[u32; 2]>, HostError> {
        Ok(None)
    }

    /// Lists all normalized relative asset paths known to the host (used by `122` op `0x700`
    /// directory listing). Defaults to empty for minimal hosts.
    fn list_paths(&self) -> Vec<String> {
        Vec::new()
    }

    /// Optional real font measurement hook used by `wolf-core` rich-text layout.
    ///
    /// Returning `Ok(Some(metrics))` enables pixel-accurate text-picture and UI box sizing
    /// using the host's loaded font bank (e.g., `wolf-media::FontBank`). Returning `Ok(None)`
    /// (the default) falls back to [`ProportionalTextMetrics`].
    fn measure_text(
        &mut self,
        _text: &str,
        _style: &TextMeasureStyle,
    ) -> Result<Option<GlyphMetrics>, HostError> {
        Ok(None)
    }

    /// Optional hook to synchronize WOLF 3.x runtime custom font-family overrides
    /// (`SysS[62..=65]` + `SysS[67]`) immediately before rich-text measurement so same-tick
    /// `SysS` updates and text creation measure with the newly selected font family.
    fn sync_font_slot_overrides(&mut self, _overrides: [Option<&str>; 5]) {}

    /// Optional RGBA image decoder used by WOLF 3.5+ `op=122 0x40200` pixel/XY queries
    /// (`<<GET_IMAGE_SIZE>>`, `<<GET_IMAGE_ARGB_X=.../Y=...>>`, `<<LOAD_IMAGE_TO_XY...>>`).
    ///
    /// Accepts raw encoded image bytes (from `SaveStore` or VFS) and returns `(width, height, rgba)`.
    fn decode_image_rgba(
        &mut self,
        _bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        Ok(None)
    }

    /// Optional PNG encoder used by WOLF 3.5+ `op=122 0x40200 <<SAVE_PNG_FROM_XY...>>`.
    fn encode_png_rgba(
        &self,
        _width: u32,
        _height: u32,
        _rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        Ok(None)
    }

    /// Optional audio duration probe in milliseconds used by `op=122 0x40200 <<GET_SOUNDTIME>>`
    /// and `op=124 0x3000` selectors `5`/`6` (active BGM/BGS duration).
    fn audio_duration_ms(&mut self, _path: &str) -> Result<Option<u32>, HostError> {
        Ok(None)
    }

    /// Optional screen backbuffer pixel RGB readback (`0..=255` per channel) at logical viewport
    /// coordinates `(x, y)` for WOLF 3.5+ `op=124 0x2000` selectors `158..=160` (`GetPixel`).
    ///
    /// Returning `None` indicates no rendered pixel or out-of-bounds; `wolf-core` returns `255`
    /// when `(x, y)` is outside the viewport (matching DxLib `GetPixel` `-1 -> 0xFFFFFF`) and `0`
    /// when a headless host does not provide a framebuffer.
    fn screen_pixel_rgb(&self, _x: i32, _y: i32) -> Option<[u8; 3]> {
        None
    }

    /// Returns `true` when the mounted project is running with a WOLF Pro encryption key
    /// (`GameFile.wolf` / `GameFile.data`). Non-Pro projects return `false` so
    /// `<<LOAD_CHECK_WOLFX_FILE>>` yields `<<NotProMode>>` matching standard `Game.exe` and
    /// Browser Woditor.
    fn is_pro_mode(&self) -> bool {
        false
    }
}

/// Snapshot of an active `op=122 source_mode == 3` interactive keyboard/IME text input session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTextInput {
    pub initial: String,
    pub current: String,
    pub max_chars: usize,
    pub can_cancel: bool,
}

/// Gamepad haptic vibration command emitted by WOLF Pro `op=1000` `sub=9` (`GamePro.exe 0xa41adc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HapticCommand {
    /// `StartJoypadVibration`: `power` in `1..=1000`, `duration_ms` in `1..=60_000`.
    Rumble { power: u16, duration_ms: u32 },
    /// `StopJoypadVibration`: cancel any active gamepad vibration immediately.
    Stop,
}

/// Explicit framebuffer encoding format for WOLF Pro `op=1000` screenshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProScreenshotFormat {
    /// `op=1000 sub=0` (`GamePro.exe 0xa4029a`: `SaveDrawScreenToJPEG`, default quality `85`).
    Jpeg { quality: u8 },
    /// `op=1000 sub=4` (`GamePro.exe 0xa41276`: `SaveDrawScreenToPNG`).
    Png,
}

/// Virtual `SaveStore` screenshot save request queued by WOLF Pro `op=1000` `sub=0` / `sub=4`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProScreenshotRequest {
    pub path: String,
    pub format: ProScreenshotFormat,
}

/// Platform-agnostic persistent save storage (virtual `Save/` directory / Retrom `GAME_SAVE`).
pub trait SaveStore {
    /// Reads a numbered save slot (e.g., `SaveData01.sav`), returning `Ok(None)` if absent.
    fn read_slot(&self, slot: u32) -> Result<Option<Vec<u8>>, HostError>;

    /// Writes a numbered save slot atomically.
    fn write_slot(&mut self, slot: u32, data: &[u8]) -> Result<(), HostError>;

    /// Removes a numbered save slot if present.
    fn delete_slot(&mut self, slot: u32) -> Result<(), HostError>;

    /// Lists populated save slot numbers in ascending order.
    fn list_slots(&self) -> Result<Vec<u32>, HostError>;

    /// Reads an arbitrary named save/config blob (e.g., `Save/CommonData.sav`).
    fn read_named(&self, key: &str) -> Result<Option<Vec<u8>>, HostError>;

    /// Writes an arbitrary named save/config blob.
    fn write_named(&mut self, key: &str, data: &[u8]) -> Result<(), HostError>;

    /// Removes an arbitrary named save/config blob if present (used by WOLF Pro `op=1000` `case 3`).
    fn delete_named(&mut self, _key: &str) -> Result<(), HostError> {
        Ok(())
    }

    /// Lists populated named save/config keys (e.g., `Save/ShareData.sav`) in deterministic order.
    fn list_named(&self) -> Result<Vec<String>, HostError> {
        Ok(Vec::new())
    }

    /// Optional monotonic mutation counter incremented on every write, delete, or external import.
    ///
    /// When implemented (`Some(rev)`), `op=221` read caching skips raw-byte re-reads and content
    /// hashing across ticks whenever the store revision is unchanged. Implementations returning
    /// `None` still benefit from intra-tick caching and cross-tick content-hash validation.
    fn revision(&self) -> Option<u64> {
        None
    }
}

mod path_policy;
pub use path_policy::{
    is_protected_write_path, normalize_save_store_key, normalize_virtual_dir_path,
    normalize_virtual_path, parse_slot_number, slot_save_path,
};

/// Deterministic in-memory [`SaveStore`] for headless tests and WASM scratch sessions.
///
/// Uses the exact same unified key contract (`normalize_save_store_key` + `slot_save_path` +
/// `parse_slot_number` + `is_protected_write_path`) as `DirSaveStore` and `WebSaveStore` (#98).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct InMemorySaveStore {
    files: BTreeMap<String, Vec<u8>>,
    #[serde(skip)]
    revision: u64,
}

impl InMemorySaveStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SaveStore for InMemorySaveStore {
    fn read_slot(&self, slot: u32) -> Result<Option<Vec<u8>>, HostError> {
        Ok(self.files.get(&slot_save_path(slot)).cloned())
    }

    fn write_slot(&mut self, slot: u32, data: &[u8]) -> Result<(), HostError> {
        self.files.insert(slot_save_path(slot), data.to_vec());
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn delete_slot(&mut self, slot: u32) -> Result<(), HostError> {
        if self.files.remove(&slot_save_path(slot)).is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
        Ok(())
    }

    fn list_slots(&self) -> Result<Vec<u32>, HostError> {
        let mut slots: Vec<u32> = self
            .files
            .keys()
            .filter_map(|k| parse_slot_number(k))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        Ok(slots)
    }

    fn read_named(&self, key: &str) -> Result<Option<Vec<u8>>, HostError> {
        let normalized = normalize_save_store_key(key)?;
        Ok(self.files.get(&normalized).cloned())
    }

    fn write_named(&mut self, key: &str, data: &[u8]) -> Result<(), HostError> {
        let normalized = normalize_save_store_key(key)?;
        if is_protected_write_path(&normalized) {
            return Err(HostError::InvalidArgument(format!(
                "save path targets protected game data: {key:?}"
            )));
        }
        self.files.insert(normalized, data.to_vec());
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn delete_named(&mut self, key: &str) -> Result<(), HostError> {
        let normalized = normalize_save_store_key(key)?;
        if is_protected_write_path(&normalized) {
            return Err(HostError::InvalidArgument(format!(
                "save path targets protected game data: {key:?}"
            )));
        }
        if self.files.remove(&normalized).is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
        Ok(())
    }

    fn list_named(&self) -> Result<Vec<String>, HostError> {
        Ok(self
            .files
            .keys()
            .filter(|k| parse_slot_number(k).is_none())
            .cloned()
            .collect())
    }

    fn revision(&self) -> Option<u64> {
        Some(self.revision)
    }
}

mod input;
pub use input::{
    InputPolicy, InputState, LogicalInput, MAX_TOUCH_POINTS, PointerState, TouchPoint,
};

/// Logical audio mixer bus matching WOLF's three sound kinds (`0`=BGM, `1`=BGS, `2`=SE).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioBus {
    Bgm,
    Bgs,
    Se,
}

/// Pure-data audio command emitted by `wolf-core` and executed by `wolf-media` / AudioWorklet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCommand {
    /// Starts a tracked logical audio voice with exact initial gain (`0..=256`), pan (`-255..=255`),
    /// pitch percent (`100` = normal), seek position, and loop point.
    StartVoice {
        voice_id: u64,
        bus: AudioBus,
        path: String,
        gain: u16,
        pan: i16,
        pitch: u32,
        seek_ms: u32,
        loop_start_ms: u32,
        looping: bool,
    },
    /// Updates gain (`0..=256`), stereo pan (`-255..=255`), and pitch percent on an active voice.
    UpdateVoice {
        voice_id: u64,
        gain: u16,
        pan: i16,
        pitch: u32,
    },
    /// Immediately stops and releases a tracked voice.
    StopVoice {
        voice_id: u64,
    },
    PlayBgm {
        path: String,
        volume: u8,
        pitch: u16,
        fade_frames: u32,
        loop_start_ms: Option<u32>,
    },
    StopBgm {
        fade_frames: u32,
    },
    PlayBgs {
        path: String,
        volume: u8,
        pitch: u16,
        fade_frames: u32,
    },
    StopBgs {
        fade_frames: u32,
    },
    PlaySe {
        path: String,
        volume: u8,
        pitch: u16,
        channel: Option<u8>,
    },
    StopAllSe,
    Preload {
        path: String,
    },
    Release {
        path: String,
    },
    SetMasterVolume {
        bgm: u8,
        bgs: u8,
        se: u8,
    },
}

/// Pure-data video playback command emitted by `wolf-core` for host decoders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCommand {
    Open {
        picture_id: i32,
        path: String,
        looping: bool,
    },
    Seek {
        picture_id: i32,
        frame: u64,
    },
    /// Seeks an open video picture to an absolute position in milliseconds (`290[pic] 0x130`).
    SeekMs {
        picture_id: i32,
        time_ms: u64,
    },
    SetPaused {
        picture_id: i32,
        paused: bool,
    },
    /// Sets playback speed percentage (`100` = 1.0x, `> 0`; `290[pic] 0x120`).
    SetSpeed {
        picture_id: i32,
        speed_pct: i32,
    },
    /// Sets video audio volume percentage (`0..=100`, already scaled by master BGM volume; `290[pic] 0x140`).
    SetVolume {
        picture_id: i32,
        volume_pct: i32,
    },
    Close {
        picture_id: i32,
    },
}

fn default_text_antialias() -> bool {
    true
}

/// Text style passed to [`TextMetricsProvider`] during layout without rasterizing full frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextMeasureStyle {
    pub font_size: u32,
    pub font_face: u8,
    pub color: i32,
    pub outline_width: u8,
    pub outline_color: i32,
    /// Text antialiasing toggle (`\A+` = `true`, `\A-` = `false`; default `true`).
    #[serde(default = "default_text_antialias")]
    pub antialias: bool,
}

impl Default for TextMeasureStyle {
    fn default() -> Self {
        Self {
            font_size: 20,
            font_face: 0,
            color: 0,
            outline_width: 0,
            outline_color: -1,
            antialias: true,
        }
    }
}

/// Measured glyph or text-run dimensions returned by [`TextMetricsProvider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlyphMetrics {
    pub width: u32,
    pub height: u32,
    /// Logical horizontal advance (may differ from bitmap ink width).
    pub advance: i32,
    pub line_height: u32,
}

/// Platform-agnostic text and inline-image measurement provider used by `rich_text` layout.
pub trait TextMetricsProvider {
    /// Measures a text run (or single character) with the active style.
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError>;

    /// Queries the pixel dimensions `[width, height]` of an inline `\img[...]` resource.
    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError>;

    /// Resolves a WOLF `\i[icon_id]` inline icon ID to its VFS image path.
    ///
    /// Defaults to `"BasicData/icon{icon_id:03}.png"`; asset-backed providers override this to
    /// consult `BasicData/EncodedIconList.*` and probe unpadded/3-digit/4-digit filenames in VFS.
    fn resolve_icon_path(&mut self, icon_id: u32) -> Option<String> {
        Some(format!("BasicData/icon{icon_id:03}.png"))
    }

    /// Synchronizes WOLF 3.x runtime custom font-family overrides (`SysS[62..=65]` + `SysS[67]`)
    /// immediately before text layout so same-tick `SysS` mutations take effect before measurement.
    fn sync_font_slot_overrides(&mut self, _overrides: [Option<&str>; 5]) {}
}

impl<T: TextMetricsProvider + ?Sized> TextMetricsProvider for &mut T {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        (**self).measure_text(text, style)
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        (**self).measure_inline_image(path)
    }

    fn resolve_icon_path(&mut self, icon_id: u32) -> Option<String> {
        (**self).resolve_icon_path(icon_id)
    }

    fn sync_font_slot_overrides(&mut self, overrides: [Option<&str>; 5]) {
        (**self).sync_font_slot_overrides(overrides);
    }
}

/// Simple deterministic monospace [`TextMetricsProvider`] for unit tests and headless layout.
#[derive(Debug, Clone)]
pub struct FixedTextMetrics {
    pub half_width_advance: u32,
    pub full_width_advance: u32,
    pub inline_images: BTreeMap<String, [u32; 2]>,
}

impl Default for FixedTextMetrics {
    fn default() -> Self {
        Self {
            half_width_advance: 8,
            full_width_advance: 16,
            inline_images: BTreeMap::new(),
        }
    }
}

impl TextMetricsProvider for FixedTextMetrics {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        let advance: u32 = text
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    self.half_width_advance
                } else {
                    self.full_width_advance
                }
            })
            .sum();
        Ok(GlyphMetrics {
            width: advance,
            height: style.font_size,
            advance: advance as i32,
            line_height: style.font_size,
        })
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        self.inline_images
            .get(path)
            .copied()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }
}

/// Proportional font-size-scaled fallback [`TextMetricsProvider`] used when no real host
/// font bank is attached. Unlike [`FixedTextMetrics`], glyph advances and heights scale
/// with `style.font_size` and account for outline expansion + vertical descent so text
/// boxes never clip large `\f[n]` fonts.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProportionalTextMetrics;

impl TextMetricsProvider for ProportionalTextMetrics {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        let sz = style.font_size.max(2);
        let half = ((sz * 60 + 50) / 100).max(1);
        let advance: u32 = text
            .chars()
            .filter(|&c| c != '\r' && c != '\n')
            .map(|c| if c.is_ascii() { half } else { sz })
            .sum();
        let cell_h = ((sz * 120 + 50) / 100).max(sz);
        Ok(GlyphMetrics {
            width: advance,
            height: cell_h,
            advance: advance as i32,
            line_height: sz,
        })
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        Err(HostError::NotFound(path.to_owned()))
    }
}

#[cfg(test)]
mod tests;
