//! `124` query multiplexer: Actor (`0x1000`), Tile (`0x2000`), System (`0x3000`), and Picture (`0x4000`).

use super::step::{StepContext, StepFrame};
use super::{
    FiberKind, ProgramId, Vm, VmError, decode_write_numeric_compat_logged, write_numeric_with_scene,
};
use crate::arithmetic::{UpdateOp, WolfInteger};
use crate::audio::AudioController;
use crate::picture::PictureManager;
use crate::scene::THIS_EVENT_ACTOR_ID;

impl Vm {
    pub(super) fn exec_query_124(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        if frame.cmd.args.len() < 3 {
            return self.handle_fault(
                frame.fiber_idx,
                "INVALID_124",
                format!(
                    "124 query requires at least 3 args, got {}",
                    frame.cmd.args.len()
                ),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            );
        }
        let dst_raw = frame.cmd.args[0];
        let flags = frame.cmd.args[1] as u32;
        let category = flags & 0xF000;

        let Some(value) = (match category {
            0x3000 => Some(self.query_124_system_3000(frame, step)?),
            0x1000 => self.query_124_actor_1000(frame, step)?,
            0x2000 => self.query_124_tile_2000(frame, step, flags)?,
            0x4000 => self.query_124_picture_4000(frame, step, flags)?,
            // IDA `0x9FDB30..0x9FF5E2`: only categories `0x1000..=0x4000` write; `0x0000` and
            // `0x5000..=0xF000` silently return without modifying the destination variable.
            _ => None,
        }) else {
            return Ok(());
        };

        self.write_query_124_result(dst_raw, flags, value, frame, step)
    }

    /// Map / System / Pointer / Foreground-Event queries (`0x3000`, 3 args: `[dst, flags, selector]`).
    /// Matches official WOLF RPG Editor `その他情報` & IDA `native_scene.rs:609-613`.
    fn query_124_system_3000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<i32, VmError> {
        let selector = step.world.resolve_operand(frame.cmd.args[2], frame.ctx)?;
        if matches!(selector, 7..=13 | 20 | 21 | 29 | 30) {
            self.polled_input_device_mask_this_tick |= 0x08; // Mouse input query (#61)
        }
        let val = match selector {
            // Native WOLF (`op=124 0x3000 sel=0`): always returns the CURRENTLY loaded map
            // ID; never expose `pending_transfer.map_id` before `commit_map_transfer` runs
            // (otherwise parallel map-change watchers like `いつか見た夢` CE#382 fire on
            // the departing map and skip initializing the destination map!).
            0 => step.subs.scene.as_deref().map_or(-1, |s| s.map_id as i32),
            1..=6 => query_124_system_audio(selector, step),
            7..=13 | 20 | 21 | 29 | 30 => self.query_124_system_pointer(selector, step),
            14..=19 | 22..=28 | 31..=35 => self.query_124_system_runtime(selector, frame, step),
            _ => 0,
        };
        Ok(val)
    }

    fn query_124_system_pointer(&self, selector: i32, step: &StepContext<'_, '_>) -> i32 {
        let input = step.input;
        let mouse_button_state = |bit: u8| -> i32 {
            if input.blocked
                || (!self.input_policy.mouse_enabled
                    && (step.latch.simulated_mouse_buttons & bit) == 0)
            {
                return 0;
            }
            let now = (input.pointer.buttons & bit) != 0;
            let prev = (self.prev_input.pointer.buttons & bit) != 0;
            if !now {
                0
            } else if !prev {
                2
            } else {
                1
            }
        };
        match selector {
            7 => mouse_button_state(0x01),
            8 => mouse_button_state(0x02),
            9 => mouse_button_state(0x04),
            10 => {
                if input.blocked
                    || (!self.input_policy.mouse_enabled
                        && step.latch.simulated_mouse_wheel.is_none())
                {
                    0
                } else {
                    i32::from(input.pointer.wheel_delta)
                }
            }
            11 => {
                if input.blocked {
                    0
                } else {
                    (input.pointer.position[0] as i32)
                        .saturating_sub(self.prev_input.pointer.position[0] as i32)
                }
            }
            12 => {
                if input.blocked {
                    0
                } else {
                    (input.pointer.position[1] as i32)
                        .saturating_sub(self.prev_input.pointer.position[1] as i32)
                }
            }
            // 13: MapEvent ID at current mouse cursor (without trigger expansion;
            // IDA `kalwud_372` `sub_9FAD60`, #42).
            13 | 30 => {
                if input.blocked {
                    -1
                } else if let Some(scene) = step.subs.scene.as_deref() {
                    let zoom = step
                        .subs
                        .pictures
                        .as_deref()
                        .and_then(PictureManager::current_scene_zoom);
                    scene.event_at_screen_point(input.pointer.position, selector == 30, zoom)
                } else {
                    -1
                }
            }
            20 => step
                .world
                .script_mouse_override
                .and_then(|o| o[0])
                .unwrap_or(input.pointer.position[0] as i32),
            21 => step
                .world
                .script_mouse_override
                .and_then(|o| o[1])
                .unwrap_or(input.pointer.position[1] as i32),
            // 29: Mouse cursor inside logical game viewport (`kalwud_372` `sub_9FAD60`, #42).
            29 => {
                if input.blocked {
                    0
                } else {
                    let [vp_w, vp_h] = step
                        .subs
                        .pictures
                        .as_deref()
                        .map_or([320, 240], PictureManager::viewport);
                    let x = input.pointer.position[0];
                    let y = input.pointer.position[1];
                    let inside = input.pointer.inside_viewport
                        && x >= 0.0
                        && y >= 0.0
                        && x <= vp_w as f32
                        && y <= vp_h as f32;
                    i32::from(inside)
                }
            }
            _ => 0,
        }
    }

