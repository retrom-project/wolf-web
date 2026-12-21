//! Progressive text reveal timing controller (`98E2F0` / `9737C0` / `993B90` selector 10).

use super::{
    RevealSpeedChange, RevealWait, RichTextLayout, RunShadowStyle, layout_to_overlay_runs_padded,
};
use crate::render_scene::DynamicTextRun;
use serde::{Deserialize, Serialize};

/// Progressive text reveal state machine (`98E2F0` / `9737C0` / `993B90` selector 10).
///
/// Advances by `step * rate / 30` units per tick, honors `\>`..`\<` instant spans and
/// `\w[]`/`\|`/`\.` pause frames, and tracks how many layout runs are currently visible
/// without holding any pixel buffers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextReveal {
    pub width: u32,
    pub height: u32,
    /// Reveal thresholds (`reveal_at`) for each laid-out run in ascending order.
    pub run_thresholds: Vec<u32>,
    pub units: u32,
    pub instant_ranges: Vec<[u32; 2]>,
    pub wait_points: Vec<RevealWait>,
    #[serde(default)]
    pub speed_changes: Vec<RevealSpeedChange>,
    pub rate: i32,
    pub accumulator: f64,
    pub last_step: i32,
    pub visible: usize,
    pub next_wait_index: usize,
    #[serde(default)]
    pub next_speed_index: usize,
    pub wait_remaining: u32,
    /// Optional pre-resolved styled runs aligned 1-to-1 with `run_thresholds` for
    /// structured [`crate::render_scene::DynamicTextOverlay`] emission.
    #[serde(default)]
    pub runs: Vec<DynamicTextRun>,
    /// Padded raster canvas dimensions `[width, height]` matching `runs` coordinates.
    /// `[0, 0]` in legacy checkpoints falls back to `[width, height]`.
    #[serde(default)]
    pub canvas_size: [u32; 2],
    /// Left/top padding `[pad_x, pad_y]` baked into `runs` relative to the unpadded logical
    /// `(width, height)` box so picture anchoring uses exact logical dimensions while the
    /// rendered quad shifts by `(-pad_x * scale_x, -pad_y * scale_y)`.
    #[serde(default)]
    pub pad: [i32; 2],
    /// Native `Sys[21]` text drop-shadow pixel offset (`-8..=8`, `0` = disabled).
    #[serde(default)]
    pub shadow_offset: i32,
    /// Optional per-run drop-shadow overrides (`\cS[n]`, `\sh+`, `\sh-`) aligned 1-to-1 with
    /// `runs`. Empty in legacy checkpoints, which fall back to `shadow_offset` + black shadow.
    #[serde(default)]
    pub run_shadows: Vec<RunShadowStyle>,
    /// Default font size active when this reveal was originally laid out (`0` in legacy
    /// checkpoints, which falls back to the current `Sys[8]` / viewport default on relayout).
    #[serde(default)]
    pub default_font_size: u32,
}

impl TextReveal {
    /// Creates a new progressive reveal controller from a [`RichTextLayout`] and reveal `rate`.
    pub fn from_layout(layout: &RichTextLayout, rate: i32) -> Self {
        Self {
            width: layout.width,
            height: layout.height,
            run_thresholds: layout.runs.iter().map(|r| r.reveal_at).collect(),
            units: layout.reveal_units,
            instant_ranges: layout.instant_ranges.clone(),
            wait_points: layout.wait_points.clone(),
            speed_changes: layout.speed_changes.clone(),
            rate,
            accumulator: 0.0,
            last_step: 0,
            visible: 0,
            next_wait_index: 0,
            next_speed_index: 0,
            wait_remaining: 0,
            runs: Vec::new(),
            canvas_size: [0, 0],
            pad: [0, 0],
            shadow_offset: 0,
            run_shadows: Vec::new(),
            default_font_size: 0,
        }
    }

