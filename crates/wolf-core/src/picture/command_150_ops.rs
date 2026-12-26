//! WOLF opcode `150` source construction, delayed enqueueing, move, and create execution for
//! [`PictureManager`].

use super::command_150::{Parsed150Command, SourceBuildKind, SourceSpec};
use super::entry::{PictureEntry, QueuedCommand};
use super::shapes::{clamp_cut_rect, parse_generated_window_spec};
use super::tweens::{AxisTween, ColorTransition, FrameAnimation, Geometry, ZoomTween};
use super::{
    MAX_ACTIVE_VIDEOS, MAX_PICTURES, MAX_QUEUED, MediaOutcome, PictureError, PictureManager,
    PictureSource,
};
use crate::render_scene::{BlendMode, NineSliceSpec, PictureFilter};
use crate::video_probe::{is_looping_video_name, is_video_picture_path};

type CornerPair = (Option<[[i32; 2]; 4]>, Option<[[i32; 2]; 4]>);

impl PictureManager {
    pub(super) fn build_source(
        &mut self,
        spec: &SourceSpec<'_>,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<PictureSource, PictureError> {
        match spec.kind {
            SourceBuildKind::Screenshot => {
                let map_only = spec.text == "<MAP_SCREENSHOT>";
                let capture_id = if map_only {
                    self.allocate_map_capture()
                } else {
                    self.allocate_capture()
                };
                let scale = self.base_screen_scale.clamp(1, 3);
                let size = [
                    self.width.saturating_mul(scale),
                    self.height.saturating_mul(scale),
                ];
                let crop = spec.cut_rect.map(|c| clamp_cut_rect(c, size));
                Ok(PictureSource::Screenshot {
                    capture_id,
                    size,
                    crop,
                    map_only,
                })
            }
            SourceBuildKind::XyImage => {
                let image = self.pending_dynamic_rgba.take().ok_or_else(|| {
                    PictureError::InvalidArgs(format!(
                        "missing staged dynamic RGBA bitmap for {}",
                        spec.text
                    ))
                })?;
                let expected_len = (image.width as usize)
                    .saturating_mul(image.height as usize)
                    .saturating_mul(4);
                if image.width == 0 || image.height == 0 || image.rgba.len() != expected_len {
                    return Err(PictureError::InvalidArgs(
                        "dynamic <XY_IMAGE> bitmap has invalid dimensions or byte length".into(),
                    ));
                }
                let size = [image.width, image.height];
                let crop = spec.cut_rect.map(|c| clamp_cut_rect(c, size));
                let image_id = self.allocate_dynamic_image_id();
                Ok(PictureSource::DynamicRgba {
                    image_id,
                    size,
                    image,
                    crop,
                })
            }
            SourceBuildKind::Text => {
                let size = if let Some(reveal) = &self.pending_text_reveal {
                    [reveal.width, reveal.height]
                } else {
                    image_dimensions(spec.text).map_err(PictureError::AssetLookup)?
                };
                let revision = self.allocate_text_revision();
                Ok(PictureSource::DynamicText {
                    picture_id: spec.id,
                    source_text: spec.text.to_owned(),
                    revision,
                    size,
                })
            }
            SourceBuildKind::Generated => {
                let trimmed = spec.text.trim();
                if trimmed.starts_with('<') {
                    parse_generated_window_spec(trimmed, spec.args[3], spec.args[4])
                } else {
                    let skin_size = image_dimensions(trimmed).map_err(PictureError::AssetLookup)?;
                    let nine_slice =
                        NineSliceSpec::new(trimmed, skin_size, spec.args[3], spec.args[4])
                            .map_err(PictureError::InvalidArgs)?;
                    Ok(PictureSource::NineSlice(nine_slice))
                }
            }
            SourceBuildKind::File if is_video_picture_path(spec.text) => {
                let active_videos = self
                    .pictures
                    .iter()
                    .filter(|(pid, e)| {
                        **pid != spec.id
                            && !e.deleted()
                            && matches!(e.source, PictureSource::Video { .. })
                    })
                    .count();
                if active_videos >= MAX_ACTIVE_VIDEOS {
                    return Err(PictureError::LimitExceeded(format!(
                        "simultaneous video picture limit ({MAX_ACTIVE_VIDEOS}) exceeded"
                    )));
                }
                let size = image_dimensions(spec.text).map_err(PictureError::AssetLookup)?;
                if size[0] == 0 || size[1] == 0 {
                    return Err(PictureError::InvalidArgs(
                        "picture video dimensions must be non-zero".into(),
                    ));
                }
                let generation = self.allocate_video_generation();
                Ok(PictureSource::Video {
                    picture_id: spec.id,
                    path: spec.text.to_owned(),
                    frame_index: 0,
                    size,
                    looping: is_looping_video_name(spec.text),
                    generation,
                    speed_pct: 100,
                    paused: false,
                    volume_pct: 100,
                    position_ms: 0,
                    seek_dirty: false,
                })
            }
            SourceBuildKind::File => {
                let sheet_size = image_dimensions(spec.text).map_err(PictureError::AssetLookup)?;
                if sheet_size[0] == 0 || sheet_size[1] == 0 {
                    return Err(PictureError::InvalidArgs(
                        "picture image dimensions must be non-zero".into(),
                    ));
                }
                let crop = spec.cut_rect.map(|c| clamp_cut_rect(c, sheet_size));
                Ok(PictureSource::Image {
                    path: spec.text.to_owned(),
                    sheet_size,
                    crop,
                })
            }
        }
    }

