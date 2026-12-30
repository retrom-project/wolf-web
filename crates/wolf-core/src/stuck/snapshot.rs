//! Diagnostic snapshot capture, state signature hashing, and one-line summary formatting.

use super::{
    StuckFiberSnapshot, StuckInputPolicy, StuckInputSnapshot, StuckRenderSummary, StuckReport,
    StuckSeverity, StuckStackFrame, StuckTickObservation, StuckVarSnapshot, StuckWaitDetail,
    decode_op123_flags,
};
use crate::host::InputState;
use crate::render_scene::{DrawQuad, RenderLayer, RenderScene, TextureRef};
use crate::vm::{ChoiceCancelMode, Fiber, FiberKind, FiberWait, ProgramId, ProgramLibrary};
use crate::world::WorldState;

const MAX_ARGS_PREVIEW: usize = 8;
const MAX_STRINGS_PREVIEW: usize = 4;
const MAX_STRING_CHARS: usize = 80;
const MAX_VARS_PER_BANK: usize = 64;
const MAX_STR_VARS_PER_BANK: usize = 32;

pub(super) struct ReportMetadata {
    pub stuck_ticks: u64,
    pub severity: StuckSeverity,
    pub unanswered_input_ticks: u64,
    pub reason: &'static str,
    pub signature: String,
    pub last_main_program: Option<String>,
}

