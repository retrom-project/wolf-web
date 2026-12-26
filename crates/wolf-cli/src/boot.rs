use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use wolf_core::engine::{EngineConfig, TickOutput, WolfEngine};
use wolf_core::host::ExecutionMode;
use wolf_core::render_scene::RenderScene;
use wolf_core::stuck::StuckReport;
use wolf_vfs::WolfVfs;

use crate::input_script::InputScriptSampler;
use crate::mount::{MountedGame, discover_corpus_targets, mount_game_with_dxa_keys};
use crate::perf::{
    PerfMetrics, ResourcePeaks, TickLatencyStats, duration_ms, duration_us_u64, read_peak_rss_bytes,
};

mod captures;
mod format;
mod host;
mod render;
mod text_invariants;
mod tracker;
mod types;
mod video;

pub(crate) use captures::CliCaptureHistory;
pub use format::{format_boot_corpus_report_human, format_boot_report_human};
pub use host::{DirSaveStore, VfsAssetHost};
pub(crate) use render::evaluate_gameplay_render_samples;
pub use text_invariants::{
    EnterGameplayDriver, find_missing_inline_icon_paths, find_no_file_text_leak,
    find_overlapping_text_collisions, find_raw_control_code_leak, has_map_backdrop_quads,
    is_progress_save_path,
};
pub use tracker::{InvariantReport, InvariantViolation};
pub use types::{
    BlockerSummary, BootCorpusOptions, BootCorpusReport, BootOptions, BootReport,
    DEFAULT_ENTER_GAMEPLAY_TICKS, TickFrameReport, WaitTraceSummary,
};

use format::{aggregate_blockers, normalize_diag_msg, sanitize_filename};
use render::dump_scene_png;
use tracker::InvariantTracker;

#[cfg(test)]
use render::{rasterize_overlay, render_scene_to_surface};
#[cfg(test)]
use wolf_core::engine::{CHOICE_OVERLAY_PICTURE_ID_BASE, MESSAGE_OVERLAY_PICTURE_ID};
#[cfg(test)]
use wolf_core::host::{AssetHost, SaveStore, TextMeasureStyle};
#[cfg(test)]
use wolf_core::render_scene::{
    DrawQuad, DynamicTextOverlay, DynamicTextRunKind, RenderLayer, TextureRef,
};
#[cfg(test)]
use wolf_core::scene::MapScene;
#[cfg(test)]
use wolf_media::{RgbaImage, encode_png};

type WaitTraceKey = (String, String, usize, String);

struct BootRunState {
    initial_map_id: Option<u32>,
    ticks_completed: u64,
    step_error: Option<String>,
    exit_requested: bool,
    return_to_title_count: usize,
    wait_trace_map: BTreeMap<WaitTraceKey, (u64, u64, u64)>,
    active_map_id: Option<u32>,
    player_tile: Option<[i32; 2]>,
    final_scene: Option<RenderScene>,
    captures: CliCaptureHistory,
    gameplay_samples: Vec<(u64, Option<u32>, RenderScene)>,
    ticks_since_map_change: u64,
    max_quad_count: usize,
    max_active_fibers: usize,
    max_picture_entries: usize,
    max_text_overlay_count: usize,
    total_audio_commands: usize,
    total_diagnostics: usize,
    diagnostic_counts: BTreeMap<String, usize>,
    stuck_reports: Vec<StuckReport>,
    tick_frames: Vec<TickFrameReport>,
    tick_samples_us: Vec<u64>,
    frame_dump_render_ms: f64,
}