    /// Creates a progressive reveal controller with palette-resolved [`DynamicTextRun`]s,
    /// preserving exact unpadded logical `(width, height)` for anchoring & `124` size queries
    /// while storing outline/descent-padded `canvas_size` and `pad` offsets for rasterization.
    pub fn from_layout_styled(
        layout: &RichTextLayout,
        rate: i32,
        palette: &[[u8; 3]],
        default_outline_width: u8,
    ) -> Self {
        Self::from_layout_styled_with_shadow(layout, rate, palette, default_outline_width, 0)
    }

    /// Variant of [`Self::from_layout_styled`] that also records the native `Sys[21]` text
    /// drop-shadow pixel offset (`-8..=8`, `0` = disabled) and reserves canvas headroom for it.
    pub fn from_layout_styled_with_shadow(
        layout: &RichTextLayout,
        rate: i32,
        palette: &[[u8; 3]],
        default_outline_width: u8,
        shadow_offset: i32,
    ) -> Self {
        let shadow = shadow_offset.clamp(-8, 8);
        let laid = layout_to_overlay_runs_padded(layout, palette, default_outline_width, shadow);
        let mut reveal = Self::from_layout(layout, rate);
        reveal.runs = laid.runs;
        reveal.canvas_size = laid.canvas_size;
        reveal.pad = laid.pad;
        reveal.shadow_offset = shadow;
        reveal.run_shadows = laid.run_shadows;
        reveal
    }

    /// Rebuilds styled runs and canvas dimensions from an updated [`RichTextLayout`] (e.g. after
    /// a late/lazy fallback font loads) while preserving the current progressive reveal progress.
    pub fn relayout_preserving_progress(
        &self,
        layout: &RichTextLayout,
        palette: &[[u8; 3]],
        default_outline_width: u8,
    ) -> Self {
        let mut rebuilt = Self::from_layout_styled_with_shadow(
            layout,
            self.rate,
            palette,
            default_outline_width,
            self.shadow_offset,
        );
        rebuilt.default_font_size = self.default_font_size;
        if self.finished() {
            rebuilt.reveal_all();
        } else {
            rebuilt.accumulator = self.accumulator;
            rebuilt.last_step = self.last_step;
            rebuilt.visible = self.visible.min(rebuilt.run_thresholds.len());
            rebuilt.next_wait_index = self.next_wait_index.min(rebuilt.wait_points.len());
            rebuilt.next_speed_index = self.next_speed_index.min(rebuilt.speed_changes.len());
            rebuilt.wait_remaining = self.wait_remaining;
        }
        rebuilt
    }

    /// Effective raster canvas dimensions (`canvas_size` when populated, else `[width, height]`).
    pub fn effective_canvas_size(&self) -> [u32; 2] {
        if self.canvas_size[0] > 0 && self.canvas_size[1] > 0 {
            self.canvas_size
        } else {
            [self.width.max(1), self.height.max(1)]
        }
    }

