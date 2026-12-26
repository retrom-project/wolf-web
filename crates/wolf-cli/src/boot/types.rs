use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use wolf_core::host::ExecutionMode;
use wolf_core::stuck::{DEFAULT_STUCK_DETECT_TICKS, StuckReport};
use wolf_data::TextEncoding;

use crate::input_script::InputScript;
use crate::perf::PerfMetrics;

use super::tracker::InvariantReport;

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
    /// Explicit text encoding override for parsing project data (`--encoding`).
    pub encoding: TextEncoding,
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
            encoding: TextEncoding::Auto,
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
    /// Explicit text encoding override for parsing project data (`--encoding`).
    pub encoding: TextEncoding,
    /// Descend recursively into non-game subdirectories when discovering corpus targets (`--recursive`).
    pub recursive: bool,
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
            encoding: TextEncoding::Auto,
            recursive: false,
        }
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
    #[serde(default)]
    pub perf_metrics: PerfMetrics,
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