impl BootRunState {
    fn new(engine: &WolfEngine, ticks_requested: u64) -> Self {
        let initial_map_id = engine.scene.as_ref().map(|s| s.map_id);
        let player_tile = current_player_tile(engine);
        Self {
            initial_map_id,
            ticks_completed: 0,
            step_error: None,
            exit_requested: false,
            return_to_title_count: 0,
            wait_trace_map: BTreeMap::new(),
            active_map_id: initial_map_id,
            player_tile,
            final_scene: None,
            captures: CliCaptureHistory::default(),
            gameplay_samples: Vec::new(),
            ticks_since_map_change: 0,
            max_quad_count: 0,
            max_active_fibers: engine.vm.fibers().len(),
            max_picture_entries: engine.pictures.picture_count(),
            max_text_overlay_count: 0,
            total_audio_commands: 0,
            total_diagnostics: 0,
            diagnostic_counts: BTreeMap::new(),
            stuck_reports: Vec::new(),
            tick_frames: Vec::new(),
            tick_samples_us: Vec::with_capacity(
                usize::try_from(ticks_requested).unwrap_or(0).min(8192),
            ),
            frame_dump_render_ms: 0.0,
        }
    }

    fn record_gameplay_sample(&mut self, options: &BootOptions, out: &TickOutput) {
        let on_new_map = self.active_map_id.is_some() && self.active_map_id != self.initial_map_id;
        if on_new_map {
            self.ticks_since_map_change += 1;
        }
        let tone = out.render_scene.screen_tone;
        let is_black_tone = tone[0] <= -240 && tone[1] <= -240 && tone[2] <= -240;
        let settled = out.render_scene.transition.is_none() && !is_black_tone;
        if !settled {
            return;
        }
        if on_new_map
            && (self.ticks_since_map_change == 15
                || self.ticks_since_map_change == 120
                || self.ticks_completed == options.ticks)
        {
            if self.gameplay_samples.len() >= 4 {
                self.gameplay_samples.remove(0);
            }
            self.gameplay_samples.push((
                self.ticks_completed,
                self.active_map_id,
                out.render_scene.clone(),
            ));
        } else if !on_new_map
            && (self.ticks_completed == options.ticks.min(300)
                || self.ticks_completed == options.ticks)
            && self.gameplay_samples.is_empty()
        {
            self.gameplay_samples.push((
                self.ticks_completed,
                self.active_map_id,
                out.render_scene.clone(),
            ));
        }
    }

    fn observe_tick_output(
        &mut self,
        out: TickOutput,
        engine: &WolfEngine,
        vfs: &WolfVfs,
        label: &str,
        options: &BootOptions,
        host: &mut VfsAssetHost<'_>,
        invariants: &mut InvariantTracker,
    ) {
        self.ticks_completed += 1;
        self.active_map_id = out.active_map_id;
        self.player_tile = current_player_tile(engine);
        invariants.observe_tick(
            self.ticks_completed,
            &out.render_scene,
            engine.scene.as_ref(),
            engine.viewport,
            vfs,
        );
        self.max_quad_count = self.max_quad_count.max(out.render_scene.quads.len());
        self.max_active_fibers = self.max_active_fibers.max(engine.vm.fibers().len());
        self.max_picture_entries = self
            .max_picture_entries
            .max(engine.pictures.picture_count());
        self.max_text_overlay_count = self
            .max_text_overlay_count
            .max(out.render_scene.text_overlays.len());
        self.total_audio_commands += out.audio_commands.len();
        let fps = f64::from(engine.target_fps().max(1));
        host.apply_video_commands(&out.video_commands, 1000.0 / fps);
        for diag in &out.diagnostics {
            let hits = diag.count.max(1) as usize;
            self.total_diagnostics += hits;
            invariants.observe_diagnostic(self.ticks_completed, &diag.code, &diag.message);
            let key = format!("[{}] {}", diag.code, normalize_diag_msg(&diag.message));
            *self.diagnostic_counts.entry(key).or_insert(0) += hits;
        }
        if let Some(stuck) = out.stuck_report.clone() {
            self.stuck_reports.push(stuck);
        }
        if options.enter_gameplay {
            self.record_gameplay_sample(options, &out);
        }
        self.captures
            .record_tick(self.final_scene.as_ref(), &out.render_scene);
        if options.dump_ticks.contains(&self.ticks_completed)
            && let Some(tick_path) = resolve_tick_dump_path(label, self.ticks_completed, options)
        {
            let render_start = Instant::now();
            let (dumped, non_black, warnings) =
                dump_scene_png(&tick_path, &out.render_scene, host, &self.captures);
            self.frame_dump_render_ms += duration_ms(render_start.elapsed());
            self.tick_frames.push(TickFrameReport {
                tick: self.ticks_completed,
                active_map_id: out.active_map_id,
                player_tile: self.player_tile,
                quad_count: out.render_scene.quads.len(),
                text_overlay_count: out.render_scene.text_overlays.len(),
                picture_count: engine.pictures.picture_count(),
                dumped_frame: dumped,
                non_black_pixels: non_black,
                render_warnings: warnings,
            });
        }
        self.final_scene = Some(out.render_scene);
        if options.trace_waits {
            for wt in engine.wait_trace_snapshot() {
                let key = (wt.kind, wt.program, wt.pc, wt.wait_reason);
                self.wait_trace_map
                    .entry(key)
                    .and_modify(|(cnt, _, last)| {
                        *cnt += 1;
                        *last = self.ticks_completed;
                    })
                    .or_insert((1, self.ticks_completed, self.ticks_completed));
            }
        }
    }
}

