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
}

/// Snapshot of an active `op=122 source_mode == 3` interactive keyboard/IME text input session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTextInput {
    pub initial: String,
    pub current: String,
    pub max_chars: usize,
    pub can_cancel: bool,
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

/// Single authoritative relative-path normalizer used by all WOLF file/save entries (#100).
///
/// Trims outer whitespace, converts `\` to `/`, collapses `.` and empty interior segments, and
/// rejects empty paths, paths > 4096 bytes, control chars (`< 0x20`, `0x7F`, `\0`), drive letters
/// (`:`), leading/trailing slashes, and `..` traversal. Preserves case (use
/// [`normalize_save_store_key`] for case-insensitive [`SaveStore`] keys).
pub fn normalize_virtual_path(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return Err(HostError::InvalidArgument(format!(
            "virtual path must be 1..=4096 bytes: {raw:?}"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || c.is_control() || c == ':')
    {
        return Err(HostError::InvalidArgument(format!(
            "virtual path contains forbidden characters: {raw:?}"
        )));
    }
    let cleaned = trimmed.replace('\\', "/");
    if cleaned.starts_with('/') || cleaned.ends_with('/') {
        return Err(HostError::InvalidArgument(format!(
            "virtual path must be relative without leading/trailing slash: {raw:?}"
        )));
    }
    let mut parts = Vec::new();
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(HostError::InvalidArgument(format!(
                    "virtual path contains traversal segment: {raw:?}"
                )));
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(HostError::InvalidArgument(format!(
            "virtual path resolves to empty: {raw:?}"
        )));
    }
    Ok(parts.join("/"))
}

/// Normalizes a virtual directory path for `op=122 0x700` (`dir_list`), allowing `""` (root) and
/// stripping trailing slashes while rejecting leading slashes, `..`, `:`, and control chars (#97, #100).
pub fn normalize_virtual_dir_path(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 4096 {
        return Err(HostError::InvalidArgument(format!(
            "directory path exceeds 4096 bytes: {raw:?}"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || c.is_control() || c == ':')
    {
        return Err(HostError::InvalidArgument(format!(
            "directory path contains forbidden characters: {raw:?}"
        )));
    }
    let cleaned = trimmed.replace('\\', "/");
    if cleaned.starts_with('/') {
        return Err(HostError::InvalidArgument(format!(
            "directory path must not start with slash: {raw:?}"
        )));
    }
    let stripped = cleaned.trim_end_matches('/');
    if stripped.is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for seg in stripped.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(HostError::InvalidArgument(format!(
                    "directory path contains traversal segment: {raw:?}"
                )));
            }
            other => parts.push(other.to_lowercase()),
        }
    }
    Ok(parts.join("/"))
}

/// Single authoritative [`SaveStore`] key normalizer shared across `InMemorySaveStore`,
/// `DirSaveStore`, and `WebSaveStore` (#98, #100).
///
/// Always produces lowercase `/`-separated relative keys with NO implicit `"save/"` prefix so
/// writes like `Data/3DObj/M_MAP.png` and `Save/CommonData.sav` resolve identically on web and CLI.
pub fn normalize_save_store_key(raw: &str) -> Result<String, HostError> {
    normalize_virtual_path(raw).map(|p| p.to_lowercase())
}

/// Single authoritative write-protection check used by all WOLF entries and [`SaveStore`]
/// implementations (#100).
///
/// Blocks writes/deletes targeting `BasicData/*.dat` (at any `basicdata/` depth, including
/// dotfile names such as `BasicData/.dat`) and any `*.project` file (including `.project`).
/// Custom non-`.dat` files under `Data/BasicData/` (e.g. `DestinyDrive.program`) remain writable.
pub fn is_protected_write_path(normalized: &str) -> bool {
    let lower = normalized.to_ascii_lowercase();
    let in_basic_data = lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.contains("/basicdata/");
    (in_basic_data && lower.ends_with(".dat")) || lower.ends_with(".project")
}

/// Canonical virtual [`SaveStore`] key for a WOLF numbered save slot (`1 -> "save/savedata01.sav"`).
pub fn slot_save_path(slot: u32) -> String {
    format!("save/savedata{slot:02}.sav")
}

/// Extracts a WOLF numbered save slot ONLY from exact top-level `save/savedata<digits>.sav`
/// keys so nested paths like `foo/savedata01.sav` never report phantom slots (#98).
pub fn parse_slot_number(normalized_path: &str) -> Option<u32> {
    let stem = normalized_path
        .strip_prefix("save/savedata")?
        .strip_suffix(".sav")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok()
}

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

/// Logical input sample matching WOLF engine logical selectors (`1..=8` directions, actions `10..=12`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalInput {
    /// Selectors 1..8: 4-way/8-way directions, up/down/left/right, vertical/horizontal.
    pub directions: [i32; 8],
    /// Directional repeat/trigger values for waiting input modes `0`/`1`.
    pub waiting_directions: [i32; 8],
    /// Bitmask of logical actions: bit 0 = confirm (10), bit 1 = cancel (11), bit 2 = sub (12).
    pub buttons: u8,
    /// Repeat pulses for confirm/cancel actions.
    pub button_repeat: u8,
    /// Enabled repeat flags for confirm/cancel actions.
    pub repeat_enabled: u8,
}

