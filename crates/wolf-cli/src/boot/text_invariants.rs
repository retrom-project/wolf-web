use std::collections::BTreeMap;

use wolf_core::host::InputState;
use wolf_core::render_scene::{
    DynamicTextOverlay, DynamicTextRunKind, RenderLayer, RenderScene, TextureRef,
};
use wolf_vfs::WolfVfs;

use super::host::has_suffix_ci;
use super::tracker::{
    aabb_is_completely_offscreen, is_builtin_ui_picture_id, quad_aabb, summarize_text_excerpt,
};

/// Returns `true` if `normalized_path` (with non-empty `bytes`) represents a gameplay-progress
/// save rather than a global settings/options/boot-baseline file.
///
/// Mirrors `wolf-web`'s `WebSaveStore` (`is_progress_save` / `is_settings_basename`) so headless
/// passive-boot verification enforces the exact same contract as the web persistence layer.
pub fn is_progress_save_path(normalized_path: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if wolf_core::save::inspect_variable_patch_only(bytes).unwrap_or(false) {
        return false;
    }
    let normalized = normalized_path.replace('\\', "/").to_ascii_lowercase();
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    if is_settings_basename(base) {
        return false;
    }
    if base == "savedata" || has_suffix_ci(base, ".sav") || has_suffix_ci(base, ".save") {
        return true;
    }
    if let Some(stem) = base.strip_suffix(".dat") {
        if let Some(rest) = stem.strip_prefix("save")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        return stem.starts_with("qsave") || stem.starts_with("quick") || stem.starts_with("auto");
    }
    false
}

fn is_settings_basename(base: &str) -> bool {
    matches!(
        base,
        "common.sav"
            | "common.save"
            | "commondata.sav"
            | "commondata.save"
            | "game.ini"
            | "config.ini"
            | "config.dat"
            | "config.sav"
            | "config.save"
            | "system.dat"
            | "system.sav"
            | "system.save"
            | "systemdata.sav"
            | "systemdata.save"
            | "sys.dat"
            | "sys.sav"
            | "sys.save"
            | "settings.dat"
            | "settings.sav"
            | "settings.save"
            | "options.dat"
            | "options.sav"
            | "options.save"
            | "global.sav"
            | "global.save"
            | "ver.sav"
            | "ver.save"
            | "version.sav"
            | "version.save"
            | "savedata99.sav"
            | "savedata99.save"
    ) || ((base.starts_with("option") || base.starts_with("opption"))
        && (has_suffix_ci(base, ".sav")
            || has_suffix_ci(base, ".save")
            || has_suffix_ci(base, ".dat")))
}

/// Scans rendered visible text for unparsed WOLF control codes:
/// - Leading `@<digits>` speaker/face prefix lines (or whole-line `@-<digits>`)
/// - Raw WOLF backslash markup tags (`\E`, `\f[`, `\c[`, `\v[`, `\s[`, `\cself[`, `\self[`,
///   `\sys[`, `\i[`, `\imgS[`).
pub fn find_raw_control_code_leak(text: &str) -> Option<&'static str> {
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(after_at) = trimmed.strip_prefix('@') {
            if after_at.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                return Some("@<digits>");
            }
            if let Some(neg) = after_at.strip_prefix('-')
                && !neg.is_empty()
                && neg.trim_end().bytes().all(|b| b.is_ascii_digit())
            {
                return Some("@-<digits>");
            }
        }
    }

    if text.contains("\\E") {
        return Some("\\E");
    }
    let lower = text.to_ascii_lowercase();
    for (needle, label) in [
        ("\\cself[", "\\cself["),
        ("\\self[", "\\self["),
        ("\\sys[", "\\sys["),
        ("\\imgs[", "\\imgS["),
        ("\\f[", "\\f["),
        ("\\c[", "\\c["),
        ("\\v[", "\\v["),
        ("\\s[", "\\s["),
        ("\\i[", "\\i["),
    ] {
        // Require a matching closing `]` after the opening `[` so unclosed mid-typewriter
        // prefixes (e.g. `NG魔王` slicing `\c[4]...` into `\c[|` / `\c[4|`) do not false-positive
        // while any actually leaked complete tag (`\c[4]`, `\f[20]`, `\v[10]`) is still flagged.
        let mut rest = lower.as_str();
        while let Some(pos) = rest.find(needle) {
            let after = &rest[pos + needle.len()..];
            if after.contains(']') {
                return Some(label);
            }
            rest = after;
        }
    }
    None
}

