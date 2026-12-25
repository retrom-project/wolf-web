//! Top-level media command dispatch (`150`, `151`, `160..162`, `290`), screen transitions,
//! and per-frame tick progression for [`PictureManager`].

use super::{
    MAX_DURATION, MediaOutcome, PictureError, PictureManager, PictureSource, validate_duration,
};
use crate::rich_text::TextReveal;

impl PictureManager {
    pub const fn transition_active(&self) -> bool {
        self.transition.active
    }

    /// Returns `true` when an active or `161`-prepared screen transition blocks player keyboard
    /// movement and map triggers (`GamePro.exe` `0x4a2dd0`: `0x11a93f0 != 0 || 0x11a93f6 != 0`).
    pub const fn transition_blocks_player_control(&self) -> bool {
        self.transition.active || self.transition.prepared_capture.is_some()
    }

    /// Returns `true` when an active transition blocks VM execution.
    pub const fn vm_blocked(&self) -> bool {
        self.transition.active
            && (self.transition.gate
                || self.transition.black_backdrop
                || self.transition.fade_in_from_black)
    }

    /// Starts a map transfer transition (`A18560` high nibble `1` = crossfade/mask, `2` = 2-phase black fade).
    ///
    /// Returns `Ok(true)` if no transition was requested (`mode != 1 && mode != 2`) or if the
    /// transition started cleanly; returns `Ok(false)` if another transition is already active
    /// (caller should yield and retry `130` on the next tick).
    pub fn map_transition(&mut self, flags: i32) -> Result<bool, PictureError> {
        let mode = (flags >> 4) & 0xf;
        if !matches!(mode, 1 | 2) {
            return Ok(true);
        }
        if self.transition.active {
            return Ok(false);
        }
        if self.transition.prepared_capture.is_none() {
            let capture_id = self.allocate_capture();
            self.transition.prepared_capture = Some(capture_id);
        }
        self.transition.active = true;
        self.transition.timer = self.transition.duration;
        self.transition.draw_timer = self.transition.duration;
        self.transition.active_duration = self.transition.duration;
        self.transition.active_kind = self.transition.kind;
        self.transition.active_mask_path = self.transition.mask_path.clone();
        self.transition.black_backdrop = mode == 2;
        self.transition.fade_in_from_black = false;
        Ok(true)
    }

    /// Executes a progressive text picture creation (`150` content mode 2) with pre-laid-out [`TextReveal`].
    pub fn execute_text(
        &mut self,
        raw_args: &[i32],
        resolved_args: &[i32],
        source_text: &str,
        reveal: TextReveal,
    ) -> Result<MediaOutcome, PictureError> {
        if !reveal.valid() {
            return Err(PictureError::InvalidState(
                "invalid text reveal state".into(),
            ));
        }
        let dims = [reveal.width, reveal.height];
        self.pending_text_reveal = Some(reveal);
        let outcome = self.execute(150, raw_args, resolved_args, source_text, |_| Ok(dims));
        self.pending_text_reveal = None;
        outcome
    }

    /// Executes a WOLF picture/screen/transition command (`150`, `151`, `160`, `161`, `162`, `290`).
    ///
    /// `image_dimensions` resolves `[width, height]` of external image resources without
    /// requiring `wolf-core` to load full RGBA pixel buffers.
    pub fn execute(
        &mut self,
        opcode: u32,
        raw_args: &[i32],
        resolved_args: &[i32],
        text: &str,
        mut image_dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        if raw_args.len() != resolved_args.len() {
            return Err(PictureError::InvalidArgs(
                "raw/resolved argument length mismatch".into(),
            ));
        }
        match opcode {
            151 => {
                self.screen.execute(raw_args, resolved_args)?;
                Ok(MediaOutcome::Applied)
            }
            150 => {
                let res =
                    self.execute_picture(raw_args, resolved_args, text, &mut image_dimensions);
                self.pending_dynamic_rgba = None;
                res
            }
            290 if raw_args.first().is_some_and(|flags| flags & 15 == 1) => {
                // Character Effect: applied onto `MapScene` by the VM; standalone accepts cleanly.
                Ok(MediaOutcome::Applied)
            }
            290 if raw_args.first().is_some_and(|flags| flags & 15 == 3) => {
                self.execute_screen_mask(raw_args, resolved_args, text)
            }
            290 if raw_args.first().is_some_and(|flags| flags & 15 == 2)
                && (7..=8).contains(&resolved_args.len()) =>
            {
                self.execute_map_or_screen_effect(raw_args, resolved_args)
            }
            290 if raw_args
                .first()
                .is_some_and(|flags| flags.trailing_zeros() >= 4) =>
            {
                self.execute_picture_effect(raw_args, resolved_args, text)
            }
            290 => Err(PictureError::Unsupported(format!(
                "unsupported 290 target kind {} (flags=0x{:x})",
                raw_args.first().copied().unwrap_or(0) & 15,
                raw_args.first().copied().unwrap_or(0) as u32
            ))),
            160 => {
                self.execute_transition_config(raw_args, resolved_args, text, &mut image_dimensions)
            }
            161 => self.execute_transition_prepare(raw_args),
            162 => self.execute_transition_start(raw_args),
            _ => Err(PictureError::Unsupported(format!(
                "unsupported media opcode {opcode}"
            ))),
        }
    }