/// Pointer / mouse snapshot in logical viewport coordinates.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PointerState {
    pub position: [f32; 2],
    /// Bit 0 = left, bit 1 = right, bit 2 = middle.
    pub buttons: u8,
    pub wheel_delta: i16,
    pub inside_viewport: bool,
}

const fn default_keys_enabled() -> [u64; 4] {
    [u64::MAX; 4]
}

const fn default_true() -> bool {
    true
}

/// Input gating policy modified by WOLF opcode `126` (`InputControl`) and `125` (`SimulateInput`).
///
/// Basic mode (`(flags as u32) >> 28 == 0`, IDA `A18380` / `A18190`, `0xF7` bit layout):
/// - Low nibble: `0x01` = Confirm, `0x02` = Cancel, `0x04` = Sub (`0x08` unused)
/// - High nibble: `0x10` = Down, `0x20` = Left, `0x40` = Right, `0x80` = Up
///
/// Raw device/key mode (`(flags as u32) >> 28 == 1`, `GamePro.exe` `0x4b3ee0..0x4b4118`):
/// - `126` enables (`flags & 0x100 == 0`) or disables (`flags & 0x100 != 0`) individual/all
///   keyboard keys (`sub = 0`), mouse (`sub = 1`), gamepad (`sub = 2`), or all 3 (`sub = 3`).
/// - `125` simulates a single raw keyboard keycode (`args[1]`, `100..=355` or `0..=255`) for 1 tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPolicy {
    pub logical_mask: u8,
    pub player_mask: u8,
    pub simulated_buttons: u8,
    /// 256-bit keyboard key-enable mask (`126` raw mode, all enabled by default).
    #[serde(default = "default_keys_enabled")]
    pub keys_enabled: [u64; 4],
    /// Mouse enable flag (`126` raw mode `sub=1`/`3`, enabled by default).
    #[serde(default = "default_true")]
    pub mouse_enabled: bool,
    /// Gamepad enable flag (`126` raw mode `sub=2`/`3`, enabled by default).
    #[serde(default = "default_true")]
    pub pad_enabled: bool,
    /// 256-bit raw keyboard keys simulated for one tick (`125` raw mode `0x1000_0000`).
    #[serde(default)]
    pub simulated_keys: [u64; 4],
}

impl Default for InputPolicy {
    fn default() -> Self {
        Self {
            logical_mask: 0xf7,
            player_mask: 0xf7,
            simulated_buttons: 0,
            keys_enabled: [u64::MAX; 4],
            mouse_enabled: true,
            pad_enabled: true,
            simulated_keys: [0; 4],
        }
    }
}

impl InputPolicy {
    /// Applies WOLF `126` input control flags (`A18380`) without an optional raw keycode argument.
    pub fn update(&mut self, flags: i32) {
        self.update_with_arg(flags, None);
    }

    /// Applies WOLF `126` input control flags (`A18380` basic mode + `GamePro.exe` `0x4b3ee0..0x4b4118`
    /// raw device/key mode when `(flags as u32) >> 28 == 1`).
    pub fn update_with_arg(&mut self, flags: i32, raw_key_arg: Option<i32>) {
        let uflags = flags as u32;
        if (uflags >> 28) == 1 {
            let enable = ((uflags >> 8) & 1) == 0;
            let sub = uflags & 0x0F;
            if matches!(sub, 0 | 3) {
                if sub == 0
                    && let Some(key_val) = raw_key_arg
                    && key_val >= 0
                {
                    let code = Self::normalize_raw_key_code(key_val);
                    self.set_key_enabled(code, enable);
                } else {
                    self.keys_enabled = if enable { [u64::MAX; 4] } else { [0; 4] };
                }
            }
            if matches!(sub, 1 | 3) {
                self.mouse_enabled = enable;
            }
            if matches!(sub, 2 | 3) {
                self.pad_enabled = enable;
            }
            return;
        }
        let selected = flags as u8 & 0xf7;
        self.logical_mask =
            (self.logical_mask & !selected) | if flags & 0x200 == 0 { selected } else { 0 };
        self.player_mask =
            (self.player_mask & !selected) | if flags & 0x300 == 0 { selected } else { 0 };
    }

