//! Event scheduling (`A05DB0` priority order) and per-tick fiber execution loop.

use super::step::{StepContext, TickInputLatch};
use super::{
    CommonProgramMeta, FiberKind, FiberWait, ProgramId, ProgramLibrary, TickReport, Vm, VmError,
    VmSubsystems, flush_pending_world_scene_writes,
};
use crate::host::{InputState, push_diagnostic_dedup};
use crate::scene::MapScene;
use crate::world::{VarContext, WorldState};
use std::collections::BTreeSet;
use wolf_data::CommonCondition;

impl Vm {
    /// Advances all fibers and scheduler triggers for one 60Hz tick within the global
    /// `instruction_budget_per_tick`.
    pub fn tick(
        &mut self,
        library: &ProgramLibrary,
        world: &mut WorldState,
        input: &InputState,
        subs: &mut VmSubsystems<'_>,
    ) -> Result<TickReport, VmError> {
        self.tick_count = self.tick_count.saturating_add(1);
        self.main_spawned_this_tick = self
            .fibers
            .iter()
            .find(|f| {
                f.kind == FiberKind::Main
                    && matches!(f.wait, FiberWait::Ready)
                    && f.stack.first().is_some_and(|fr| fr.pc == 0)
            })
            .and_then(|f| f.stack.first().map(|fr| fr.program.clone()));
        self.polled_123_edge_this_tick = false;
        self.polled_input_device_mask_this_tick = 0;
        self.input_wait_resumed_this_tick = false;
        self.prev_input_before_tick = self.prev_input;
        world.systems.set_number(108, 0);
        let mut report = TickReport {
            tick: self.tick_count,
            instructions_executed: 0,
            budget_exhausted: false,
            diagnostics: Vec::new(),
        };

        // 1. Schedule reserved common/map events, auto common/map events, and parallel fibers.
        self.schedule_events(library, world, subs)?;
        // Track whether the `Main` fiber started this tick suspended in a blocking wait (`180`/`101`/
        // `102`/`123`/move/scroll/text). Only a resumed wait finishing its previous-tick tail may
        // re-schedule `Main` on the same tick (`Game.exe` `sub_9EC500` `0x9ED358` -> `sub_9EBB50`),
        // giving `Wait(1) + Exit` Auto-Run loops (e.g. RIMWING CE#3, #47) true 60 Hz execution
        // without double-running fresh 0-wait `Ready` Main events on Tick 1.
        let allow_same_tick_main_reschedule = self.fibers.iter().any(|f| {
            f.kind == FiberKind::Main
                && !matches!(
                    f.wait,
                    FiberWait::Ready | FiberWait::Done | FiberWait::Fault(_)
                )
        });

        // Snapshot previous tick's `125` simulated inputs so Tick N+1's waits and non-waiting
        // `123` polls see them once (matching native WOLF `set_keyboard`/`sub_9A3040` snapshot
        // semantics), then clear simulated state before fibers run so new `125` commands latch
        // for the following tick.
        let latched_simulated = self.input_policy.simulated_buttons;
        let latched_simulated_keys = self.input_policy.simulated_keys;
        let latched_mouse_buttons = self.input_policy.simulated_mouse_buttons;
        let latched_mouse_pos = self.input_policy.simulated_mouse_pos;
        let latched_mouse_wheel = self.input_policy.simulated_mouse_wheel;

        let mut effective_input = *input;
        if !effective_input.blocked {
            let base_buttons = if self.input_policy.mouse_enabled {
                effective_input.pointer.buttons
            } else {
                0
            };
            effective_input.pointer.buttons = base_buttons | latched_mouse_buttons;
            if let Some([sx, sy]) = latched_mouse_pos {
                // Native WOLF (`GamePro.exe 3.73`): `op=125` mode 2 (`0x2000_0008`) accepts
                // physical backbuffer coordinates (`viewport * native_draw_scale`, where
                // `native_draw_scale = resolve_rich_text_cursor_scale(viewport, base_screen_scale)`
                // = `Sys[119]`), divides by `native_draw_scale`, and clamps to `[0, vw] x [0, vh]`.
                let (cx, cy) = if let Some(pics) = subs.pictures.as_deref() {
                    let [vw, vh] = pics.viewport();
                    let draw_scale = crate::rich_text::resolve_rich_text_cursor_scale(
                        [vw, vh],
                        pics.base_screen_scale(),
                    )
                    .max(1);
                    (
                        (sx / draw_scale).clamp(0, vw as i32),
                        (sy / draw_scale).clamp(0, vh as i32),
                    )
                } else {
                    let draw_scale = world.systems.number(119).clamp(1, 3);
                    (sx / draw_scale, sy / draw_scale)
                };
                effective_input.pointer.position = [cx as f32, cy as f32];
                effective_input.pointer.inside_viewport = true;
                world.script_mouse_override = None;
                world.systems.set_number(71, cx);
                world.systems.set_number(72, cy);
            }
            if let Some(sw) = latched_mouse_wheel {
                effective_input.pointer.wheel_delta = sw;
            }
        }

        // 2. Advance suspended fibers (timers, message reveal, choice nav, input waits, move waits).
        let (message_dismissed, cancel_consumed_by_message) =
            self.advance_waits(world, &effective_input, subs)?;
        flush_pending_world_scene_writes(world, subs);

        // Clear consumed simulated inputs before fiber execution so any new `125` issued during
        // this tick persists into the next tick's `engine.rs`, `scene.tick()`, and `advance_waits()`.
        self.input_policy.clear_simulated();

        // 3. Synchronize Sys[12] (message active), Sys[13] (event/UI active), and Sys[20] (choice cursor).
        // - When a `101` message was just dismissed this tick, keep Sys[12]=1 until post-parallel
        //   end-of-tick so parallel `123` menu listeners (e.g. `if Sys[12]==0 && KeyX`) do not
        //   falsely open the pause menu on the exact frame `KeyX` dismissed the dialogue.
        // - When a `102` choice just resolved in `advance_waits`, `tick_resolved_choice_cursor`
        //   preserves `Sys[20]` across Step 4 fiber execution so `ChoiceCase`/`CancelCase`/`402`
        //   branches observe the chosen index before end-of-tick resets `Sys[20]` to `-1` (#124).
        self.sync_ui_and_event_status(world, true, !message_dismissed);

        // 4. Execute runnable fibers within global instruction budget.
        let latch = TickInputLatch {
            simulated_buttons: latched_simulated,
            simulated_keys: latched_simulated_keys,
            simulated_mouse_buttons: latched_mouse_buttons,
            simulated_mouse_pos: latched_mouse_pos,
            simulated_mouse_wheel: latched_mouse_wheel,
            suppress_cancel_poll: cancel_consumed_by_message,
        };
        let mut step = StepContext {
            world,
            input: &effective_input,
            latch,
            subs,
            report: &mut report,
        };
        self.run_ready_fibers(
            library,
            &mut step,
            allow_same_tick_main_reschedule,
            message_dismissed,
        )?;

        // Prune finished fibers (retain faulted fibers so callers can inspect errors).
        self.fibers.retain(|f| !matches!(f.wait, FiberWait::Done));

        // Finalize Sys[12]/Sys[13]/Sys[20] after pruning finished fibers; clear any transient
        // resolved `Sys[20]` choice cursor so `Sys[20]` becomes `-1` unless a new `102` opened
        // during Step 4 (matching native `Game.exe` `0x6ad0f6`, #124).
        self.tick_resolved_choice_cursor = None;
        self.sync_ui_and_event_status(world, true, true);

        // Latch current tick's effective input for next tick's rising/falling edge & `123` wait-mode gating.
        self.prev_input = effective_input;

        // Drain aggregated compat diagnostics produced by world reads/writes during this tick.
        for diag in world.pending_compat_diagnostics.drain(..) {
            push_diagnostic_dedup(&mut report.diagnostics, diag);
        }

        Ok(report)
    }

