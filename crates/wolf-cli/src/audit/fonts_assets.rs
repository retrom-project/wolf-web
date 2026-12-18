use std::collections::{BTreeMap, BTreeSet};

use wolf_data::{Database, RawCommand, Span, TextEncoding, WolfString};
use wolf_media::{FontBank, FontId, FontSelector};
use wolf_vfs::WolfVfs;

use super::rich_text::{for_each_inline_img_arg, strip_inline_image_tag_for_reachability};
use super::save_targets::has_suffix_ci;
use super::tables::strip_150_cut_prefix;
use super::types::{
    AssetReachabilityAudit, AssetReachabilityIssue, FontAuditSummary, FontMetricsAuditEntry,
};

/// Representative ASCII + CJK glyphs audited for vertical metrics & top clipping (Rule 1).
const FONT_AUDIT_SAMPLE_CHARS: &[char] = &[
    'A', 'E', 'H', 'M', 'W', '0', '8', 'g', 'j', 'p', 'y', 'あ', 'ア', '漢', '字', '開', '始',
    '永', '遊', '戲', '！',
];
const FONT_AUDIT_SIZES: &[u32] = &[16, 20, 32];

fn is_vfs_font_path(path: &str) -> bool {
    has_suffix_ci(path, ".ttf")
        || has_suffix_ci(path, ".otf")
        || has_suffix_ci(path, ".ttc")
        || has_suffix_ci(path, ".ttf.wolfx")
        || has_suffix_ci(path, ".otf.wolfx")
        || has_suffix_ci(path, ".ttc.wolfx")
}

/// Audits all `.ttf`/`.otf`/`.ttc`/`.wolfx` font faces inside `vfs` for vertical metrics integrity
/// (Permanent Audit Rule 1: `y_max <= ascender` no top clipping + balanced top/bottom padding).
pub fn audit_vfs_fonts(summary: &mut FontAuditSummary, game_label: &str, vfs: &WolfVfs) {
    for entry in vfs.entries() {
        if !is_vfs_font_path(&entry.path) {
            continue;
        }
        summary.font_files_scanned += 1;
        let bytes = match vfs.read_wolfx(&entry.path, &[]) {
            Ok(b) => b,
            Err(err) => {
                summary.load_errors.push(format!(
                    "{game_label}:{}: read/decrypt failed: {err}",
                    entry.path
                ));
                continue;
            }
        };
        audit_font_bytes(summary, game_label, &entry.path, bytes);
    }
}

struct FontSizeSample {
    ascent: f32,
    descent: f32,
    cell_height: u32,
    baseline_y: i32,
    min_y: i32,
    worst_ch: Option<char>,
    bot_ovf: i32,
    tested: usize,
}

fn sample_font_size(
    bank: &mut FontBank,
    selector: FontSelector,
    size_px: u32,
) -> Option<FontSizeSample> {
    let metrics = bank.measure_text("A", selector, size_px, 0.0).ok()?;
    let baseline_y = metrics.ascent.round() as i32;
    let logical_h = (metrics.ascent - metrics.descent)
        .round()
        .max(size_px as f32)
        .max(1.0) as i32;

    // Capture `.notdef` signature using U+FFFE so absent glyphs (e.g. CJK in a Latin-only
    // font) are never confused with supported glyphs.
    let notdef = bank.rasterize_glyph('\u{FFFE}', selector, size_px).ok();

    let mut min_y = i32::MAX;
    let mut worst_ch: Option<char> = None;
    let mut bot_ovf = 0i32;
    let mut tested = 0usize;

    for &ch in FONT_AUDIT_SAMPLE_CHARS {
        let Ok(glyph) = bank.rasterize_glyph(ch, selector, size_px) else {
            continue;
        };
        if glyph.width == 0 || glyph.height == 0 {
            continue;
        }
        if let Some(ref nd) = notdef
            && nd.width == glyph.width
            && nd.height == glyph.height
            && nd.left == glyph.left
            && nd.top == glyph.top
            && nd.coverage == glyph.coverage
        {
            continue;
        }
        tested += 1;
        let glyph_top_y = baseline_y.saturating_add(glyph.top);
        let glyph_bot_y = glyph_top_y.saturating_add(glyph.height as i32);
        if glyph_top_y < min_y {
            min_y = glyph_top_y;
            worst_ch = Some(ch);
        }
        let ovf = glyph_bot_y.saturating_sub(logical_h).max(0);
        if ovf > bot_ovf {
            bot_ovf = ovf;
        }
    }

    Some(FontSizeSample {
        ascent: metrics.ascent,
        descent: metrics.descent,
        cell_height: metrics.cell_height,
        baseline_y,
        min_y,
        worst_ch,
        bot_ovf,
        tested,
    })
}

