//! WOLF opcode `150` parsing, ranged dispatch, queue clear, and deletion for
//! [`PictureManager`].

use super::entry::QueuedCommand;
use super::shapes::parse_cut_prefix;
use super::tweens::Geometry;
use super::{
    MAX_PICTURES, MAX_QUEUED, MediaOutcome, PictureError, PictureManager, PictureSource,
    validate_duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceBuildKind {
    Screenshot,
    XyImage,
    Text,
    Generated,
    File,
}

pub(super) struct SourceSpec<'a> {
    pub(super) id: i32,
    pub(super) text: &'a str,
    pub(super) args: &'a [i32],
    pub(super) kind: SourceBuildKind,
    pub(super) cut_rect: Option<[i32; 4]>,
}

pub(super) struct Parsed150Command<'a> {
    pub(super) flags: u32,
    pub(super) operation: u32,
    pub(super) id: i32,
    pub(super) duration: i32,
    pub(super) anchor: u32,
    pub(super) blend_raw: u32,
    pub(super) generated: bool,
    pub(super) text_picture: bool,
    pub(super) screenshot: bool,
    pub(super) xy_image: bool,
    pub(super) cut_rect: Option<[i32; 4]>,
    pub(super) effective_text: &'a str,
    pub(super) trimmed_effective: &'a str,
    pub(super) source_text: &'a str,
    pub(super) div_x: i32,
    pub(super) div_y: i32,
    pub(super) init_cell: i32,
    pub(super) has_rgb_tint: bool,
    pub(super) keep_rgb_tint: bool,
    pub(super) delay: i32,
    pub(super) range: bool,
    pub(super) to: Geometry,
    pub(super) parsed_corners: Option<[[i32; 2]; 4]>,
}

impl Parsed150Command<'_> {
    fn source_kind(&self) -> SourceBuildKind {
        if self.screenshot {
            SourceBuildKind::Screenshot
        } else if self.xy_image {
            SourceBuildKind::XyImage
        } else if self.text_picture {
            SourceBuildKind::Text
        } else if self.generated {
            SourceBuildKind::Generated
        } else {
            SourceBuildKind::File
        }
    }

    pub(super) fn source_spec<'a>(&'a self, args: &'a [i32]) -> SourceSpec<'a> {
        SourceSpec {
            id: self.id,
            text: if self.screenshot || self.xy_image {
                self.trimmed_effective
            } else {
                self.effective_text
            },
            args,
            kind: self.source_kind(),
            cut_rect: self.cut_rect,
        }
    }

    pub(super) fn needs_path_rejection(&self) -> bool {
        !self.text_picture
            && (self.trimmed_effective.is_empty()
                || (!self.generated
                    && !self.screenshot
                    && !self.xy_image
                    && self.trimmed_effective.starts_with('<')))
    }
}

impl PictureManager {
    pub(super) fn execute_picture(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        self.execute_picture_inner(raw, args, text, None, image_dimensions)
    }

    pub(super) fn execute_picture_inner(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
        preloaded_source: Option<PictureSource>,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        let flags = *raw
            .first()
            .ok_or_else(|| PictureError::InvalidArgs("150 missing flags".into()))?
            as u32;
        let operation = flags & 15;
        if operation == 3 {
            return self.execute_150_queue_clear(flags, args);
        }
        if args.len() < 3 {
            return Err(PictureError::InvalidArgs(
                "150 requires flags, picture ID and duration".into(),
            ));
        }
        let duration = args[2].max(0);
        validate_duration(duration)?;
        if operation == 2 {
            return self.delete_picture(flags, args, text);
        }

        let cmd = self.parse_150_command(flags, operation, duration, raw, args, text)?;

        if cmd.range {
            return self.execute_150_ranged(
                raw,
                args,
                text,
                cmd.operation,
                cmd.id,
                image_dimensions,
            );
        }
        if cmd.operation == 1 && !self.pictures.contains_key(&cmd.id) {
            return Ok(MediaOutcome::Applied);
        }
        if cmd.delay > 0 {
            return self.enqueue_150_delayed(&cmd, raw, args, image_dimensions);
        }
        if cmd.operation == 1 {
            return self.execute_150_move(&cmd, raw, args);
        }
        self.execute_150_create(&cmd, args, preloaded_source, image_dimensions)
    }