    /// Executes runnable fibers within the per-tick global instruction budget (Main before
    /// parallel fibers in each pass, matching native WOLF `A05DB0` ordering).
    fn run_ready_fibers(
        &mut self,
        library: &ProgramLibrary,
        step: &mut StepContext<'_, '_>,
        mut allow_same_tick_main_reschedule: bool,
        message_dismissed: bool,
    ) -> Result<(), VmError> {
        let mut spawned_main_this_tick: BTreeSet<ProgramId> = BTreeSet::new();
        let mut budget = self.config.instruction_budget_per_tick;
        let mut made_progress = true;

        while made_progress && budget > 0 {
            made_progress = false;
            let mut restarted_main = false;
            for main_pass in [true, false] {
                for idx in 0..self.fibers.len() {
                    if budget == 0 {
                        break;
                    }
                    let is_main = self.fibers[idx].kind == FiberKind::Main;
                    if is_main != main_pass || !matches!(self.fibers[idx].wait, FiberWait::Ready) {
                        continue;
                    }
                    if self.should_cancel_before_step(idx, library, step)? {
                        self.fibers[idx].wait = FiberWait::Done;
                        continue;
                    }
                    // Native WOLF (`Game.exe` `0x437fe6`) executes each runnable fiber
                    // cooperatively until a blocking wait (`180`/`101`/`102`/`123`/`290`) or
                    // completion, without artificial mid-loop preemption that would race shared
                    // `cself[0..99]` state across fibers calling the same common event. Only the
                    // global tick `budget` caps runaway infinite loops.
                    while budget > 0
                        && matches!(self.fibers[idx].wait, FiberWait::Ready)
                        && !self.is_tick_halted()
                    {
                        self.step_fiber(idx, library, step)?;
                        flush_pending_world_scene_writes(step.world, step.subs);
                        step.report.instructions_executed += 1;
                        step.world
                            .systems
                            .set_number(108, step.report.instructions_executed as i32);
                        budget -= 1;
                        made_progress = true;
                    }
                    // Keep Sys[12]/Sys[20] live mid-tick (and raise Sys[13] 0->1 immediately)
                    // without dropping Sys[13] (or a dismissed message's Sys[12]) 1->0 before
                    // parallel menu-key listeners finish this tick.
                    self.sync_ui_and_event_status(step.world, false, !message_dismissed);
                    if self.is_tick_halted() {
                        break;
                    }
                    if is_main
                        && allow_same_tick_main_reschedule
                        && matches!(self.fibers[idx].wait, FiberWait::Done)
                        && self.try_same_tick_main_reschedule(
                            idx,
                            library,
                            step,
                            &mut allow_same_tick_main_reschedule,
                            &mut spawned_main_this_tick,
                        )?
                    {
                        made_progress = true;
                        restarted_main = true;
                        break;
                    }
                }
                if restarted_main || self.is_tick_halted() {
                    break;
                }
            }
            if self.is_tick_halted() {
                break;
            }
        }
        if budget == 0
            && self
                .fibers
                .iter()
                .any(|f| matches!(f.wait, FiberWait::Ready))
        {
            step.report.budget_exhausted = true;
        }
        Ok(())
    }