    fn execute_transition_prepare(
        &mut self,
        raw_args: &[i32],
    ) -> Result<MediaOutcome, PictureError> {
        if !raw_args.is_empty() {
            return Err(PictureError::InvalidArgs(
                "161 unexpected numeric arguments".into(),
            ));
        }
        if self.transition.active {
            return Ok(MediaOutcome::Retry);
        }
        let capture_id = self.allocate_capture();
        self.transition.prepared_capture = Some(capture_id);
        self.transition.black_backdrop = false;
        self.transition.fade_in_from_black = false;
        Ok(MediaOutcome::Applied)
    }

    fn execute_transition_start(&mut self, raw_args: &[i32]) -> Result<MediaOutcome, PictureError> {
        if !raw_args.is_empty() {
            return Err(PictureError::InvalidArgs(
                "162 unexpected numeric arguments".into(),
            ));
        }
        if self.transition.active {
            return Ok(MediaOutcome::Retry);
        }
        if self.transition.prepared_capture.is_none() {
            let capture_id = self.allocate_capture();
            self.transition.prepared_capture = Some(capture_id);
        }
        self.transition.active = true;
        self.transition.black_backdrop = false;
        self.transition.fade_in_from_black = false;
        self.transition.timer = self.transition.duration;
        self.transition.draw_timer = self.transition.duration;
        self.transition.active_duration = self.transition.duration;
        self.transition.active_kind = self.transition.kind;
        self.transition.active_mask_path = self.transition.mask_path.clone();
        Ok(MediaOutcome::Applied)
    }

    fn execute_transition_config(
        &mut self,
        raw_args: &[i32],
        resolved_args: &[i32],
        text: &str,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        if !(2..=3).contains(&raw_args.len()) {
            return Err(PictureError::InvalidArgs(
                "160 requires kind, packed duration/gate, and optional duration".into(),
            ));
        }
        let kind = raw_args[0];
        let duration = if raw_args.len() == 3 {
            resolved_args[2].max(0)
        } else {
            raw_args[1] & 0xffff
        };
        validate_duration(duration)?;
        let gate = raw_args[1] & 0x10000 != 0;
        if kind < -2 {
            return Err(PictureError::Unsupported(format!(
                "160 unsupported transition kind {kind}"
            )));
        }
        if kind == -2 {
            // Preserve the previously configured transition `kind` and `mask_path`,
            // updating only `duration` and `gate` (WOLF `op=160` "keep current effect").
            self.transition.duration = duration;
            self.transition.gate = gate;
            return Ok(MediaOutcome::Applied);
        }
        let mask_path = if kind >= 0 {
            if text.is_empty() {
                return Err(PictureError::AssetLookup(format!(
                    "160 mask row {kind} has no resolved SystemDB type 11 path"
                )));
            }
            let dims = image_dimensions(text).map_err(PictureError::AssetLookup)?;
            if dims[0] == 0 || dims[1] == 0 {
                return Err(PictureError::AssetLookup(format!(
                    "160 mask '{text}' dimensions must be non-zero"
                )));
            }
            Some(text.to_owned())
        } else {
            None
        };
        self.transition.kind = kind;
        self.transition.duration = duration;
        self.transition.gate = gate;
        self.transition.mask_path = mask_path;
        Ok(MediaOutcome::Applied)
    }

    /// Advances all picture tweens, delay queues, text reveals, effects, screen tone/flash,
    /// scene zoom, and transition timers by `step` host ticks (`996B80` / `9652B0`).
    ///
    /// Returns `true` if any visible state changed.
    pub fn tick(&mut self, step: i32) -> Result<bool, PictureError> {
        if !(0..=MAX_DURATION).contains(&step) {
            return Err(PictureError::InvalidArgs("invalid media host step".into()));
        }
        let mut changed = self.screen.tick(step);
        changed |= self.tick_queued_commands(step)?;
        changed |= self.tick_picture_entries(step)?;
        changed |= self.tick_global_filters();
        self.collect_deleted();

        if self.transition.active {
            self.transition.timer = self.transition.timer.saturating_sub(step).max(-10);
            // 9652B0 uses the newly updated main timer, not the old draw_timer.
            self.transition.draw_timer = self.transition.timer.saturating_sub(step).max(-10);
            changed = true;
        }

        Ok(changed)
    }

