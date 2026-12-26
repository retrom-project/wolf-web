use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use wolf_core::engine::{EngineConfig, TickOutput, WolfEngine};
use wolf_core::host::{ExecutionMode, InMemorySaveStore, InputState};
use wolf_core::render_scene::RenderScene;
use wolf_data::TextEncoding;

use crate::boot::{
    CliCaptureHistory, DirSaveStore, EnterGameplayDriver, InvariantReport, InvariantViolation,
    VfsAssetHost, evaluate_gameplay_render_samples,
};
use crate::input_script::{InputScript, InputScriptSampler};
use crate::mount::{MountedGame, discover_corpus_targets, mount_game_with_dxa_keys};
use crate::perf::{
    PerfMetrics, ResourcePeaks, TickLatencyStats, duration_ms, duration_us_u64, read_peak_rss_bytes,
};

mod tracker;

#[cfg(test)]
use tracker::footprints_overlap;
use tracker::{PlayerTickSnap, StressTracker};
#[cfg(test)]
use wolf_core::render_scene::{QuadGeometry, RenderLayer, TextureRef};
#[cfg(test)]
use wolf_vfs::WolfVfs;

#[derive(Debug, Clone)]
pub struct StressOptions {
    pub ticks: u64,
    pub mode: ExecutionMode,
    pub input_script: InputScript,
    pub fallback_font: Option<PathBuf>,
    pub save_dir: Option<PathBuf>,
    /// Actively fuzz directional + Confirm + Cancel inputs during locked cutscenes/transitions.
    pub fuzz_cutscene_inputs: bool,
    /// Check 3-bucket actor depth ordering & solid collision invariants.
    pub check_depth_and_collision: bool,
    /// Check 1-frame picture flickers, unmasked map flashes, and missing textures.
    pub check_picture_flicker: bool,
    /// Auto-advance past title screens into real Map 1 gameplay and assert Rule 3 hard invariants.
    pub enter_gameplay: bool,
    /// Optional caller-supplied custom DXA v8 key strings (`--dxa-key`).
    pub dxa_keys: Vec<String>,
    /// Explicit text encoding override for parsing project data (`--encoding`).
    pub encoding: TextEncoding,
    /// Descend recursively into non-game subdirectories when discovering corpus targets (`--recursive`).
    pub recursive: bool,
}