    fn query_124_system_runtime(
        &self,
        selector: i32,
        frame: &StepFrame<'_>,
        step: &StepContext<'_, '_>,
    ) -> i32 {
        match selector {
            // 14: Current / calling map event ID on this fiber (`-1` if not in a map event;
            // prefers `ctx.event_id` so cloned `MAKE_EVENT /COPY=` instances report their own ID).
            14 => frame
                .ctx
                .event_id
                .or_else(|| {
                    self.fibers[frame.fiber_idx]
                        .stack
                        .iter()
                        .rev()
                        .find_map(|f| {
                            f.ctx.event_id.or(match f.program {
                                ProgramId::MapPage { event_id, .. } => Some(event_id),
                                _ => None,
                            })
                        })
                })
                .map_or(-1, |id| id as i32),
            15 => step.subs.scene.as_deref().map_or(0, |s| s.width as i32),
            16 => step.subs.scene.as_deref().map_or(0, |s| s.height as i32),
            17 => frame.ctx.common_event.map_or(-1, |id| id as i32),
            18 => self
                .fibers
                .iter()
                .find(|f| matches!(f.kind, FiberKind::Main))
                .and_then(|f| f.stack.last())
                .map_or(-1, |f| match f.program {
                    ProgramId::Common(id) => 500_000 + id as i32,
                    ProgramId::MapPage { event_id, .. } => {
                        f.ctx.event_id.unwrap_or(event_id) as i32
                    }
                    ProgramId::Named(_) => -1,
                }),
            // GamePro.exe `tbl_a02288`:
            // 19 = active Main event PC (`-1` if idle), 25 = tileset_id, 26 = map event count.
            19 => self
                .fibers
                .iter()
                .find(|f| matches!(f.kind, FiberKind::Main))
                .and_then(|f| f.stack.last())
                .map_or(-1, |f| f.pc as i32),
            // 22/23: Process working-set / available memory MB (`kalwud_372` `sub_9FAD60`).
            22 => 64,
            23 => 1024,
            // 24: Game language ID from `Game.dat cfg[17]` (`1`=JP, `2`=EN, `3`=Other,
            // `4`=zh-CN, `5`=zh-TW, `6`=KO; IDA `kalwud_372` `0x9FDBB9`).
            24 => step.world.game_language_id,
            25 => step
                .subs
                .scene
                .as_deref()
                .map_or(0, |s| s.tileset_id as i32),
            26 => step
                .subs
                .scene
                .as_deref()
                .map_or(0, |s| s.events.len() as i32),
            // 27: XInput gamepad connection status (`1`=connected, `-1`=absent; IDA `0x9FE0B0`).
            27 => {
                if step.input.pad_connected {
                    1
                } else {
                    -1
                }
            }
            // 28: Player/touch-triggered map event ID on the current frame (`-1` if none).
            28 => self.last_triggered_event_id,
            // 31/32/33: Active map zoom scale % and zoom center X/Y.
            31 => step
                .subs
                .pictures
                .as_deref()
                .and_then(PictureManager::current_scene_zoom)
                .map_or(100, |z| z.scale_percent.round() as i32),
            32 => step
                .subs
                .pictures
                .as_deref()
                .and_then(PictureManager::current_scene_zoom)
                .map_or(0, |z| z.center[0].round() as i32),
            33 => step
                .subs
                .pictures
                .as_deref()
                .and_then(PictureManager::current_scene_zoom)
                .map_or(0, |z| z.center[1].round() as i32),
            // 34/35: Previous frame logic / draw time in 0.1 ms units (`us / 100`).
            34 => self.prev_logic_us / 100,
            35 => self.prev_draw_us / 100,
            _ => 0,
        }
    }

