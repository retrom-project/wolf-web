//! Bounded per-run `<SCREENSHOT>`, `<MAP_SCREENSHOT>`, and transition capture history for
//! headless `wolf-cli` rendering (`boot-game` and `stress-game`).
//!
//! Mirrors `wolf-web`'s `WebHostBridge` capture semantics verified against native Windows WOLF
//! `Game.exe`:
//! - `<SCREENSHOT>` / `161` / `162` freezes the previously presented frame at creation time (even
//!   when the owning picture begins at `opacity == 0` or `delay > 0`), or opaque black on Tick 1
//!   when no prior frame exists.
//! - `<MAP_SCREENSHOT>` freezes the pre-UI map-only scene (`RenderScene::map_only_clone`), using
//!   the initial map scene on Tick 1 (excluding self-referencing `MapCapture` quads) when no prior
//!   frame exists.
//! - Transitive nested captures (e.g. a second `<SCREENSHOT>` capturing a frame that displays an
//!   earlier `<SCREENSHOT>` or `<MAP_SCREENSHOT>`) are topologically sorted with cycle protection.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use wolf_core::render_scene::RenderScene;

const MAX_RETAINED_CLI_CAPTURES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CliCaptureKey {
    Screen(u64),
    Map(u64),
}

/// Retains frozen pre-capture [`RenderScene`] snapshots across headless ticks so CLI frame dumps
/// and gameplay invariant checks replay real `<SCREENSHOT>`, `<MAP_SCREENSHOT>`, and transition
/// frames instead of opaque black fallbacks.
#[derive(Debug, Default, Clone)]
pub(crate) struct CliCaptureHistory {
    captured_scenes: BTreeMap<u64, RenderScene>,
    captured_map_scenes: BTreeMap<u64, RenderScene>,
}

impl CliCaptureHistory {
    /// Clears all retained capture snapshots (e.g. on `ReturnToTitle`).
    pub(crate) fn clear(&mut self) {
        self.captured_scenes.clear();
        self.captured_map_scenes.clear();
    }

    /// Records any newly requested or referenced `<SCREENSHOT>` / `<MAP_SCREENSHOT>` / transition
    /// captures introduced by `current_scene`, snapshotting `prev_scene` (the immediately
    /// preceding rendered tick) when available.
    pub(crate) fn record_tick(
        &mut self,
        prev_scene: Option<&RenderScene>,
        current_scene: &RenderScene,
    ) {
        for capture_id in current_scene.collect_screen_capture_ids() {
            if let Entry::Vacant(entry) = self.captured_scenes.entry(capture_id) {
                let snap = if let Some(prev) = prev_scene {
                    prev.clone()
                } else {
                    let mut blank =
                        RenderScene::new(current_scene.viewport[0], current_scene.viewport[1]);
                    blank.render_scale = current_scene.effective_render_scale();
                    blank
                };
                entry.insert(snap);
                while self.captured_scenes.len() > MAX_RETAINED_CLI_CAPTURES {
                    let _ = self.captured_scenes.pop_first();
                }
            }
        }
        for capture_id in current_scene.collect_map_capture_ids() {
            if let Entry::Vacant(entry) = self.captured_map_scenes.entry(capture_id) {
                let map_scene = if let Some(prev) = prev_scene {
                    prev.map_only_clone()
                } else {
                    current_scene.map_only_clone_without_capture(capture_id)
                };
                entry.insert(map_scene);
                while self.captured_map_scenes.len() > MAX_RETAINED_CLI_CAPTURES {
                    let _ = self.captured_map_scenes.pop_first();
                }
            }
        }
    }

    pub(super) fn get(&self, key: CliCaptureKey) -> Option<&RenderScene> {
        match key {
            CliCaptureKey::Screen(id) => self.captured_scenes.get(&id),
            CliCaptureKey::Map(id) => self.captured_map_scenes.get(&id),
        }
    }

    /// Computes topological dependency order for all transitive captures referenced by `scene`.
    pub(super) fn replay_order(&self, scene: &RenderScene) -> Vec<CliCaptureKey> {
        let mut visited = BTreeSet::new();
        let mut order = Vec::new();
        self.collect_replay_order(scene, &mut visited, &mut order);
        order
    }

    fn collect_replay_order(
        &self,
        scene: &RenderScene,
        visited: &mut BTreeSet<CliCaptureKey>,
        order: &mut Vec<CliCaptureKey>,
    ) {
        for capture_id in scene.collect_screen_capture_ids() {
            let key = CliCaptureKey::Screen(capture_id);
            if !visited.insert(key) {
                continue;
            }
            if let Some(prev) = self.captured_scenes.get(&capture_id) {
                self.collect_replay_order(prev, visited, order);
                order.push(key);
            }
        }
        for capture_id in scene.collect_map_capture_ids() {
            let key = CliCaptureKey::Map(capture_id);
            if !visited.insert(key) {
                continue;
            }
            if let Some(prev) = self.captured_map_scenes.get(&capture_id) {
                self.collect_replay_order(prev, visited, order);
                order.push(key);
            }
        }
    }
}