fn audit_font_face(
    summary: &mut FontAuditSummary,
    bank: &mut FontBank,
    game_label: &str,
    path: &str,
    face_index: usize,
    id: FontId,
) {
    summary.faces_scanned += 1;
    let families = bank.family_names(id).to_vec();
    let selector = FontSelector::Id(id);

    let mut worst_min_y = i32::MAX;
    let mut worst_top_char: Option<String> = None;
    let mut worst_bottom_overflow = 0i32;
    let mut worst_size_px = 20u32;
    let mut ref_ascent = 0.0f32;
    let mut ref_descent = 0.0f32;
    let mut ref_cell_height = 0u32;
    let mut sample_chars_tested = 0usize;
    let mut clipped_issues = Vec::new();
    let mut balance_issues = Vec::new();

    for &size_px in FONT_AUDIT_SIZES {
        let Some(sample) = sample_font_size(bank, selector, size_px) else {
            continue;
        };
        if size_px == 20 || ref_cell_height == 0 {
            ref_ascent = sample.ascent;
            ref_descent = sample.descent;
            ref_cell_height = sample.cell_height;
        }
        if size_px == 20 {
            sample_chars_tested += sample.tested;
        }
        if sample.min_y < worst_min_y {
            worst_min_y = sample.min_y;
            worst_top_char = sample.worst_ch.map(|c| c.to_string());
            worst_size_px = size_px;
        }
        if sample.bot_ovf > worst_bottom_overflow {
            worst_bottom_overflow = sample.bot_ovf;
        }

        // Allow 1px subpixel anti-aliasing floor tolerance (`min_y == -1`), flag `<= -2` as
        // genuine top clipping (`y_max > ascender`).
        if sample.min_y <= -2 {
            clipped_issues.push(format!(
                "@{size_px}px top_clip min_y={} (char={:?}, baseline_y={})",
                sample.min_y, sample.worst_ch, sample.baseline_y
            ));
        }
    }

    if worst_min_y == i32::MAX {
        worst_min_y = 0;
    }
    let total_h = ref_ascent - ref_descent;
    let ascent_ratio = if total_h > 0.0 {
        ref_ascent / total_h
    } else {
        0.0
    };
    if ref_ascent <= 0.0 || total_h <= 0.0 {
        clipped_issues.push(format!(
            "invalid vertical metrics ascent={ref_ascent:.2} descent={ref_descent:.2}"
        ));
    } else {
        if !(0.50..=0.98).contains(&ascent_ratio) {
            balance_issues.push(format!(
                "imbalanced ascent_ratio={ascent_ratio:.2} (expected 0.50..=0.98)"
            ));
        }
        if !(20.0 * 0.70..=20.0 * 1.60).contains(&total_h) {
            balance_issues.push(format!(
                "unusual vertical span @20px total_h={total_h:.2} (cell={ref_cell_height})"
            ));
        }
        if worst_bottom_overflow > 6 {
            balance_issues.push(format!(
                "descender overflow max_bottom_overflow={worst_bottom_overflow}px"
            ));
        }
    }

    if !clipped_issues.is_empty() {
        let mut issues = clipped_issues;
        issues.extend(balance_issues);
        summary.clipped_faces.push(FontMetricsAuditEntry {
            game: game_label.to_owned(),
            path: path.to_owned(),
            face_index,
            family_names: families,
            size_px: worst_size_px,
            ascent: ref_ascent,
            descent: ref_descent,
            cell_height: ref_cell_height,
            sample_chars_tested,
            min_glyph_y: worst_min_y,
            max_bottom_overflow: worst_bottom_overflow,
            worst_top_char,
            ascent_ratio,
            issues,
        });
    } else if !balance_issues.is_empty() {
        summary.unbalanced_faces.push(FontMetricsAuditEntry {
            game: game_label.to_owned(),
            path: path.to_owned(),
            face_index,
            family_names: families,
            size_px: 20,
            ascent: ref_ascent,
            descent: ref_descent,
            cell_height: ref_cell_height,
            sample_chars_tested,
            min_glyph_y: worst_min_y,
            max_bottom_overflow: worst_bottom_overflow,
            worst_top_char,
            ascent_ratio,
            issues: balance_issues,
        });
    } else {
        summary.healthy_faces += 1;
    }
}