/// Scans rendered visible text for Rule 3(b) file-load failure sentinels:
/// - WOLF's native `<NoFile>` (`op=122 0x500` failed read sentinel)
/// - Standalone `"no file"` / `"nofile"` fallback lines (without false-positiving on English prose).
pub fn find_no_file_text_leak(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("<nofile>") {
        return Some("<NoFile>");
    }
    for line in lower.lines() {
        let trimmed = line.trim();
        if trimmed == "no file" || trimmed == "nofile" {
            return Some("no file");
        }
    }
    None
}

fn vfs_icon_exists(vfs: &WolfVfs, path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    if vfs.exists(trimmed) {
        return true;
    }
    !has_suffix_ci(trimmed, ".wolfx") && vfs.exists(&format!("{trimmed}.wolfx"))
}

/// Rule 3(c): Returns `(picture_id, missing_path)` for any visible `DynamicTextOverlay` containing
/// an `InlineImage` run whose asset path does not exist in `vfs`.
pub fn find_missing_inline_icon_paths(scene: &RenderScene, vfs: &WolfVfs) -> Vec<(i32, String)> {
    let mut visible_pics: BTreeMap<(i32, u64), u8> = BTreeMap::new();
    for q in &scene.quads {
        if let TextureRef::DynamicText {
            picture_id,
            revision,
        } = q.texture
        {
            visible_pics
                .entry((picture_id, revision))
                .and_modify(|op| *op = (*op).max(q.opacity))
                .or_insert(q.opacity);
        }
    }

    let mut missing = Vec::new();
    for overlay in &scene.text_overlays {
        if let Some(&opacity) = visible_pics.get(&(overlay.picture_id, overlay.revision))
            && opacity == 0
        {
            continue;
        }
        for run in &overlay.runs {
            if let DynamicTextRunKind::InlineImage { path } = &run.kind {
                let spec = wolf_core::rich_text::parse_inline_image_spec(path);
                if !vfs_icon_exists(vfs, &spec.path) {
                    missing.push((overlay.picture_id, path.clone()));
                }
            }
        }
    }
    missing
}

#[derive(Debug, Clone)]
struct RunInkBox {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    label: String,
}

impl RunInkBox {
    fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
}

struct TextQuadMeta {
    quad_idx: usize,
    aabb: [f32; 4],
    opacity: u8,
    rotation: f32,
}

struct ProjectedOverlay {
    picture_id: i32,
    quad_idx: usize,
    bounds: [f32; 4],
    runs: Vec<RunInkBox>,
}

fn collect_text_quad_meta(scene: &RenderScene) -> BTreeMap<(i32, u64), TextQuadMeta> {
    let mut quad_lookup = BTreeMap::new();
    for (idx, quad) in scene.quads.iter().enumerate() {
        if let TextureRef::DynamicText {
            picture_id,
            revision,
        } = quad.texture
        {
            quad_lookup.insert(
                (picture_id, revision),
                TextQuadMeta {
                    quad_idx: idx,
                    aabb: quad_aabb(quad),
                    opacity: quad.opacity,
                    rotation: quad.rotation,
                },
            );
        }
    }
    quad_lookup
}

fn extract_overlay_canvas_runs(overlay: &DynamicTextOverlay) -> Vec<RunInkBox> {
    let mut canvas_runs = Vec::new();
    for run in &overlay.runs {
        if run.width == 0 || run.height == 0 || run.backbuffer_offset != [0, 0] {
            continue;
        }
        match &run.kind {
            DynamicTextRunKind::Text {
                text,
                outline_width,
                ..
            } => {
                if text.trim().is_empty() {
                    continue;
                }
                let pad = f32::from(*outline_width);
                let x0 = run.x as f32 + pad;
                let y0 = run.y as f32 + pad;
                let x1 = (run.x as f32 + run.width as f32 - pad).max(x0 + 1.0);
                let y1 = (run.y as f32 + run.height as f32 - pad).max(y0 + 1.0);
                canvas_runs.push(RunInkBox {
                    x0,
                    y0,
                    x1,
                    y1,
                    label: summarize_text_excerpt(text),
                });
            }
            DynamicTextRunKind::InlineImage { path } => {
                let x0 = run.x as f32;
                let y0 = run.y as f32;
                let x1 = x0 + run.width as f32;
                let y1 = y0 + run.height as f32;
                canvas_runs.push(RunInkBox {
                    x0,
                    y0,
                    x1,
                    y1,
                    label: format!("[img:{path}]"),
                });
            }
        }
    }
    canvas_runs
}

