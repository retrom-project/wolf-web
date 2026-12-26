//! Unified top-level deterministic WOLF RPG Editor runtime loop ([`WolfEngine`]).
//!
//! Coordinates [`WorldState`], [`Vm`], [`MapScene`], [`PictureManager`], [`AudioController`],
//! and [`crate::save`] over platform-agnostic [`crate::host::AssetHost`] and
//! [`crate::host::SaveStore`] traits with zero OS filesystem, windowing, or audio-device coupling.

mod boot;
mod choice_overlay;
mod map;
mod overlay;
mod save_state;
mod tick;

pub(crate) use map::resolve_map_path;

use crate::audio::{AudioController, AudioError};
use crate::host::{AudioCommand, Diagnostic, ExecutionMode, HostError, VideoCommand};
use crate::picture::{PictureError, PictureManager};
use crate::render_scene::RenderScene;
use crate::save::{SaveError, SaveReadCache};
use crate::scene::{MapScene, SceneError};
use crate::stuck::{DEFAULT_STUCK_DETECT_TICKS, StuckDetector, StuckReport};
use crate::vm::{DEFAULT_INSTRUCTION_BUDGET, ProgramLibrary, Vm, VmError};
use crate::world::{WorldError, WorldState};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use thiserror::Error;
use wolf_data::{DataError, GameConfig, GameIni, ParseOptions, TileSetData};
use wolf_vfs::VfsError;

#[cfg(test)]
use choice_overlay::{ChoiceOverlayParams, emit_choice_overlay};
#[cfg(test)]
use overlay::decode_system_blend_mode;

/// Reserved [`crate::render_scene::TextureRef::DynamicText`] picture ID for built-in `101` Message window text.
pub const MESSAGE_OVERLAY_PICTURE_ID: i32 = -900_001;
/// Reserved base [`crate::render_scene::TextureRef::DynamicText`] picture ID for built-in `102` Choice options.
pub const CHOICE_OVERLAY_PICTURE_ID_BASE: i32 = -900_100;