/// Audits a single raw font file blob (`.ttf`/`.otf`/`.ttc`) across all contained faces.
pub fn audit_font_bytes(
    summary: &mut FontAuditSummary,
    game_label: &str,
    path: &str,
    bytes: Vec<u8>,
) {
    let mut bank = FontBank::new();
    let ids = match bank.register_font_bytes(bytes) {
        Ok(ids) => ids,
        Err(err) => {
            summary
                .load_errors
                .push(format!("{game_label}:{path}: font register failed: {err}"));
            return;
        }
    };

    for (face_index, id) in ids.into_iter().enumerate() {
        audit_font_face(summary, &mut bank, game_label, path, face_index, id);
    }
}

/// Checks whether a normalized WOLF asset path (or its `.wolfx` encrypted counterpart) exists in VFS.
fn vfs_asset_exists(vfs: &WolfVfs, raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return true;
    }
    let norm = trimmed.replace('\\', "/");
    let norm = norm.trim_start_matches("./").trim_start_matches('/');
    if norm.is_empty() {
        return true;
    }
    if vfs.exists(norm) {
        return true;
    }
    if !has_suffix_ci(norm, ".wolfx") && vfs.exists(&format!("{norm}.wolfx")) {
        return true;
    }
    false
}

/// Parses `BasicData/EncodedIconList.*` if present in `vfs`, returning `icon_id -> BasicData/<file>`.
fn load_encoded_icon_list(vfs: &WolfVfs, encoding: TextEncoding) -> BTreeMap<u32, String> {
    let mut map = BTreeMap::new();
    let list_entry = vfs.entries().into_iter().find(|e| {
        let lower = e.path.replace('\\', "/").to_ascii_lowercase();
        let stripped = lower.strip_prefix("data/").unwrap_or(&lower);
        stripped.starts_with("basicdata/encodediconlist")
    });
    let Some(entry) = list_entry else {
        return map;
    };
    let Ok(bytes) = vfs.read_basic_data_auto(&entry.path) else {
        return map;
    };
    let text = decode_text_lossy(&bytes, encoding);
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() {
            continue;
        }
        let norm = line.replace('\\', "/");
        let base = norm.rsplit('/').next().unwrap_or(&norm);
        // Native WOLF Game.exe (`0x41B912`): `icon<digits>.*` -> atoi(name[4..])
        let lower_base = base.to_ascii_lowercase();
        let Some(rest) = lower_base.strip_prefix("icon") else {
            continue;
        };
        let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            continue;
        }
        let Ok(icon_id) = rest[..digit_len].parse::<u32>() else {
            continue;
        };
        let path = if norm.contains('/') {
            norm
        } else {
            format!("BasicData/{norm}")
        };
        map.entry(icon_id).or_insert(path);
    }
    map
}