fn collect_intra_overlay_overlaps(
    picture_id: i32,
    canvas_runs: &[RunInkBox],
    violations: &mut Vec<String>,
) {
    let mut intra_reported = 0usize;
    for i in 0..canvas_runs.len() {
        if intra_reported >= 4 {
            break;
        }
        for j in (i + 1)..canvas_runs.len() {
            let a = &canvas_runs[i];
            let b = &canvas_runs[j];
            let ix = a.x1.min(b.x1) - a.x0.max(b.x0);
            let iy = a.y1.min(b.y1) - a.y0.max(b.y0);
            let min_w = a.width().min(b.width());
            let min_h = a.height().min(b.height());
            if ix >= 4.0 && iy >= 4.0 && iy >= min_h * 0.25 && ix >= min_w * 0.20 {
                // Skip intentional drop-shadow duplicates (identical text shifted <= 3px).
                if a.label == b.label && (a.x0 - b.x0).abs() <= 3.0 && (a.y0 - b.y0).abs() <= 3.0 {
                    continue;
                }
                violations.push(format!(
                    "intra-overlay pic={picture_id} runs ({:?} @[{:.0}..{:.0},{:.0}..{:.0}] vs {:?} @[{:.0}..{:.0},{:.0}..{:.0}]) overlap={:.0}x{:.0}",
                    a.label,
                    a.x0,
                    a.x1,
                    a.y0,
                    a.y1,
                    b.label,
                    b.x0,
                    b.x1,
                    b.y0,
                    b.y1,
                    ix,
                    iy,
                ));
                intra_reported += 1;
                if intra_reported >= 4 {
                    break;
                }
            }
        }
    }
}

fn collect_inter_overlay_overlaps(
    scene: &RenderScene,
    projected: &mut [ProjectedOverlay],
    violations: &mut Vec<String>,
) {
    projected.sort_by_key(|o| o.quad_idx);
    for i in 0..projected.len() {
        for j in (i + 1)..projected.len() {
            let oa = &projected[i];
            let ob = &projected[j];
            if oa.picture_id == ob.picture_id {
                continue;
            }
            // Built-in `op=101`/`op=102` message/choice overlays intentionally render above
            // lower-stage user `MapPicture` title/HUD graphics (even when a game uses a
            // transparent message window). Only flag inter-overlay collisions within the same
            // UI stage (user-vs-user or builtin-vs-builtin, or builtin-vs-UiPicture>=100_000).
            let a_builtin = is_builtin_ui_picture_id(oa.picture_id);
            let b_builtin = is_builtin_ui_picture_id(ob.picture_id);
            if (a_builtin && !b_builtin && ob.picture_id < 100_000)
                || (b_builtin && !a_builtin && oa.picture_id < 100_000)
            {
                continue;
            }
            if oa.bounds[2] <= ob.bounds[0] + 4.0
                || ob.bounds[2] <= oa.bounds[0] + 4.0
                || oa.bounds[3] <= ob.bounds[1] + 4.0
                || ob.bounds[3] <= oa.bounds[1] + 4.0
            {
                continue;
            }
            'pair: for ra in &oa.runs {
                for rb in &ob.runs {
                    let inter_x0 = ra.x0.max(rb.x0);
                    let inter_y0 = ra.y0.max(rb.y0);
                    let inter_x1 = ra.x1.min(rb.x1);
                    let inter_y1 = ra.y1.min(rb.y1);
                    let ix = inter_x1 - inter_x0;
                    let iy = inter_y1 - inter_y0;
                    let min_w = ra.width().min(rb.width());
                    let min_h = ra.height().min(rb.height());
                    if ix < 4.0 || iy < 4.0 || iy < min_h * 0.30 || ix < min_w * 0.25 {
                        continue;
                    }
                    // Skip intentional drop-shadow duplicates across two pictures.
                    if ra.label == rb.label
                        && (ra.x0 - rb.x0).abs() <= 3.0
                        && (ra.y0 - rb.y0).abs() <= 3.0
                    {
                        continue;
                    }
                    // Check if any intervening opaque non-text quad (e.g., modal window skin or
                    // backdrop) covers the overlapping region between oa and ob.
                    let occluded = scene.quads[(oa.quad_idx + 1)..ob.quad_idx].iter().any(|q| {
                        if q.opacity < 180 || matches!(q.texture, TextureRef::DynamicText { .. }) {
                            return false;
                        }
                        let qb = quad_aabb(q);
                        qb[0] <= inter_x0 + 1.0
                            && qb[1] <= inter_y0 + 1.0
                            && qb[2] >= inter_x1 - 1.0
                            && qb[3] >= inter_y1 - 1.0
                    });
                    if occluded {
                        continue;
                    }
                    violations.push(format!(
                        "inter-overlay pic={} ({:?}) vs pic={} ({:?}) @[{:.0}..{:.0},{:.0}..{:.0}] overlap={:.0}x{:.0}",
                        oa.picture_id,
                        ra.label,
                        ob.picture_id,
                        rb.label,
                        inter_x0,
                        inter_x1,
                        inter_y0,
                        inter_y1,
                        ix,
                        iy,
                    ));
                    break 'pair;
                }
            }
        }
    }
}