    /// Actor / Event queries (`0x1000`, 4 args: `[dst, flags, actor_id, field]`).
    fn query_124_actor_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<Option<i32>, VmError> {
        if frame.cmd.args.len() < 4 {
            self.handle_fault(
                frame.fiber_idx,
                "INVALID_124",
                format!(
                    "124 actor query requires 4 args, got {}",
                    frame.cmd.args.len()
                ),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            )?;
            return Ok(None);
        }
        // IDA A14CEF + A0AE50: resolve actor selector numerically (supports variable holding actor ID).
        let first = step.world.resolve_operand(frame.cmd.args[2], frame.ctx)?;
        let subject = if first >= 1_000_000 {
            step.world
                .resolve_operand(first, frame.ctx)
                .unwrap_or(first)
        } else {
            first
        };
        let field = step.world.resolve_operand(frame.cmd.args[3], frame.ctx)?;
        let val = if let Some(scene) = step.subs.scene.as_deref() {
            let resolved_id = if subject == THIS_EVENT_ACTOR_ID {
                frame.ctx.event_id.map_or(subject, |id| id as i32)
            } else {
                subject
            };
            let scene_zoom = step
                .subs
                .pictures
                .as_deref()
                .and_then(PictureManager::current_scene_zoom);
            let viewport = step.subs.pictures.as_deref().map(PictureManager::viewport);
            scene
                .query_actor_with_context(resolved_id, field, scene_zoom, viewport)
                .unwrap_or(-1)
        } else {
            -1
        };
        Ok(Some(val))
    }