fn decode_text_lossy(bytes: &[u8], encoding: TextEncoding) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    WolfString::from_raw(bytes.to_vec(), Span::new(0, bytes.len()), encoding, false).text
}

pub(super) struct AssetAuditContext<'a> {
    game_label: &'a str,
    vfs: &'a WolfVfs,
    encoded_icons: BTreeMap<u32, String>,
    /// `true` when the game ships any `BasicData/icon*` file or `EncodedIconList.*` entry.
    /// Games with zero icon assets in `BasicData/` often retain unused default WOLF BasicSystem
    /// RPG item templates (`UserDB[2..=4]`) referencing `\i[N]`.
    has_any_icon_assets: bool,
    seen_tilesets: BTreeSet<String>,
    seen_parallaxes: BTreeSet<String>,
    seen_icons: BTreeSet<u32>,
    seen_inline_images: BTreeSet<String>,
    seen_static_files: BTreeSet<String>,
    /// SystemDB type 11 transition mask image paths indexed by row (`op=160 kind >= 0`, `#67`).
    transition_mask_paths: BTreeMap<usize, String>,
    /// Whether `SysDataBase` has been loaded into [`Self::transition_mask_paths`].
    has_sysdb_transition_masks: bool,
}

impl<'a> AssetAuditContext<'a> {
    pub(super) fn new(game_label: &'a str, vfs: &'a WolfVfs, encoding: TextEncoding) -> Self {
        let encoded_icons = load_encoded_icon_list(vfs, encoding);
        let has_any_icon_assets = !encoded_icons.is_empty()
            || vfs.entries().iter().any(|e| {
                let lower = e.path.replace('\\', "/").to_ascii_lowercase();
                let stripped = lower.strip_prefix("data/").unwrap_or(&lower);
                stripped.starts_with("basicdata/icon")
            });
        Self {
            game_label,
            vfs,
            encoded_icons,
            has_any_icon_assets,
            seen_tilesets: BTreeSet::new(),
            seen_parallaxes: BTreeSet::new(),
            seen_icons: BTreeSet::new(),
            seen_inline_images: BTreeSet::new(),
            seen_static_files: BTreeSet::new(),
            transition_mask_paths: BTreeMap::new(),
            has_sysdb_transition_masks: false,
        }
    }

    /// Indexes `SysDataBase` type 11 transition mask paths (`row -> field 0`) so `op=160` commands
    /// with `kind >= 0` can be audited for missing/unresolved mask entries (`#67`).
    pub(super) fn load_sysdb_transition_masks(&mut self, sys_db: &Database) {
        self.has_sysdb_transition_masks = true;
        self.transition_mask_paths.clear();
        let Some(mask_type) = sys_db.types.get(11) else {
            return;
        };
        for (row_idx, row) in mask_type.rows.iter().enumerate() {
            if let Some(path) = row
                .strings
                .first()
                .map(|s| s.text.trim())
                .filter(|s| !s.is_empty())
            {
                self.transition_mask_paths.insert(row_idx, path.to_owned());
            }
        }
    }

    pub(super) fn verify_encoded_icon_list(&mut self, audit: &mut AssetReachabilityAudit) {
        for (&icon_id, path) in &self.encoded_icons {
            let check_path = strip_inline_image_tag_for_reachability(path).unwrap_or(path);
            audit.inline_icon_refs_checked += 1;
            if !vfs_asset_exists(self.vfs, check_path) {
                audit.missing_inline_icons.push(AssetReachabilityIssue {
                    game: self.game_label.to_owned(),
                    category: "encoded_icon_list".to_owned(),
                    asset_path: path.clone(),
                    source: format!("BasicData/EncodedIconList (icon_id={icon_id})"),
                });
            }
        }
    }