fn current_player_tile(engine: &WolfEngine) -> Option<[i32; 2]> {
    engine
        .scene
        .as_ref()
        .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2])
}

fn sample_boot_tick_input(
    tick_idx: u64,
    options: &BootOptions,
    engine: &mut WolfEngine,
    input_sampler: &mut InputScriptSampler<'_>,
    gameplay_driver: &mut Option<EnterGameplayDriver>,
) -> wolf_core::host::InputState {
    if let Some(typed) = input_sampler.sample_typed_text(tick_idx) {
        engine.push_typed_text(&typed);
    }
    if !input_sampler.is_empty() {
        input_sampler.sample_tick(tick_idx)
    } else if let Some(driver) = gameplay_driver.as_mut() {
        let cur_map = engine.scene.as_ref().map(|s| s.map_id);
        let main_active = engine.vm.is_main_active();
        let has_prompt =
            engine.vm.active_message().is_some() || engine.vm.active_choice().is_some();
        let trans_blocks = engine.pictures.transition_blocks_player_control();
        driver.next_input(
            tick_idx,
            options.ticks,
            cur_map,
            main_active,
            has_prompt,
            trans_blocks,
        )
    } else {
        input_sampler.sample_tick(tick_idx)
    }
}

fn boot_failure_report(
    mounted: MountedGame,
    options: &BootOptions,
    vfs_hint: String,
    fonts_loaded: usize,
    saves: &DirSaveStore,
    invariants: InvariantTracker,
    boot_error: String,
    perf_metrics: PerfMetrics,
) -> BootReport {
    BootReport {
        label: mounted.label,
        mode: options.mode,
        vfs_hint,
        boot_ok: false,
        boot_error: Some(boot_error),
        ticks_requested: options.ticks,
        ticks_completed: 0,
        step_error: None,
        exit_requested: false,
        return_to_title_count: 0,
        viewport: None,
        active_map_id: None,
        player_tile: None,
        final_quad_count: 0,
        max_quad_count: 0,
        final_text_overlay_count: 0,
        final_picture_count: 0,
        total_audio_commands: 0,
        total_diagnostics: 0,
        diagnostic_counts: BTreeMap::new(),
        wait_summary: Vec::new(),
        stuck_reports: Vec::new(),
        fonts_loaded,
        dumped_frame: None,
        frame_non_black_pixels: None,
        frame_render_warnings: Vec::new(),
        tick_frames: Vec::new(),
        saved_files: saves.saved_files(),
        save_slots: saves.save_slots(),
        invariants: invariants.finish(),
        streamed_bytes: mounted.io_stats.bytes(),
        total_wolf_bytes: mounted.total_wolf_bytes,
        perf_metrics,
    }
}