    /// Applies WOLF `125` input simulation (`A18190` basic mode `0x0`, raw keycode mode
    /// `0x1000_0000`, and mouse/touch/pad modes `>= 0x2000_0000` which must never bleed into
    /// logical `simulated_buttons`).
    pub fn simulate_with_arg(&mut self, flags: i32, raw_key_arg: Option<i32>) {
        let uflags = flags as u32;
        match uflags >> 28 {
            0 => {
                self.simulated_buttons |= (flags as u8) & 0xf7;
            }
            1 => {
                if let Some(key_val) = raw_key_arg
                    && key_val >= 0
                {
                    let code = Self::normalize_raw_key_code(key_val);
                    self.set_key_simulated(code, true);
                }
            }
            // High nibble `2` (`0x2000_000x`, e.g. `0x2000_0009` pointer warp) and other
            // non-logical device simulation modes never press logical buttons.
            _ => {}
        }
    }

    const fn normalize_raw_key_code(key_val: i32) -> u8 {
        let shifted = if key_val >= 100 {
            key_val - 100
        } else {
            key_val
        };
        if shifted < 0 {
            0
        } else if shifted > 255 {
            255
        } else {
            shifted as u8
        }
    }

    /// Sets or clears the `126` enable bit for raw keyboard keycode `code` (`0..=255`).
    pub fn set_key_enabled(&mut self, code: u8, enabled: bool) {
        let word = &mut self.keys_enabled[usize::from(code) / 64];
        let mask = 1u64 << (code % 64);
        if enabled {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Returns `true` if raw keyboard keycode `code` (`0..=255`) is permitted by `126`.
    pub const fn is_key_enabled(self, code: u8) -> bool {
        (self.keys_enabled[(code as usize) / 64] & (1u64 << (code % 64))) != 0
    }

    /// Sets or clears the `125` one-tick simulated key bit for raw keyboard keycode `code` (`0..=255`).
    pub fn set_key_simulated(&mut self, code: u8, down: bool) {
        let word = &mut self.simulated_keys[usize::from(code) / 64];
        let mask = 1u64 << (code % 64);
        if down {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Returns `true` if raw keyboard keycode `code` (`0..=255`) is simulated on this tick.
    pub const fn is_key_simulated(self, code: u8) -> bool {
        (self.simulated_keys[(code as usize) / 64] & (1u64 << (code % 64))) != 0
    }

    /// Computes effective raw key state after applying `126` key disables and `125` simulated keys.
    pub const fn effective_key_down(self, physical_down: bool, code: u8) -> bool {
        (physical_down && self.is_key_enabled(code)) || self.is_key_simulated(code)
    }

    /// Maps a WOLF numpad direction (`1..=9 != 5`) to its `InputPolicy` high-nibble bitmask
    /// (`0x10` = Down, `0x20` = Left, `0x40` = Right, `0x80` = Up).
    pub const fn direction_mask(dir: i32) -> u8 {
        match dir {
            1 => 0x20 | 0x10,
            2 => 0x10,
            3 => 0x40 | 0x10,
            4 => 0x20,
            6 => 0x40,
            7 => 0x20 | 0x80,
            8 => 0x80,
            9 => 0x40 | 0x80,
            _ => 0,
        }
    }

    /// Computes effective logical buttons (`0x01`=Confirm, `0x02`=Cancel, `0x04`=Sub) after
    /// applying `logical_mask & 0x07` and bypassing gates for `simulated_buttons & 0x07`
    /// (IDA `keyboard.rs:149-150`).
    pub const fn effective_logical_buttons(self, physical_buttons: u8) -> u8 {
        (physical_buttons & (self.logical_mask & 0x07)) | (self.simulated_buttons & 0x07)
    }

    /// Returns `true` if `logical_mask` (or simulated input) permits numpad direction `dir`.
    pub const fn logical_allows_direction(self, dir: i32) -> bool {
        let mask = Self::direction_mask(dir);
        mask != 0 && ((self.logical_mask | self.simulated_buttons) & mask) == mask
    }

    /// Returns `true` if `player_mask` permits direct player movement in numpad direction `dir`
    /// (IDA `game.rs:671-682`).
    pub const fn player_allows_direction(self, dir: i32) -> bool {
        let mask = Self::direction_mask(dir);
        mask != 0 && (self.player_mask & mask) == mask
    }

    /// Returns `true` if `player_mask` permits map decide-key interaction (`0x01`, IDA `game.rs:669`).
    pub const fn player_allows_confirm(self) -> bool {
        (self.player_mask & 0x01) != 0
    }
}

/// Tick-boundary platform-agnostic input snapshot passed from host/DOM/gamepad into `wolf-core`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InputState {
    /// 256-bit keyboard state indexed by WOLF/DirectInput key indices (`0..=255`).
    pub keys_down: [u64; 4],
    /// Host-level input inhibition (e.g., unfocused window / modal pause).
    pub blocked: bool,
    /// Gamepad button mask (`301..=316` occupy bits `4..=19`; `317..=320` occupy bits `28..=31`;
    /// bits `20..=23` carry POV D-pad and `24..=27` carry left-stick D-pad).
    pub pad_buttons: u32,
    pub pad_connected: bool,
    /// Left analog stick `[x, y]` in WOLF `-1000..=1000` units (`+X` right, `+Y` down) for `op=123` `0x401..=0x404`.
    #[serde(default)]
    pub pad_left_stick: [i16; 2],
    /// Right analog stick `[x, y]` in WOLF `-1000..=1000` units (`+X` right, `+Y` down) for `op=123` `0x405..=0x408`.
    #[serde(default)]
    pub pad_right_stick: [i16; 2],
    /// Pre-mapped engine logical directions and action buttons.
    pub logical: LogicalInput,
    /// Logical-coordinate mouse/pointer state.
    pub pointer: PointerState,
}

impl InputState {
    const fn pad_button_bit(button_code: i32) -> Option<u32> {
        if button_code >= 301 && button_code <= 316 {
            Some(1u32 << (button_code - 297))
        } else if button_code >= 317 && button_code <= 320 {
            Some(1u32 << (28 + (button_code - 317)))
        } else {
            None
        }
    }

    /// Sets or clears a WOLF/DirectInput key index (`0..=255`).
    pub fn set_key(&mut self, key_index: u8, down: bool) {
        let word = &mut self.keys_down[usize::from(key_index) / 64];
        let mask = 1u64 << (key_index % 64);
        if down {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Queries whether a WOLF/DirectInput key index (`0..=255`) is pressed.
    pub const fn is_key_down(&self, key_index: u8) -> bool {
        (self.keys_down[(key_index as usize) / 64] & (1u64 << (key_index % 64))) != 0
    }

    /// Sets or clears a WOLF gamepad button (`301..=320`, IDA `sub_93F740` / `sub_9A5120`).
    pub fn set_pad_button(&mut self, button_code: i32, down: bool) {
        if let Some(mask) = Self::pad_button_bit(button_code) {
            if down {
                self.pad_buttons |= mask;
            } else {
                self.pad_buttons &= !mask;
            }
        }
    }

    /// Queries whether a WOLF gamepad button (`301..=320`) is pressed.
    pub const fn is_pad_button_down(&self, button_code: i32) -> bool {
        match Self::pad_button_bit(button_code) {
            Some(mask) => (self.pad_buttons & mask) != 0,
            None => false,
        }
    }

    /// Stores optional separate gamepad POV/D-pad directional bits (`0x1=Up, 0x2=Down, 0x4=Left,
    /// 0x8=Right`) in unused upper bits `20..=23` of `pad_buttons` (for `Sys[134]` gating).
    pub fn set_pad_pov_dpad(&mut self, mask: u8) {
        self.pad_buttons = (self.pad_buttons & !(0x0F << 20)) | (u32::from(mask & 0x0F) << 20);
    }

    /// Stores optional separate gamepad left-stick directional bits (`0x1=Up, 0x2=Down, 0x4=Left,
    /// 0x8=Right`) in unused upper bits `24..=27` of `pad_buttons` (for `Sys[135]` gating).
    pub fn set_pad_lstick_dpad(&mut self, mask: u8) {
        self.pad_buttons = (self.pad_buttons & !(0x0F << 24)) | (u32::from(mask & 0x0F) << 24);
    }

    /// Returns the separated gamepad POV/D-pad directional mask (`0x1=Up, 0x2=Down, 0x4=Left, 0x8=Right`).
    pub const fn pad_pov_dpad(&self) -> u8 {
        ((self.pad_buttons >> 20) & 0x0F) as u8
    }

    /// Returns the separated gamepad left-stick directional mask (`0x1=Up, 0x2=Down, 0x4=Left, 0x8=Right`).
    pub const fn pad_lstick_dpad(&self) -> u8 {
        ((self.pad_buttons >> 24) & 0x0F) as u8
    }

    /// Sets analog left/right stick coordinates clamped to WOLF `-1000..=1000` units.
    pub fn set_pad_sticks(&mut self, lx: i16, ly: i16, rx: i16, ry: i16) {
        self.pad_left_stick = [lx.clamp(-1000, 1000), ly.clamp(-1000, 1000)];
        self.pad_right_stick = [rx.clamp(-1000, 1000), ry.clamp(-1000, 1000)];
    }
}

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