    fn is_tick_halted(&self) -> bool {
        self.pending_save_request.is_some() || self.exit_requested || self.return_to_title_requested
    }

    fn should_cancel_before_step(
        &self,
        idx: usize,
        library: &ProgramLibrary,
        step: &mut StepContext<'_, '_>,
    ) -> Result<bool, VmError> {
        // Note: native WOLF `177` (`StopNonPic` / `ピクチャ以外停止`) pauses map/character
        // scene updates and rendering, NOT event fibers. Parallel map events (including
        // cutscenes like `狂い月` Map 75 Ev#0 that issue `177`, wait, and later issue
        // `178`) must keep executing while `self.non_pic_paused` is active.
        // Native WOLF (`Game.exe` `sub_4C94C0` / `sub_44E9A0` / `sub_44A4A0`): once a cross-map
        // transfer is queued, departing-map parallel events must not execute again on the same
        // tick before `WolfEngine::commit_map_transfer` loads the destination map. Likewise, if
        // an earlier fiber on the same tick (e.g. a `Main` map-entry initializer writing enemy
        // HP `self[0]` after `op=130`) erased the event or switched its active page away from
        // `page_index`, cancel the stale `ParallelMapEvent` immediately before it can execute.
        if let FiberKind::ParallelMapEvent {
            map_id,
            event_id,
            page_index,
        } = self.fibers[idx].kind
            && let Some(scene) = step.subs.scene.as_deref()
        {
            if scene
                .pending_transfer
                .as_ref()
                .is_some_and(|req| req.map_id != map_id)
            {
                return Ok(true);
            }
            if scene.map_id == map_id
                && scene.evaluate_event_active_page_mut(event_id, step.world)? != Some(page_index)
            {
                return Ok(true);
            }
        }
        // Official WOLF 3.50 cancels conditional ParallelCommon (`trigger_mode == 2`)
        // immediately if an earlier fiber on the same tick invalidated its condition.
        if let FiberKind::ParallelCommon { common_id } = self.fibers[idx].kind
            && let Some(meta) = library.common_meta(common_id)
            && meta.condition.trigger_mode() == 2
            && !eval_common_condition(&meta.condition, common_id, step.world)?
        {
            return Ok(true);
        }
        Ok(false)
    }