    pub(super) fn enqueue_150_delayed(
        &mut self,
        cmd: &Parsed150Command<'_>,
        raw: &[i32],
        args: &[i32],
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        if self.queued.len() >= MAX_QUEUED {
            return Err(PictureError::LimitExceeded(
                "queued picture command limit".into(),
            ));
        }
        if cmd.operation == 0
            && self.pictures.len() >= MAX_PICTURES
            && !self.pictures.contains_key(&cmd.id)
        {
            return Err(PictureError::LimitExceeded("picture count limit".into()));
        }
        let prepared_source = if cmd.operation == 0 {
            if cmd.needs_path_rejection() {
                if cmd.trimmed_effective.is_empty() {
                    // Native WOLF: `op=150` Show with an empty path clears any existing picture in `id`.
                    self.pictures.remove(&cmd.id);
                }
                return Err(PictureError::AssetLookup(format!(
                    "150 requires a resolved resource path (got {:?})",
                    cmd.trimmed_effective
                )));
            }
            Some(self.build_source(&cmd.source_spec(args), image_dimensions)?)
        } else {
            None
        };

        if let Some(src) = prepared_source
            .as_ref()
            .filter(|_| !self.pictures.contains_key(&cmd.id))
        {
            self.insert_pending_picture_slot(cmd, src)?;
        }

        let mut queued_raw = raw.to_vec();
        let mut queued_args = args.to_vec();
        queued_raw[13] = 0;
        queued_args[13] = 0;
        self.queued.push(QueuedCommand {
            opcode: 150,
            raw: queued_raw,
            args: queued_args,
            text: cmd.source_text.to_owned(),
            prepared_source,
            text_reveal: self.pending_text_reveal.clone(),
            delay: cmd.delay,
        });
        Ok(MediaOutcome::Applied)
    }

    fn insert_pending_picture_slot(
        &mut self,
        cmd: &Parsed150Command<'_>,
        src: &PictureSource,
    ) -> Result<(), PictureError> {
        let empty = Geometry {
            x: 0,
            y: 0,
            scale: 100,
            scale_y: 100,
            rotation: 0,
            opacity: 0,
            color: [0; 3],
        };
        let frames = if !cmd.generated && !cmd.text_picture && (cmd.div_x > 1 || cmd.div_y > 1) {
            let frames = FrameAnimation {
                columns: cmd.div_x,
                rows: cmd.div_y,
                base: cmd.init_cell,
                first: 1,
                last: 1,
                current: cmd.init_cell,
                remaining: 0,
                duration: 0,
                mode: 0,
            };
            frames.validate(src.full_dimensions())?;
            Some(frames)
        } else {
            None
        };
        self.pictures.insert(
            cmd.id,
            PictureEntry {
                source: src.clone(),
                frames,
                pattern: 1,
                text_reveal: None,
                path: cmd.source_text.to_owned(),
                anchor: 0,
                blend: BlendMode::Normal,
                from: empty,
                to: empty,
                duration: 0,
                remaining: 0,
                deleting: false,
                swing: None,
                scale_effect: AxisTween::constant([100, 100]),
                zoom: ZoomTween::default(),
                scale_pulse: None,
                offset_effect: AxisTween::constant([0, 0]),
                rot_scale_offset: AxisTween::constant([0, 0]),
                opacity_effect: AxisTween::constant([0, 0]),
                rotation_effect: AxisTween::constant([0, 0]),
                color_effect: None,
                color_flash: None,
                color_overlay: None,
                color_transition: ColorTransition::default(),
                pending: true,
                masked: false,
                map_relative: false,
                from_corners: None,
                to_corners: None,
                conversion_filters: PictureFilter::new(),
                draw_priority: 0,
                sharp: std::mem::take(&mut self.next_picture_sharp),
                attached_actor: None,
                attached_offset: [0, 0],
                ignore_map_zoom: false,
                attached_actor_present: true,
                attached_actor_orphaned: false,
                elapsed_frames: 0,
            },
        );
        Ok(())
    }