    fn tick_queued_commands(&mut self, step: i32) -> Result<bool, PictureError> {
        let mut changed = false;
        // 996B80: test delay before subtracting; a delay reaching zero fires next tick.
        for cmd in &mut self.queued {
            cmd.delay = if cmd.delay > 0 {
                (cmd.delay - step).max(0)
            } else {
                -1
            };
        }
        while let Some(index) = self.queued.iter().position(|cmd| cmd.delay < 0) {
            let cmd = self.queued.remove(index);
            if cmd.opcode == 290 {
                self.execute_picture_effect(&cmd.raw, &cmd.args, &cmd.text)?;
            } else {
                self.pending_text_reveal = cmd.text_reveal;
                let res = self.execute_picture_inner(
                    &cmd.raw,
                    &cmd.args,
                    &cmd.text,
                    cmd.prepared_source,
                    &mut |_| Err("queued command unexpectedly requested dimensions".into()),
                );
                self.pending_text_reveal = None;
                res?;
            }
            changed = true;
        }
        Ok(changed)
    }

    fn tick_picture_entries(&mut self, step: i32) -> Result<bool, PictureError> {
        let mut changed = false;
        let mut next_text_revision = self.next_text_revision.max(1);
        for entry in self.pictures.values_mut() {
            let was_dynamic = entry.is_dynamic();
            if !entry.pending
                && let Some(text) = &mut entry.text_reveal
                && text.tick(step)
            {
                if let PictureSource::DynamicText { revision, .. } = &mut entry.source {
                    *revision = next_text_revision;
                    next_text_revision = next_text_revision.saturating_add(1);
                }
                changed = true;
            }
            if let Some(frames) = &mut entry.frames
                && frames.tick()?
            {
                changed = true;
            }
            if !entry.pending {
                entry.elapsed_frames = entry.elapsed_frames.saturating_add(step.max(0) as u32);
            }
            entry.remaining = entry.remaining.saturating_sub(step).max(0);
            if let Some(swing) = &mut entry.swing {
                swing.tick();
            }
            entry.scale_effect.tick();
            if let Some(pulse) = &mut entry.scale_pulse {
                pulse.tick();
            }
            entry.offset_effect.tick();
            entry.rot_scale_offset.tick();
            entry.opacity_effect.tick();
            entry.rotation_effect.tick();
            entry.zoom.remaining = (entry.zoom.remaining - 1).max(0);
            entry.color_transition.remaining = (entry.color_transition.remaining - 1).max(0);
            if let Some(color) = &mut entry.color_effect {
                color.tick();
            }
            if let Some(flash) = &mut entry.color_flash {
                flash.remaining = (flash.remaining - 1).max(0);
            }
            if let Some(overlay) = &mut entry.color_overlay {
                overlay.remaining = (overlay.remaining - 1).max(0);
            }
            if !entry.pending
                && !entry.deleted()
                && let PictureSource::Video {
                    paused: false,
                    speed_pct,
                    position_ms,
                    ..
                } = &mut entry.source
            {
                let delta_ms =
                    (i64::from(step.max(0)) * 1000 * i64::from((*speed_pct).max(0))) / 6000;
                *position_ms = position_ms.saturating_add(delta_ms as i32);
            }
            changed |= was_dynamic || entry.is_dynamic();
        }
        self.next_text_revision = next_text_revision;
        Ok(changed)
    }

    fn tick_global_filters(&mut self) -> bool {
        let scene_zoom_was = self.scene_zoom.remaining > 0;
        self.scene_zoom.remaining = (self.scene_zoom.remaining - 1).max(0);
        let map_hsb_was = self.map_hsb_filter.remaining > 0;
        self.map_hsb_filter.tick();
        let map_blur_was = self.map_blur_filter.remaining > 0;
        self.map_blur_filter.tick();
        let screen_hsb_was = self.screen_hsb_filter.remaining > 0;
        self.screen_hsb_filter.tick();
        let screen_blur_was = self.screen_blur_filter.remaining > 0;
        self.screen_blur_filter.tick();
        scene_zoom_was
            || self.scene_zoom.remaining > 0
            || map_hsb_was
            || self.map_hsb_filter.remaining > 0
            || map_blur_was
            || self.map_blur_filter.remaining > 0
            || screen_hsb_was
            || self.screen_hsb_filter.remaining > 0
            || screen_blur_was
            || self.screen_blur_filter.remaining > 0
    }

    /// Completes the draw stage of an active transition (`964370`).
    ///
    /// Call once per rendered frame after [`Self::emit_render_scene`] so transitions that
    /// reached `draw_timer < 0` advance 2-phase black fades (mode 2) or clear `active`
    /// and release `vm_blocked()`.
    pub fn complete_transition_frame(&mut self) {
        if self.transition.active
            && (self.transition.draw_timer < 0 || self.transition.active_duration <= 0)
        {
            if self.transition.black_backdrop
                && !self.transition.fade_in_from_black
                && self.transition.active_duration > 0
            {
                // Phase 1 (old scene -> black) complete: enter Phase 2 (black -> new scene).
                self.transition.black_backdrop = false;
                self.transition.fade_in_from_black = true;
                self.transition.prepared_capture = None;
                self.transition.active_mask_path = None;
                self.transition.timer = self.transition.active_duration;
                self.transition.draw_timer = self.transition.active_duration;
            } else {
                self.transition.active = false;
                self.transition.black_backdrop = false;
                self.transition.fade_in_from_black = false;
                self.transition.prepared_capture = None;
                self.transition.active_mask_path = None;
            }
        }
    }
}