    pub(super) fn check_tileset_image(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        raw_path: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = trimmed.replace('\\', "/").to_ascii_lowercase();
        if !self.seen_tilesets.insert(key) {
            return;
        }
        audit.tileset_refs_checked += 1;
        let exists = vfs_asset_exists(self.vfs, trimmed)
            || (!trimmed.contains('/')
                && !trimmed.contains('\\')
                && vfs_asset_exists(self.vfs, &format!("MapChip/{trimmed}")));
        if !exists {
            audit.missing_tilesets.push(AssetReachabilityIssue {
                game: self.game_label.to_owned(),
                category: "tileset".to_owned(),
                asset_path: trimmed.to_owned(),
                source: source_fn(),
            });
        }
    }

    pub(super) fn audit_sysdb_parallax(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        sys_db: &Database,
    ) {
        let Some(map_type) = sys_db.types.first() else {
            return;
        };
        let bg_type = sys_db.types.get(13);

        for (map_id, row) in map_type.rows.iter().enumerate() {
            let map_file = row.strings.first().map_or("", |s| s.text.trim());
            if map_file.is_empty() || !vfs_asset_exists(self.vfs, map_file) {
                continue;
            }
            let bg_id = row.integers.get(3).copied().unwrap_or(-1);
            let bg_path: Option<String> = if bg_id == -3 {
                row.strings
                    .get(3)
                    .and_then(|s| s.text.lines().next())
                    .map(|l| l.trim().to_owned())
                    .filter(|l| !l.is_empty())
            } else if bg_id >= 0 {
                bg_type
                    .and_then(|t| t.rows.get(bg_id as usize))
                    .and_then(|r| r.strings.first())
                    .map(|s| s.text.trim().to_owned())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            let Some(path) = bg_path else {
                continue;
            };
            let key = path.replace('\\', "/").to_ascii_lowercase();
            if !self.seen_parallaxes.insert(key) {
                continue;
            }
            audit.parallax_refs_checked += 1;
            let exists = vfs_asset_exists(self.vfs, &path)
                || (!path.contains('/')
                    && !path.contains('\\')
                    && vfs_asset_exists(self.vfs, &format!("Picture/{path}")));
            if !exists {
                audit.missing_parallaxes.push(AssetReachabilityIssue {
                    game: self.game_label.to_owned(),
                    category: "parallax".to_owned(),
                    asset_path: path,
                    source: format!("SysDB[0] map#{map_id} ({map_file}) bg_id={bg_id}"),
                });
            }
        }
    }

    fn check_inline_icon_id(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        icon_id: u32,
        source_fn: impl FnOnce() -> String,
    ) {
        if !self.seen_icons.insert(icon_id) {
            return;
        }
        audit.inline_icon_refs_checked += 1;
        if let Some(mapped) = self.encoded_icons.get(&icon_id) {
            let check_path = strip_inline_image_tag_for_reachability(mapped).unwrap_or(mapped);
            if vfs_asset_exists(self.vfs, check_path) {
                return;
            }
        }
        let candidates = [
            format!("BasicData/icon{icon_id}.png"),
            format!("BasicData/icon{icon_id:03}.png"),
            format!("BasicData/icon{icon_id:04}.png"),
            format!("BasicData/icon{icon_id}.bmp"),
            format!("BasicData/icon{icon_id:03}.bmp"),
        ];
        if candidates.iter().any(|c| vfs_asset_exists(self.vfs, c)) {
            return;
        }
        audit.missing_inline_icons.push(AssetReachabilityIssue {
            game: self.game_label.to_owned(),
            category: "inline_icon".to_owned(),
            asset_path: format!("\\i[{icon_id}]"),
            source: source_fn(),
        });
    }

    fn check_inline_image_path(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        raw_arg: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let Some(stripped) = strip_inline_image_tag_for_reachability(raw_arg) else {
            return;
        };
        if stripped.is_empty()
            || stripped.starts_with('<')
            || stripped.contains('\n')
            || stripped.contains('\r')
            || contains_wolf_var_escape(stripped)
        {
            return;
        }
        let norm = stripped.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        if lower.starts_with("save/") || lower.starts_with("data/save/") || !lower.contains('.') {
            return;
        }
        if !self.seen_inline_images.insert(lower) {
            return;
        }
        audit.inline_icon_refs_checked += 1;
        if !vfs_asset_exists(self.vfs, &norm) {
            audit.missing_inline_icons.push(AssetReachabilityIssue {
                game: self.game_label.to_owned(),
                category: "inline_image".to_owned(),
                asset_path: norm,
                source: source_fn(),
            });
        }
    }

    fn scan_text_for_static_icons(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        text: &str,
        source: &str,
        check_icon_ids: bool,
    ) {
        if check_icon_ids {
            let bytes = text.as_bytes();
            let mut i = 0;
            while i + 3 < bytes.len() {
                if bytes[i] == b'\\' {
                    if bytes[i + 1] == b'\\' {
                        i += 2;
                        continue;
                    }
                    let icon_prefix =
                        if (bytes[i + 1] == b'i' || bytes[i + 1] == b'I') && bytes[i + 2] == b'[' {
                            Some((3usize, "\\i"))
                        } else if i + 4 < bytes.len()
                            && (bytes[i + 1] == b'i' || bytes[i + 1] == b'I')
                            && bytes[i + 2] == b'S'
                            && bytes[i + 3] == b'['
                        {
                            Some((4usize, "\\iS"))
                        } else {
                            None
                        };
                    if let Some((plen, label)) = icon_prefix {
                        let start = i + plen;
                        if let Some(rel_end) = text[start..].find(']') {
                            let inner = text[start..start + rel_end].trim();
                            if !inner.is_empty()
                                && inner.bytes().all(|b| b.is_ascii_digit())
                                && let Ok(icon_id) = inner.parse::<u32>()
                            {
                                self.check_inline_icon_id(audit, icon_id, || {
                                    format!("{source}:{label}[{icon_id}]")
                                });
                            }
                            i = start + rel_end + 1;
                            continue;
                        }
                    }
                }
                i += 1;
            }
        }
        if text.contains("\\img[") || text.contains("\\imgS[") {
            for_each_inline_img_arg(text, |arg| {
                self.check_inline_image_path(audit, arg, || format!("{source}:\\img[{arg}]"));
            });
        }
    }

    pub(super) fn scan_database_inline_icons(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        kind: &str,
        db: &Database,
    ) {
        // Gate DB-table `\i[N]`/`\iS[N]` checks on `has_any_icon_assets` (games without any
        // `BasicData/icon*` often retain unused WOLF BasicSystem RPG template rows); explicit
        // `\img[...]` / `\imgS[...]` paths are always checked with `<CUT>`/`<DIV>`/`<ANIME>` stripped.
        let check_icon_ids = self.has_any_icon_assets;
        for (ti, ty) in db.types.iter().enumerate() {
            for (ri, row) in ty.rows.iter().enumerate() {
                for (si, s) in row.strings.iter().enumerate() {
                    let has_icon = check_icon_ids
                        && (s.text.contains("\\i[")
                            || s.text.contains("\\I[")
                            || s.text.contains("\\iS[")
                            || s.text.contains("\\IS["));
                    let has_img = s.text.contains("\\img[") || s.text.contains("\\imgS[");
                    if has_icon || has_img {
                        let src = format!("{kind}[{ti}][{ri}].s{si}");
                        self.scan_text_for_static_icons(audit, &s.text, &src, check_icon_ids);
                    }
                }
            }
        }
    }

    fn check_static_file(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        category: &str,
        raw_path: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let trimmed = raw_path.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('<')
            || trimmed.contains('\n')
            || trimmed.contains('\r')
            || trimmed.contains('\\')
        {
            return;
        }
        let norm = trimmed.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        // Skip runtime-generated Save/ files and bare strings without file extensions.
        if lower.starts_with("save/") || lower.starts_with("data/save/") || !lower.contains('.') {
            return;
        }
        let key = format!("{category}:{lower}");
        if !self.seen_static_files.insert(key) {
            return;
        }
        audit.static_file_refs_checked += 1;
        if !vfs_asset_exists(self.vfs, &norm) {
            audit.missing_static_files.push(AssetReachabilityIssue {
                game: self.game_label.to_owned(),
                category: category.to_owned(),
                asset_path: trimmed.to_owned(),
                source: source_fn(),
            });
        }
    }

    pub(super) fn audit_command_assets(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        loc_prefix: &str,
        ci: usize,
        cmd: &RawCommand,
    ) {
        let op = cmd.opcode;
        // Scan static literal `\i[N]`/`\iS[N]` and `\img[...]`/`\imgS[...]` (with `<CUT>`/`<DIV>`/`<ANIME>` stripped).
        if matches!(op, 101 | 102 | 122 | 150) {
            let src = format!("{loc_prefix}[{ci}](op={op})");
            for s in &cmd.strings {
                if s.text.contains("\\i[")
                    || s.text.contains("\\I[")
                    || s.text.contains("\\iS[")
                    || s.text.contains("\\IS[")
                    || s.text.contains("\\img[")
                    || s.text.contains("\\imgS[")
                {
                    self.scan_text_for_static_icons(audit, &s.text, &src, true);
                }
            }
        }

        // Static file references:
        // - op=150: Show Picture (operation == 0) from File (variant == 0) or Window skin (variant == 3)
        // - op=122: Read File into String (flags & 0x0F00 == 0x0500, excluding <<GET_FILE_EXIST>> probes)
        // - op=290: Screen Mask from Image (mode 5 or 6)
        match op {
            150 => {
                let flags = cmd.args.first().copied().unwrap_or(0) as u32;
                let operation = flags & 0x0F;
                let variant = (flags >> 4) & 0x0F;
                if operation == 0
                    && matches!(variant, 0 | 3)
                    && let Some(s) = cmd.strings.first()
                {
                    let raw = s.text.trim();
                    let path_candidate = strip_150_cut_prefix(raw).unwrap_or(raw).trim();
                    // Note: Windows relative paths in WOLF may use backslashes as path separators
                    // (`Picture\foo.png`) vs WOLF escapes (`\s[0]`, `\cself[0]`). Only skip when
                    // the string contains a WOLF variable/text escape pattern (`\...[`).
                    if !contains_wolf_var_escape(path_candidate) {
                        self.check_static_path_allow_backslash(
                            audit,
                            "picture_150",
                            path_candidate,
                            || format!("{loc_prefix}[{ci}]:op=150"),
                        );
                    }
                }
            }
            122 => {
                let flags = cmd.args.get(1).copied().unwrap_or(0) as u32;
                // Only plain file-read `0x0500` (`(flags & 0xF0F00) == 0x0500`) reads a path;
                // `0x40500` (`flags & 0xF0000 == 0x40000`) is regex capture-group extraction!
                if (flags & 0xF0F00) == 0x0500
                    && let Some(s) = cmd.strings.first()
                {
                    let raw = s.text.trim();
                    if !raw.starts_with("<<") && !contains_wolf_var_escape(raw) {
                        self.check_static_path_allow_backslash(audit, "file_read_122", raw, || {
                            format!("{loc_prefix}[{ci}]:op=122(0x500)")
                        });
                    }
                }
            }
            160 => {
                // Static `op=160` (`SetTransition`) mask reachability (`#67`): when `kind >= 0`
                // references a literal SystemDB type 11 row, verify both that the row has a
                // non-empty path and that the referenced mask image exists in VFS.
                if self.has_sysdb_transition_masks
                    && let Some(&kind) = cmd.args.first()
                    && (0..1_000_000).contains(&kind)
                {
                    let row = kind as usize;
                    if let Some(mask_path) = self.transition_mask_paths.get(&row).cloned() {
                        if !contains_wolf_var_escape(&mask_path) {
                            self.check_static_path_allow_backslash(
                                audit,
                                "transition_mask_160",
                                &mask_path,
                                || format!("{loc_prefix}[{ci}]:op=160(kind={kind})"),
                            );
                        }
                    } else {
                        let key = format!("transition_mask_160:unresolved_row_{row}");
                        if self.seen_static_files.insert(key) {
                            audit.static_file_refs_checked += 1;
                            audit.missing_static_files.push(AssetReachabilityIssue {
                                game: self.game_label.to_owned(),
                                category: "transition_mask_160".to_owned(),
                                asset_path: format!("SysDB[11][{row}][0] (unresolved)"),
                                source: format!("{loc_prefix}[{ci}]:op=160(kind={kind})"),
                            });
                        }
                    }
                }
            }
            290 => {
                let flags = cmd.args.first().copied().unwrap_or(0) as u32;
                let mode = (flags >> 4) & 0xFF;
                if matches!(mode, 5 | 6)
                    && let Some(s) = cmd.strings.first()
                {
                    let raw = s.text.trim();
                    if !contains_wolf_var_escape(raw) {
                        self.check_static_path_allow_backslash(
                            audit,
                            "screen_mask_290",
                            raw,
                            || format!("{loc_prefix}[{ci}]:op=290"),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn check_static_path_allow_backslash(
        &mut self,
        audit: &mut AssetReachabilityAudit,
        category: &str,
        raw_path: &str,
        source_fn: impl FnOnce() -> String,
    ) {
        let norm = raw_path.trim().replace('\\', "/");
        self.check_static_file(audit, category, &norm, source_fn);
    }
}

pub(super) fn contains_wolf_var_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_alphanumeric() && j - i <= 8 {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'[' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Fast header-only dimension probe for PNG, BMP, and GIF files (`None` for other formats).
fn probe_header_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((w, h));
    }
    if bytes.len() >= 26 && bytes.starts_with(b"BM") {
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
        return Some((w, h));
    }
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        return Some((w, h));
    }
    None
}

/// Static scan for `CharaChip/*` sprites smaller than the game's configured actor atlas
/// (`width < columns || height < 4`), which native DXLib skips as a 0-pixel `DrawRectGraph`.
pub(super) fn audit_sub_atlas_charachips(
    report: &mut super::report::AuditReport,
    game_label: &str,
    vfs: &WolfVfs,
    actor_directions: u8,
    actor_patterns: u8,
) {
    let patterns = u32::from(actor_patterns.max(1));
    let columns = if actor_directions == 8 {
        patterns.saturating_mul(2)
    } else {
        patterns
    };
    let rows = 4u32;
    for entry in vfs.entries() {
        let norm = entry.path.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        let in_charachip = lower.starts_with("charachip/") || lower.starts_with("data/charachip/");
        let is_img = std::path::Path::new(&norm)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("png")
                    || ext.eq_ignore_ascii_case("bmp")
                    || ext.eq_ignore_ascii_case("gif")
            });
        if !in_charachip || !is_img {
            continue;
        }
        let Ok(bytes) = vfs.read_bytes(&entry.path) else {
            continue;
        };
        let Some((w, h)) = probe_header_dimensions(&bytes) else {
            continue;
        };
        if w < columns || h < rows {
            report
                .wolf3x_compat_audit
                .signals
                .entry("vfs:sub_atlas_charachip".to_owned())
                .or_default()
                .record(game_label, || {
                    format!("{game_label}:vfs:{norm} ({w}x{h} < {columns}x{rows})")
                });
        }
    }
}