fn finalize_wait_summary(
    wait_trace_map: BTreeMap<WaitTraceKey, (u64, u64, u64)>,
) -> Vec<WaitTraceSummary> {
    let mut wait_summary: Vec<WaitTraceSummary> = wait_trace_map
        .into_iter()
        .map(
            |((kind, program, pc, wait_reason), (ticks, first_tick, last_tick))| WaitTraceSummary {
                kind,
                program,
                pc,
                wait_reason,
                ticks,
                first_tick,
                last_tick,
            },
        )
        .collect();
    wait_summary.sort_by(|a, b| {
        b.ticks
            .cmp(&a.ticks)
            .then_with(|| a.first_tick.cmp(&b.first_tick))
    });
    wait_summary
}

fn write_stuck_dump(dump_path: &Path, stuck_reports: &[StuckReport]) -> Result<(), String> {
    if let Some(parent) = dump_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(stuck_reports)
        .map_err(|e| format!("serialize stuck dump: {e}"))?;
    fs::write(dump_path, json)
        .map_err(|e| format!("write stuck dump '{}': {e}", dump_path.display()))
}

fn run_boot_tick_loop(
    engine: &mut WolfEngine,
    state: &mut BootRunState,
    mounted: &MountedGame,
    options: &BootOptions,
    host: &mut VfsAssetHost<'_>,
    saves: &mut DirSaveStore,
    invariants: &mut InvariantTracker,
) {
    let mut gameplay_driver = options
        .enter_gameplay
        .then(|| EnterGameplayDriver::new(state.initial_map_id));
    let mut input_sampler = options.input_script.sampler();

    for tick_idx in 0..options.ticks {
        let input = sample_boot_tick_input(
            tick_idx,
            options,
            engine,
            &mut input_sampler,
            &mut gameplay_driver,
        );
        host.sync_runtime_font_slots(engine.font_slot_overrides_all());
        let tick_start = Instant::now();
        let step_res = engine.step_tick(&input, host, saves);
        let tick_us = duration_us_u64(tick_start.elapsed());
        match step_res {
            Ok(out) => {
                state.tick_samples_us.push(tick_us);
                host.sync_runtime_font_slots(engine.font_slot_overrides_all());
                let exit_requested = out.exit_requested;
                let return_to_title_requested = out.return_to_title_requested;
                state.observe_tick_output(
                    out,
                    engine,
                    &mounted.vfs,
                    &mounted.label,
                    options,
                    host,
                    invariants,
                );
                if exit_requested {
                    state.exit_requested = true;
                    break;
                }
                if return_to_title_requested {
                    state.return_to_title_count += 1;
                    state.captures.clear();
                    state.final_scene = None;
                    host.clear_videos();
                    if let Err(err) = engine.reset_to_title(host, saves) {
                        let err_str = err.to_string();
                        invariants.record_fatal_abort(
                            state.ticks_completed,
                            "reset_to_title",
                            &err_str,
                        );
                        state.step_error = Some(err_str);
                        break;
                    }
                    host.sync_runtime_font_slots(engine.font_slot_overrides_all());
                    state.active_map_id = engine.scene.as_ref().map(|s| s.map_id);
                    state.player_tile = current_player_tile(engine);
                }
            }
            Err(err) => {
                let err_str = err.to_string();
                invariants.record_fatal_abort(state.ticks_completed + 1, "step", &err_str);
                state.step_error = Some(err_str);
                break;
            }
        }
    }

    if let Some(ref driver) = gameplay_driver {
        invariants.report.entered_gameplay_map = driver.map_changed();
    }
}

fn finalize_boot_renders(
    options: &BootOptions,
    state: &mut BootRunState,
    host: &mut VfsAssetHost<'_>,
    invariants: &mut InvariantTracker,
) -> (Option<String>, Option<usize>, Vec<String>) {
    let (dumped_frame, mut frame_non_black_pixels, frame_render_warnings) =
        if let (Some(dump_path), Some(scene)) = (&options.dump_frame, &state.final_scene) {
            let render_start = Instant::now();
            let res = dump_scene_png(dump_path, scene, host, &state.captures);
            state.frame_dump_render_ms += duration_ms(render_start.elapsed());
            res
        } else {
            (None, None, Vec::new())
        };

    // Rule 3(a): Verify non-black Map 1 / gameplay render during `--enter-gameplay`.
    if options.enter_gameplay && state.step_error.is_none() {
        if state.gameplay_samples.is_empty()
            && let Some(ref scene) = state.final_scene
        {
            state.gameplay_samples.push((
                state.ticks_completed,
                state.active_map_id,
                scene.clone(),
            ));
        }
        let render_start = Instant::now();
        evaluate_gameplay_render_samples(
            &state.gameplay_samples,
            host,
            &state.captures,
            &mut invariants.report,
            &mut frame_non_black_pixels,
        );
        state.frame_dump_render_ms += duration_ms(render_start.elapsed());
    }

    (dumped_frame, frame_non_black_pixels, frame_render_warnings)
}