    /// Native WOLF 3.72 (`sub_9EC500` `0x9ED358..0x9ED373` -> `sub_9EBB50`): when a top-level
    /// Main event exits (`op=172` or EOF), immediately re-schedule Reserved -> Auto Map -> Auto
    /// Common on the SAME tick before `prev_input` latches so `op=180 [1]` + `op=172` Auto-Run
    /// loops (e.g. RIMWING CE#3, #47) run at true 60 Hz without a 1-tick dead gap that drops
    /// rising-edge clicks. `spawned_main_this_tick` prevents a 0-wait Auto-Run from looping
    /// infinitely.
    fn try_same_tick_main_reschedule(
        &mut self,
        idx: usize,
        library: &ProgramLibrary,
        step: &mut StepContext<'_, '_>,
        allow_same_tick_main_reschedule: &mut bool,
        spawned_main_this_tick: &mut BTreeSet<ProgramId>,
    ) -> Result<bool, VmError> {
        if step
            .subs
            .scene
            .as_deref()
            .and_then(|s| s.pending_transfer.as_ref())
            .is_some()
        {
            return Ok(false);
        }
        *allow_same_tick_main_reschedule = false;
        if let Some(scene) = step.subs.scene.as_deref_mut() {
            scene.reselect_all_pages_mut(step.world, true)?;
        }
        if let Some(new_prog) = self.schedule_main_only(
            library,
            step.world,
            step.subs.scene.as_deref(),
            spawned_main_this_tick,
        )? {
            spawned_main_this_tick.insert(new_prog);
            self.fibers.remove(idx);
            return Ok(true);
        }
        Ok(false)
    }

    fn schedule_events(
        &mut self,
        library: &ProgramLibrary,
        world: &mut WorldState,
        subs: &mut VmSubsystems<'_>,
    ) -> Result<(), VmError> {
        self.schedule_events_for_scene(library, world, subs.scene.as_deref())
    }