/// Rule 3(d): Detects overlapping UI `DynamicText` lines/runs both inside a single overlay
/// (e.g., broken `\ay` vertical advancement stacking lines on top of each other) and across
/// distinct un-occluded sibling UI overlays.
pub fn find_overlapping_text_collisions(scene: &RenderScene) -> Vec<String> {
    let vp = scene.viewport;
    let quad_lookup = collect_text_quad_meta(scene);
    let mut projected: Vec<ProjectedOverlay> = Vec::new();
    let mut violations: Vec<String> = Vec::new();

    for overlay in &scene.text_overlays {
        if overlay.runs.is_empty() {
            continue;
        }
        let Some(meta) = quad_lookup.get(&(overlay.picture_id, overlay.revision)) else {
            continue;
        };
        let qaabb = meta.aabb;
        if meta.opacity == 0
            || meta.rotation.abs() > 0.01
            || aabb_is_completely_offscreen(qaabb, vp)
        {
            continue;
        }
        let qw = qaabb[2] - qaabb[0];
        let qh = qaabb[3] - qaabb[1];
        if qw <= 1.0 || qh <= 1.0 {
            continue;
        }
        let cw = if overlay.canvas_size[0] > 0 {
            overlay.canvas_size[0] as f32
        } else {
            qw
        };
        let ch = if overlay.canvas_size[1] > 0 {
            overlay.canvas_size[1] as f32
        } else {
            qh
        };
        let sx = qw / cw;
        let sy = qh / ch;

        // Extract non-whitespace ink boxes in canvas space (insetting by outline width so
        // adjacent outline strokes do not trigger false positives).
        let canvas_runs = extract_overlay_canvas_runs(overlay);
        // Pass 1: Intra-overlay run-to-run overlap (directly catches `\ay` / line-height stacking).
        collect_intra_overlay_overlaps(overlay.picture_id, &canvas_runs, &mut violations);

        // Project runs into viewport space for Pass 2 (inter-overlay collision check).
        let vp_runs: Vec<RunInkBox> = canvas_runs
            .into_iter()
            .map(|r| RunInkBox {
                x0: qaabb[0] + r.x0 * sx,
                y0: qaabb[1] + r.y0 * sy,
                x1: qaabb[0] + r.x1 * sx,
                y1: qaabb[1] + r.y1 * sy,
                label: r.label,
            })
            .collect();
        if !vp_runs.is_empty() {
            projected.push(ProjectedOverlay {
                picture_id: overlay.picture_id,
                quad_idx: meta.quad_idx,
                bounds: qaabb,
                runs: vp_runs,
            });
        }
    }

    // Pass 2: Inter-overlay sibling UI text overlap (ignoring overlays occluded by an intervening
    // opaque panel/window quad).
    collect_inter_overlay_overlaps(scene, &mut projected, &mut violations);
    violations
}