    pub(super) fn execute_150_move(
        &mut self,
        cmd: &Parsed150Command<'_>,
        raw: &[i32],
        args: &[i32],
    ) -> Result<MediaOutcome, PictureError> {
        let id = cmd.id;
        if self.pictures.get(&id).is_some_and(|e| e.pending) {
            return self.defer_move_for_pending_create(cmd, raw, args);
        }
        let Some(entry) = self.pictures.get_mut(&id) else {
            return Ok(MediaOutcome::Applied);
        };
        if entry.deleted() {
            return Ok(MediaOutcome::Applied);
        }
        let mut to = cmd.to;
        // Native WOLF (`Game.exe` `sub_4A1EF0` / `sub_4A3140`): calls `sub_49EC50` to advance
        // `remaining` by one frame step BEFORE sampling `current()` when interrupting an active
        // tween. Without this pre-step, a script that waits `N-1` frames (`op=180 [9]` for a
        // `delay=5, dur=5` slide-in) and then issues a 0-frame relative Move (`dx=0, dy=0`) to
        // toggle opacity freezes the picture 1 frame short of its target coordinate.
        if entry.remaining > 0 {
            entry.remaining = entry.remaining.saturating_sub(1);
        }
        let pre_move_effective_corners = entry.effective_corners();
        let pre_move_free_corners = entry.current_corners();
        entry.from = entry.current();
        if to.opacity == -1_000_000 {
            to.opacity = entry.to.opacity;
        }
        if to.scale == -1_000_000 || to.scale_y == -1_000_000 {
            to.scale = entry.to.scale;
            to.scale_y = entry.to.scale_y;
        }
        if to.rotation == -1_000_000 {
            to.rotation = entry.to.rotation;
        }
        let keep_x = to.x == -1_000_000;
        let keep_y = to.y == -1_000_000;
        if keep_x {
            to.x = entry.to.x;
        }
        if keep_y {
            to.y = entry.to.y;
        }
        for i in 0..3 {
            if to.color[i] == -1_000_000 {
                to.color[i] = entry.to.color[i];
            }
        }
        // Native WOLF (`Game.exe` `sub_4A8850` / `sub_4A9880`):
        // Unlike `op=150` Show (`sub_4A3560`, which converts screen coords to map-world coords by
        // adding `camera_offset` when `0x0200_0000` is set), `op=150` Move NEVER adds
        // `camera_offset` for `map_relative` pictures: relative moves add to `entry.from`, while
        // absolute moves write map-origin coordinates directly (e.g. `PicParallaxe` shows a
        // map-relative picture at `(0, 0)` and immediately moves it to `(0, 0)` to pin it to the
        // map origin).
        if cmd.flags & 0x10000 != 0 {
            to.x = entry
                .from
                .x
                .checked_add(to.x)
                .ok_or_else(|| PictureError::Overflow("relative move X overflow".into()))?;
            to.y = entry
                .from
                .y
                .checked_add(to.y)
                .ok_or_else(|| PictureError::Overflow("relative move Y overflow".into()))?;
        }
        if let Some(mut corners) = cmd.parsed_corners {
            // Native WOLF (`GamePro.exe` `sub_698130` `0x6984a8..0x699381`): when a regular
            // picture transitions into free-deform mode, initialize the starting 4 corners from
            // its current scaled/anchored rectangle before applying relative deltas or tweening.
            let prev_corners = pre_move_effective_corners;
            if cmd.flags & 0x10000 != 0 {
                for c in 0..4 {
                    corners[c][0] = prev_corners[c][0].saturating_add(corners[c][0]);
                    corners[c][1] = prev_corners[c][1].saturating_add(corners[c][1]);
                }
            }
            entry.from_corners = Some(prev_corners);
            entry.to_corners = Some(corners);
        } else if let Some(prev_corners) = pre_move_free_corners {
            // Native WOLF (`GamePro.exe` `sub_697570` `0x697a84..0x697ecc`): a regular Move on
            // an already free-deformed picture keeps free-deform active and shifts all four
            // corners (relative adds `(dx, dy)`; absolute moves the 4-corner centroid to `(x, y)`).
            let (dx, dy) = if cmd.flags & 0x10000 != 0 {
                (
                    if keep_x { 0 } else { cmd.to.x },
                    if keep_y { 0 } else { cmd.to.y },
                )
            } else {
                let cx = ((i64::from(prev_corners[0][0])
                    + i64::from(prev_corners[1][0])
                    + i64::from(prev_corners[2][0])
                    + i64::from(prev_corners[3][0]))
                    / 4) as i32;
                let cy = ((i64::from(prev_corners[0][1])
                    + i64::from(prev_corners[1][1])
                    + i64::from(prev_corners[2][1])
                    + i64::from(prev_corners[3][1]))
                    / 4) as i32;
                (
                    if keep_x {
                        0
                    } else {
                        cmd.to.x.saturating_sub(cx)
                    },
                    if keep_y {
                        0
                    } else {
                        cmd.to.y.saturating_sub(cy)
                    },
                )
            };
            let next_corners =
                prev_corners.map(|[x, y]| [x.saturating_add(dx), y.saturating_add(dy)]);
            entry.from_corners = Some(prev_corners);
            entry.to_corners = Some(next_corners);
        }
        entry.to = to;
        // Native WOLF (`GamePro.exe 3.73`) `op=150` Move (`operation == 1`): `args[5]` updates
        // the picture pattern immediately (even when `duration > 0`) unless `-1_000_000` ("keep").
        // Store raw `move_pattern` matching `op=150 Show` (`0` hides File pictures, `< 0` renders
        // last cell, `> total` renders transparent without desyncing `entry.pattern` vs `frames`).
        // While a `290` pattern animation is active (`frames.duration > 0`), `GamePro.exe 3.73`
        // updates only `frames.base` and leaves `frames.current` untouched so the active animation
        // keeps cycling inside `first..=last` cleanly and falls back to `frames.base` once stopped.
        let move_pattern = args[5];
        if move_pattern != -1_000_000 {
            entry.pattern = move_pattern;
            if let Some(frames) = entry.frames.as_mut() {
                frames.base = move_pattern;
                if frames.duration == 0 {
                    frames.current = move_pattern;
                }
            }
        }
        if let Some(b) = BlendMode::from_wolf_code(cmd.blend_raw) {
            entry.blend = b;
        }
        entry.duration = cmd.duration;
        entry.remaining = cmd.duration;
        let expired = entry.deleted();
        if expired {
            self.collect_deleted();
        }
        Ok(MediaOutcome::Applied)
    }

