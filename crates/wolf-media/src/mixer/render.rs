//! Internal voice state, fade envelope progression, and stereo resampling/mixing kernels.

use std::sync::Arc;

use crate::audio::{AudioClip, AudioStream, resolve_loop_bounds_u64};

use super::params::AudioGroup;

#[derive(Debug, Clone, Copy)]
pub(super) struct FadeEnvelope {
    pub(super) start_gain: f32,
    pub(super) target_gain: f32,
    pub(super) elapsed_frames: u64,
    pub(super) duration_frames: u64,
    pub(super) stop_on_complete: bool,
}

pub(super) enum VoiceSource {
    Clip(Arc<AudioClip>),
    Stream(Box<AudioStream>),
}

pub(super) struct VoiceState {
    pub(super) sample_rate: u32,
    pub(super) group: AudioGroup,
    /// Current fractional source frame index.
    pub(super) cursor: f64,
    pub(super) gain: f32,
    pub(super) pan: i16,
    pub(super) pitch: f32,
    pub(super) looping: bool,
    pub(super) loop_start_opt: Option<u64>,
    pub(super) loop_len_opt: Option<u64>,
    pub(super) loop_start: u64,
    pub(super) loop_end: Option<u64>,
    pub(super) paused: bool,
    pub(super) fade: Option<FadeEnvelope>,
    pub(super) finished: bool,
}

pub(super) struct Voice {
    pub(super) source: VoiceSource,
    pub(super) state: VoiceState,
}

pub(super) struct RenderVoiceCtx {
    pub(super) frame_count: usize,
    pub(super) step: f64,
    pub(super) group_scale: f32,
    pub(super) pan_l: f32,
    pub(super) pan_r: f32,
}

pub(super) fn render_voice(voice: &mut Voice, output: &mut [f32], ctx: &RenderVoiceCtx) {
    match &mut voice.source {
        VoiceSource::Clip(clip) => render_clip_voice(clip, &mut voice.state, output, ctx),
        VoiceSource::Stream(stream) => render_stream_voice(stream, &mut voice.state, output, ctx),
    }
}

fn render_clip_voice(
    clip: &AudioClip,
    state: &mut VoiceState,
    output: &mut [f32],
    ctx: &RenderVoiceCtx,
) {
    let total_frames = clip.frame_count();
    if total_frames == 0 {
        state.finished = true;
        return;
    }
    let pcm = &clip.samples;
    let loop_start = state.loop_start as usize;
    let loop_end = state.loop_end.unwrap_or(total_frames as u64) as usize;
    let loop_len = (loop_end - loop_start) as f64;

    for frame_idx in 0..ctx.frame_count {
        let (frame_gain, stop_after_frame) = advance_voice_fade(&mut state.gain, &mut state.fade);

        if !state.looping && state.cursor >= total_frames as f64 {
            state.finished = true;
            break;
        }

        let pos = state.cursor;
        let i0 = (pos.floor() as usize).min(total_frames - 1);
        let frac = (pos - i0 as f64).clamp(0.0, 1.0) as f32;
        let i1 = if state.looping {
            if i0 + 1 < loop_end {
                i0 + 1
            } else {
                loop_start
            }
        } else {
            (i0 + 1).min(total_frames - 1)
        };

        let base0 = i0 * 2;
        let base1 = i1 * 2;
        let s0 = [pcm[base0], pcm[base0 + 1]];
        let s1 = [pcm[base1], pcm[base1 + 1]];
        mix_interpolated_frame(output, frame_idx, s0, s1, frac, frame_gain, ctx);

        let mut next_pos = pos + ctx.step;
        if state.looping {
            if next_pos >= loop_end as f64 {
                next_pos = loop_start as f64 + (next_pos - loop_start as f64).rem_euclid(loop_len);
            }
        } else if next_pos >= total_frames as f64 {
            state.cursor = total_frames as f64;
            state.finished = true;
            break;
        }
        state.cursor = next_pos;

        if stop_after_frame {
            state.finished = true;
            break;
        }
    }
}

fn render_stream_voice(
    stream: &mut AudioStream,
    state: &mut VoiceState,
    output: &mut [f32],
    ctx: &RenderVoiceCtx,
) {
    for frame_idx in 0..ctx.frame_count {
        let (frame_gain, stop_after_frame) = advance_voice_fade(&mut state.gain, &mut state.fade);

        if !state.looping
            && let Some(total) = stream.known_total_frames()
            && state.cursor >= total as f64
        {
            state.finished = true;
            break;
        }

        let Some((pos, i0, s0)) = fetch_stream_frame0(stream, state) else {
            break;
        };

        let frac = (pos - i0 as f64).clamp(0.0, 1.0) as f32;
        let s1 = fetch_stream_frame1(stream, state, i0, s0);
        mix_interpolated_frame(output, frame_idx, s0, s1, frac, frame_gain, ctx);

        if !advance_stream_cursor(stream, state, pos + ctx.step) || stop_after_frame {
            state.finished = true;
            break;
        }
    }
    if !state.finished {
        stream.discard_before(state.cursor.floor() as u64);
        if stream.step_pending_loop_seek(1).is_err() {
            state.finished = true;
        }
    }
}

