use super::pathfind::xy_grid_dims;
use super::text_utils::{
    extract_slash_tag, normalize_virtual_save_path, reject_protected_write_path,
    resolve_vfs_candidate,
};
use super::{DecodedRgbaImage, MAX_XY_ARRAY_CELLS, WorldError, WorldState};
use crate::arithmetic::WolfInteger;
use crate::host::{AssetHost, HostError, SaveStore};
use crate::render_scene::DynamicRgbaImage;
use std::collections::BTreeMap;
use std::sync::Arc;

impl WorldState {
    pub(super) fn eval_122_get_image_size(
        &self,
        raw_path: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return Ok("<InvalidFileName>".to_owned());
        };
        if let Some(store) = save_store
            && let Some(bytes) = read_save_store_media(store, &norm)?
            && let Some(host) = assets.as_deref_mut()
            && let Ok(Some((w, h, _))) = host.decode_image_rgba(&bytes)
        {
            return Ok(format!("{w}\n{h}"));
        }
        if let Some(host) = assets
            && let Some(cand) = resolve_vfs_candidate(host, &norm)
            && let Ok([w, h]) = host.image_dimensions(&cand)
        {
            return Ok(format!("{w}\n{h}"));
        }
        Ok("<NotFound>".to_owned())
    }

    fn load_122_image_rgba(
        &mut self,
        raw_path: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<Result<Arc<DecodedRgbaImage>, &'static str>, WorldError> {
        const MAX_IMAGE_RGBA_CACHE_ENTRIES: usize = 16;
        const MAX_IMAGE_RGBA_CACHE_BYTES: usize = 16 * 1024 * 1024;
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return Ok(Err("<<InvalidFileName>>"));
        };
        let Some(host) = assets else {
            return Ok(Err("<<NotFound>>"));
        };
        let cache_key = norm.to_ascii_lowercase();
        if let Some(pos) = self
            .image_rgba_cache
            .iter()
            .position(|(k, _)| k == &cache_key)
            && let Some(entry) = self.image_rgba_cache.remove(pos)
        {
            let img = entry.1.clone();
            self.image_rgba_cache.push_back(entry);
            return Ok(Ok(img));
        }
        let bytes = if let Some(store) = save_store
            && let Some(b) = read_save_store_media(store, &norm)?
        {
            Some(b)
        } else if let Some(cand) = resolve_vfs_candidate(host, &norm) {
            host.read_bytes(&cand).ok()
        } else {
            None
        };
        let Some(raw) = bytes else {
            return Ok(Err("<<NotFound>>"));
        };
        match host.decode_image_rgba(&raw) {
            Ok(Some(decoded)) => {
                let arc = Arc::new(decoded);
                let item_bytes = arc.2.len();
                if item_bytes <= MAX_IMAGE_RGBA_CACHE_BYTES {
                    let mut total_bytes: usize =
                        self.image_rgba_cache.iter().map(|(_, v)| v.2.len()).sum();
                    while self.image_rgba_cache.len() >= MAX_IMAGE_RGBA_CACHE_ENTRIES
                        || total_bytes.saturating_add(item_bytes) > MAX_IMAGE_RGBA_CACHE_BYTES
                    {
                        let Some((_, evicted)) = self.image_rgba_cache.pop_front() else {
                            break;
                        };
                        total_bytes = total_bytes.saturating_sub(evicted.2.len());
                    }
                    self.image_rgba_cache.push_back((cache_key, arc.clone()));
                }
                Ok(Ok(arc))
            }
            _ => Ok(Err("<<NotFound>>")),
        }
    }

    pub(super) fn eval_122_get_image_argb(
        &mut self,
        rest: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let Some(y_pos) = rest.find("/Y=") else {
            return Ok("<<ERROR>> Missing \"/Y=\"".to_owned());
        };
        let x = WolfInteger::parse_native_integer(rest[..y_pos].trim()).unwrap_or(-1);
        let after_y = &rest[y_pos + "/Y=".len()..];
        let Some((y_str, raw_path)) = after_y.split_once(">>") else {
            return Ok("<<ERROR>> Missing \">>\"".to_owned());
        };
        let y = WolfInteger::parse_native_integer(y_str.trim()).unwrap_or(-1);
        let decoded = match self.load_122_image_rgba(raw_path, save_store, assets)? {
            Ok(decoded) => decoded,
            Err(err_str) => return Ok(err_str.to_owned()),
        };
        let (w, h, ref rgba) = *decoded;
        if x < 0 || y < 0 || (x as u32) >= w || (y as u32) >= h {
            return Ok(format!("<<X_Y_Over>> maxX={w}/maxY={h}"));
        }
        let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
        if idx + 4 > rgba.len() {
            return Ok(format!("<<X_Y_Over>> maxX={w}/maxY={h}"));
        }
        let r = rgba[idx];
        let g = rgba[idx + 1];
        let b = rgba[idx + 2];
        let a = rgba[idx + 3];
        // Verified WOLF 3.72 `sub_94C9A0`: returns A, R, G, B on 4 lines!
        Ok(format!("{a}\n{r}\n{g}\n{b}"))
    }

    pub(super) fn eval_122_load_image_to_xy(
        &mut self,
        rest: &str,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let (is_named, after_prefix) = if let Some(r) = rest.strip_prefix("N/") {
            (true, r)
        } else if let Some(r) = rest.strip_prefix('/') {
            (false, r)
        } else {
            return Ok("<<Error>> Invalid Code <<LOAD_IMAGE_TO_XY?".to_owned());
        };
        let Some((header, raw_path)) = after_prefix.split_once(">>") else {
            return Ok("<<Error>> Missing \">>\"".to_owned());
        };
        let decoded = match self.load_122_image_rgba(raw_path, save_store, assets)? {
            Ok(decoded) => decoded,
            Err(err_str) => return Ok(err_str.to_owned()),
        };
        let (w, h, ref rgba) = *decoded;
        let header_slashed = format!("/{header}");
        let chan_specs = [
            (extract_slash_tag(&header_slashed, "/A="), 3usize),
            (extract_slash_tag(&header_slashed, "/R="), 0usize),
            (extract_slash_tag(&header_slashed, "/G="), 1usize),
            (extract_slash_tag(&header_slashed, "/B="), 2usize),
        ];
        let active_chans = chan_specs.iter().filter(|(s, _)| s.is_some()).count();
        let needed_cells = (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(active_chans);
        if needed_cells > MAX_XY_ARRAY_CELLS {
            return Ok("<<Error>> Image Too Large".to_owned());
        }
        for (spec_opt, rgba_off) in chan_specs {
            let Some(spec) = spec_opt else {
                continue;
            };
            let mut rows: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
            for x in 0..w {
                let mut col: BTreeMap<u32, i32> = BTreeMap::new();
                for y in 0..h {
                    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4 + rgba_off;
                    let val = rgba.get(idx).copied().unwrap_or(0) as i32;
                    col.insert(y, val);
                }
                rows.insert(x, col);
            }
            if is_named {
                self.xy_arrays_str.insert(spec.to_owned(), rows);
            } else if let Ok(key) = WolfInteger::parse_native_integer(spec) {
                self.xy_arrays_num.insert(key, rows);
            }
        }
        Ok("1".to_owned())
    }

    pub(super) fn eval_122_save_png_from_xy(
        &mut self,
        rest: &str,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&(dyn AssetHost + '_)>,
    ) -> Result<String, WorldError> {
        let (is_named, after_prefix) = if let Some(r) = rest.strip_prefix("N/") {
            (true, r)
        } else if let Some(r) = rest.strip_prefix('/') {
            (false, r)
        } else {
            return Ok("0 <<Error>> Invalid Code <<SAVE_PNG_FROM_XY?>>  ?=N or / ".to_owned());
        };
        let Some((header, raw_path)) = after_prefix.split_once(">>") else {
            return Ok("0 <<Error>> Missing \">>\"".to_owned());
        };
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return Ok("0 <<InvalidFileName>>".to_owned());
        };
        if reject_protected_write_path(&norm).is_err() {
            return Ok("0 <<InvalidFileName>>".to_owned());
        }
        let header_slashed = format!("/{header}");
        let lookup_xy = |spec_opt: Option<&str>| -> Option<&BTreeMap<u32, BTreeMap<u32, i32>>> {
            let spec = spec_opt?;
            if is_named {
                self.xy_arrays_str.get(spec)
            } else {
                WolfInteger::parse_native_integer(spec)
                    .ok()
                    .and_then(|k| self.xy_arrays_num.get(&k))
            }
        };
        let a_xy = lookup_xy(extract_slash_tag(&header_slashed, "/A="));
        let r_xy = lookup_xy(extract_slash_tag(&header_slashed, "/R="));
        let g_xy = lookup_xy(extract_slash_tag(&header_slashed, "/G="));
        let b_xy = lookup_xy(extract_slash_tag(&header_slashed, "/B="));

        let mut auto_w = 0u32;
        let mut auto_h = 0u32;
        for grid in [a_xy, r_xy, g_xy, b_xy].into_iter().flatten() {
            if let Some(&mx) = grid.keys().next_back() {
                auto_w = auto_w.max(mx.saturating_add(1));
            }
            for col in grid.values() {
                if let Some(&my) = col.keys().next_back() {
                    auto_h = auto_h.max(my.saturating_add(1));
                }
            }
        }
        let w = extract_slash_tag(&header_slashed, "/XSIZE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map_or(auto_w, |v| v as u32);
        let h = extract_slash_tag(&header_slashed, "/YSIZE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map_or(auto_h, |v| v as u32);
        if w == 0 || h == 0 || (w as usize).saturating_mul(h as usize) > MAX_XY_ARRAY_CELLS {
            return Ok("0 <<SizeError>>".to_owned());
        }
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        let sample =
            |grid: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>, x: u32, y: u32, default: u8| -> u8 {
                grid.and_then(|g| g.get(&x))
                    .and_then(|col| col.get(&y))
                    .map_or(default, |&v| v.clamp(0, 255) as u8)
            };
        for y in 0..h {
            for x in 0..w {
                let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
                rgba[idx] = sample(r_xy, x, y, 0);
                rgba[idx + 1] = sample(g_xy, x, y, 0);
                rgba[idx + 2] = sample(b_xy, x, y, 0);
                rgba[idx + 3] = sample(a_xy, x, y, 255);
            }
        }
        let Some(png_bytes) =
            assets.and_then(|host| host.encode_png_rgba(w, h, &rgba).ok().flatten())
        else {
            return Ok("0 <<SaveFailed>>".to_owned());
        };
        let Some(store) = save_store else {
            return Ok("0 <<SaveFailed>>".to_owned());
        };
        store.write_named(&norm, &png_bytes)?;
        self.image_rgba_cache.clear();
        Ok("1".to_owned())
    }

    /// Synthesizes a straight-alpha RGBA8 bitmap for WOLF 3.5+ `op=150` `<XY_IMAGE/...>` or
    /// `<XYN_IMAGE/...>` (including after an optional leading `<CUT/X...>` prefix, IDA `sub_96DFB0`).
    ///
    /// Missing/empty `/A=` defaults to `255`; missing/empty `/R=`, `/G=`, `/B=` default to `0`.
    /// Omitted or non-positive `/XSIZE=` / `/YSIZE=` auto-size to the maximum extent across provided arrays.
    pub fn build_xy_image_rgba(&self, spec: &str) -> Option<DynamicRgbaImage> {
        let mut s = spec.trim();
        if s.starts_with("<CUT/") {
            let close = s.find('>')?;
            s = s[close + 1..].trim_start();
        }
        let (is_named, after_prefix) = if let Some(rest) = s.strip_prefix("<XYN_IMAGE/") {
            (true, rest)
        } else {
            let rest = s.strip_prefix("<XY_IMAGE/")?;
            (false, rest)
        };
        let (header, _) = after_prefix.split_once('>')?;
        let header_slashed = format!("/{header}");
        let lookup_xy = |spec_opt: Option<&str>| -> Option<&BTreeMap<u32, BTreeMap<u32, i32>>> {
            let spec = spec_opt?;
            if is_named {
                self.xy_arrays_str.get(spec)
            } else {
                WolfInteger::parse_native_integer(spec)
                    .ok()
                    .and_then(|k| self.xy_arrays_num.get(&k))
            }
        };
        let a_xy = lookup_xy(extract_slash_tag(&header_slashed, "/A="));
        let r_xy = lookup_xy(extract_slash_tag(&header_slashed, "/R="));
        let g_xy = lookup_xy(extract_slash_tag(&header_slashed, "/G="));
        let b_xy = lookup_xy(extract_slash_tag(&header_slashed, "/B="));

        let mut auto_w = 0u32;
        let mut auto_h = 0u32;
        for grid in [a_xy, r_xy, g_xy, b_xy].into_iter().flatten() {
            let (gw, gh) = xy_grid_dims(grid);
            auto_w = auto_w.max(gw as u32);
            auto_h = auto_h.max(gh as u32);
        }
        let width = extract_slash_tag(&header_slashed, "/XSIZE=")
            .and_then(|v| WolfInteger::parse_native_integer(v).ok())
            .filter(|&v| v > 0)
            .map_or(auto_w, |v| v as u32);
        let height = extract_slash_tag(&header_slashed, "/YSIZE=")
            .and_then(|v| WolfInteger::parse_native_integer(v).ok())
            .filter(|&v| v > 0)
            .map_or(auto_h, |v| v as u32);
        if width == 0
            || height == 0
            || width > 4096
            || height > 4096
            || (width as usize).saturating_mul(height as usize) > MAX_XY_ARRAY_CELLS
        {
            return None;
        }
        let sample =
            |grid: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>, x: u32, y: u32, default: u8| -> u8 {
                grid.and_then(|g| g.get(&x))
                    .and_then(|col| col.get(&y))
                    .map_or(default, |&v| v.clamp(0, 255) as u8)
            };
        let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
        for y in 0..height {
            for x in 0..width {
                let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
                rgba[idx] = sample(r_xy, x, y, 0);
                rgba[idx + 1] = sample(g_xy, x, y, 0);
                rgba[idx + 2] = sample(b_xy, x, y, 0);
                rgba[idx + 3] = sample(a_xy, x, y, 255);
            }
        }
        Some(DynamicRgbaImage {
            width,
            height,
            rgba,
        })
    }

    pub(super) fn eval_122_get_soundtime(
        &self,
        raw_path: &str,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> String {
        let Some(norm) = normalize_122_media_path(raw_path) else {
            return "-1".to_owned();
        };
        if let Some(host) = assets
            && let Some(cand) = resolve_vfs_candidate(host, &norm)
            && let Ok(Some(ms)) = host.audio_duration_ms(&cand)
        {
            return ms.to_string();
        }
        "-1".to_owned()
    }
}

fn normalize_122_media_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.contains(['\0', '*', '?', '<', '>']) {
        return None;
    }
    // Native WOLF treats `../` relative to `Data/` (meaning game root); normalize cleanly.
    let stripped = trimmed
        .strip_prefix("../")
        .or_else(|| trimmed.strip_prefix("./"))
        .unwrap_or(&trimmed);
    normalize_virtual_save_path(stripped).ok()
}

/// Looks up a virtual media path in `SaveStore`, trying both the normalized path and its
/// `Data/`-stripped or `Data/`-prefixed counterpart (`#48` SaveStore prefix symmetry).
pub(super) fn read_save_store_media(
    store: &dyn SaveStore,
    norm: &str,
) -> Result<Option<Vec<u8>>, HostError> {
    if let Some(bytes) = store.read_named(norm)? {
        return Ok(Some(bytes));
    }
    let lower = norm.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_prefix("data/") {
        if let Some(bytes) = store.read_named(stripped)? {
            return Ok(Some(bytes));
        }
    } else {
        let prefixed = format!("Data/{norm}");
        if let Some(bytes) = store.read_named(&prefixed)? {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}