/// Boot and step a single game directory or `.zip` package headlessly.
pub fn boot_game(path: &Path, options: &BootOptions) -> Result<BootReport, String> {
    let mount_start = Instant::now();
    let mounted = mount_game_with_dxa_keys(path, &options.dxa_keys)?;
    let vfs_mount_ms = duration_ms(mount_start.elapsed());

    let vfs_hint = format!("{:?}", mounted.vfs.detect_wolf_version().primary_hint);
    let mut host = VfsAssetHost::new(&mounted.vfs);
    let font_start = Instant::now();
    let mut fonts_loaded = host.load_vfs_fonts();
    if let Some(ref fb_path) = options.fallback_font {
        fonts_loaded += host.load_fallback_font(fb_path);
    }
    let font_load_ms = duration_ms(font_start.elapsed());

    let mut saves = match options.save_dir {
        Some(ref dir) => DirSaveStore::load_from_dir(dir)?,
        None => DirSaveStore::new(),
    };

    let passive_boot = options.input_script.events.is_empty() && !options.enter_gameplay;
    let mut invariants = InvariantTracker::new(passive_boot, options.enter_gameplay);

    let engine_cfg = EngineConfig {
        execution_mode: options.mode,
        stuck_detect_ticks: options.stuck_ticks,
        text_encoding: options.encoding,
        ..EngineConfig::default()
    };

    let db_start = Instant::now();
    let mut engine = match WolfEngine::boot(&mut host, &mut saves, engine_cfg) {
        Ok(engine) => engine,
        Err(err) => {
            let db_parse_ms = duration_ms(db_start.elapsed());
            let err_str = err.to_string();
            invariants.record_fatal_abort(0, "boot", &err_str);
            invariants.check_passive_saves(&saves.written_files());
            drop(host);
            let perf_metrics = PerfMetrics {
                vfs_mount_ms,
                font_load_ms,
                db_parse_ms,
                vm_tick_us: TickLatencyStats::default(),
                frame_dump_render_ms: 0.0,
                resource_peaks: ResourcePeaks {
                    vfs_decoded_bytes: mounted.vfs.decoded_bytes(),
                    max_active_fibers: 0,
                    max_picture_entries: 0,
                    max_quad_count: 0,
                    peak_rss_bytes: read_peak_rss_bytes(),
                },
            };
            return Ok(boot_failure_report(
                mounted,
                options,
                vfs_hint,
                fonts_loaded,
                &saves,
                invariants,
                err_str,
                perf_metrics,
            ));
        }
    };
    let db_parse_ms = duration_ms(db_start.elapsed());

    host.bind_game_font_slots(&engine.game_config);
    host.sync_runtime_font_slots(engine.font_slot_overrides_all());
    let viewport = engine.viewport;
    let mut state = BootRunState::new(&engine, options.ticks);
    run_boot_tick_loop(
        &mut engine,
        &mut state,
        &mounted,
        options,
        &mut host,
        &mut saves,
        &mut invariants,
    );
    // Sample decoded VFS bytes right after the tick loop BEFORE final `--dump-frame` /
    // `--enter-gameplay` software rendering so frame dumps never perturb `vfs_decoded_bytes`.
    let vfs_decoded_bytes = mounted.vfs.decoded_bytes();

    if let Some(ref save_dir) = options.save_dir {
        saves.persist_to_dir(save_dir)?;
    }
    invariants.check_passive_saves(&saves.written_files());

    let final_quad_count = state.final_scene.as_ref().map_or(0, |s| s.quads.len());
    let final_text_overlay_count = state
        .final_scene
        .as_ref()
        .map_or(0, |s| s.text_overlays.len());
    let final_picture_count = engine.pictures.picture_count();
    if fonts_loaded == 0 && state.max_text_overlay_count > 0 {
        let key =
            "[MISSING_FONT] no fonts loaded; text overlays rendered blank (pass --font <path.ttf>)"
                .to_owned();
        *state.diagnostic_counts.entry(key).or_insert(0) += 1;
        state.total_diagnostics += 1;
    }

    let (dumped_frame, frame_non_black_pixels, frame_render_warnings) =
        finalize_boot_renders(options, &mut state, &mut host, &mut invariants);

    let wait_summary = finalize_wait_summary(state.wait_trace_map);
    if let Some(ref dump_path) = options.stuck_dump {
        write_stuck_dump(dump_path, &state.stuck_reports)?;
    }

    let perf_metrics = PerfMetrics {
        vfs_mount_ms,
        font_load_ms,
        db_parse_ms,
        vm_tick_us: TickLatencyStats::from_samples_us(&state.tick_samples_us),
        frame_dump_render_ms: state.frame_dump_render_ms,
        resource_peaks: ResourcePeaks {
            vfs_decoded_bytes,
            max_active_fibers: state.max_active_fibers,
            max_picture_entries: state.max_picture_entries,
            max_quad_count: state.max_quad_count,
            peak_rss_bytes: read_peak_rss_bytes(),
        },
    };

    Ok(BootReport {
        label: mounted.label,
        mode: options.mode,
        vfs_hint,
        boot_ok: true,
        boot_error: None,
        ticks_requested: options.ticks,
        ticks_completed: state.ticks_completed,
        step_error: state.step_error,
        exit_requested: state.exit_requested,
        return_to_title_count: state.return_to_title_count,
        viewport: Some(viewport),
        active_map_id: state.active_map_id,
        player_tile: state.player_tile,
        final_quad_count,
        max_quad_count: state.max_quad_count,
        final_text_overlay_count,
        final_picture_count,
        total_audio_commands: state.total_audio_commands,
        total_diagnostics: state.total_diagnostics,
        diagnostic_counts: state.diagnostic_counts,
        wait_summary,
        stuck_reports: state.stuck_reports,
        fonts_loaded,
        dumped_frame,
        frame_non_black_pixels,
        frame_render_warnings,
        tick_frames: state.tick_frames,
        saved_files: saves.saved_files(),
        save_slots: saves.save_slots(),
        invariants: invariants.finish(),
        streamed_bytes: mounted.io_stats.bytes(),
        total_wolf_bytes: mounted.total_wolf_bytes,
        perf_metrics,
    })
}