/// Errors returned while booting or stepping [`WolfEngine`].
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("boot error: {0}")]
    Boot(String),
    #[error("unsupported legacy format: {0}")]
    UnsupportedLegacyFormat(String),
    #[error("data parse error ({path}): {source}")]
    Data {
        path: String,
        #[source]
        source: DataError,
    },
    #[error("basic data unprotect error ({path}): {source}")]
    Vfs {
        path: String,
        #[source]
        source: VfsError,
    },
    #[error("host error: {0}")]
    Host(#[from] HostError),
    #[error("world error: {0}")]
    World(#[from] WorldError),
    #[error("VM error: {0}")]
    Vm(#[from] VmError),
    #[error("scene error: {0}")]
    Scene(#[from] SceneError),
    #[error("picture error: {0}")]
    Picture(#[from] PictureError),
    #[error("audio error: {0}")]
    Audio(#[from] AudioError),
    #[error("save error: {0}")]
    Save(#[from] SaveError),
}

/// Configuration for booting [`WolfEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineConfig {
    pub execution_mode: ExecutionMode,
    pub instruction_budget_per_tick: usize,
    pub initial_rng_seed: u32,
    pub fallback_viewport: [u32; 2],
    /// Optional 3x3 9-slice window skin image path for built-in `101`/`102` overlays.
    pub window_skin_path: Option<String>,
    /// Optional internal HiDPI backing framebuffer multiplier (`Some(1..=4)`).
    /// `None` (default) selects [`RenderScene::recommended_render_scale`] (`2` for `<= 480×360`, else `1`).
    #[serde(default)]
    pub render_scale: Option<u32>,
    /// Consecutive stagnant ticks before emitting a `#56` [`StuckReport`] diagnostic (`0` disables; default `600`).
    #[serde(default = "default_stuck_detect_ticks")]
    pub stuck_detect_ticks: u64,
    /// Whether WOLF Editor TestPlay/debug mode is active (`false` by default, matching shipped `Game.exe`).
    #[serde(default)]
    pub test_play: bool,
    /// Optional explicit text encoding override for parsing `Game.dat`, databases, common events,
    /// tilesets, and maps (`TextEncoding::Auto` by default).
    #[serde(default)]
    pub text_encoding: wolf_data::TextEncoding,
}

const fn default_stuck_detect_ticks() -> u64 {
    DEFAULT_STUCK_DETECT_TICKS
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            execution_mode: ExecutionMode::Compat,
            instruction_budget_per_tick: DEFAULT_INSTRUCTION_BUDGET,
            initial_rng_seed: 1,
            fallback_viewport: [640, 480],
            window_skin_path: None,
            render_scale: None,
            stuck_detect_ticks: DEFAULT_STUCK_DETECT_TICKS,
            test_play: false,
            text_encoding: wolf_data::TextEncoding::Auto,
        }
    }
}

/// Pure-data output of a single 60Hz [`WolfEngine::step_tick`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickOutput {
    pub tick: u64,
    pub render_scene: RenderScene,
    pub audio_commands: Vec<AudioCommand>,
    pub video_commands: Vec<VideoCommand>,
    pub diagnostics: Vec<Diagnostic>,
    pub exit_requested: bool,
    #[serde(default)]
    pub return_to_title_requested: bool,
    pub active_map_id: Option<u32>,
    /// Populated at most once per unique stuck state signature when `#56` wait-condition detection triggers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck_report: Option<StuckReport>,
    /// Virtual `SaveStore` screenshot requests queued by WOLF Pro `op=1000` `sub=0` (JPEG) / `sub=4` (PNG).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pro_screenshots: Vec<crate::host::ProScreenshotRequest>,
    /// Gamepad haptic vibration commands queued by WOLF Pro `op=1000` `sub=9`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub haptic_commands: Vec<crate::host::HapticCommand>,
}

/// Complete deterministic WOLF RPG Editor runtime engine.
pub struct WolfEngine {
    pub config: EngineConfig,
    pub(super) parse_opts: ParseOptions,
    pub game_config: GameConfig,
    pub game_ini: GameIni,
    pub game_identity: String,
    pub viewport: [u32; 2],
    /// Internal HiDPI backing framebuffer multiplier (`1..=4`; logical coordinates stay at `viewport`).
    pub render_scale: u32,
    pub tilesets: TileSetData,
    pub library: ProgramLibrary,
    pub world: WorldState,
    boot_static_databases: crate::world::DatabaseBank,
    pub vm: Vm,
    pub scene: Option<MapScene>,
    pub pictures: PictureManager,
    pub audio: AudioController,
    pub tick_count: u64,
    pub exit_requested: bool,
    pub return_to_title_requested: bool,
    /// Native `Game.dat cfg[4]` frame-step multiplier (`1` at 60 FPS, `2` at 30 FPS, clamped `1..=4`).
    frame_step: i32,
    /// Last rounded logical pointer coordinates observed from the host (used so script writes to
    /// `Sys[71]`/`Sys[72]` are preserved until the host actually reports a pointer movement).
    last_host_pointer_pos: Option<[i32; 2]>,
    prev_confirm_down: bool,
    ui_text_revision: u64,
    last_message_visible: String,
    last_choice_signature: Vec<String>,
    save_read_cache: SaveReadCache,
    stuck_detector: StuckDetector,
    pending_triggered_events: VecDeque<(u32, u32, usize)>,
    /// Remaining whole-frame freeze ticks queued by WOLF Pro `op=1000` `case 5` (`処理停止ウェイト`).
    pro_freeze_remaining_ticks: u32,
    /// Cross-tick deduplication table of already-emitted diagnostic keys (bounded to prevent
    /// per-tick diagnostic flooding from parallel events or 60Hz polls).
    seen_diagnostics: std::collections::HashSet<(
        crate::host::DiagnosticSeverity,
        String,
        String,
        Option<String>,
    )>,
}

impl WolfEngine {
    /// Updates an active video picture's pixel dimensions and advances its frame counter.
    ///
    /// Returns `Some(frame_index)` when `picture_id` is currently a video picture, or `None` if
    /// the slot was closed or replaced before the decoded frame arrived.
    pub fn update_video_frame(&mut self, picture_id: i32, size: [u32; 2]) -> Option<u64> {
        self.pictures.update_video_frame(picture_id, size)
    }

    /// Returns the physical backing framebuffer dimensions `[viewport[0] * render_scale, viewport[1] * render_scale]`.
    pub const fn backing_dimensions(&self) -> [u32; 2] {
        let s = if self.render_scale == 0 {
            1
        } else if self.render_scale > 4 {
            4
        } else {
            self.render_scale
        };
        let w = if self.viewport[0] == 0 {
            1
        } else {
            self.viewport[0]
        };
        let h = if self.viewport[1] == 0 {
            1
        } else {
            self.viewport[1]
        };
        [w.saturating_mul(s), h.saturating_mul(s)]
    }

    /// Updates the internal HiDPI backing framebuffer multiplier (`1..=4`).
    pub fn set_render_scale(&mut self, scale: u32) {
        self.render_scale = scale.clamp(1, 4);
    }

    /// Returns whether this title's WOLF generation persists `126` [`crate::host::InputPolicy`]
    /// inside `220` save files (`GamePro.exe` `0x958c23`: `save_ver >= 0x8D`, i.e., WOLF 3.30+).
    ///
    /// WOLF 2.x and WOLF 3.0x–3.2x (`save_ver < 0x8D`, e.g., WOLF 3.14 `word[18] == 317`) store
    /// `126` input locks outside the serialized system block (`0x47d2d0`), so `220` Load leaves
    /// live `InputPolicy` untouched.
    pub fn persists_input_policy_in_saves(&self) -> bool {
        if !self.game_config.is_utf8 {
            return false;
        }
        match self
            .game_config
            .native_version_word()
            .filter(|&ver| ver > 0)
        {
            Some(ver) => ver >= 330,
            None => {
                self.game_config.string_count >= 14 || self.game_config.configuration.len() >= 36
            }
        }
    }

    /// Returns WOLF 3.x runtime custom font-family overrides from `SysS[62..=65]`
    /// (`\font[0]`..`\font[3]`), yielding `None` for empty/whitespace-only slots.
    pub fn font_slot_overrides(&self) -> [Option<&str>; 4] {
        let all = self.font_slot_overrides_all();
        [all[0], all[1], all[2], all[3]]
    }

    /// Returns all 5 WOLF 3.x runtime custom font-family overrides (`SysS[62..=65]` + `SysS[67]`
    /// for `\font[0]`..`\font[4]`), yielding `None` for empty/whitespace-only slots.
    pub fn font_slot_overrides_all(&self) -> [Option<&str>; 5] {
        self.world.font_slot_overrides_all()
    }

    /// Returns the native `Game.dat cfg[4]` target frame rate (`60 / frame_step`, clamped `15..=60`).
    ///
    /// Hosts must pace [`Self::step_tick`] calls at this rate (e.g., `33.33 ms` at 30 FPS) because
    /// each engine tick advances internal timers, movement, animations, picture tweens, and audio
    /// fades by `frame_step` 60 Hz sub-steps.
    #[inline]
    pub fn target_fps(&self) -> u32 {
        (60 / self.frame_step.max(1)).clamp(15, 60) as u32
    }

    /// Returns the currently active `op=122 source_mode == 3` interactive text-input session, if any.
    pub fn active_text_input(&self) -> Option<crate::host::ActiveTextInput> {
        self.vm.active_text_input()
    }

    /// Delivers a completed host text-input dialog answer (`Some(text)` = OK, `None` = Cancel).
    pub fn submit_text_input(&mut self, text: Option<String>) {
        self.vm.submit_text_input(text);
    }

    /// Appends UTF-8 typed characters (`\x08` = Backspace, `\n`/`\r` = Enter) into an active
    /// `op=122 source_mode == 3` text-input session.
    pub fn push_typed_text(&mut self, text: &str) {
        self.vm.push_typed_text(text);
    }

    /// Records the previous completed frame's logic/update and draw/render durations in microseconds
    /// for `op=124 0x3000` selectors `34` and `35` (0.1 ms units = `us / 100`).
    pub fn set_prev_frame_timings_us(&mut self, logic_us: i32, draw_us: i32) {
        self.vm.set_prev_frame_timings_us(logic_us, draw_us);
    }

    /// Configures real host wall-clock time (`unix_utc_secs` since `1970-01-01 00:00:00 UTC`,
    /// `local_tz_offset_secs` east of UTC) so `Sys[77..=82]` reflect live local/UTC time.
    pub fn set_wall_clock(&mut self, unix_utc_secs: i64, local_tz_offset_secs: i32) {
        self.world
            .set_wall_clock(unix_utc_secs, local_tz_offset_secs);
    }

    /// Installs or clears the read-only `RTXTTHK1` display-boundary translation hook.
    pub fn set_text_hook(&mut self, hook: Option<std::sync::Arc<crate::text_hook::TextHook>>) {
        self.world.set_text_hook(hook);
    }

    /// Returns the display-translated window title without mutating `self.game_identity` or
    /// `SysS[60]` / `SysS[80]`.
    pub fn display_window_title(&self) -> String {
        let base_title = self.world.systems.string(60);
        let title_plus = self.world.systems.string(80);
        let template = if title_plus.is_empty() {
            "<TITLE>"
        } else {
            "<TITLE><TITLE_PLUS>"
        };
        let fallback_title = if base_title.is_empty() {
            self.game_identity.as_str()
        } else {
            base_title
        };
        crate::rich_text::expand_window_title_with_hook(
            template,
            fallback_title,
            title_plus,
            "",
            self.world.text_hook(),
        )
        .unwrap_or_else(|_| self.game_identity.clone())
    }

    /// Returns a diagnostic snapshot of every active VM fiber's location and wait condition.
    pub fn wait_trace_snapshot(&self) -> Vec<crate::vm::FiberWaitTrace> {
        self.vm.wait_trace_snapshot()
    }

    /// Returns cumulative Compat-mode degradation counts grouped by risk tier.
    #[inline]
    pub const fn compat_degrade_counts(&self) -> crate::vm::CompatDegradeCounts {
        self.vm.compat_degrade_counts()
    }

    /// Returns a privacy-safe live summary of the engine's [`StuckDetector`] and fiber wait stack.
    pub fn stuck_detector_summary(&self) -> crate::stuck::StuckDetectorSummary {
        self.stuck_detector.summary(self.vm.fibers())
    }

    /// Returns the effective text encoding inferred for this booted game project.
    pub fn inferred_encoding(&self) -> wolf_data::TextEncoding {
        if self.game_config.is_utf8 {
            wolf_data::TextEncoding::Utf8
        } else if self.parse_opts.encoding != wolf_data::TextEncoding::Auto {
            self.parse_opts.encoding
        } else if let Some(hint) = self.parse_opts.cjk_hint {
            hint
        } else if self.game_config.title.encoding != wolf_data::TextEncoding::Auto {
            self.game_config.title.encoding
        } else {
            wolf_data::TextEncoding::Cp932
        }
    }

    /// Re-measures all active and queued `op=150` `DynamicText` pictures against the current
    /// `text_metrics` provider (e.g. after a late/lazy fallback font is registered), preserving
    /// progressive reveal state and bumping picture revisions so stale narrow `.notdef` canvas
    /// widths are replaced cleanly.
    pub fn relayout_text_pictures(
        &mut self,
        mut assets: Option<&mut (dyn crate::host::AssetHost + '_)>,
        text_metrics: &mut (dyn crate::host::TextMetricsProvider + '_),
    ) -> usize {
        let palette = self.world.text_color_palette();
        let sys8 = self.world.systems.number(8);
        let viewport_h = u32::try_from(self.world.systems.number(117))
            .ok()
            .filter(|&h| h > 0)
            .unwrap_or(480);
        let fallback_font_size = crate::vm::resolve_default_text_font_size(sys8, viewport_h);
        let env =
            crate::vm::picture_cmd::PictureTextLayoutEnv::from_state(&self.pictures, &self.world);
        let font_overrides = self.world.font_slot_overrides_all();
        text_metrics.sync_font_slot_overrides(font_overrides);
        let world = &self.world;
        self.pictures.relayout_dynamic_text(|source_text, old| {
            let default_font_size = if old.default_font_size > 0 {
                old.default_font_size
            } else {
                fallback_font_size
            };
            let instant = old.rate <= 0 || old.rate >= 1_000_000;
            let layout = crate::vm::picture_cmd::layout_picture_text_with_env(
                source_text,
                default_font_size,
                !instant,
                &env,
                world,
                assets.as_deref_mut(),
                Some(text_metrics),
            )
            .ok()?;
            Some(old.relayout_preserving_progress(&layout, &palette, 0))
        })
    }
}

#[cfg(test)]
mod tests;
