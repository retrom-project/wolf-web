//! WOLF opcode `290` picture, map/screen filter, and screen-mask effects for
//! [`PictureManager`].

use super::entry::{PictureEntry, QueuedCommand};
use super::tweens::{
    AxisTween, ColorEffect, ColorFlash, ColorOverlay, ColorTransition, ScalePulse, SwingState,
    ZoomTween,
};
use super::{
    MAX_DURATION, MAX_PICTURES, MAX_QUEUED, MediaOutcome, PictureError, PictureManager,
    PictureSource, validate_duration,
};
use crate::host::VideoCommand;
use crate::render_scene::{ConversionFilterOp, ScreenMaskOp, TextureRef, wrap_hue_signed_deg};

impl PictureManager {
    pub(super) fn execute_map_or_screen_effect(
        &mut self,
        raw_args: &[i32],
        resolved_args: &[i32],
    ) -> Result<MediaOutcome, PictureError> {
        let dur = resolved_args[1].max(0);
        validate_duration(dur)?;
        match raw_args[0] {
            0x02 => {
                // IDA `Drago Noka` `Game.exe` `0x4537a0` (`MapScene::SetZoom`): target zoom
                // is stored directly without rewriting `<= 0` to `100`.
                let zoom_pct = resolved_args[6].max(0);
                self.scene_zoom
                    .set([resolved_args[4], resolved_args[5], zoom_pct], dur);
            }
            0xA2 => {
                // GamePro 0x4be114: instant reset of ALL map + screen HSB & blur filters (ignores args[1]).
                self.map_hsb_filter.reset(0);
                self.screen_hsb_filter.reset(0);
                self.map_blur_filter.reset_instant();
                self.screen_blur_filter.reset_instant();
            }
            0xB2 => {
                // Map-only (phase 1, pre-UI) HSB HueType=0 (Relative)
                self.map_hsb_filter.set_with_mode(
                    [resolved_args[4], resolved_args[5], resolved_args[6]],
                    dur,
                    false,
                );
            }
            0xC2 => {
                // Map-only (phase 1, pre-UI) HSB HueType=1 (Absolute Hue Lock / Colorize)
                self.map_hsb_filter.set_with_mode(
                    [resolved_args[4], resolved_args[5], resolved_args[6]],
                    dur,
                    true,
                );
            }
            0xD2 => {
                // Map-only (phase 1, pre-UI) Gaussian Blur (`strength` 0..=16)
                self.map_blur_filter.set(resolved_args[4], dur);
            }
            0x102 => {
                // Full-screen (phase 2, post-UI) HSB HueType=0 (Relative)
                self.screen_hsb_filter.set_with_mode(
                    [resolved_args[4], resolved_args[5], resolved_args[6]],
                    dur,
                    false,
                );
            }
            0x112 => {
                // Full-screen (phase 2, post-UI) HSB HueType=1 (Absolute Hue Lock / Colorize)
                self.screen_hsb_filter.set_with_mode(
                    [resolved_args[4], resolved_args[5], resolved_args[6]],
                    dur,
                    true,
                );
            }
            0x122 => {
                // Full-screen (phase 2, post-UI) Gaussian Blur (`strength` 0..=16)
                self.screen_blur_filter.set(resolved_args[4], dur);
            }
            _ => {}
        }
        Ok(MediaOutcome::Applied)
    }