impl Default for StressOptions {
    fn default() -> Self {
        Self {
            ticks: 300,
            mode: ExecutionMode::Compat,
            input_script: InputScript::default(),
            fallback_font: None,
            save_dir: None,
            fuzz_cutscene_inputs: true,
            check_depth_and_collision: true,
            check_picture_flicker: true,
            enter_gameplay: false,
            dxa_keys: Vec::new(),
            encoding: TextEncoding::Auto,
            recursive: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StressInvariantReport {
    pub locked_ticks_fuzzed: u64,
    pub map_transfers_observed: u64,
    pub cutscene_input_leaks: Vec<InvariantViolation>,
    pub depth_order_violations: Vec<InvariantViolation>,
    pub solid_collision_violations: Vec<InvariantViolation>,
    pub unmasked_map_flashes: Vec<InvariantViolation>,
    pub picture_flickers: Vec<InvariantViolation>,
    pub missing_asset_violations: Vec<InvariantViolation>,
    pub raw_control_code_leaks: Vec<InvariantViolation>,
    #[serde(default)]
    pub black_gameplay_frames: Vec<InvariantViolation>,
    #[serde(default)]
    pub no_file_text_leaks: Vec<InvariantViolation>,
    #[serde(default)]
    pub missing_inline_icons: Vec<InvariantViolation>,
    #[serde(default)]
    pub overlapping_text_collisions: Vec<InvariantViolation>,
}

impl StressInvariantReport {
    pub fn hard_failure_count(&self) -> usize {
        self.cutscene_input_leaks.len()
            + self.depth_order_violations.len()
            + self.solid_collision_violations.len()
            + self.unmasked_map_flashes.len()
            + self.missing_asset_violations.len()
            + self.raw_control_code_leaks.len()
            + self.black_gameplay_frames.len()
            + self.no_file_text_leaks.len()
            + self.missing_inline_icons.len()
            + self.overlapping_text_collisions.len()
    }

    pub fn passed_strict(&self) -> bool {
        self.hard_failure_count() == 0 && self.picture_flickers.is_empty()
    }

    pub fn passed_hard(&self) -> bool {
        self.hard_failure_count() == 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StressGameReport {
    pub label: String,
    pub boot_ok: bool,
    pub ticks_requested: u64,
    pub ticks_completed: u64,
    pub final_map_id: Option<u32>,
    pub final_player_tile: Option<[i32; 2]>,
    #[serde(default)]
    pub exit_requested: bool,
    pub error: Option<String>,
    pub stress: StressInvariantReport,
    #[serde(default)]
    pub perf_metrics: PerfMetrics,
}

impl StressGameReport {
    pub fn passed(&self) -> bool {
        self.boot_ok
            && (self.ticks_completed == self.ticks_requested || self.exit_requested)
            && self.error.is_none()
            && self.stress.passed_hard()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StressCorpusReport {
    pub root: String,
    pub ticks_requested: u64,
    pub games: Vec<StressGameReport>,
    pub boot_ok_count: usize,
    pub hard_ok_count: usize,
    pub strict_ok_count: usize,
    pub total_locked_ticks_fuzzed: u64,
    pub total_cutscene_input_leaks: usize,
    pub total_depth_order_violations: usize,
    pub total_solid_collision_violations: usize,
    pub total_unmasked_map_flashes: usize,
    pub total_picture_flickers: usize,
    pub total_missing_asset_violations: usize,
}

const DIK_UP: u8 = 200;
const DIK_LEFT: u8 = 203;
const DIK_RIGHT: u8 = 205;
const DIK_DOWN: u8 = 208;
const DIK_Z: u8 = 44;
const DIK_X: u8 = 45;

fn apply_fuzz_to_input(base: &InputState, tick: u64, allow_buttons: bool) -> (InputState, i16) {
    let mut inp = *base;
    let script_has_dir = inp.logical.directions.iter().any(|&d| d != 0);
    let injected_dir = if script_has_dir {
        0
    } else {
        let (dik, dir) = match tick % 4 {
            0 => (DIK_UP, 8i16),
            1 => (DIK_RIGHT, 6i16),
            2 => (DIK_DOWN, 2i16),
            _ => (DIK_LEFT, 4i16),
        };
        inp.set_key(dik, true);
        let d = i32::from(dir);
        inp.logical.directions = [
            d,
            d,
            if dir == 8 { 8 } else { 0 },
            if dir == 2 { 2 } else { 0 },
            if dir == 4 { 4 } else { 0 },
            if dir == 6 { 6 } else { 0 },
            if dir == 8 || dir == 2 { d } else { 0 },
            if dir == 4 || dir == 6 { d } else { 0 },
        ];
        dir
    };
    if allow_buttons {
        if tick.is_multiple_of(2) {
            inp.set_key(DIK_Z, true);
            inp.logical.buttons |= 0x01;
        } else {
            inp.set_key(DIK_X, true);
            inp.logical.buttons |= 0x02;
        }
    }
    (inp, injected_dir)
}

struct CutsceneLockCtx {
    tick: u64,
    main_active: bool,
    trans_locked: bool,
    injected_dir: i16,
}

fn check_cutscene_input_leak(
    tracker: &mut StressTracker,
    engine: &WolfEngine,
    prev_snap: Option<&PlayerTickSnap>,
    ctx: &CutsceneLockCtx,
) {
    let (Some(prev), Some(scene)) = (prev_snap, engine.scene.as_ref()) else {
        return;
    };
    if prev.map_id != scene.map_id || prev.sim_buttons != 0 {
        return;
    }
    let p = &scene.player;
    let direct_step_started = !prev.has_step
        && p.step.is_some()
        && p.route.is_none()
        && !prev.has_jump
        && p.jump.is_none();
    let direct_bump_or_turn =
        !prev.has_route && p.route.is_none() && p.bumped_target.is_some() && !prev.has_step;
    if !(direct_step_started || direct_bump_or_turn) {
        return;
    }
    let kind = if direct_step_started {
        "direct_step"
    } else {
        "direct_bump_turn"
    };
    StressTracker::record(
        &mut tracker.seen,
        &mut tracker.report.cutscene_input_leaks,
        format!(
            "cutscene_leak:{}:{kind}:main={}:trans={}",
            scene.map_id, ctx.main_active, ctx.trans_locked
        ),
        ctx.tick,
        format!(
            "map={} locked(main={},trans={}) fuzz_dir={} caused {kind}: pos {:?}->{:?} dir {}->{} frame {}->{}",
            scene.map_id,
            ctx.main_active,
            ctx.trans_locked,
            ctx.injected_dir,
            prev.position,
            p.position,
            prev.direction,
            p.direction,
            prev.frame,
            p.frame
        ),
    );
}

fn record_missing_inline_diags(tracker: &mut StressTracker, tick: u64, out: &TickOutput) {
    for diag in &out.diagnostics {
        if matches!(
            diag.code.as_str(),
            "MISSING_INLINE_ICON" | "MISSING_INLINE_IMAGE"
        ) {
            StressTracker::record(
                &mut tracker.seen,
                &mut tracker.report.missing_inline_icons,
                format!("diag:{}:{}", diag.code, diag.message),
                tick,
                format!("[{}] {}", diag.code, diag.message),
            );
        }
    }
}

fn maybe_record_gameplay_sample(
    gameplay_samples: &mut Vec<(u64, Option<u32>, RenderScene)>,
    ticks_since_map_change: &mut u64,
    initial_map_id: Option<u32>,
    completed: u64,
    total_ticks: u64,
    out: &TickOutput,
) {
    let on_new_map = out.active_map_id.is_some() && out.active_map_id != initial_map_id;
    if on_new_map {
        *ticks_since_map_change += 1;
    }
    let tone = out.render_scene.screen_tone;
    let is_black_tone = tone[0] <= -240 && tone[1] <= -240 && tone[2] <= -240;
    if out.render_scene.transition.is_some() || is_black_tone {
        return;
    }
    if on_new_map
        && (*ticks_since_map_change == 15
            || *ticks_since_map_change == 120
            || completed == total_ticks)
    {
        if gameplay_samples.len() >= 4 {
            gameplay_samples.remove(0);
        }
        gameplay_samples.push((completed, out.active_map_id, out.render_scene.clone()));
    } else if !on_new_map
        && (completed == total_ticks.min(300) || completed == total_ticks)
        && gameplay_samples.is_empty()
    {
        gameplay_samples.push((completed, out.active_map_id, out.render_scene.clone()));
    }
}

fn capture_player_snap(engine: &WolfEngine) -> Option<PlayerTickSnap> {
    engine.scene.as_ref().map(|s| PlayerTickSnap {
        map_id: s.map_id,
        position: s.player.position,
        direction: s.player.direction,
        frame: s.player.frame,
        through: s.player.through,
        has_step: s.player.step.is_some(),
        has_jump: s.player.jump.is_some(),
        has_route: s.player.route.is_some(),
        sim_buttons: engine.vm.input_policy.simulated_buttons,
    })
}

fn prepare_stress_tick_input(
    tick: u64,
    options: &StressOptions,
    engine: &WolfEngine,
    initial_map_id: Option<u32>,
    sampler: &mut InputScriptSampler<'_>,
    gameplay_driver: &mut Option<EnterGameplayDriver>,
    tracker: &mut StressTracker,
) -> (InputState, CutsceneLockCtx) {
    let has_script = !options.input_script.events.is_empty();
    let cur_map_before = engine.scene.as_ref().map(|s| s.map_id);
    let main_active = engine.vm.is_main_active();
    let has_ui_prompt = engine.vm.active_message().is_some() || engine.vm.active_choice().is_some();
    let trans_locked = engine.pictures.transition_blocks_player_control();
    let script_inp = if has_script {
        sampler.sample_tick(tick)
    } else if let Some(driver) = gameplay_driver.as_mut() {
        driver.next_input(
            tick,
            options.ticks,
            cur_map_before,
            main_active,
            has_ui_prompt,
            trans_locked,
        )
    } else {
        sampler.sample_tick(tick)
    };
    let locked = main_active || trans_locked;
    let mut injected_dir = 0i16;
    // When an explicit `--input-script` or `--enter-gameplay` drives navigation off the initial
    // title map, avoid clobbering menu selection on the title map; once off the title map (or
    // during any active screen transition), fuzz directional keys on every locked tick without
    // stomping script buttons.
    let allow_fuzz_this_tick = (!has_script && !options.enter_gameplay)
        || cur_map_before != initial_map_id
        || trans_locked;
    let input = if locked && options.fuzz_cutscene_inputs && allow_fuzz_this_tick {
        tracker.report.locked_ticks_fuzzed += 1;
        let allow_buttons = !has_script && !options.enter_gameplay && !has_ui_prompt;
        let (fuzzed, dir) = apply_fuzz_to_input(&script_inp, tick, allow_buttons);
        injected_dir = dir;
        fuzzed
    } else {
        script_inp
    };
    (
        input,
        CutsceneLockCtx {
            tick,
            main_active,
            trans_locked,
            injected_dir,
        },
    )
}

fn finalize_stress_gameplay_samples(
    engine: &WolfEngine,
    host: &mut VfsAssetHost<'_>,
    captures: &CliCaptureHistory,
    tracker: &mut StressTracker,
    gameplay_samples: &mut Vec<(u64, Option<u32>, RenderScene)>,
    final_scene: Option<&RenderScene>,
    completed: u64,
) {
    if gameplay_samples.is_empty()
        && let Some(scene) = final_scene
    {
        gameplay_samples.push((
            completed,
            engine.scene.as_ref().map(|s| s.map_id),
            scene.clone(),
        ));
    }
    let mut gp_inv = InvariantReport {
        enter_gameplay_mode: true,
        ..InvariantReport::default()
    };
    let mut px_opt = None;
    evaluate_gameplay_render_samples(gameplay_samples, host, captures, &mut gp_inv, &mut px_opt);
    tracker
        .report
        .black_gameplay_frames
        .extend(gp_inv.black_gameplay_frames);
}

fn step_or_reset_engine(
    engine: &mut WolfEngine,
    input: &InputState,
    host: &mut VfsAssetHost<'_>,
    dir_saves: &mut Option<DirSaveStore>,
    mem_saves: &mut InMemorySaveStore,
) -> Result<TickOutput, wolf_core::engine::EngineError> {
    if let Some(ds) = dir_saves.as_mut() {
        engine.step_tick(input, host, ds)
    } else {
        engine.step_tick(input, host, mem_saves)
    }
}

fn reset_stress_engine(
    engine: &mut WolfEngine,
    host: &mut VfsAssetHost<'_>,
    dir_saves: &mut Option<DirSaveStore>,
    mem_saves: &mut InMemorySaveStore,
) -> Result<(), wolf_core::engine::EngineError> {
    if let Some(ds) = dir_saves.as_mut() {
        engine.reset_to_title(host, ds)
    } else {
        engine.reset_to_title(host, mem_saves)
    }
}

fn boot_stress_engine(
    host: &mut VfsAssetHost<'_>,
    dir_saves: &mut Option<DirSaveStore>,
    mem_saves: &mut InMemorySaveStore,
    mode: ExecutionMode,
    encoding: TextEncoding,
) -> Result<WolfEngine, wolf_core::engine::EngineError> {
    let cfg = EngineConfig {
        execution_mode: mode,
        text_encoding: encoding,
        ..EngineConfig::default()
    };
    if let Some(ds) = dir_saves.as_mut() {
        WolfEngine::boot(host, ds, cfg)
    } else {
        WolfEngine::boot(host, mem_saves, cfg)
    }
}

struct StressLoopState {
    tracker: StressTracker,
    gameplay_samples: Vec<(u64, Option<u32>, RenderScene)>,
    captures: CliCaptureHistory,
    final_scene: Option<RenderScene>,
    completed: u64,
    exit_requested: bool,
    error: Option<String>,
    tick_samples_us: Vec<u64>,
    max_active_fibers: usize,
    max_picture_entries: usize,
    max_quad_count: usize,
}

fn run_stress_tick_loop(
    engine: &mut WolfEngine,
    mounted: &MountedGame,
    options: &StressOptions,
    host: &mut VfsAssetHost<'_>,
    dir_saves: &mut Option<DirSaveStore>,
    mem_saves: &mut InMemorySaveStore,
) -> StressLoopState {
    let initial_map_id = engine.scene.as_ref().map(|s| s.map_id);
    let mut gameplay_driver = options
        .enter_gameplay
        .then(|| EnterGameplayDriver::new(initial_map_id));
    let mut sampler = InputScriptSampler::new(&options.input_script);
    let mut ticks_since_map_change = 0u64;
    let mut state = StressLoopState {
        tracker: StressTracker::default(),
        gameplay_samples: Vec::new(),
        captures: CliCaptureHistory::default(),
        final_scene: None,
        completed: 0,
        exit_requested: false,
        error: None,
        tick_samples_us: Vec::with_capacity(usize::try_from(options.ticks).unwrap_or(0).min(8192)),
        max_active_fibers: engine.vm.fibers().len(),
        max_picture_entries: engine.pictures.picture_count(),
        max_quad_count: 0,
    };

    for tick in 0..options.ticks {
        let prev_snap = capture_player_snap(engine);
        let (input, lock_ctx) = prepare_stress_tick_input(
            tick,
            options,
            engine,
            initial_map_id,
            &mut sampler,
            &mut gameplay_driver,
            &mut state.tracker,
        );
        let tick_start = Instant::now();
        let step_res = step_or_reset_engine(engine, &input, host, dir_saves, mem_saves);
        let tick_us = duration_us_u64(tick_start.elapsed());
        let out = match step_res {
            Ok(out) => {
                state.tick_samples_us.push(tick_us);
                out
            }
            Err(err) => {
                state.error = Some(err.to_string());
                break;
            }
        };
        state.completed += 1;
        state.max_active_fibers = state.max_active_fibers.max(engine.vm.fibers().len());
        state.max_picture_entries = state
            .max_picture_entries
            .max(engine.pictures.picture_count());
        state.max_quad_count = state.max_quad_count.max(out.render_scene.quads.len());

        if (lock_ctx.main_active || lock_ctx.trans_locked)
            && options.fuzz_cutscene_inputs
            && lock_ctx.injected_dir != 0
        {
            check_cutscene_input_leak(&mut state.tracker, engine, prev_snap.as_ref(), &lock_ctx);
        }
        if options.check_depth_and_collision
            && let Some(scene) = engine.scene.as_ref()
        {
            state.tracker.check_depth_and_collision(
                tick,
                &out.render_scene,
                scene,
                prev_snap.as_ref(),
            );
        }
        if options.check_picture_flicker {
            state.tracker.check_pictures_and_assets(
                tick,
                &out.render_scene,
                out.active_map_id,
                engine.pictures.transition_blocks_player_control(),
                &mounted.vfs,
            );
        }
        record_missing_inline_diags(&mut state.tracker, tick, &out);
        if options.enter_gameplay {
            maybe_record_gameplay_sample(
                &mut state.gameplay_samples,
                &mut ticks_since_map_change,
                initial_map_id,
                state.completed,
                options.ticks,
                &out,
            );
        }
        state
            .captures
            .record_tick(state.final_scene.as_ref(), &out.render_scene);
        state.final_scene = Some(out.render_scene);

        if out.exit_requested {
            state.exit_requested = true;
            break;
        }
        if out.return_to_title_requested {
            state.captures.clear();
            state.final_scene = None;
            if let Err(err) = reset_stress_engine(engine, host, dir_saves, mem_saves) {
                state.error = Some(err.to_string());
                break;
            }
        }
    }

    state
}

/// Runs headless adversarial stress probing against a single game directory or `.zip`.
pub fn stress_game(path: &Path, options: &StressOptions) -> Result<StressGameReport, String> {
    let mount_start = Instant::now();
    let mounted = mount_game_with_dxa_keys(path, &options.dxa_keys)?;
    let vfs_mount_ms = duration_ms(mount_start.elapsed());

    let label = mounted.label.clone();
    let mut host = VfsAssetHost::new(&mounted.vfs);
    let font_start = Instant::now();
    host.load_vfs_fonts();
    if let Some(ref font_path) = options.fallback_font {
        let _ = host.load_fallback_font(font_path);
    }
    let font_load_ms = duration_ms(font_start.elapsed());

    let mut dir_saves = match &options.save_dir {
        Some(dir) => Some(DirSaveStore::load_from_dir(dir)?),
        None => None,
    };
    let mut mem_saves = InMemorySaveStore::new();
    let db_start = Instant::now();
    let mut engine = match boot_stress_engine(
        &mut host,
        &mut dir_saves,
        &mut mem_saves,
        options.mode,
        options.encoding,
    ) {
        Ok(e) => e,
        Err(err) => {
            let db_parse_ms = duration_ms(db_start.elapsed());
            return Ok(StressGameReport {
                label,
                boot_ok: false,
                ticks_requested: options.ticks,
                ticks_completed: 0,
                final_map_id: None,
                final_player_tile: None,
                exit_requested: false,
                error: Some(err.to_string()),
                stress: StressInvariantReport::default(),
                perf_metrics: PerfMetrics {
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
                },
            });
        }
    };
    let db_parse_ms = duration_ms(db_start.elapsed());

    host.bind_game_font_slots(&engine.game_config);
    let mut state = run_stress_tick_loop(
        &mut engine,
        &mounted,
        options,
        &mut host,
        &mut dir_saves,
        &mut mem_saves,
    );
    let vfs_decoded_bytes = mounted.vfs.decoded_bytes();

    let mut frame_dump_render_ms = 0.0;
    if options.enter_gameplay && state.error.is_none() {
        let render_start = Instant::now();
        finalize_stress_gameplay_samples(
            &engine,
            &mut host,
            &state.captures,
            &mut state.tracker,
            &mut state.gameplay_samples,
            state.final_scene.as_ref(),
            state.completed,
        );
        frame_dump_render_ms += duration_ms(render_start.elapsed());
    }

    let final_map_id = engine.scene.as_ref().map(|s| s.map_id);
    let final_player_tile = engine
        .scene
        .as_ref()
        .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]);

    let perf_metrics = PerfMetrics {
        vfs_mount_ms,
        font_load_ms,
        db_parse_ms,
        vm_tick_us: TickLatencyStats::from_samples_us(&state.tick_samples_us),
        frame_dump_render_ms,
        resource_peaks: ResourcePeaks {
            vfs_decoded_bytes,
            max_active_fibers: state.max_active_fibers,
            max_picture_entries: state.max_picture_entries,
            max_quad_count: state.max_quad_count,
            peak_rss_bytes: read_peak_rss_bytes(),
        },
    };

    Ok(StressGameReport {
        label,
        boot_ok: true,
        ticks_requested: options.ticks,
        ticks_completed: state.completed,
        final_map_id,
        final_player_tile,
        exit_requested: state.exit_requested,
        error: state.error,
        stress: state.tracker.report,
        perf_metrics,
    })
}

/// Runs headless adversarial stress probing across every `.zip` game or unpacked game directory
/// discovered under `corpus_dir`.
pub fn stress_corpus(
    corpus_dir: &Path,
    options: &StressOptions,
) -> Result<StressCorpusReport, String> {
    let paths = discover_corpus_targets(corpus_dir, options.recursive)?;
    if paths.is_empty() {
        return Err(format!(
            "no game archives or game directories found in '{}'",
            corpus_dir.display()
        ));
    }

    let mut games = Vec::with_capacity(paths.len());
    for p in paths {
        games.push(stress_game(&p, options)?);
    }

    let boot_ok_count = games.iter().filter(|g| g.boot_ok).count();
    let hard_ok_count = games.iter().filter(|g| g.passed()).count();
    let strict_ok_count = games
        .iter()
        .filter(|g| g.passed() && g.stress.passed_strict())
        .count();
    let total_locked_ticks_fuzzed = games.iter().map(|g| g.stress.locked_ticks_fuzzed).sum();
    let total_cutscene_input_leaks = games
        .iter()
        .map(|g| g.stress.cutscene_input_leaks.len())
        .sum();
    let total_depth_order_violations = games
        .iter()
        .map(|g| g.stress.depth_order_violations.len())
        .sum();
    let total_solid_collision_violations = games
        .iter()
        .map(|g| g.stress.solid_collision_violations.len())
        .sum();
    let total_unmasked_map_flashes = games
        .iter()
        .map(|g| g.stress.unmasked_map_flashes.len())
        .sum();
    let total_picture_flickers = games.iter().map(|g| g.stress.picture_flickers.len()).sum();
    let total_missing_asset_violations = games
        .iter()
        .map(|g| g.stress.missing_asset_violations.len())
        .sum();

    Ok(StressCorpusReport {
        root: corpus_dir.display().to_string(),
        ticks_requested: options.ticks,
        games,
        boot_ok_count,
        hard_ok_count,
        strict_ok_count,
        total_locked_ticks_fuzzed,
        total_cutscene_input_leaks,
        total_depth_order_violations,
        total_solid_collision_violations,
        total_unmasked_map_flashes,
        total_picture_flickers,
        total_missing_asset_violations,
    })
}

pub fn format_stress_game_report_human(r: &StressGameReport) -> String {
    let status = if r.passed() { "OK" } else { "FAIL" };
    let s = &r.stress;
    let mut out = format!(
        "Stress: {} [{status}] ticks={}/{} map={:?} tile={:?} fuzzed_locked={} xfers={} leaks={} depth={} coll={} map_flash={} pic_1f={} missing={} raw_code={} black_gp={} no_file={} miss_icons={} text_overlap={}\n",
        r.label,
        r.ticks_completed,
        r.ticks_requested,
        r.final_map_id,
        r.final_player_tile,
        s.locked_ticks_fuzzed,
        s.map_transfers_observed,
        s.cutscene_input_leaks.len(),
        s.depth_order_violations.len(),
        s.solid_collision_violations.len(),
        s.unmasked_map_flashes.len(),
        s.picture_flickers.len(),
        s.missing_asset_violations.len(),
        s.raw_control_code_leaks.len(),
        s.black_gameplay_frames.len(),
        s.no_file_text_leaks.len(),
        s.missing_inline_icons.len(),
        s.overlapping_text_collisions.len(),
    );
    if r.exit_requested {
        let _ = writeln!(
            out,
            "  note: game requested exit (op=175) at tick {}/{}",
            r.ticks_completed, r.ticks_requested
        );
    }
    if let Some(ref err) = r.error {
        let _ = writeln!(out, "  error: {err}");
    }
    for (tag, list) in [
        ("cutscene_leak", &s.cutscene_input_leaks),
        ("depth_order", &s.depth_order_violations),
        ("solid_coll", &s.solid_collision_violations),
        ("unmasked_map_flash", &s.unmasked_map_flashes),
        ("missing_asset", &s.missing_asset_violations),
        ("raw_code", &s.raw_control_code_leaks),
        ("black_gameplay", &s.black_gameplay_frames),
        ("no_file", &s.no_file_text_leaks),
        ("missing_icon", &s.missing_inline_icons),
        ("text_overlap", &s.overlapping_text_collisions),
        ("pic_1f", &s.picture_flickers),
    ] {
        for v in list {
            let _ = writeln!(out, "  - [{tag}@t{}] {}", v.tick, v.detail);
        }
    }
    out
}

pub fn format_stress_corpus_report_human(r: &StressCorpusReport) -> String {
    let mut out = format!(
        "=== WOLF Adversarial Stress Report: {} (ticks={}, boot_ok={}/{}, hard_ok={}/{}, strict_ok={}/{}, locked_fuzzed={}) ===\n\n",
        r.root,
        r.ticks_requested,
        r.boot_ok_count,
        r.games.len(),
        r.hard_ok_count,
        r.games.len(),
        r.strict_ok_count,
        r.games.len(),
        r.total_locked_ticks_fuzzed,
    );
    for g in &r.games {
        out.push_str(&format_stress_game_report_human(g));
    }
    let _ = writeln!(
        out,
        "\n=== Stress Totals: leaks={} depth={} coll={} map_flash={} missing={} pic_1f={} ===",
        r.total_cutscene_input_leaks,
        r.total_depth_order_violations,
        r.total_solid_collision_violations,
        r.total_unmasked_map_flashes,
        r.total_missing_asset_violations,
        r.total_picture_flickers,
    );
    out
}

#[cfg(test)]
mod tests;