    /// Tile / Coordinate queries (`0x2000`, 4 args: `[dst, flags, x, y]`).
    fn query_124_tile_2000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
        flags: u32,
    ) -> Result<Option<i32>, VmError> {
        if frame.cmd.args.len() < 4 {
            self.handle_fault(
                frame.fiber_idx,
                "INVALID_124",
                format!(
                    "124 tile query requires 4 args, got {}",
                    frame.cmd.args.len()
                ),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            )?;
            return Ok(None);
        }
        let x = step
            .world
            .resolve_operand_mut(frame.cmd.args[2], frame.ctx)?;
        let y = step
            .world
            .resolve_operand_mut(frame.cmd.args[3], frame.ctx)?;
        let sel = (flags >> 16) & 0xFF;
        let val = if let Some(&legacy_sel) = frame.cmd.args.get(4) {
            let q_sel = step.world.resolve_operand_mut(legacy_sel, frame.ctx)?;
            step.subs
                .scene
                .as_deref()
                .map_or(0, |scene| scene.query_tile_or_map(x * 2, y * 2, q_sel))
        } else if matches!(sel, 156 | 157) {
            // Frontmost (156: by draw_priority, id) or highest-ID (157) picture at `(x, y)`;
            // native fallback when no picture matches is `-2_000_000_000`.
            step.subs.pictures.as_deref().map_or(-2_000_000_000, |p| {
                p.frontmost_picture_at(x as f32, y as f32, sel == 156)
            })
        } else if matches!(sel, 158..=160) {
            // Screen pixel R/G/B readback at logical `(x, y)` (DxLib `GetPixel` returns
            // `-1 -> 0xFFFFFF` so out-of-bounds channels return `255`).
            let [vw, vh] = step.subs.pictures.as_deref().map_or_else(
                || {
                    let w = u32::try_from(step.world.systems.number(116))
                        .ok()
                        .filter(|&v| v > 0)
                        .unwrap_or(320);
                    let h = u32::try_from(step.world.systems.number(117))
                        .ok()
                        .filter(|&v| v > 0)
                        .unwrap_or(240);
                    [w, h]
                },
                PictureManager::viewport,
            );
            if x < 0 || y < 0 || x >= vw as i32 || y >= vh as i32 {
                255
            } else {
                step.subs
                    .assets
                    .as_deref()
                    .and_then(|a| a.screen_pixel_rgb(x, y))
                    .map_or(0, |rgb| i32::from(rgb[(sel - 158) as usize]))
            }
        } else if let Some(scene) = step.subs.scene.as_deref() {
            let zoom = step
                .subs
                .pictures
                .as_deref()
                .and_then(PictureManager::current_scene_zoom);
            scene.query_tile_124_ext(flags, x, y, zoom)
        } else {
            0
        };
        Ok(Some(val))
    }

    /// Picture queries (`0x4000`, 4 args: `[dst, flags, pic_id, selector]`, IDA `993B90`).
    fn query_124_picture_4000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
        flags: u32,
    ) -> Result<Option<i32>, VmError> {
        if frame.cmd.args.len() < 4 {
            self.handle_fault(
                frame.fiber_idx,
                "INVALID_124",
                format!(
                    "124 picture query requires 4 args, got {}",
                    frame.cmd.args.len()
                ),
                format!("{:?}@{}", frame.prog_id, frame.pc),
                step.report,
            )?;
            return Ok(None);
        }
        let subject = step
            .world
            .resolve_operand_mut(frame.cmd.args[2], frame.ctx)?;
        let selector = step
            .world
            .resolve_operand_mut(frame.cmd.args[3], frame.ctx)?;
        let effect_pos = (flags & 0x40) != 0;
        let Some(pics) = step.subs.pictures.as_deref() else {
            return Ok(Some(0));
        };
        // Official WOLF `124 0x4000` picture selectors (`kalwud_372` `sub_97AC90`):
        // 0/1 = X/Y, 2/3 = base W/H, 4 = pattern cell (1-based), 5 = opacity (0..=255),
        // 6 = rotation angle, 7 = scale %, 8 = mouse hit (-1 missing, 0/1),
        // 9 = exists (0/1), 10 = text reveal finished (0/1/-1), 11/12 = scale X/Y %,
        // 13..=20 = free corners, 21/22 = movie pos/dur ms, 23 = draw priority,
        // 24 = anchor code, 25/26 = divisions, 27..=29 = RGB, 30 = blend mode,
        // 31 = map_relative, 32 = move total duration, 33 = remaining move frames,
        // 34/35 = min/max pending delay frames, 36/37 = prev/next existing picture ID.
        let val = match selector {
            0 | 1 => {
                let pos = if effect_pos {
                    pics.picture_effect_position(subject)?
                } else {
                    pics.picture_position(subject)?
                };
                pos.map_or(-1, |p| p[selector as usize])
            }
            2 => pics
                .picture_dimensions(subject)
                .map_or(-1, |[w, _]| w as i32),
            3 => pics
                .picture_dimensions(subject)
                .map_or(-1, |[_, h]| h as i32),
            4 => pics.picture_pattern_cell(subject).unwrap_or(-1),
            5 => pics.picture_opacity(subject).unwrap_or(-1),
            6 => pics.picture_rotation(subject).unwrap_or(-1),
            7 | 11 => pics.picture_scale(subject).map_or(-1, |[sx, _]| sx),
            8 => {
                self.polled_input_device_mask_this_tick |= 0x08; // Mouse hover/hit query (#61)
                if !pics.picture_exists_active(subject) {
                    -1
                } else {
                    i32::from(
                        !step.input.blocked
                            && pics.picture_contains_point(subject, step.input.pointer.position),
                    )
                }
            }
            9 => i32::from(pics.picture_exists(subject)),
            10 => pics.picture_text_finished(subject),
            12 => pics.picture_scale(subject).map_or(-1, |[_, sy]| sy),
            13..=20 => pics
                .picture_free_corner(subject, ((selector - 13) / 2) as usize)
                .map_or(-1, |pt| pt[((selector - 13) % 2) as usize]),
            // 21/22: Movie playback position & total duration in ms (`kalwud_372`, #32).
            21 => pics.picture_movie_position_ms(subject).unwrap_or(-1),
            22 => pics.picture_movie_duration_ms(subject).unwrap_or(-1),
            23 => pics.picture_draw_priority(subject).unwrap_or(-1),
            24 => pics.picture_anchor_code(subject).unwrap_or(-1),
            25 => pics.picture_divisions(subject).map_or(-1, |[dx, _]| dx),
            26 => pics.picture_divisions(subject).map_or(-1, |[_, dy]| dy),
            27 => pics.picture_color_rgb(subject).map_or(-1, |[r, _, _]| r),
            28 => pics.picture_color_rgb(subject).map_or(-1, |[_, g, _]| g),
            29 => pics.picture_color_rgb(subject).map_or(-1, |[_, _, b]| b),
            30 => pics.picture_blend_mode(subject).unwrap_or(-1),
            31 => pics.picture_map_relative(subject).map_or(-1, i32::from),
            32 => pics.picture_move_duration(subject).unwrap_or(-1),
            33 => pics.picture_remaining_frames(subject).unwrap_or(-1),
            34 => pics.picture_min_delay_frames(subject),
            35 => pics.picture_max_delay_frames(subject),
            36 => pics.prev_picture_id(subject),
            37 => pics.next_picture_id(subject),
            _ => -1,
        };
        Ok(Some(val))
    }

    fn write_query_124_result(
        &self,
        dst_raw: i32,
        flags: u32,
        value: i32,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        // Universal compound assignment operator in bits `8..=11` (`(flags >> 8) & 0x0F`, IDA
        // `0x9FF590`): `0`=`=`, `1`=`+=`, `2`=`-=`, `3`=`*=`, `4`=`/=`, `5`=`%=`, `6`=Max,
        // `7`=Min, `8`=Abs, `9..=15`=silent no-op without writing!
        let update_op = match (flags >> 8) & 0x0F {
            0 => UpdateOp::Set,
            1 => UpdateOp::Add,
            2 => UpdateOp::Sub,
            3 => UpdateOp::Mul,
            4 => UpdateOp::Div,
            5 => UpdateOp::Rem,
            6 => UpdateOp::Max,
            7 => UpdateOp::Min,
            8 => UpdateOp::Abs,
            _ => return Ok(()),
        };
        // Bit `0x10` in WOLF `124` (`セット変数＋`, IDA `0x9FF572`) means indirect destination
        // pointer: resolve `dst_raw`, and map raw values `< 1_000_000` to `V[raw]` (`+ 2_000_000`).
        let effective_dst = if (flags & 0x10) != 0 {
            let raw = step.world.resolve_operand_mut(dst_raw, frame.ctx)?;
            if raw < 1_000_000 {
                raw.wrapping_add(2_000_000)
            } else {
                raw
            }
        } else {
            dst_raw
        };
        let Some(dst) = decode_write_numeric_compat_logged(
            effective_dst,
            frame.ctx,
            self.config.execution_mode,
            step.world,
        )?
        else {
            return Ok(());
        };
        let clamp_999999 = (flags & 0x01) != 0;
        let old = if matches!(update_op, UpdateOp::Set | UpdateOp::Abs) {
            0
        } else {
            step.world.read_number(dst, frame.ctx)?
        };
        let final_val = WolfInteger::apply_update(old, value, update_op, clamp_999999)?;
        write_numeric_with_scene(
            step.world,
            step.subs.scene.as_deref_mut(),
            dst,
            final_val,
            frame.ctx,
        )?;
        Ok(())
    }
}

/// Official WOLF `124 0x3000` audio queries:
/// 1/2 = active BGM/BGS SysDB row (-1 if none/direct), 3/4 = playback position ms,
/// 5/6 = total duration ms (0 in pure core without host duration).
fn query_124_system_audio(selector: i32, step: &mut StepContext<'_, '_>) -> i32 {
    match selector {
        1 => step
            .subs
            .audio
            .as_deref()
            .map_or(-1, AudioController::active_bgm_row),
        2 => step
            .subs
            .audio
            .as_deref()
            .map_or(-1, AudioController::active_bgs_row),
        3 => step
            .subs
            .audio
            .as_deref()
            .map_or(0, AudioController::active_bgm_position_ms),
        4 => step
            .subs
            .audio
            .as_deref()
            .map_or(0, AudioController::active_bgs_position_ms),
        5 => step.subs.audio.as_deref_mut().map_or(0, |a| {
            a.active_bgm_duration_ms(step.subs.assets.as_deref_mut())
        }),
        6 => {
            let ch = step.world.systems.number(99).max(0);
            step.subs.audio.as_deref_mut().map_or(0, |a| {
                a.active_bgs_duration_ms(ch, step.subs.assets.as_deref_mut())
            })
        }
        _ => 0,
    }
}