fn fetch_stream_frame0(
    stream: &mut AudioStream,
    state: &mut VoiceState,
) -> Option<(f64, u64, [f32; 2])> {
    let mut pos = state.cursor;
    let mut i0 = pos.floor() as u64;
    match stream.ensure_frame(i0) {
        Ok(Some(frame0)) => Some((pos, i0, frame0)),
        Ok(None) => {
            let total = stream.known_total_frames().unwrap_or(0);
            if !state.looping || total == 0 {
                state.cursor = total as f64;
                state.finished = true;
                return None;
            }
            let (ls, le) = resolve_loop_bounds_u64(total, state.loop_start_opt, state.loop_len_opt);
            state.loop_start = ls;
            state.loop_end = Some(le);
            stream.set_loop_region(ls, Some(le));
            pos = normalize_cursor_u64(pos, true, ls, le, total);
            state.cursor = pos;
            i0 = pos.floor() as u64;
            if stream.seek_to_frame(i0).is_err() {
                state.finished = true;
                return None;
            }
            let Ok(Some(f0)) = stream.ensure_frame(i0) else {
                state.finished = true;
                return None;
            };
            Some((pos, i0, f0))
        }
        Err(_) => {
            state.finished = true;
            None
        }
    }
}

fn fetch_stream_frame1(
    stream: &mut AudioStream,
    state: &mut VoiceState,
    i0: u64,
    s0: [f32; 2],
) -> [f32; 2] {
    if state.looping && state.loop_end.is_some_and(|le| i0 + 1 >= le) {
        return stream
            .cached_loop_start_sample(state.loop_start)
            .unwrap_or(s0);
    }
    match stream.ensure_frame(i0 + 1) {
        Ok(Some(f1)) => f1,
        Ok(None) => {
            let total = stream.known_total_frames().unwrap_or(i0 + 1);
            if state.looping {
                let (ls, le) =
                    resolve_loop_bounds_u64(total, state.loop_start_opt, state.loop_len_opt);
                state.loop_start = ls;
                state.loop_end = Some(le);
                stream.set_loop_region(ls, Some(le));
                stream.cached_loop_start_sample(ls).unwrap_or(s0)
            } else {
                s0
            }
        }
        Err(_) => s0,
    }
}

fn advance_stream_cursor(
    stream: &mut AudioStream,
    state: &mut VoiceState,
    mut next_pos: f64,
) -> bool {
    if state.looping {
        if let Some(le) = state.loop_end
            && next_pos >= le as f64
        {
            let ls = state.loop_start;
            let loop_len = (le - ls).max(1) as f64;
            next_pos = ls as f64 + (next_pos - ls as f64).rem_euclid(loop_len);
            if stream.seek_to_frame(next_pos.floor() as u64).is_err() {
                return false;
            }
        }
    } else if let Some(total) = stream.known_total_frames()
        && next_pos >= total as f64
    {
        state.cursor = total as f64;
        return false;
    }
    state.cursor = next_pos;
    true
}

#[inline]
fn mix_interpolated_frame(
    output: &mut [f32],
    frame_idx: usize,
    s0: [f32; 2],
    s1: [f32; 2],
    frac: f32,
    frame_gain: f32,
    ctx: &RenderVoiceCtx,
) {
    let sample_l = s0[0] + (s1[0] - s0[0]) * frac;
    let sample_r = s0[1] + (s1[1] - s0[1]) * frac;
    let gain = frame_gain * ctx.group_scale;
    let out_base = frame_idx * 2;
    output[out_base] += sample_l * gain * ctx.pan_l;
    output[out_base + 1] += sample_r * gain * ctx.pan_r;
}

fn advance_voice_fade(gain: &mut f32, fade_slot: &mut Option<FadeEnvelope>) -> (f32, bool) {
    let mut frame_gain = *gain;
    let mut stop_after_frame = false;
    if let Some(fade) = fade_slot {
        let t = (fade.elapsed_frames as f64 / fade.duration_frames as f64).clamp(0.0, 1.0) as f32;
        frame_gain = fade.start_gain + (fade.target_gain - fade.start_gain) * t;
        fade.elapsed_frames = fade.elapsed_frames.saturating_add(1);
        if fade.elapsed_frames >= fade.duration_frames {
            *gain = fade.target_gain;
            stop_after_frame = fade.stop_on_complete;
            *fade_slot = None;
        } else {
            *gain = frame_gain;
        }
    }
    (frame_gain, stop_after_frame)
}

pub(super) fn normalize_cursor(
    frame: f64,
    looping: bool,
    loop_start: usize,
    loop_end: usize,
    total_frames: usize,
) -> f64 {
    normalize_cursor_u64(
        frame,
        looping,
        loop_start as u64,
        loop_end as u64,
        total_frames as u64,
    )
}

pub(super) fn normalize_cursor_u64(
    frame: f64,
    looping: bool,
    loop_start: u64,
    loop_end: u64,
    total_frames: u64,
) -> f64 {
    if looping {
        if frame >= loop_end as f64 {
            let loop_len = (loop_end - loop_start).max(1) as f64;
            loop_start as f64 + (frame - loop_start as f64).rem_euclid(loop_len)
        } else {
            frame
        }
    } else {
        frame.min(total_frames as f64)
    }
}