/// Returns `true` if `scene` emits any visible map backdrop (tiles, parallax, background picture,
/// or a picture covering at least 20% of the viewport area).
pub fn has_map_backdrop_quads(scene: &RenderScene) -> bool {
    let vp_area = (scene.viewport[0] as f32) * (scene.viewport[1] as f32);
    for quad in &scene.quads {
        if quad.opacity == 0 {
            continue;
        }
        match quad.layer {
            RenderLayer::MapParallax
            | RenderLayer::MapTilePriority0
            | RenderLayer::MapTilePriority2
            | RenderLayer::BackgroundPicture(_) => return true,
            RenderLayer::MapFloorPicture(_)
            | RenderLayer::MapAttachedPicture(_)
            | RenderLayer::MapPicture(_)
            | RenderLayer::UiPicture(_)
                if vp_area > 0.0 =>
            {
                let b = quad_aabb(quad);
                let area = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
                if area >= vp_area * 0.20 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Generic zero-hardcoding auto-advance input driver for `--enter-gameplay` (Permanent Audit Rule 3).
///
/// Waits for boot/title settle, then periodically taps Confirm (`DIK_Z` / `DIK_RETURN` + logical
/// Confirm) to advance title screens and opening dialogue into real Map 1 gameplay, stopping once
/// free map gameplay is reached.
#[derive(Debug, Clone)]
pub struct EnterGameplayDriver {
    initial_map_id: Option<u32>,
    map_changed: bool,
    free_ticks_after_map_change: u64,
    settled_in_gameplay: bool,
}

impl EnterGameplayDriver {
    pub fn new(initial_map_id: Option<u32>) -> Self {
        Self {
            initial_map_id,
            map_changed: false,
            free_ticks_after_map_change: 0,
            settled_in_gameplay: false,
        }
    }

    pub fn map_changed(&self) -> bool {
        self.map_changed
    }

    pub fn next_input(
        &mut self,
        tick: u64,
        total_ticks: u64,
        cur_map_id: Option<u32>,
        main_active: bool,
        has_prompt: bool,
        trans_blocks: bool,
    ) -> InputState {
        if cur_map_id.is_some()
            && self.initial_map_id.is_some()
            && cur_map_id != self.initial_map_id
        {
            self.map_changed = true;
        }

        if self.map_changed {
            if !main_active && !has_prompt && !trans_blocks {
                self.free_ticks_after_map_change += 1;
                if self.free_ticks_after_map_change >= 20 {
                    self.settled_in_gameplay = true;
                }
            } else {
                self.free_ticks_after_map_change = 0;
            }
        }

        // Once settled in free Map 1 gameplay (or during initial/final settle windows), release inputs.
        if self.settled_in_gameplay {
            return InputState::default();
        }
        if tick < 45 {
            return InputState::default();
        }
        if total_ticks >= 120 && tick >= total_ticks.saturating_sub(45) && !has_prompt {
            return InputState::default();
        }

        let phase = tick - 45;
        // Phase 1 (`tick < 450`, or after map change, or when an active 101/102 prompt is open):
        // periodically pulse Confirm to select cursor-0 "New Game" and advance opening dialogue.
        if self.map_changed || has_prompt || tick < 450 {
            let pulse_idx = phase / 24;
            if phase % 24 < 2 {
                return Self::confirm_input(pulse_idx);
            }
            return InputState::default();
        }

        // Phase 2 (`tick >= 450` and still on `initial_map_id` with no active built-in prompt):
        // generically handles title screens whose default cursor index 0 is "Continue" / "Load"
        // (either a no-op on empty saves or opening a Load submenu) or 2D grid title menus:
        // Cancel -> move Down (even cycles) or Right (odd cycles) -> pulse Confirm.
        let rescue = tick - 450;
        let cycle = rescue / 240;
        let offset = rescue % 240;
        if offset < 2 {
            // Cancel (DIK_X = 45, logical Cancel bit 0x02) to exit any Load submenu.
            let mut input = InputState::default();
            input.set_key(45, true);
            input.logical.buttons |= 0x02;
            input.logical.repeat_enabled = 0x03;
            input
        } else if (24..26).contains(&offset) {
            let mut input = InputState::default();
            if cycle.is_multiple_of(2) {
                // Down (DIK_DOWN = 208 -> selector 4 = directions[3] = 2)
                input.set_key(208, true);
                input.logical.directions = [2, 2, 0, 2, 0, 0, 2, 0];
            } else {
                // Right (DIK_RIGHT = 205 -> selector 6 = directions[5] = 6)
                input.set_key(205, true);
                input.logical.directions = [6, 6, 0, 0, 0, 6, 0, 6];
            }
            input.logical.repeat_enabled = 0x03;
            input
        } else if offset >= 48 && (offset - 48) % 24 < 2 {
            Self::confirm_input((offset - 48) / 24 + cycle)
        } else {
            InputState::default()
        }
    }

    fn confirm_input(pulse_idx: u64) -> InputState {
        let mut input = InputState::default();
        // Alternate Z (44) and Return (28) while setting logical Confirm bit 0x01 so games
        // polling logical Confirm or raw DirectInput keys all advance cleanly.
        let dik = if pulse_idx.is_multiple_of(2) { 44 } else { 28 };
        input.set_key(dik, true);
        input.logical.buttons |= 0x01;
        input.logical.repeat_enabled = 0x03;
        input
    }
}