    pub(super) fn execute_screen_mask(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
    ) -> Result<MediaOutcome, PictureError> {
        if !(7..=8).contains(&args.len()) {
            return Err(PictureError::Unsupported(
                "290 unsupported screen-mask form".into(),
            ));
        }
        // IDA `sub_A12A00` `0xA13C75`: bits 4..=11 only (bits 12..=31 ignored); modes > 10 are no-op.
        let mode = ((raw[0] as u32) >> 4) & 0xFF;
        match mode {
            0 => {
                // IDA `0xA13C8B`: clears ONLY picture masks + mask buffer/cache (preserves `map_masked` & `actor.masked`).
                for picture in self.pictures.values_mut() {
                    picture.masked = false;
                }
                self.screen_mask_ops.clear();
                self.screen_mask_ops.push(ScreenMaskOp::Clear);
            }
            1 | 2 => {
                let first = args[2].min(args[3]);
                let last = args[2].max(args[3]);
                let enable = mode == 1;
                if first <= last {
                    for (_, picture) in self.pictures.range_mut(first..=last) {
                        picture.masked = enable;
                    }
                }
            }
            3 => {
                self.screen_mask_ops.clear();
                self.screen_mask_ops.push(ScreenMaskOp::Clear);
            }
            4 => {
                self.screen_mask_ops.clear();
                self.screen_mask_ops.push(ScreenMaskOp::Fill);
            }
            5 | 6 => {
                if text.is_empty() {
                    return Err(PictureError::InvalidArgs(
                        "290 screen mask requires resource path".into(),
                    ));
                }
                // IDA `sub_964270`: `origin = raw[6]` (`1` = centered, any other value = top-left); clamp `x >= -9998`.
                let centered = raw[6] == 1;
                let x = args[4].max(-9998);
                let y = args[5];
                let texture = TextureRef::ImagePath(text.to_owned());
                let op = if mode == 5 {
                    ScreenMaskOp::AndImage {
                        texture,
                        x,
                        y,
                        centered,
                    }
                } else {
                    ScreenMaskOp::OrImage {
                        texture,
                        x,
                        y,
                        centered,
                    }
                };
                self.screen_mask_ops.push(op);
            }
            9 => {
                // IDA `0xA143B5`: enable ScreenMask on map tile layers (`dword_14AD7BC = 1`).
                self.map_masked = true;
            }
            10 => {
                // IDA `0xA143C1`: disable ScreenMask on map tile layers (`dword_14AD7BC = 0`).
                self.map_masked = false;
            }
            // Modes 7 & 8 toggle ScreenMask on MapScene actors (routed by `vm.rs`), NOT Pictures;
            // modes 11..=255 silently no-op in both Standard and Pro (`0xA13C7B`).
            _ => {}
        }
        Ok(MediaOutcome::Applied)
    }

    pub(super) fn execute_picture_effect(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
    ) -> Result<MediaOutcome, PictureError> {
        if !(7..=8).contains(&args.len()) || !text.is_empty() {
            return Err(PictureError::Unsupported(format!(
                "290 unsupported picture effect form {:#x}",
                raw.first().copied().unwrap_or(0)
            )));
        }
        // IDA `sub_A12A00` / `sub_98A540` `0x98AA7A`: mode = bits 4..=11; modes > 28 silently no-op.
        let mode = ((raw[0] as u32) >> 4) & 0xFF;
        if mode > 28 {
            return Ok(MediaOutcome::Applied);
        }
        let first = args[2].min(args[3]);
        let last = args[2].max(args[3]);

        // IDA `sub_98F3D0 -> sub_98F650`: `0x0F0` (Copy Picture ID, mode 15) & `0x100` (Move Picture ID,
        // mode 16) are intercepted BEFORE the delay-queue check and ignore both `delay` and `dur`!
        if mode == 15 || mode == 16 {
            return self.execute_picture_copy_or_move(first, last, args[4], mode == 16);
        }

        let delay = args.get(7).copied().unwrap_or(0).max(0);
        validate_duration(delay)?;
        // Note: for `0x1A0` (mode 26, Level Correction), `args[1]` is `AfterMax` (`0..=255`), NOT duration!
        let dur = args[1].max(0);
        if mode != 26 {
            validate_duration(dur)?;
        }
        if delay > 0 {
            return self.enqueue_delayed_picture_effect(raw, args, first, last, delay);
        }

        match mode {
            0..=14 | 17 | 25 | 28 => {
                self.apply_picture_motion_or_color_effect(mode, first, last, dur, args)?;
            }
            18..=20 => self.apply_picture_video_effect(mode, first, last, args),
            21..=24 | 26 | 27 => self.apply_picture_conversion_filter(mode, first, last, args),
            _ => unreachable!(),
        }
        Ok(MediaOutcome::Applied)
    }