    fn execute_150_queue_clear(
        &mut self,
        flags: u32,
        args: &[i32],
    ) -> Result<MediaOutcome, PictureError> {
        let range = flags & 0x0100_0000 != 0;
        if args.len() < 2 || (range && args.len() < 3) {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported queue-clear form {flags:#x}"
            )));
        }
        let first = args[1];
        let last = if range { args[2] } else { first };
        self.queued
            .retain(|cmd| !cmd.overlaps_cancel_range(first, last));
        Ok(MediaOutcome::Applied)
    }

    fn parse_150_command<'a>(
        &self,
        flags: u32,
        operation: u32,
        duration: i32,
        raw: &[i32],
        args: &[i32],
        text: &'a str,
    ) -> Result<Parsed150Command<'a>, PictureError> {
        let id = args[1];
        validate_picture_layer(id)?;
        // Bit layout: op (0..3), variant 0..4 (4..6), blend (8..11), anchor (12..15),
        // relative (16), scale_mode (20..22), range (24), map_relative (25), free_deform (26).
        let allowed = 0x0771_ff7f_u32;
        if operation > 1 || flags & !allowed != 0 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported flags {flags:#x}"
            )));
        }
        let variant = (flags >> 4) & 15;
        if operation == 0 && !matches!(variant, 0..=4) {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported content variant {variant}"
            )));
        }
        let generated = operation == 0 && matches!(variant, 3 | 4);
        let text_picture = operation == 0 && variant == 2;
        let (cut_rect, effective_text) = if operation == 0 && !generated && !text_picture {
            parse_cut_prefix(text)
        } else {
            (None, text)
        };
        let trimmed_effective = effective_text.trim();
        let screenshot = operation == 0
            && !generated
            && !text_picture
            && (trimmed_effective == "<SCREENSHOT>" || trimmed_effective == "<MAP_SCREENSHOT>");
        let xy_image = operation == 0
            && !generated
            && !text_picture
            && (trimmed_effective.starts_with("<XY_IMAGE/")
                || trimmed_effective.starts_with("<XYN_IMAGE/"));
        let blend_raw = (flags >> 8) & 15;
        if !matches!(blend_raw, 0..=3 | 15) {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported blend {blend_raw}"
            )));
        }
        if args.len() < 11 {
            return Err(PictureError::InvalidArgs(format!(
                "150 unexpected argument count {}",
                args.len()
            )));
        }
        let range = flags & 0x0100_0000 != 0;
        let free_deform = (flags & 0x0400_0000 != 0) && args.len() >= 25;
        let color_mode = raw.get(12).copied().unwrap_or(0) as u32;
        let has_rgb_tint = args.len() >= 18 && (color_mode & 0x0200_0000) != 0;
        let keep_rgb_tint = (color_mode & 0x0100_0000) != 0;
        let delay = if args.len() >= 14 {
            let d = args[13].max(0);
            validate_duration(d)?;
            d
        } else {
            0
        };
        let anchor = (flags >> 12) & 15;
        if anchor > 8 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported anchor {anchor}"
            )));
        }
        let (div_x, div_y, init_cell) = if operation == 0 && !generated && !text_picture {
            let cols = args[3].clamp(1, 4096);
            let rows = args[4].clamp(1, 4096);
            // Native WOLF divided pictures (`div_x > 1 || div_y > 1`): `-1_000_000` is the
            // "unchanged/default 1" sentinel, while `0` or any pattern outside `1..=cols*rows`
            // is stored as-is and renders transparent/hidden rather than clamping to cell 1.
            let cell = if args[5] == -1_000_000 { 1 } else { args[5] };
            (cols, rows, cell)
        } else {
            (1, 1, 1)
        };

        let to = self.decode_150_geometry(
            flags,
            operation,
            id,
            args,
            free_deform,
            has_rgb_tint,
            keep_rgb_tint,
        )?;
        // WOLF 150 Free-Deform wire order: `[TL=(7,8), TR=(19,20), BL=(21,22), BR=(23,24)]`;
        // reorder to clockwise `[TL, TR, BR, BL]` for `QuadGeometry::FreeCorners`.
        let parsed_corners: Option<[[i32; 2]; 4]> = free_deform.then(|| {
            [
                [args[7], args[8]],
                [args[19], args[20]],
                [args[23], args[24]],
                [args[21], args[22]],
            ]
        });

        Ok(Parsed150Command {
            flags,
            operation,
            id,
            duration,
            anchor,
            blend_raw,
            generated,
            text_picture,
            screenshot,
            xy_image,
            cut_rect,
            effective_text,
            trimmed_effective,
            source_text: text,
            div_x,
            div_y,
            init_cell,
            has_rgb_tint,
            keep_rgb_tint,
            delay,
            range,
            to,
            parsed_corners,
        })
    }

    fn decode_150_geometry(
        &self,
        flags: u32,
        operation: u32,
        id: i32,
        args: &[i32],
        free_deform: bool,
        has_rgb_tint: bool,
        keep_rgb_tint: bool,
    ) -> Result<Geometry, PictureError> {
        let scale_mode = (flags >> 20) & 15;
        let (scale_x, scale_y) = match scale_mode {
            1 => (100, args[9]),
            2 => (args[9], 100),
            3 if args.len() >= 19 => (args[9], args[18]),
            0 | 3 => (args[9], args[9]),
            4 => (-1_000_000, -1_000_000),
            _ => {
                return Err(PictureError::Unsupported(
                    "150 unsupported scale mode".into(),
                ));
            }
        };
        let scale_x = if operation == 0 && scale_x == -1_000_000 {
            self.pictures.get(&id).map_or(100, |p| p.to.scale)
        } else {
            scale_x
        };
        let scale_y = if operation == 0 && scale_y == -1_000_000 {
            self.pictures.get(&id).map_or(100, |p| p.to.scale_y)
        } else {
            scale_y
        };
        let clamp_scale = |s: i32| {
            if free_deform || (operation == 1 && s == -1_000_000) {
                s
            } else {
                // Keep safely inside `±999_999` so `-1_000_000` remains unambiguous as the "keep" sentinel.
                s.clamp(-999_999, 999_999)
            }
        };
        let opacity_arg = if args[6] == -1_000_000 {
            -1_000_000
        } else {
            args[6].clamp(0, 255)
        };
        let rotation_arg = if free_deform || args[10] == -1_000_000 {
            args[10]
        } else if args[10].unsigned_abs() > 36_000 {
            args[10] % 36_000
        } else {
            args[10]
        };
        let coord_x = if args[7] == -1_000_000 {
            -1_000_000
        } else {
            args[7].clamp(-1_000_000, 1_000_000)
        };
        let coord_y = if args[8] == -1_000_000 {
            -1_000_000
        } else {
            args[8].clamp(-1_000_000, 1_000_000)
        };
        Ok(Geometry {
            x: coord_x,
            y: coord_y,
            scale: clamp_scale(scale_x),
            scale_y: clamp_scale(scale_y),
            rotation: rotation_arg,
            opacity: opacity_arg,
            color: if has_rgb_tint {
                std::array::from_fn(|i| {
                    if args[15 + i] == -1_000_000 {
                        -1_000_000
                    } else {
                        (f64::from(args[15 + i].clamp(0, 200) - 100) * 2.55) as i32
                    }
                })
            } else if keep_rgb_tint {
                [-1_000_000; 3]
            } else {
                [0; 3]
            },
        })
    }

    fn execute_150_ranged(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
        operation: u32,
        id: i32,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        if !matches!(operation, 0 | 1) || args.len() < 15 {
            return Err(PictureError::InvalidArgs(
                "150 range requires extended show or move".into(),
            ));
        }
        let end = args[14];
        let (lo, hi) = (id.min(end), id.max(end));
        let ids: Vec<i32> = if operation == 0 {
            validate_picture_layer(end)?;
            let count = i64::from(hi) - i64::from(lo) + 1;
            if count > MAX_PICTURES as i64 {
                return Err(PictureError::LimitExceeded(format!(
                    "150 ranged show span {count} exceeds limit {MAX_PICTURES}"
                )));
            }
            (lo..=hi).collect()
        } else {
            self.pictures
                .range(lo..=hi)
                .map(|(&pic_id, _)| pic_id)
                .collect()
        };
        let mut one_raw = raw.to_vec();
        let mut one_args = args.to_vec();
        one_raw[0] &= !0x0100_0000;
        one_args[0] &= !0x0100_0000;
        one_raw[14] = 0;
        one_args[14] = 0;
        let range_sharp = if operation == 0 {
            std::mem::take(&mut self.next_picture_sharp)
        } else {
            false
        };
        let range_dynamic_rgba = if operation == 0 {
            self.pending_dynamic_rgba.take()
        } else {
            None
        };
        for pic_id in ids {
            if operation == 0 {
                self.next_picture_sharp = range_sharp;
                if let Some(img) = &range_dynamic_rgba {
                    self.pending_dynamic_rgba = Some(img.clone());
                }
            }
            one_args[1] = pic_id;
            self.execute_picture_inner(&one_raw, &one_args, text, None, image_dimensions)?;
        }
        if operation == 0 {
            self.next_picture_sharp = false;
            self.pending_dynamic_rgba = None;
        }
        Ok(MediaOutcome::Applied)
    }

    fn delete_picture(
        &mut self,
        flags: u32,
        args: &[i32],
        _text: &str,
    ) -> Result<MediaOutcome, PictureError> {
        let range = flags & 0x0100_0000 != 0;
        if flags & !0x0771_ff7f != 0 || args.len() < 3 || args.len() > 6 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported delete form {flags:#x}"
            )));
        }
        let delay = args.get(3).copied().unwrap_or(0).max(0);
        validate_duration(delay)?;
        let end = if range {
            if args.len() >= 6 {
                args[5]
            } else if args.len() == 5 {
                args[4]
            } else {
                args[1]
            }
        } else {
            args[1]
        };
        let first = args[1].min(end);
        let last = args[1].max(end);
        if last < first {
            return Ok(MediaOutcome::Applied);
        }
        if delay > 0 {
            if self.queued.len() >= MAX_QUEUED {
                return Err(PictureError::LimitExceeded(
                    "queued picture command limit".into(),
                ));
            }
            let command = if range {
                vec![flags as i32, first, args[2], 0, 0, last]
            } else {
                vec![2, first, args[2]]
            };
            self.queued.push(QueuedCommand {
                opcode: 150,
                raw: command.clone(),
                args: command,
                text: String::new(),
                prepared_source: None,
                text_reveal: None,
                delay,
            });
            return Ok(MediaOutcome::Applied);
        }
        for (_, entry) in self.pictures.range_mut(first..=last) {
            // Native WOLF (`GamePro.exe` `sub_6E92B0` `0x6e95f3` + `sub_69AB10` `0x69ad03`):
            // an already deleting object does not restart its timer, and `Delete` always passes
            // keep-color (`0x0100_0000`) so RGB tint stays constant while opacity fades to 0.
            if !entry.deleting {
                entry.from = entry.current();
                entry.to = entry.from;
                if let Some(cur_c) = entry.current_corners() {
                    entry.from_corners = Some(cur_c);
                    entry.to_corners = Some(cur_c);
                }
                entry.duration = args[2];
                entry.remaining = args[2];
                entry.deleting = true;
                if entry.deleted() {
                    entry.swing = None;
                }
            }
        }
        // Native WOLF (`sub_996790`/`sub_996B80`): defer final map removal to `tick()`.
        Ok(MediaOutcome::Applied)
    }

    pub(super) fn collect_deleted(&mut self) {
        self.pictures.retain(|id, p| {
            !p.deleted()
                || self
                    .queued
                    .iter()
                    .any(|q| !q.is_delete() && q.overlaps_cancel_range(*id, *id))
        });
    }
}

fn validate_picture_layer(_id: i32) -> Result<(), PictureError> {
    // All picture IDs (including negative map-background / interleaved IDs) map cleanly via
    // `RenderLayer::for_picture_id`.
    Ok(())
}