    fn defer_move_for_pending_create(
        &mut self,
        cmd: &Parsed150Command<'_>,
        raw: &[i32],
        args: &[i32],
    ) -> Result<MediaOutcome, PictureError> {
        let id = cmd.id;
        if let Some(create_delay) = self
            .queued
            .iter()
            .filter(|q| q.opcode == 150 && q.args[0].trailing_zeros() >= 4 && q.picture_id() == id)
            .map(|q| q.delay)
            .max()
        {
            if self.queued.len() >= MAX_QUEUED {
                return Err(PictureError::LimitExceeded(
                    "queued picture command limit".into(),
                ));
            }
            let mut queued_raw = raw.to_vec();
            let mut queued_args = args.to_vec();
            if queued_raw.len() > 13 {
                queued_raw[13] = 0;
            }
            if queued_args.len() > 13 {
                queued_args[13] = 0;
            }
            self.queued.push(QueuedCommand {
                opcode: 150,
                raw: queued_raw,
                args: queued_args,
                text: cmd.source_text.to_owned(),
                prepared_source: None,
                text_reveal: None,
                delay: create_delay,
            });
        }
        Ok(MediaOutcome::Applied)
    }

    pub(super) fn execute_150_create(
        &mut self,
        cmd: &Parsed150Command<'_>,
        args: &[i32],
        preloaded_source: Option<PictureSource>,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        let id = cmd.id;
        if cmd.needs_path_rejection() {
            if cmd.trimmed_effective.is_empty() {
                self.pictures.remove(&id);
            }
            return Err(PictureError::AssetLookup(format!(
                "150 requires a resolved resource path (got {:?})",
                cmd.trimmed_effective
            )));
        }
        if self.pictures.len() >= MAX_PICTURES && !self.pictures.contains_key(&id) {
            return Err(PictureError::LimitExceeded("picture count limit".into()));
        }

        let source = match preloaded_source {
            Some(src) => src,
            None => self.build_source(&cmd.source_spec(args), image_dimensions)?,
        };
        let frames = self.resolve_create_frames(cmd, &source)?;
        let previous = self.pictures.get(&id);
        let (from, to, (from_corners, to_corners)) =
            self.resolve_create_geometry_and_corners(cmd, previous)?;

        let blend = if cmd.blend_raw == 15 {
            previous.map_or(BlendMode::Normal, |p| p.blend)
        } else {
            BlendMode::from_wolf_code(cmd.blend_raw).unwrap_or(BlendMode::Normal)
        };
        let map_relative = cmd.flags & 0x0200_0000 != 0;
        let pending_prev = previous.filter(|p| p.pending);
        let conversion_filters =
            pending_prev.map_or_else(PictureFilter::new, |p| p.conversion_filters.clone());
        let draw_priority = pending_prev.map_or(0, |p| p.draw_priority);
        let sharp =
            pending_prev.is_some_and(|p| p.sharp) || std::mem::take(&mut self.next_picture_sharp);

        let entry = PictureEntry {
            source,
            frames,
            pattern: cmd.init_cell,
            text_reveal: if cmd.text_picture {
                self.pending_text_reveal.clone()
            } else {
                None
            },
            path: cmd.source_text.to_owned(),
            anchor: cmd.anchor,
            blend,
            from,
            to,
            duration: cmd.duration,
            remaining: cmd.duration,
            deleting: false,
            swing: previous.and_then(|p| p.swing),
            scale_effect: previous.map_or(AxisTween::constant([100, 100]), |p| p.scale_effect),
            zoom: previous.map_or_else(Default::default, |p| p.zoom),
            scale_pulse: previous.and_then(|p| p.scale_pulse),
            offset_effect: previous.map_or(AxisTween::constant([0, 0]), |p| p.offset_effect),
            rot_scale_offset: previous.map_or(AxisTween::constant([0, 0]), |p| p.rot_scale_offset),
            opacity_effect: previous.map_or(AxisTween::constant([0, 0]), |p| p.opacity_effect),
            rotation_effect: previous.map_or(AxisTween::constant([0, 0]), |p| p.rotation_effect),
            color_effect: previous.and_then(|p| p.color_effect),
            color_flash: previous.and_then(|p| p.color_flash),
            color_overlay: previous.and_then(|p| p.color_overlay),
            color_transition: previous.map_or_else(Default::default, |p| p.color_transition),
            pending: false,
            masked: previous.is_some_and(|p| p.masked),
            map_relative,
            from_corners,
            to_corners,
            conversion_filters,
            draw_priority,
            sharp,
            attached_actor: previous.and_then(|p| p.attached_actor),
            attached_offset: previous.map_or([0, 0], |p| p.attached_offset),
            ignore_map_zoom: previous.is_some_and(|p| p.ignore_map_zoom),
            attached_actor_present: previous.is_none_or(|p| p.attached_actor_present),
            attached_actor_orphaned: previous.is_some_and(|p| p.attached_actor_orphaned),
            elapsed_frames: 0,
        };
        self.pictures.insert(id, entry);
        Ok(MediaOutcome::Applied)
    }