    fn execute_picture_copy_or_move(
        &mut self,
        first: i32,
        last: i32,
        src_id: i32,
        is_move: bool,
    ) -> Result<MediaOutcome, PictureError> {
        if src_id == first && src_id == last {
            return Ok(MediaOutcome::Applied);
        }
        let Some(src) = self.pictures.get(&src_id).cloned() else {
            return Ok(MediaOutcome::Applied);
        };
        let span = i64::from(last) - i64::from(first) + 1;
        if span > MAX_PICTURES as i64 {
            return Err(PictureError::LimitExceeded(format!(
                "290 copy/move span {span} exceeds limit {MAX_PICTURES}"
            )));
        }
        let added = (first..=last)
            .filter(|id| !self.pictures.contains_key(id))
            .count();
        let removed = usize::from(is_move && !(first..=last).contains(&src_id));
        if self.pictures.len() + added - removed > MAX_PICTURES {
            return Err(PictureError::LimitExceeded("picture count limit".into()));
        }
        if is_move {
            self.pictures.remove(&src_id);
        }
        for dst_id in first..=last {
            let mut cloned = src.clone();
            if dst_id != src_id {
                cloned.attached_actor = None;
                cloned.attached_offset = [0, 0];
                cloned.ignore_map_zoom = false;
            }
            match &mut cloned.source {
                PictureSource::DynamicText {
                    picture_id,
                    revision,
                    ..
                } => {
                    *picture_id = dst_id;
                    *revision = self.allocate_text_revision();
                }
                PictureSource::Video {
                    picture_id,
                    generation,
                    ..
                } => {
                    *picture_id = dst_id;
                    *generation = self.allocate_video_generation();
                }
                _ => {}
            }
            self.pictures.insert(dst_id, cloned);
        }
        Ok(MediaOutcome::Applied)
    }

    fn enqueue_delayed_picture_effect(
        &mut self,
        raw: &[i32],
        args: &[i32],
        first: i32,
        last: i32,
        delay: i32,
    ) -> Result<MediaOutcome, PictureError> {
        if self.queued.len() + 1 > MAX_QUEUED {
            return Err(PictureError::LimitExceeded(
                "queued picture command limit".into(),
            ));
        }
        let mut queued_raw = raw.to_vec();
        let mut resolved = args.to_vec();
        queued_raw[2] = first;
        queued_raw[3] = last;
        resolved[2] = first;
        resolved[3] = last;
        if queued_raw.len() > 7 {
            queued_raw[7] = 0;
        }
        if resolved.len() > 7 {
            resolved[7] = 0;
        }
        self.queued.push(QueuedCommand {
            opcode: 290,
            raw: queued_raw,
            args: resolved,
            text: String::new(),
            prepared_source: None,
            text_reveal: None,
            delay,
        });
        Ok(MediaOutcome::Applied)
    }