    /// Evaluates WOLF `A05DB0` priority event scheduling (`211` reserved common/map -> Auto Map ->
    /// Auto Common, plus conditional Parallel Map & Parallel Common maintenance) for the current tick.
    ///
    /// Matches native `A05DB0` order (`wolf-rs` `game.rs:239, 325-368`): Auto Map (`trigger == 1`)
    /// claims `Main` BEFORE Auto Common (`trigger_mode == 1`) so map-entry boot scripts run before
    /// background auto-common save/init hooks.
    ///
    /// Called by [`crate::engine::WolfEngine::step_tick`] BEFORE Decide/PlayerTouch/EventTouch
    /// (`trigger == 0 | 3 | 4`) triggers so a 1-tick `Event Touch` (e.g. setting a Game Over switch)
    /// can never starve an Auto Map, Auto Common (`trigger_mode == 1`), or Reserved event from
    /// claiming `Main`.
    pub fn schedule_events_for_scene(
        &mut self,
        library: &ProgramLibrary,
        world: &mut WorldState,
        scene: Option<&MapScene>,
    ) -> Result<(), VmError> {
        // 1. Reserved common events (`211`) get first priority on the Main fiber (`A05DB0`).
        if !self.is_main_active()
            && let Some(common_id) = self.reserved_commons.pop_front()
        {
            let ctx = VarContext {
                map_id: world.active_map_id,
                event_id: None,
                common_event: Some(common_id),
            };
            self.spawn(FiberKind::Main, ProgramId::Common(common_id), ctx, library)?;
        }

        // 2. Reserved map events (`211` < 500_000) run on Main if idle.
        if !self.is_main_active()
            && let Some(scene) = scene
            && let Some(event_id) = self.reserved_map_events.pop_front()
            && let Some((page_index, _)) = scene.active_page(event_id)
        {
            let prog = ProgramId::MapPage {
                map_id: scene.map_id,
                event_id: scene.program_event_id_for(event_id),
                page_index,
            };
            if library.get(&prog).is_some() {
                let ctx = VarContext {
                    map_id: Some(scene.map_id),
                    event_id: Some(event_id),
                    common_event: None,
                };
                self.spawn(FiberKind::Main, prog, ctx, library)?;
            }
        }

        // 3. Evaluate active MapScene Auto (trigger=1) and Parallel (trigger=2) events BEFORE
        // Auto Common (`A05DB0` / `wolf-rs` `game.rs:239, 325-368`).
        if let Some(scene) = scene {
            self.schedule_map_auto_and_parallel(library, scene)?;
        }

        // 4. Evaluate CommonEvent auto (trigger_mode=1) & parallel (2=if, 3=always).
        self.schedule_common_auto_and_parallel(library, world)
    }

    fn schedule_map_auto_and_parallel(
        &mut self,
        library: &ProgramLibrary,
        scene: &MapScene,
    ) -> Result<(), VmError> {
        let map_id = scene.map_id;
        let active_triggers = scene.active_auto_and_parallel_events();
        // Prune parallel map fibers whose page is no longer active/parallel.
        self.fibers.retain(|f| match f.kind {
            FiberKind::ParallelMapEvent {
                map_id: fm,
                event_id,
                page_index,
            } => {
                fm == map_id
                    && active_triggers.iter().any(|t| {
                        t.trigger == 2 && t.event_id == event_id && t.page_index == page_index
                    })
            }
            _ => true,
        });
        for trig in active_triggers {
            let prog = ProgramId::MapPage {
                map_id,
                event_id: scene.program_event_id_for(trig.event_id),
                page_index: trig.page_index,
            };
            if library.get(&prog).is_none() {
                continue;
            }
            let ctx = VarContext {
                map_id: Some(map_id),
                event_id: Some(trig.event_id),
                common_event: None,
            };
            if trig.trigger == 1 {
                if !self.is_main_active() {
                    self.spawn(FiberKind::Main, prog, ctx, library)?;
                }
            } else if trig.trigger == 2 {
                let kind = FiberKind::ParallelMapEvent {
                    map_id,
                    event_id: trig.event_id,
                    page_index: trig.page_index,
                };
                if !self.fibers.iter().any(|f| f.kind == kind) {
                    self.spawn(kind, prog, ctx, library)?;
                }
            }
        }
        Ok(())
    }