    fn resolve_create_frames(
        &self,
        cmd: &Parsed150Command<'_>,
        source: &PictureSource,
    ) -> Result<Option<FrameAnimation>, PictureError> {
        if cmd.generated || cmd.text_picture || (cmd.div_x <= 1 && cmd.div_y <= 1) {
            return Ok(None);
        }
        let mut frames = FrameAnimation {
            columns: cmd.div_x,
            rows: cmd.div_y,
            base: cmd.init_cell,
            first: 1,
            last: 1,
            current: cmd.init_cell,
            remaining: 0,
            duration: 0,
            mode: 0,
        };
        frames.validate(source.full_dimensions())?;
        if let Some(previous) = self.pictures.get(&cmd.id).filter(|p| p.pending)
            && let Some(pending) = previous.frames.as_ref().filter(|f| f.duration > 0)
        {
            frames.first = pending.first;
            frames.last = pending.last;
            frames.current = pending.current;
            frames.remaining = pending.remaining;
            frames.duration = pending.duration;
            frames.mode = pending.mode;
        }
        frames.validate(source.full_dimensions())?;
        Ok(Some(frames))
    }

    fn resolve_create_geometry_and_corners(
        &self,
        cmd: &Parsed150Command<'_>,
        previous: Option<&PictureEntry>,
    ) -> Result<(Geometry, Geometry, CornerPair), PictureError> {
        let mut to = cmd.to;
        if to.opacity == -1_000_000 {
            to.opacity = previous.map_or(255, |p| p.to.opacity);
        }
        if to.rotation == -1_000_000 {
            to.rotation = previous.map_or(0, |p| p.to.rotation);
        }
        if to.x == -1_000_000 {
            to.x = previous.map_or(0, |p| p.to.x);
        }
        if to.y == -1_000_000 {
            to.y = previous.map_or(0, |p| p.to.y);
        }
        for i in 0..3 {
            if to.color[i] == -1_000_000 {
                to.color[i] = if cmd.has_rgb_tint || cmd.keep_rgb_tint {
                    previous.map_or(0, |p| p.to.color[i])
                } else {
                    0
                };
            }
        }
        let map_relative = cmd.flags & 0x0200_0000 != 0;
        let relative = cmd.flags & 0x10000 != 0;
        let was_map_relative = previous.is_some_and(|p| p.map_relative);
        let camera_sign = if map_relative && !(relative && was_map_relative) {
            1_i64
        } else if !map_relative && was_map_relative && relative {
            -1
        } else {
            0
        };
        to.x = i32::try_from(i64::from(to.x) + camera_sign * i64::from(self.camera_offset[0]))
            .map_err(|_| PictureError::Overflow("map-relative create X overflow".into()))?;
        to.y = i32::try_from(i64::from(to.y) + camera_sign * i64::from(self.camera_offset[1]))
            .map_err(|_| PictureError::Overflow("map-relative create Y overflow".into()))?;

        let from = if let Some(prev) = previous.filter(|p| !p.pending) {
            prev.current()
        } else {
            Geometry { opacity: 0, ..to }
        };
        if relative && let Some(prev) = previous {
            let current = prev.current();
            to.x = current
                .x
                .checked_add(to.x)
                .ok_or_else(|| PictureError::Overflow("relative create X overflow".into()))?;
            to.y = current
                .y
                .checked_add(to.y)
                .ok_or_else(|| PictureError::Overflow("relative create Y overflow".into()))?;
        }

        let corners = if let Some(mut corners) = cmd.parsed_corners {
            for pt in &mut corners {
                pt[0] = (i64::from(pt[0]) + camera_sign * i64::from(self.camera_offset[0])) as i32;
                pt[1] = (i64::from(pt[1]) + camera_sign * i64::from(self.camera_offset[1])) as i32;
            }
            let prev_c = previous
                .filter(|p| !p.pending)
                .map_or(corners, PictureEntry::effective_corners);
            if relative {
                for c in 0..4 {
                    corners[c][0] = prev_c[c][0].saturating_add(corners[c][0]);
                    corners[c][1] = prev_c[c][1].saturating_add(corners[c][1]);
                }
            }
            (Some(prev_c), Some(corners))
        } else {
            (None, None)
        };
        Ok((from, to, corners))
    }
}