pub(super) fn format_program_id(id: &ProgramId) -> String {
    match id {
        ProgramId::Common(cid) => format!("Common({cid})"),
        ProgramId::MapPage {
            map_id,
            event_id,
            page_index,
        } => format!("Map({map_id})/Ev({event_id})/P({page_index})"),
        ProgramId::Named(name) => format!("Named({name})"),
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub(super) fn compute_fiber_pc_signature(fibers: &[Fiber]) -> String {
    compute_fiber_signature_inner(fibers, false)
}

/// Per-tick fiber progress signature (`#69`): extends [`compute_fiber_pc_signature`] with
/// interactive UI state (`Choice` cursor index and `Message` reveal progress) so active cursor
/// movement or progressive text reveal resets `all_fibers_waiting_no_pc_change`.
pub(super) fn compute_fiber_progress_signature(fibers: &[Fiber]) -> String {
    compute_fiber_signature_inner(fibers, true)
}

fn compute_fiber_signature_inner(fibers: &[Fiber], include_ui_progress: bool) -> String {
    let mut parts = Vec::with_capacity(fibers.len());
    for f in fibers {
        let kind = match f.kind {
            FiberKind::Main => "M",
            FiberKind::ParallelCommon { common_id } => {
                // Keep signature concise and deterministic
                parts.push(format_fiber_sig_entry(
                    f,
                    &format!("PC{common_id}"),
                    include_ui_progress,
                ));
                continue;
            }
            FiberKind::ParallelMapEvent {
                map_id,
                event_id,
                page_index,
            } => {
                parts.push(format_fiber_sig_entry(
                    f,
                    &format!("PM{map_id}:{event_id}:{page_index}"),
                    include_ui_progress,
                ));
                continue;
            }
        };
        parts.push(format_fiber_sig_entry(f, kind, include_ui_progress));
    }
    parts.join(";")
}

fn format_fiber_sig_entry(f: &Fiber, kind: &str, include_ui_progress: bool) -> String {
    let top = f.stack.last().map_or_else(
        || "empty".to_owned(),
        |fr| format!("{}@{}", format_program_id(&fr.program), fr.pc),
    );
    match &f.wait {
        FiberWait::Choice(ch) if include_ui_progress => {
            return format!("{kind}:Choice({}):{top}", ch.cursor);
        }
        FiberWait::Message(msg) if include_ui_progress => {
            return format!(
                "{kind}:Message({}:{}):{top}",
                u8::from(msg.is_fully_revealed()),
                msg.next_confirm_wait_index
            );
        }
        _ => {}
    }
    let wait_tag = match &f.wait {
        FiberWait::Ready => "Ready",
        FiberWait::Ticks(_) => "Ticks",
        FiberWait::Input { .. } => "Input",
        FiberWait::Message(_) => "Message",
        FiberWait::Choice(_) => "Choice",
        FiberWait::TextInput { .. } => "TextInput",
        FiberWait::MoveRoute | FiberWait::MoveRouteActor(_) => "MoveRoute",
        FiberWait::CameraScroll => "CameraScroll",
        FiberWait::Retry => "Retry",
        FiberWait::Done => "Done",
        FiberWait::Fault(_) => "Fault",
    };
    format!("{kind}:{wait_tag}:{top}")
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

pub(super) fn compute_scene_signature(
    map_id: Option<u32>,
    scene: &RenderScene,
    picture_count: usize,
) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    fnv1a_update(&mut h, &map_id.unwrap_or(u32::MAX).to_le_bytes());
    fnv1a_update(&mut h, &(picture_count as u64).to_le_bytes());
    fnv1a_update(&mut h, &(scene.text_overlays.len() as u64).to_le_bytes());
    for ov in &scene.text_overlays {
        fnv1a_update(&mut h, &ov.picture_id.to_le_bytes());
        fnv1a_update(&mut h, &ov.revision.to_le_bytes());
        fnv1a_update(&mut h, ov.text.as_bytes());
    }
    for quad in &scene.quads {
        if matches!(
            quad.layer,
            RenderLayer::BackgroundPicture(_)
                | RenderLayer::MapFloorPicture(_)
                | RenderLayer::MapAttachedPicture(_)
                | RenderLayer::MapPicture(_)
                | RenderLayer::UiPicture(_)
        ) {
            fnv1a_update(&mut h, &[quad.opacity]);
            match &quad.texture {
                TextureRef::ImagePath(p) => {
                    fnv1a_update(&mut h, b"img:");
                    fnv1a_update(&mut h, p.as_bytes());
                }
                TextureRef::DynamicText {
                    picture_id,
                    revision,
                } => {
                    fnv1a_update(&mut h, b"txt:");
                    fnv1a_update(&mut h, &picture_id.to_le_bytes());
                    fnv1a_update(&mut h, &revision.to_le_bytes());
                }
                TextureRef::Video {
                    picture_id,
                    frame_index,
                } => {
                    fnv1a_update(&mut h, b"vid:");
                    fnv1a_update(&mut h, &picture_id.to_le_bytes());
                    fnv1a_update(&mut h, &frame_index.to_le_bytes());
                }
                _ => {}
            }
        }
    }
    h
}

fn build_fiber_snapshot(fiber: &Fiber, library: &ProgramLibrary) -> StuckFiberSnapshot {
    let kind = match fiber.kind {
        FiberKind::Main => "Main".to_owned(),
        FiberKind::ParallelCommon { common_id } => format!("ParallelCommon({common_id})"),
        FiberKind::ParallelMapEvent {
            map_id,
            event_id,
            page_index,
        } => format!("ParallelMapEvent({map_id}:{event_id}:{page_index})"),
    };
    let wait = decode_wait_detail(&fiber.wait);
    let stack = fiber
        .stack
        .iter()
        .map(|fr| {
            let prog = library.get(&fr.program);
            let program_name = prog.map_or_else(String::new, |p| p.name.clone());
            // When waiting after stepping past an opcode (e.g. `102`/`123`/`180`), inspect the
            // current instruction if in bounds, or `pc - 1` when `pc` points right past the waiter.
            let cmd = prog.and_then(|p| {
                let target_pc = if !matches!(fiber.wait, FiberWait::Ready) && fr.pc > 0 {
                    fr.pc - 1
                } else {
                    fr.pc
                };
                p.commands.get(target_pc).or_else(|| p.commands.get(fr.pc))
            });
            StuckStackFrame {
                program_id: format_program_id(&fr.program),
                program_name,
                pc: fr.pc,
                opcode: cmd.map(|c| c.opcode),
                args: cmd.map_or_else(Default::default, |c| {
                    c.args.iter().take(MAX_ARGS_PREVIEW).copied().collect()
                }),
                strings: cmd.map_or_else(Default::default, |c| {
                    c.strings
                        .iter()
                        .take(MAX_STRINGS_PREVIEW)
                        .map(|s| truncate_str(s.as_str(), MAX_STRING_CHARS))
                        .collect()
                }),
            }
        })
        .collect();
    StuckFiberSnapshot {
        fiber_id: fiber.id,
        kind,
        wait,
        stack,
    }
}

fn decode_wait_detail(wait: &FiberWait) -> StuckWaitDetail {
    let mut detail = StuckWaitDetail {
        wait_type: String::new(),
        ticks_remaining: None,
        input_device: None,
        input_mode: None,
        input_flags: None,
        input_dst_raw: None,
        input_key_filter: None,
        choice_options: None,
        choice_cursor: None,
        choice_cancel_mode: None,
        message_revealed: None,
        message_waiting_confirm: None,
        text_input_max_chars: None,
        text_input_can_cancel: None,
    };
    match wait {
        FiberWait::Ready => detail.wait_type = "Ready".into(),
        FiberWait::Ticks(rem) => {
            detail.wait_type = "Ticks".into();
            detail.ticks_remaining = Some(*rem);
        }
        FiberWait::Input {
            dst_raw,
            flags,
            key_filter,
        } => {
            let (dev, mode) = decode_op123_flags(*flags);
            detail.wait_type = "Input".into();
            detail.input_device = Some(dev.into());
            detail.input_mode = Some(mode.into());
            detail.input_flags = Some(format!("0x{flags:x}"));
            detail.input_dst_raw = Some(*dst_raw);
            detail.input_key_filter = Some(*key_filter);
        }
        FiberWait::Choice(choice) => {
            detail.wait_type = "Choice".into();
            detail.choice_options = Some(
                choice
                    .options
                    .iter()
                    .take(12)
                    .map(|s| truncate_str(s, MAX_STRING_CHARS))
                    .collect(),
            );
            detail.choice_cursor = Some(choice.cursor);
            detail.choice_cancel_mode = Some(match choice.cancel_mode {
                ChoiceCancelMode::Disallow => "Disallow".into(),
                ChoiceCancelMode::SelectOption(i) => format!("SelectOption({i})"),
                ChoiceCancelMode::SelectTarget { index, target_pc } => {
                    format!("SelectTarget(idx={index}, pc={target_pc})")
                }
                ChoiceCancelMode::CancelBranch(pc) => format!("CancelBranch(pc={pc})"),
            });
        }
        FiberWait::Message(msg) => {
            detail.wait_type = "Message".into();
            detail.message_revealed = Some(msg.is_fully_revealed());
            detail.message_waiting_confirm = Some(msg.waiting_for_confirm);
        }
        FiberWait::TextInput {
            max_chars,
            can_cancel,
            ..
        } => {
            detail.wait_type = "TextInput".into();
            detail.text_input_max_chars = Some(*max_chars);
            detail.text_input_can_cancel = Some(*can_cancel);
        }
        FiberWait::MoveRoute => detail.wait_type = "MoveRoute".into(),
        FiberWait::MoveRouteActor(actor_id) => {
            detail.wait_type = format!("MoveRouteActor({actor_id})");
        }
        FiberWait::CameraScroll => detail.wait_type = "CameraScroll".into(),
        FiberWait::Retry => detail.wait_type = "Retry".into(),
        FiberWait::Done => detail.wait_type = "Done".into(),
        FiberWait::Fault(msg) => detail.wait_type = format!("Fault({})", truncate_str(msg, 64)),
    }
    detail
}

fn snapshot_input(input: &InputState) -> StuckInputSnapshot {
    let mut keys_down = Vec::new();
    for code in 0u8..=255 {
        if input.is_key_down(code) {
            keys_down.push(code);
            if keys_down.len() >= 16 {
                break;
            }
        }
    }
    StuckInputSnapshot {
        pointer_x: input.pointer.position[0],
        pointer_y: input.pointer.position[1],
        pointer_buttons: input.pointer.buttons,
        pointer_wheel: input.pointer.wheel_delta,
        logical_buttons: input.logical.buttons,
        logical_directions: input.logical.directions,
        pad_buttons: input.pad_buttons,
        keys_down,
        blocked: input.blocked,
    }
}

fn snapshot_vars(world: &WorldState) -> StuckVarSnapshot {
    let mut out = StuckVarSnapshot::default();
    for (&k, &v) in &world.globals.numbers {
        if v == 0 {
            continue;
        }
        if out.v.len() >= MAX_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.v.insert(k, v);
    }
    for (&k, &v) in &world.systems.numbers {
        if v == 0 {
            continue;
        }
        if out.sys.len() >= MAX_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.sys.insert(k, v);
    }
    for (&k, &v) in &world.commons.numbers {
        if v == 0 {
            continue;
        }
        if out.cmn.len() >= MAX_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.cmn.insert(k, v);
    }
    for (&k, s) in &world.globals.strings {
        if s.is_empty() {
            continue;
        }
        if out.s.len() >= MAX_STR_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.s.insert(k, truncate_str(s, MAX_STRING_CHARS));
    }
    for (&k, s) in &world.systems.strings {
        if s.is_empty() {
            continue;
        }
        if out.sys_s.len() >= MAX_STR_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.sys_s.insert(k, truncate_str(s, MAX_STRING_CHARS));
    }
    for (&k, s) in &world.commons.strings {
        if s.is_empty() {
            continue;
        }
        if out.cmn_s.len() >= MAX_STR_VARS_PER_BANK {
            out.truncated = true;
            break;
        }
        out.cmn_s.insert(k, truncate_str(s, MAX_STRING_CHARS));
    }
    out
}

pub(super) fn summarize_render(scene: &RenderScene, picture_count: usize) -> StuckRenderSummary {
    let tone = scene.screen_tone;
    let tone_blackout = tone[0] <= -255 && tone[1] <= -255 && tone[2] <= -255;
    let visible_quads = scene
        .quads
        .iter()
        .filter(|q: &&DrawQuad| q.opacity > 0)
        .count();
    let has_visible_ui_over_tone = scene
        .quads
        .iter()
        .any(|q| q.opacity > 0 && matches!(q.layer, RenderLayer::UiPicture(_)));
    let black_screen = visible_quads == 0
        || (tone_blackout && !has_visible_ui_over_tone && scene.text_overlays.is_empty());
    StuckRenderSummary {
        picture_count,
        text_overlay_count: scene.text_overlays.len(),
        quad_count: scene.quads.len(),
        black_screen,
    }
}

fn build_summary_line(
    obs: &StuckTickObservation<'_>,
    meta: &ReportMetadata,
    fibers: &[StuckFiberSnapshot],
    policy: &StuckInputPolicy,
    render: &StuckRenderSummary,
) -> String {
    let main_desc = fibers.iter().find(|f| f.kind == "Main").map_or_else(
        || {
            format!(
                "none(last={})",
                meta.last_main_program.as_deref().unwrap_or("none")
            )
        },
        |f| {
            let loc = f.stack.last().map_or_else(
                || "<empty>".to_owned(),
                |fr| format!("{}@{}", fr.program_id, fr.pc),
            );
            format!("{loc} wait={}", f.wait.wait_type)
        },
    );
    format!(
        "[STUCK] severity={} tick={} (+{}) map={} reason={} main=[{main_desc}] fibers={} in_ticks={} policy(log=0x{:02x},plr=0x{:02x},mouse={},pad={},sys73={}) pics={} texts={} quads={} black={}",
        meta.severity.as_str(),
        obs.tick,
        meta.stuck_ticks,
        obs.map_id.map_or_else(|| "none".into(), |m| m.to_string()),
        meta.reason,
        fibers.len(),
        meta.unanswered_input_ticks,
        policy.logical_mask,
        policy.player_mask,
        u8::from(policy.mouse_enabled),
        u8::from(policy.pad_enabled),
        policy.sys73_mouse_advance,
        render.picture_count,
        render.text_overlay_count,
        render.quad_count,
        render.black_screen,
    )
}

pub(super) fn build_stuck_report(
    obs: &StuckTickObservation<'_>,
    meta: ReportMetadata,
    render: StuckRenderSummary,
) -> StuckReport {
    let fiber_snaps: Vec<StuckFiberSnapshot> = obs
        .fibers
        .iter()
        .map(|f| build_fiber_snapshot(f, obs.library))
        .collect();
    let input_policy = StuckInputPolicy {
        logical_mask: obs.policy.logical_mask,
        player_mask: obs.policy.player_mask,
        simulated_buttons: obs.policy.simulated_buttons,
        mouse_enabled: obs.policy.mouse_enabled,
        pad_enabled: obs.policy.pad_enabled,
        sys73_mouse_advance: obs.world.systems.number(73),
    };
    let input_current = snapshot_input(obs.current_input);
    let input_previous = snapshot_input(obs.prev_input);
    let non_zero_vars = snapshot_vars(obs.world);
    let summary = build_summary_line(obs, &meta, &fiber_snaps, &input_policy, &render);

    StuckReport {
        tick: obs.tick,
        stuck_ticks: meta.stuck_ticks,
        severity: meta.severity,
        unanswered_input_ticks: meta.unanswered_input_ticks,
        trigger_reason: meta.reason.to_owned(),
        signature: meta.signature,
        summary,
        map_id: obs.map_id,
        last_main_program: meta.last_main_program,
        fibers: fiber_snaps,
        input_policy,
        input_current,
        input_previous,
        non_zero_vars,
        recent_events: obs.recent_events.to_vec(),
        render,
    }
}