    fn schedule_common_auto_and_parallel(
        &mut self,
        library: &ProgramLibrary,
        world: &mut WorldState,
    ) -> Result<(), VmError> {
        let common_list: Vec<CommonProgramMeta> = library.commons().cloned().collect();
        for meta in &common_list {
            let mode = meta.condition.trigger_mode();
            match mode {
                1 => {
                    if !self.is_main_active()
                        && eval_common_condition(&meta.condition, meta.id, world)?
                    {
                        let ctx = VarContext {
                            map_id: world.active_map_id,
                            event_id: None,
                            common_event: Some(meta.id),
                        };
                        self.spawn(FiberKind::Main, ProgramId::Common(meta.id), ctx, library)?;
                    }
                }
                2 | 3 => {
                    let eligible =
                        mode == 3 || eval_common_condition(&meta.condition, meta.id, world)?;
                    let kind = FiberKind::ParallelCommon { common_id: meta.id };
                    let exists = self.fibers.iter().any(|f| f.kind == kind);
                    if eligible && !exists {
                        let ctx = VarContext {
                            map_id: world.active_map_id,
                            event_id: None,
                            common_event: Some(meta.id),
                        };
                        self.spawn(kind, ProgramId::Common(meta.id), ctx, library)?;
                    } else if !eligible && exists {
                        // Official WOLF 3.50 (`wolf-rs` `game.rs:283-285`) cancels a running
                        // parallel common immediately when its trigger condition turns false.
                        self.fibers.retain(|f| f.kind != kind);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Same-tick `Main`-only re-scheduling (`Game.exe` `sub_9EBB50`): claims `Main` for the
    /// highest-priority Reserved Common -> Reserved Map -> Auto Map -> Auto Common, skipping Auto
    /// events already spawned earlier on the same tick so 0-wait Auto-Run events cannot starve the
    /// tick budget.
    fn schedule_main_only(
        &mut self,
        library: &ProgramLibrary,
        world: &mut WorldState,
        scene: Option<&MapScene>,
        skip_auto: &BTreeSet<ProgramId>,
    ) -> Result<Option<ProgramId>, VmError> {
        if self.is_main_active() {
            return Ok(None);
        }
        if let Some(common_id) = self.reserved_commons.pop_front() {
            let prog = ProgramId::Common(common_id);
            let ctx = VarContext {
                map_id: world.active_map_id,
                event_id: None,
                common_event: Some(common_id),
            };
            self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
            return Ok(Some(prog));
        }
        if let Some(scene) = scene
            && let Some(event_id) = self.reserved_map_events.pop_front()
            && let Some((page_index, _)) = scene.active_page(event_id)
        {
            let prog = ProgramId::MapPage {
                map_id: scene.map_id,
                event_id: scene.program_event_id_for(event_id),
                page_index,
            };
            if library.get(&prog).is_some() {
                let ctx = VarContext {
                    map_id: Some(scene.map_id),
                    event_id: Some(event_id),
                    common_event: None,
                };
                self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
                return Ok(Some(prog));
            }
        }
        if let Some(scene) = scene {
            let map_id = scene.map_id;
            for trig in scene.active_auto_and_parallel_events() {
                if trig.trigger != 1 {
                    continue;
                }
                let prog = ProgramId::MapPage {
                    map_id,
                    event_id: scene.program_event_id_for(trig.event_id),
                    page_index: trig.page_index,
                };
                if skip_auto.contains(&prog) || library.get(&prog).is_none() {
                    continue;
                }
                let ctx = VarContext {
                    map_id: Some(map_id),
                    event_id: Some(trig.event_id),
                    common_event: None,
                };
                self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
                return Ok(Some(prog));
            }
        }
        let common_list: Vec<CommonProgramMeta> = library.commons().cloned().collect();
        for meta in &common_list {
            if meta.condition.trigger_mode() == 1 {
                let prog = ProgramId::Common(meta.id);
                if skip_auto.contains(&prog) {
                    continue;
                }
                if eval_common_condition(&meta.condition, meta.id, world)? {
                    let ctx = VarContext {
                        map_id: world.active_map_id,
                        event_id: None,
                        common_event: Some(meta.id),
                    };
                    self.spawn(FiberKind::Main, prog.clone(), ctx, library)?;
                    return Ok(Some(prog));
                }
            }
        }
        Ok(None)
    }
}

fn eval_common_condition(
    cond: &CommonCondition,
    common_id: u32,
    world: &mut WorldState,
) -> Result<bool, VmError> {
    let encoded = if (1_600_000..=1_699_999).contains(&cond.encoded_lhs) {
        let slot = (cond.encoded_lhs % 100) as u32;
        15_000_000 + (common_id * 100 + slot) as i32
    } else {
        cond.encoded_lhs
    };
    let lhs = world.resolve_operand_mut(encoded, VarContext::default())?;
    let rhs = cond.raw_rhs;
    Ok(match cond.comparison_op() {
        0 => lhs > rhs,
        1 => lhs >= rhs,
        2 => lhs == rhs,
        3 => lhs <= rhs,
        4 => lhs < rhs,
        5 => lhs != rhs,
        6 => (lhs & rhs) == rhs,
        _ => false,
    })
}