    fn apply_picture_motion_or_color_effect(
        &mut self,
        mode: u32,
        first: i32,
        last: i32,
        dur: i32,
        args: &[i32],
    ) -> Result<(), PictureError> {
        match mode {
            // `0x000`: Flash (1-shot linear decay)
            0 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_overlay = Some(ColorOverlay {
                        channels: [args[4], args[5], args[6]].map(|v| (v / 2 + 100).clamp(0, 200)),
                        duration: dur,
                        remaining: dur,
                    });
                }
            }
            // `0x010`: Color Tone (persistent tween)
            1 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry
                        .color_transition
                        .set([args[4], args[5], args[6]].map(|v| v.clamp(-200, 200)), dur);
                }
            }
            // `0x020`: Position Offset (screen-space tween)
            2 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.offset_effect.set(
                        [
                            args[4].clamp(-32_768, 32_768),
                            args[5].clamp(-32_768, 32_768),
                        ],
                        dur,
                    );
                }
            }
            // `0x030`: Shake / Swing
            3 => {
                let leg = dur.clamp(1, MAX_DURATION);
                let sx = args[4].clamp(-32_768, 32_768);
                let sy = args[5].clamp(-32_768, 32_768);
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.swing = Some(SwingState {
                        x: sx,
                        y: sy,
                        count: args[6],
                        leg,
                        remaining: leg.saturating_mul(2),
                    });
                }
            }
            // `0x040`: Zoom (around center `(cx, cy)`)
            4 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.zoom.set([args[4], args[5], args[6]], dur);
                }
            }
            // `0x050` (Auto-Blink triangle) & `0x060` (Auto-Flash sawtooth): shared slot; ANY `dur <= 0` stops!
            5 | 6 => {
                let sawtooth = mode == 6;
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_effect = if dur <= 0 {
                        None
                    } else {
                        Some(ColorEffect {
                            channels: [args[4], args[5], args[6]]
                                .map(|v| (v.clamp(-200, 200) / 2 + 100).clamp(0, 200)),
                            duration: dur,
                            phase: 0,
                            sawtooth,
                        })
                    };
                }
            }
            // `0x070`: Auto-Scale / Scale Pulse
            7 => {
                let pause = args[6].max(0);
                validate_duration(pause)?;
                let amount = [
                    args[4].clamp(-999_999, 999_999),
                    args[5].clamp(-999_999, 999_999),
                ];
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.scale_pulse = Some(ScalePulse {
                        amount,
                        duration: dur,
                        remaining: dur.saturating_mul(2),
                        pause,
                    });
                }
            }
            // `0x080`/`0x090`/`0x0A0`: Pattern Anim Once / Loop / Ping-Pong
            8..=10 => self.apply_picture_pattern_anim(mode, first, last, dur, args),
            // `0x0B0`: Rotation- & Scale-Aware Local Offset
            11 => {
                let target = [
                    args[4].clamp(-32_768, 32_768),
                    args[5].clamp(-32_768, 32_768),
                ];
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.rot_scale_offset.set(target, dur);
                }
            }
            // `0x0C0`: Scale Multiplier (`0` collapse and negative mirror flip permitted)
            12 => {
                let target = [
                    args[4].clamp(-999_999, 999_999),
                    args[5].clamp(-999_999, 999_999),
                ];
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.scale_effect.set(target, dur);
                }
            }
            // `0x0D0`: Separate Additive Rotation Offset (tenth-degrees)
            13 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.rotation_effect.set([args[4], 0], dur);
                }
            }
            // `0x0E0`: Additive Opacity Offset
            14 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.opacity_effect.set([args[4]; 2], dur);
                }
            }
            // `0x110`: Blink / 1-Shot Triangle Flash
            17 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_flash = Some(ColorFlash {
                        channels: [args[4], args[5], args[6]].map(|v| (v / 2 + 100).clamp(0, 200)),
                        duration: dur,
                        remaining: dur,
                    });
                }
            }
            // `0x190`: Reset All Non-Conversion Effects (`全エフェクト解除`)
            25 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    reset_picture_non_conversion_effects(entry);
                }
            }
            // `0x1C0`: Picture Draw Priority (`描画順優先度`, `pic[353] = args[4]`)
            28 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.draw_priority = args[4];
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn apply_picture_pattern_anim(
        &mut self,
        mode: u32,
        first: i32,
        last: i32,
        dur: i32,
        args: &[i32],
    ) {
        for (_, entry) in self.pictures.range_mut(first..=last) {
            if let Some(frames) = &mut entry.frames {
                let total = frames.total_cells();
                if dur > 0 {
                    let start = args[4].clamp(1, total);
                    let end = args[5].clamp(1, total);
                    frames.duration = dur;
                    frames.remaining = dur;
                    frames.first = start;
                    frames.last = end;
                    frames.current = start;
                    frames.mode = (mode - 8) as i32;
                } else {
                    frames.duration = 0;
                    frames.remaining = 0;
                }
            }
        }
    }

    fn apply_picture_video_effect(&mut self, mode: u32, first: i32, last: i32, args: &[i32]) {
        match mode {
            // `0x120`: Video Play / Speed / Pause (`0x98B32E..0x98B384`)
            18 => {
                let speed_arg = args[4];
                for (&id, entry) in self.pictures.range_mut(first..=last) {
                    if let PictureSource::Video {
                        speed_pct, paused, ..
                    } = &mut entry.source
                    {
                        if speed_arg > 0 {
                            *speed_pct = speed_arg;
                            *paused = false;
                            self.pending_video_commands.push(VideoCommand::SetSpeed {
                                picture_id: id,
                                speed_pct: speed_arg,
                            });
                            self.pending_video_commands.push(VideoCommand::SetPaused {
                                picture_id: id,
                                paused: false,
                            });
                        } else {
                            *speed_pct = 0;
                            *paused = true;
                            self.pending_video_commands.push(VideoCommand::SetPaused {
                                picture_id: id,
                                paused: true,
                            });
                        }
                    }
                }
            }
            // `0x130`: Video Seek in ms (`0x98B389..0x98B39B`)
            19 => {
                let time_ms = args[4].max(0);
                for (&id, entry) in self.pictures.range_mut(first..=last) {
                    if let PictureSource::Video {
                        position_ms,
                        seek_dirty,
                        ..
                    } = &mut entry.source
                    {
                        *position_ms = time_ms;
                        if self.active_host_videos.contains_key(&id) {
                            self.pending_video_commands.push(VideoCommand::SeekMs {
                                picture_id: id,
                                time_ms: time_ms as u64,
                            });
                        } else {
                            *seek_dirty = true;
                        }
                    }
                }
            }
            // `0x140`: Video Volume % (`0x98B3A0..0x98B400`)
            20 => {
                let vol = args[4].clamp(0, 100);
                for (&id, entry) in self.pictures.range_mut(first..=last) {
                    if let PictureSource::Video { volume_pct, .. } = &mut entry.source {
                        *volume_pct = vol;
                        self.pending_video_commands.push(VideoCommand::SetVolume {
                            picture_id: id,
                            volume_pct: vol,
                        });
                    }
                }
            }
            _ => unreachable!(),
        }
    }

    fn apply_picture_conversion_filter(&mut self, mode: u32, first: i32, last: i32, args: &[i32]) {
        match mode {
            // `0x150`: Conversion Filter HSB Relative (`HueType=0`)
            21 => {
                let op = ConversionFilterOp::HsbRelative {
                    hue_deg: wrap_hue_signed_deg(args[4]),
                    sat_delta: args[5].clamp(-255, 255),
                    bright_delta: args[6].clamp(-255, 255),
                };
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(op);
                    }
                }
            }
            // `0x160`: Conversion Filter HSB Absolute / Colorize (`HueType=1`)
            22 => {
                let op = ConversionFilterOp::HsbAbsolute {
                    hue_deg: args[4],
                    sat_delta: args[5].clamp(-255, 255),
                    bright_delta: args[6].clamp(-255, 255),
                };
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(op);
                    }
                }
            }
            // `0x170`: Conversion Filter Gaussian Blur (`0..=16`)
            23 => {
                let radius = args[4].clamp(0, 16) as u8;
                if radius > 0 {
                    let op = ConversionFilterOp::GaussianBlur { radius };
                    for (_, entry) in self.pictures.range_mut(first..=last) {
                        if entry.source.supports_conversion_filters() {
                            entry.conversion_filters.push(op);
                        }
                    }
                }
            }
            // `0x180`: Conversion Filter Color Invert (`DX_GRAPH_FILTER_INVERT`)
            24 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(ConversionFilterOp::Invert);
                    }
                }
            }
            // `0x1A0`: Conversion Filter Level Correction (`DX_GRAPH_FILTER_LEVEL`)
            26 => {
                let op = ConversionFilterOp::Level {
                    min: args[4].clamp(0, 255) as u8,
                    max: args[5].clamp(0, 255) as u8,
                    after_min: args[6].clamp(0, 255) as u8,
                    after_max: args[1].clamp(0, 255) as u8,
                };
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(op);
                    }
                }
            }
            // `0x1B0`: Reset Conversion Filters Only (`変換系のみ全解除`)
            27 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.conversion_filters.clear();
                }
            }
            _ => unreachable!(),
        }
    }
}

fn reset_picture_non_conversion_effects(entry: &mut PictureEntry) {
    if let Some(frames) = &mut entry.frames {
        frames.duration = 0;
        frames.remaining = 0;
    }
    entry.swing = None;
    entry.scale_pulse = None;
    entry.color_flash = None;
    entry.color_effect = None;
    entry.color_overlay = None;
    entry.color_transition = ColorTransition::default();
    entry.zoom = ZoomTween::default();
    entry.offset_effect = AxisTween::constant([0, 0]);
    entry.rot_scale_offset = AxisTween::constant([0, 0]);
    entry.scale_effect = AxisTween::constant([100, 100]);
    entry.opacity_effect = AxisTween::constant([0, 0]);
    entry.rotation_effect = AxisTween::constant([0, 0]);
}
