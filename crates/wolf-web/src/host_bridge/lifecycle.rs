//! VFS mounting, engine boot, per-frame simulation tick, and exit / return-to-title handling.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use wolf_core::engine::{EngineConfig, TickOutput, WolfEngine};
use wolf_core::host::{
    ActiveTextInput, AudioCommand, Diagnostic, DiagnosticSeverity, ExecutionMode, HapticCommand,
    InputState, ProScreenshotFormat, VideoCommand,
};
use wolf_core::render_scene::RenderScene;
use wolf_vfs::{MountPriority, RandomAccessSource, WolfVfs};

use super::assets::TickAssetHost;
use super::fonts::{FontBankTextMetrics, FontSlotSyncContext, game_font_default_refs};
use super::{BootSummary, MountSummary, StepSummary, TextInputAnswer, WebHostBridge};
use crate::error::WebHostError;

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

type SourceList = Vec<(String, Arc<dyn RandomAccessSource>)>;

fn normalize_overlay_roots(overlay_roots: &[String]) -> Vec<String> {
    overlay_roots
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
        .collect()
}

fn partition_mount_sources(
    sources: SourceList,
    norm_overlays: &[String],
) -> (SourceList, Vec<SourceList>) {
    let overlay_prefixes: Vec<String> = norm_overlays
        .iter()
        .map(|r| format!("{}/", r.to_ascii_lowercase()))
        .collect();
    let mut base_entries = Vec::new();
    let mut overlay_buckets: Vec<SourceList> = vec![Vec::new(); norm_overlays.len()];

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

    (base_entries, overlay_buckets)
}

fn mount_overlay_bucket(
    vfs: &mut WolfVfs,
    overlay_root: &str,
    entries: SourceList,
) -> Result<(), WebHostError> {
    let mount_name = format!("overlay:{overlay_root}");
    let mut loose_overlay = Vec::new();
    for (path, src) in entries {
        let lower = path.to_ascii_lowercase();
        if lower == "data.wolf" {
            vfs.mount_archive_source(&mount_name, None, src, MountPriority::PatchOverlay)?;
        } else if let Some(rest) = lower.strip_prefix("data/")
            && Path::new(rest)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wolf"))
            && !rest.contains('/')
        {
            let stem_len = path.len() - "data/".len() - ".wolf".len();
            let stem = &path["data/".len().."data/".len() + stem_len];
            vfs.mount_archive_source(&mount_name, Some(stem), src, MountPriority::PatchOverlay)?;
        } else {
            loose_overlay.push((path, src));
        }
    }
    if !loose_overlay.is_empty() {
        vfs.mount_patch_sources(mount_name, loose_overlay)?;
    }
    Ok(())
}

impl WebHostBridge {
    /// Mount lazy [`RandomAccessSource`] files (base package + optional Retrom patch overlays)
    /// into [`WolfVfs`] without materializing archives into memory.
    pub fn mount_sources(
        &mut self,
        sources: Vec<(String, Arc<dyn RandomAccessSource>)>,
        overlay_roots: &[String],
    ) -> Result<MountSummary, WebHostError> {
        // Drop any cached 64 KiB SAB blocks before reading new archive headers so same-session
        // remounts reusing `file_id = 0..N` never hit blocks from the previous mount.
        self.sab_cache.clear();

        let norm_overlays = normalize_overlay_roots(overlay_roots);
        let (base_entries, overlay_buckets) = partition_mount_sources(sources, &norm_overlays);

        let mounted_files = base_entries.len();
        let mut overlay_files = 0usize;

        let mut vfs = WolfVfs::new();
        vfs.mount_package_sources(base_entries)?;

        for (tier, entries) in overlay_buckets.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            overlay_files += entries.len();
            mount_overlay_bucket(&mut vfs, &norm_overlays[tier], entries)?;
        }

        let version = vfs.detect_wolf_version();
        self.mount_version = Some(version.clone());
        self.assets.set_vfs(vfs);
        self.engine = None;
        self.render_scale = 1;
        self.host_effective_dpr = 1.0;
        self.clear_vfs_autoloaded_fonts();
        self.runtime_font_slot_overrides = std::array::from_fn(|_| None);
        self.glyph_fallback_needed =
            !self.fallback_font_registered && self.text_hook_font_priority();
        self.vfs_fonts_autoloaded = false;
        self.vfs_autoloaded_font_faces = 0;
        self.exit_requested = false;
        self.last_active_map_id = None;
        self.last_scene = RenderScene::new(self.viewport[0], self.viewport[1]);
        self.se_pcm_cache.clear();
        self.encoded_audio_cache.clear();
        self.tracked_voices.clear();
        self.active_midi_voice_id = None;
        self.pending_midi = None;
        self.mixer.stop_all();
        self.renderer.reset_for_remount();
        self.captured_scenes.clear();
        self.captured_map_scenes.clear();
        self.gpu_text_textures.clear();
        self.gpu_video_textures.clear();
        self.video_streams.clear();
        self.animated_text_steps.clear();
        self.assets.set_pixel_surface(None, 1);
        self.has_rendered_frame = false;
        self.pending_text_input = None;
        self.active_text_input_dialog_id = None;
        self.completed_text_inputs.clear();
        self.pending_video_commands.clear();
        self.pending_haptic_commands.clear();
        self.pending_stuck_reports.clear();