fn resolve_tick_dump_path(label: &str, tick: u64, options: &BootOptions) -> Option<PathBuf> {
    if let Some(ref dump_frame) = options.dump_frame {
        let stem = dump_frame
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("frame");
        let ext = dump_frame
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("png");
        let file_name = format!("{stem}_t{tick:04}.{ext}");
        return Some(match dump_frame.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
            _ => PathBuf::from(file_name),
        });
    }
    if let Some(ref dump_dir) = options.dump_dir {
        let stem = Path::new(label)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("game");
        return Some(dump_dir.join(format!("{}_t{tick:04}.png", sanitize_filename(stem))));
    }
    None
}

/// Boot and step every `.zip` game package (or game directory) inside `dir`.
pub fn boot_corpus(
    dir: &Path,
    ticks: u64,
    mode: ExecutionMode,
    dump_dir: Option<&Path>,
) -> Result<BootCorpusReport, String> {
    boot_corpus_with_options(
        dir,
        &BootCorpusOptions {
            ticks,
            mode,
            dump_dir: dump_dir.map(Path::to_path_buf),
            ..BootCorpusOptions::default()
        },
    )
}

/// Boot and step every `.zip` game package or unpacked game directory discovered under `dir`
/// with full options.
pub fn boot_corpus_with_options(
    dir: &Path,
    options: &BootCorpusOptions,
) -> Result<BootCorpusReport, String> {
    let targets = discover_corpus_targets(dir, options.recursive)?;

    if let Some(ref d) = options.dump_dir {
        fs::create_dir_all(d)
            .map_err(|e| format!("failed to create dump dir {}: {e}", d.display()))?;
    }

    let mut games = Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().enumerate() {
        let stem = target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("game");
        let mode_tag = match options.mode {
            ExecutionMode::Strict => "strict",
            ExecutionMode::Compat => "compat",
        };
        let dump_frame = options.dump_dir.as_ref().map(|d| {
            d.join(format!(
                "{:02}_{}_{}.png",
                idx + 1,
                sanitize_filename(stem),
                mode_tag
            ))
        });
        let opts = BootOptions {
            ticks: options.ticks,
            mode: options.mode,
            dump_frame,
            dump_dir: options.dump_dir.clone(),
            dump_ticks: options.dump_ticks.clone(),
            input_script: options.input_script.clone(),
            fallback_font: options.fallback_font.clone(),
            save_dir: None,
            check_invariants: options.check_invariants,
            enter_gameplay: options.enter_gameplay,
            trace_waits: options.trace_waits,
            stuck_ticks: options.stuck_ticks,
            stuck_dump: None,
            dxa_keys: options.dxa_keys.clone(),
            encoding: options.encoding,
        };
        let passive_boot = options.input_script.events.is_empty() && !options.enter_gameplay;
        let report = match boot_game(target, &opts) {
            Ok(r) => r,
            Err(err) => {
                let mut invariants = InvariantTracker::new(passive_boot, options.enter_gameplay);
                invariants.record_fatal_abort(0, "mount", &err);
                BootReport {
                    label: target
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("<unknown>")
                        .to_owned(),
                    mode: options.mode,
                    vfs_hint: "Unknown".into(),
                    boot_ok: false,
                    boot_error: Some(format!("mount error: {err}")),
                    ticks_requested: options.ticks,
                    ticks_completed: 0,
                    step_error: None,
                    exit_requested: false,
                    return_to_title_count: 0,
                    viewport: None,
                    active_map_id: None,
                    player_tile: None,
                    final_quad_count: 0,
                    max_quad_count: 0,
                    final_text_overlay_count: 0,
                    final_picture_count: 0,
                    total_audio_commands: 0,
                    total_diagnostics: 0,
                    diagnostic_counts: BTreeMap::new(),
                    wait_summary: Vec::new(),
                    stuck_reports: Vec::new(),
                    fonts_loaded: 0,
                    dumped_frame: None,
                    frame_non_black_pixels: None,
                    frame_render_warnings: Vec::new(),
                    tick_frames: Vec::new(),
                    saved_files: Vec::new(),
                    save_slots: Vec::new(),
                    invariants: invariants.finish(),
                    streamed_bytes: 0,
                    total_wolf_bytes: 0,
                    perf_metrics: PerfMetrics::default(),
                }
            }
        };
        games.push(report);
    }

    let boot_ok_count = games.iter().filter(|g| g.boot_ok).count();
    let full_ticks_ok_count = games.iter().filter(|g| g.completed_cleanly()).count();
    let invariants_ok_count = games
        .iter()
        .filter(|g| g.completed_cleanly() && g.invariants.passed())
        .count();
    let blockers = aggregate_blockers(&games);

    Ok(BootCorpusReport {
        root: dir.display().to_string(),
        mode: options.mode,
        ticks_requested: options.ticks,
        games,
        boot_ok_count,
        full_ticks_ok_count,
        invariants_checked: options.check_invariants,
        invariants_ok_count,
        blockers,
    })
}

#[cfg(test)]
pub(crate) fn synthetic_test_ttf_for_tests(family: &str, ch: char) -> Vec<u8> {
    tests::synthetic_test_ttf(family, ch)
}

#[cfg(test)]
mod captures_tests;
#[cfg(test)]
mod tests;