    /// Validates serialized state invariants (`98E2F0` host bounds).
    pub fn valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && u64::from(self.width) * u64::from(self.height) <= 16_000_000
            && self.run_thresholds.len() <= 1_048_576
            && self.units <= 2_097_152
            && self.accumulator.is_finite()
            && self.accumulator.abs() <= 50_000_000.0
            && (0..=1_000_000).contains(&self.last_step)
            && self.visible <= self.run_thresholds.len()
            && self.run_thresholds.iter().all(|&t| t <= self.units)
            && self
                .instant_ranges
                .iter()
                .all(|r| r[0] <= self.units + 1 && r[1] <= self.units)
            && self.next_wait_index <= self.wait_points.len()
            && self.next_speed_index <= self.speed_changes.len()
    }

    /// Returns `true` when progressive text reveal has finished (`993B90` selector 10).
    ///
    /// Native tests the previous reveal step:
    /// `accumulator.trunc() - last_step * rate / 30.0 + 1.0 >= units`.
    pub fn finished(&self) -> bool {
        if self.wait_remaining > 0 || self.next_wait_index < self.wait_points.len() {
            return false;
        }
        self.accumulator.trunc() - f64::from(self.last_step) * f64::from(self.rate) / 30.0 + 1.0
            >= f64::from(self.units)
    }

    /// Immediately reveals all remaining text and clears any pending wait frames.
    pub fn reveal_all(&mut self) {
        self.wait_remaining = 0;
        self.next_wait_index = self.wait_points.len();
        if let Some(&last_sc) = self.speed_changes.last() {
            self.rate = if last_sc.rate <= 0 {
                1_000_000
            } else {
                last_sc.rate
            };
        }
        self.next_speed_index = self.speed_changes.len();
        self.accumulator = f64::from(self.units).max(self.accumulator)
            + f64::from(self.last_step) * f64::from(self.rate).max(0.0) / 30.0;
        self.visible = self.run_thresholds.len();
    }

    /// Fast-forwards progressive reveal up to `target_unit`, consuming timed wait points strictly
    /// preceding `target_wait_index` so an inline `\!` confirm pause stops cleanly at its boundary.
    pub fn reveal_up_to(&mut self, target_unit: u32, target_wait_index: usize) {
        self.wait_remaining = 0;
        self.next_wait_index = self
            .next_wait_index
            .max(target_wait_index.min(self.wait_points.len()));
        while let Some(&sc) = self.speed_changes.get(self.next_speed_index) {
            if sc.at_unit <= target_unit {
                self.rate = if sc.rate <= 0 { 1_000_000 } else { sc.rate };
                self.next_speed_index += 1;
            } else {
                break;
            }
        }
        self.accumulator = self.accumulator.max(f64::from(target_unit));
        self.visible = self
            .run_thresholds
            .iter()
            .take_while(|&&t| f64::from(t) <= self.accumulator)
            .count();
    }

    /// Advances progressive reveal by `step` host ticks (`step * rate / 30`).
    ///
    /// Returns `true` if `self.visible` changed on this tick.
    pub fn tick(&mut self, step: i32) -> bool {
        self.tick_with_stop(step, None).0
    }

    /// Advances progressive reveal by `step` host ticks while honoring an optional inline `\!`
    /// confirm-wait barrier `(stop_unit, before_next_wait)`.
    ///
    /// Returns `(visible_changed, hit_stop)`. Instant `\>`..`\<` spans are evaluated before
    /// barrier clamping so timed waits (`\w[]`/`\|`/`\.`) and `\!` pauses embedded inside `\>`
    /// (for example when `SysS[26]` prepends `\>`) never leak subsequent text early.
    pub fn tick_with_stop(&mut self, step: i32, stop_at_unit: Option<(u32, bool)>) -> (bool, bool) {
        let step = step.max(0);
        self.last_step = step;

        // Drain active pause timer (\w[], \|, \.) before advancing reveal accumulator.
        if self.wait_remaining > 0 {
            self.wait_remaining = self.wait_remaining.saturating_sub(step as u32);
            return (false, false);
        }

        // Check if an unconsumed confirm-wait (`\!`) is already due before any same-unit wait.
        if let Some((stop_unit, before_next_wait)) = stop_at_unit {
            let wait_ready = self
                .wait_points
                .get(self.next_wait_index)
                .is_some_and(|wp| self.accumulator >= f64::from(wp.at_unit));
            if self.accumulator >= f64::from(stop_unit) && (before_next_wait || !wait_ready) {
                return (false, true);
            }
        }

        // Check if we hit an unconsumed wait point at the current accumulator position.
        if let Some(&wp) = self.wait_points.get(self.next_wait_index)
            && self.accumulator >= f64::from(wp.at_unit)
        {
            self.next_wait_index += 1;
            self.wait_remaining = wp.frames.saturating_sub(step as u32);
            return (false, false);
        }

        // Apply any `\sp[n]` speed changes already reached at the current accumulator position.
        while let Some(&sc) = self.speed_changes.get(self.next_speed_index) {
            if self.accumulator >= f64::from(sc.at_unit) {
                self.rate = if sc.rate <= 0 { 1_000_000 } else { sc.rate };
                self.next_speed_index += 1;
            } else {
                break;
            }
        }

        let barrier_cap = earliest_barrier_unit(
            stop_at_unit,
            self.wait_points.get(self.next_wait_index).copied(),
        );
        let mut next_acc = self.advance_accumulator(step, barrier_cap);

        // Clamp accumulator at the earliest pending barrier (\w[]/\|/\. vs \!) so characters
        // after a pause never leak early even inside `\>`..`\<` instant spans.
        let mut hit_stop = false;
        let stop_hits = stop_at_unit.filter(|&(u, _)| next_acc >= f64::from(u));
        let wp_hits = self
            .wait_points
            .get(self.next_wait_index)
            .copied()
            .filter(|wp| next_acc >= f64::from(wp.at_unit));

        match (stop_hits, wp_hits) {
            (Some((su, before_next_wait)), Some(wp))
                if su < wp.at_unit || (su == wp.at_unit && before_next_wait) =>
            {
                next_acc = f64::from(su);
                hit_stop = true;
            }
            (_, Some(wp)) => {
                next_acc = f64::from(wp.at_unit);
                self.next_wait_index += 1;
                self.wait_remaining = wp.frames;
            }
            (Some((su, _)), None) => {
                next_acc = f64::from(su);
                hit_stop = true;
            }
            (None, None) => {}
        }

        self.accumulator = next_acc;
        let new_visible = self
            .run_thresholds
            .iter()
            .take_while(|&&t| f64::from(t) <= self.accumulator)
            .count();
        let changed = new_visible != self.visible;
        self.visible = new_visible;
        (changed, hit_stop)
    }

    fn advance_accumulator(&mut self, step: i32, barrier_cap: Option<u32>) -> f64 {
        let mut cur_acc = self.accumulator;
        let mut step_rem = f64::from(step);
        let mut next_acc = (cur_acc + step_rem * f64::from(self.rate) / 30.0).min(50_000_000.0);
        for &[start, end] in &self.instant_ranges {
            if next_acc >= f64::from(start) {
                next_acc = next_acc.max(f64::from(end));
            }
        }

        // Advance across any inline `\sp[n]` speed changes that occur strictly before the next
        // wait/confirm barrier, switching reveal speed mid-tick proportionally.
        while let Some(&sc) = self.speed_changes.get(self.next_speed_index) {
            if barrier_cap.is_some_and(|b| sc.at_unit > b) || next_acc < f64::from(sc.at_unit) {
                break;
            }
            if self.rate > 0 && self.rate < 1_000_000 {
                let used_units = (f64::from(sc.at_unit) - cur_acc).max(0.0);
                let used_step = used_units * 30.0 / f64::from(self.rate);
                step_rem = (step_rem - used_step).max(0.0);
            }
            cur_acc = cur_acc.max(f64::from(sc.at_unit));
            self.rate = if sc.rate <= 0 { 1_000_000 } else { sc.rate };
            self.next_speed_index += 1;
            if self.rate >= 1_000_000 {
                // Instant speed (`\sp[0]`) takes zero ticks to advance to the next finite speed
                // change or wait/confirm barrier (even when reached right at the end of a tick).
                next_acc = (cur_acc + f64::from(self.units).max(1.0) + 1.0).min(50_000_000.0);
            } else {
                next_acc = (cur_acc + step_rem * f64::from(self.rate) / 30.0).min(50_000_000.0);
            }
            for &[start, end] in &self.instant_ranges {
                if next_acc >= f64::from(start) {
                    next_acc = next_acc.max(f64::from(end));
                }
            }
        }
        next_acc
    }
}

fn earliest_barrier_unit(stop_at: Option<(u32, bool)>, next_wp: Option<RevealWait>) -> Option<u32> {
    match (stop_at, next_wp) {
        (Some((su, _)), Some(wp)) => Some(su.min(wp.at_unit)),
        (Some((su, _)), None) => Some(su),
        (None, Some(wp)) => Some(wp.at_unit),
        (None, None) => None,
    }
}