        Ok(MountSummary {
            version,
            mounted_files,
            overlay_files,
        })
    }

    /// Boot [`WolfEngine`] over the mounted [`WolfVfs`] and [`crate::WebSaveStore`].
    ///
    /// Auto-discovers and registers game-bundled `.ttf`/`.otf`/`.ttc`/`.wolfx` fonts into
    /// `FontBank`, binds `Game.dat` primary/fallback family names to font slots `0..4` when
    /// matched, and initializes the logical viewport from `Game.dat`.
    pub fn boot_engine(&mut self, mut config: EngineConfig) -> Result<BootSummary, WebHostError> {
        if config.text_encoding == wolf_data::TextEncoding::Auto
            && self.text_encoding != wolf_data::TextEncoding::Auto
        {
            config.text_encoding = self.text_encoding;
        }
        let loaded_font_faces = self.autoload_vfs_fonts();
        let mut engine = WolfEngine::boot(&mut self.assets, &mut self.save_store, config)?;
        if let Some((utc_secs, tz_offset_secs)) = self.wall_clock {
            engine.set_wall_clock(utc_secs, tz_offset_secs);
        }
        engine.set_text_hook(self.text_hook.clone());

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
        let title = engine.display_window_title();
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
        self.pending_haptic_commands.clear();
        self.glyph_fallback_needed = !self.fallback_font_registered
            && (self.text_hook_font_priority()
                || self
                    .font_bank
                    .has_missing_glyphs(engine.game_config.title.as_str())
                || self
                    .font_bank
                    .has_missing_glyphs(engine.game_config.font.as_str()));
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
    /// dispatching emitted [`AudioCommand`]s to `SoftwareMixer` and rendering the
    /// emitted [`RenderScene`] (including `DynamicTextOverlay`s) onto `WebRenderer`.
    ///
    /// If no engine has been booted yet, presents the current scene as an idle frame.
    pub fn step_engine_tick(&mut self) -> Result<StepSummary, WebHostError> {
        if self.paused || self.exit_requested {
            return Ok(self.idle_step_summary(self.exit_requested, self.last_active_map_id));
        }

        if self.input.pad_connected {
            self.recompute_logical_input();
        }
        self.prepare_input_repeat_for_tick();
        if self.engine.is_none() {
            self.present_current_scene()?;
            self.end_input_tick();
            return Ok(self.idle_step_summary(false, None));
        }

        let logic_clock = FrameClock::now();
        self.sync_runtime_font_slots();
        let text_answer = self.completed_text_inputs.pop_front();
        if text_answer.is_some() {
            self.active_text_input_dialog_id = None;
        }
        let input = self.input;
        let Some((mode, tick_out, active_text_input)) =
            self.step_booted_engine(input, text_answer)?
        else {
            return Ok(self.idle_step_summary(false, None));
        };
        self.sync_active_text_input_dialog(active_text_input);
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
        let closed_video_ids = self.collect_tick_video_commands(tick_out.video_commands);
        for haptic in tick_out.haptic_commands {
            if self.pending_haptic_commands.len() >= 16 {
                self.pending_haptic_commands.pop_front();
            }
            self.pending_haptic_commands.push_back(haptic);
        }

        let audio_command_count = tick_out.audio_commands.len();
        if !tick_out.exit_requested && !tick_out.return_to_title_requested {
            self.apply_tick_audio_commands(&tick_out.audio_commands, mode)?;
        }

        if tick_out.exit_requested {
            self.handle_exit_request();
        } else if tick_out.return_to_title_requested {
            self.handle_return_to_title(closed_video_ids)?;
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
        if !tick_out.pro_screenshots.is_empty() {
            let mut cached_png: Option<Vec<u8>> = None;
            let mut cached_jpg: Option<(u8, Vec<u8>)> = None;
            for req in tick_out.pro_screenshots {
                let encoded = match req.format {
                    ProScreenshotFormat::Jpeg { quality } => {
                        if cached_jpg.as_ref().is_none_or(|(q, _)| *q != quality) {
                            match self.screenshot_jpeg(quality) {
                                Ok(bytes) => cached_jpg = Some((quality, bytes)),
                                Err(err) => {
                                    self.push_diagnostic(Diagnostic::new(
                                        DiagnosticSeverity::Warning,
                                        "PRO_1000_SCREENSHOT_ENCODE_ERROR",
                                        format!(
                                            "1000 JPEG screenshot encode failed for {:?}: {err}",
                                            req.path
                                        ),
                                        None,
                                    ));
                                    continue;
                                }
                            }
                        }
                        cached_jpg.as_ref().map(|(_, b)| b.as_slice())
                    }
                    ProScreenshotFormat::Png => {
                        if cached_png.is_none() {
                            match self.screenshot_png() {
                                Ok(bytes) => cached_png = Some(bytes),
                                Err(err) => {
                                    self.push_diagnostic(Diagnostic::new(
                                        DiagnosticSeverity::Warning,
                                        "PRO_1000_SCREENSHOT_ENCODE_ERROR",
                                        format!(
                                            "1000 PNG screenshot encode failed for {:?}: {err}",
                                            req.path
                                        ),
                                        None,
                                    ));
                                    continue;
                                }
                            }
                        }
                        cached_png.as_deref()
                    }
                };
                if let Some(bytes) = encoded
                    && let Err(err) = self.save_store.write_file(&req.path, bytes)
                {
                    self.push_diagnostic(Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "PRO_1000_SCREENSHOT_WRITE_ERROR",
                        format!("1000 screenshot write failed for {:?}: {err}", req.path),
                        None,
                    ));
                }
            }
        }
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

    fn idle_step_summary(&self, exit_requested: bool, active_map_id: Option<u32>) -> StepSummary {
        StepSummary {
            frames: self.frames,
            viewport: self.viewport,
            exit_requested,
            active_map_id,
            quad_count: self.last_scene.quads.len(),
            text_overlay_count: self.last_scene.text_overlays.len(),
            audio_command_count: 0,
            diagnostic_count: 0,
        }
    }

    fn step_booted_engine(
        &mut self,
        input: InputState,
        text_answer: Option<TextInputAnswer>,
    ) -> Result<Option<(ExecutionMode, TickOutput, Option<ActiveTextInput>)>, WebHostError> {
        let Some(engine) = self.engine.as_mut() else {
            return Ok(None);
        };
        if let Some(ans) = text_answer {
            engine.submit_text_input(ans.text);
        }
        let mode = engine.config.execution_mode;
        let render_scale = engine.render_scale.clamp(1, 4);
        let game_defaults_owned: [Option<String>; super::WOLF_FONT_SLOT_COUNT] = {
            let refs = game_font_default_refs(&engine.game_config);
            std::array::from_fn(|idx| refs[idx].map(str::to_owned))
        };
        let game_font_defaults: [Option<&str>; super::WOLF_FONT_SLOT_COUNT] =
            std::array::from_fn(|idx| game_defaults_owned[idx].as_deref());
        let mut font_metrics = FontBankTextMetrics {
            font_bank: &mut self.font_bank,
            render_scale,
            glyph_fallback_needed: (!self.fallback_font_registered)
                .then_some(&mut self.glyph_fallback_needed),
            font_slot_sync: Some(FontSlotSyncContext {
                pinned_font_slots: &self.pinned_font_slots,
                game_font_defaults,
                runtime_font_slot_overrides: &mut self.runtime_font_slot_overrides,
            }),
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
        Ok(Some((mode, tick_out, active_text_input)))
    }

    fn sync_active_text_input_dialog(&mut self, active_text_input: Option<ActiveTextInput>) {
        if let Some(req) = active_text_input {
            if self.active_text_input_dialog_id.is_none() {
                let dialog = self.request_text_input(
                    "",
                    req.current,
                    Some(req.max_chars.min(u32::MAX as usize) as u32),
                    false,
                    req.can_cancel,
                );
                self.active_text_input_dialog_id = Some(dialog.id);
            }
        } else {
            self.active_text_input_dialog_id = None;
        }
    }

    fn collect_tick_video_commands(&mut self, video_commands: Vec<VideoCommand>) -> BTreeSet<i32> {
        let mut closed_video_ids = BTreeSet::new();
        for cmd in video_commands {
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
        closed_video_ids
    }

    fn apply_tick_audio_commands(
        &mut self,
        audio_commands: &[AudioCommand],
        mode: ExecutionMode,
    ) -> Result<(), WebHostError> {
        for cmd in audio_commands {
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
        Ok(())
    }

    fn clear_session_io_and_audio(&mut self) {
        self.release_all_input();
        self.pending_text_input = None;
        self.active_text_input_dialog_id = None;
        self.completed_text_inputs.clear();
        self.active_midi_voice_id = None;
        self.pending_midi = None;
        self.tracked_voices.clear();
        self.mixer.stop_all();
        self.pending_haptic_commands.clear();
        self.pending_haptic_commands.push_back(HapticCommand::Stop);
    }

    fn handle_exit_request(&mut self) {
        self.exit_requested = true;
        self.clear_session_io_and_audio();
    }

    fn handle_return_to_title(
        &mut self,
        closed_video_ids: BTreeSet<i32>,
    ) -> Result<(), WebHostError> {
        self.clear_session_io_and_audio();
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
        Ok(())
    }
}
