//! Font registration, VFS font auto-discovery, runtime `SysS[62..=65]`/`SysS[67]` slot syncing,
//! and [`TextMetricsProvider`] integration over [`FontBank`].

use std::collections::BTreeSet;
use std::path::Path;

use wolf_core::host::{
    AssetHost, Diagnostic, DiagnosticSeverity, GlyphMetrics, HostError, TextMeasureStyle,
    TextMetricsProvider,
};
use wolf_core::render_scene::TextureRef;
use wolf_media::{FontBank, FontId, FontSelector, RasterizedText, TextStyle};
use wolf_vfs::{decrypt_wolfx, is_wolfx};

use super::{WOLF_FONT_SLOT_COUNT, WebHostBridge};
use crate::error::WebHostError;

pub(super) struct FontSlotSyncContext<'a> {
    pub pinned_font_slots: &'a BTreeSet<usize>,
    pub game_font_defaults: [Option<&'a str>; WOLF_FONT_SLOT_COUNT],
    pub runtime_font_slot_overrides: &'a mut [Option<String>; WOLF_FONT_SLOT_COUNT],
}

pub(super) struct FontBankTextMetrics<'a> {
    pub font_bank: &'a mut FontBank,
    pub render_scale: u32,
    pub glyph_fallback_needed: Option<&'a mut bool>,
    pub font_slot_sync: Option<FontSlotSyncContext<'a>>,
}

impl TextMetricsProvider for FontBankTextMetrics<'_> {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        if self.font_bank.face_count() == 0 {
            if let Some(flag) = self.glyph_fallback_needed.as_deref_mut()
                && self.font_bank.has_missing_glyphs(text)
            {
                *flag = true;
            }
            return Err(HostError::Unsupported("no font registered".into()));
        }
        if let Some(flag) = self.glyph_fallback_needed.as_deref_mut()
            && !*flag
            && (self.font_bank.has_missing_glyphs(text)
                || (style.font_face > 0
                    && self
                        .font_bank
                        .slot_font(usize::from(style.font_face))
                        .is_none()))
        {
            *flag = true;
        }
        let size = style.font_size.clamp(2, 999);
        let scale = self.render_scale.clamp(1, 4);
        let scaled_size = size.saturating_mul(scale).clamp(2, 999);
        let effective_scale = scaled_size as f32 / size as f32;
        let selector = FontSelector::Slot(usize::from(style.font_face));
        // Native `GamePro.exe` `0x45989e` + DxLib `FontCacheCharAdd` `0x5336d3`/`0x53224a`:
        // `CreateFontToHandle` receives unscaled `EdgeSize` in backbuffer pixels and adds
        // `2 * EdgeSize` to every glyph's `AddX` advance.
        let edge = style.outline_width.min(wolf_media::MAX_OUTLINE_WIDTH);
        let edge_advance = f32::from(edge) * 2.0;
        let metrics = self
            .font_bank
            .measure_text(text, selector, scaled_size, edge_advance)
            .map_err(|err| HostError::Io(err.to_string()))?;
        let logical_advance = metrics.advance / effective_scale;
        let logical_cell_height = ((metrics.cell_height as f32) / effective_scale)
            .ceil()
            .max(size as f32) as u32;
        Ok(GlyphMetrics {
            width: logical_advance.ceil().max(1.0) as u32,
            height: logical_cell_height,
            advance: logical_advance.round() as i32,
            line_height: size,
        })
    }

    fn measure_inline_image(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
        // Delegate inline image dimension queries to `AssetHost::image_dimensions`.
        Err(HostError::Unsupported("delegate to AssetHost".into()))
    }

    fn sync_font_slot_overrides(&mut self, overrides: [Option<&str>; 5]) {
        if let Some(sync) = self.font_slot_sync.as_mut() {
            apply_font_slot_overrides(
                self.font_bank,
                sync.pinned_font_slots,
                &sync.game_font_defaults,
                sync.runtime_font_slot_overrides,
                overrides,
            );
        }
    }
}

impl TextMetricsProvider for WebHostBridge {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        let mut metrics = FontBankTextMetrics {
            font_bank: &mut self.font_bank,
            render_scale: self.render_scale,
            glyph_fallback_needed: (!self.fallback_font_registered)
                .then_some(&mut self.glyph_fallback_needed),
            font_slot_sync: None,
        };
        metrics.measure_text(text, style)
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        let spec = wolf_core::rich_text::parse_inline_image_spec(path);
        self.image_dimensions(&spec.path)
    }

    fn sync_font_slot_overrides(&mut self, overrides: [Option<&str>; 5]) {
        let defaults: [Option<String>; WOLF_FONT_SLOT_COUNT] = self
            .engine
            .as_ref()
            .map_or_else(|| std::array::from_fn(|_| None), extract_game_font_defaults);
        let default_refs: [Option<&str>; WOLF_FONT_SLOT_COUNT] =
            std::array::from_fn(|idx| defaults[idx].as_deref());
        apply_font_slot_overrides(
            &mut self.font_bank,
            &self.pinned_font_slots,
            &default_refs,
            &mut self.runtime_font_slot_overrides,
            overrides,
        );
    }
}

impl WebHostBridge {
    /// Returns the number of loaded font faces in [`FontBank`].
    pub fn font_face_count(&self) -> usize {
        self.font_bank.face_count()
    }

    /// Returns `true` when the host fallback font (`font.ttf`) should be fetched and registered:
    /// either zero font faces are loaded at all, or a text measurement/rasterization lookup missed
    /// all currently registered font faces and no host fallback font has been registered yet.
    #[inline]
    pub fn needs_fallback_font(&self) -> bool {
        !self.fallback_font_registered
            && (self.font_bank.face_count() == 0
                || self.glyph_fallback_needed
                || self.text_hook_font_priority())
    }

    /// Returns `true` once a host fallback font (`register_font_bytes(bytes, None)`) has been
    /// registered.
    #[inline]
    pub fn is_fallback_font_registered(&self) -> bool {
        self.fallback_font_registered
    }

    /// Register a `.ttf`, `.otf`, `.ttc`, or encrypted `.wolfx` font into [`FontBank`].
    ///
    /// Automatically decrypts `WOLFX` font containers via `wolf_vfs::decrypt_wolfx` before
    /// loading all faces into `FontBank`. When `slot` is `Some(slot_idx)`, binds the first
    /// loaded face to `slot_idx` and pins that slot so `Game.dat` auto-binding does not override
    /// an explicit host/overlay font; all loaded faces are appended to the glyph fallback chain.
    ///
    /// Passing `slot = None` marks the host fallback font as registered and clears cached text
    /// textures and glyph bitmaps so any previously missing glyphs re-rasterize cleanly on the
    /// next rendered frame.
    pub fn register_font_bytes(
        &mut self,
        bytes: Vec<u8>,
        slot: Option<usize>,
    ) -> Result<Vec<FontId>, WebHostError> {
        self.register_font_bytes_internal(bytes, slot, slot.is_none())
    }

    fn register_font_bytes_internal(
        &mut self,
        bytes: Vec<u8>,
        slot: Option<usize>,
        is_host_fallback: bool,
    ) -> Result<Vec<FontId>, WebHostError> {
        let plain = if is_wolfx(&bytes) {
            decrypt_wolfx(&bytes, &[])?
        } else {
            bytes
        };
        let ids = self.font_bank.register_font_bytes(plain)?;
        if let Some(slot_idx) = slot
            && let Some(&first) = ids.first()
        {
            self.font_bank.bind_slot(slot_idx, first)?;
            self.pinned_font_slots.insert(slot_idx);
        }
        for &id in &ids {
            self.font_bank.add_fallback(id)?;
        }
        if is_host_fallback && !ids.is_empty() {
            let preferred = if self.text_hook_font_priority() {
                ids.iter()
                    .copied()
                    .max_by_key(|&id| {
                        self.font_bank
                            .face_sc_assessment(id)
                            .and_then(wolf_media::ScFontAssessment::sc_rank)
                    })
                    .unwrap_or(ids[0])
            } else {
                ids[0]
            };
            self.font_bank.set_system_fallback(preferred)?;
        }
        if !ids.is_empty() {
            if is_host_fallback {
                self.fallback_font_registered = true;
                self.glyph_fallback_needed = false;
            }
            // Invalidate cached glyph coverages and rasterized DynamicText textures so dynamic
            // post-boot font arrivals immediately re-render previously missing glyphs cleanly.
            self.font_bank.clear_cache();
            self.gpu_text_textures.clear();
            self.animated_text_steps.clear();
            self.renderer.invalidate_dynamic_text();
            self.bind_unbound_game_config_fonts();
            if let Some(engine) = self.engine.as_mut() {
                let mut metrics = FontBankTextMetrics {
                    font_bank: &mut self.font_bank,
                    render_scale: self.render_scale,
                    glyph_fallback_needed: None,
                    font_slot_sync: None,
                };
                let _ = engine.relayout_text_pictures(Some(&mut self.assets), &mut metrics);
            }
        }
        Ok(ids)
    }

    /// Bind any still-unbound `Game.dat` primary/fallback slots if a matching family is loaded
    /// (never overriding pinned or already-bound slots).
    fn bind_unbound_game_config_fonts(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let primary_name = engine.game_config.font.as_str().trim();
        if !primary_name.is_empty()
            && !self.pinned_font_slots.contains(&0)
            && self.font_bank.slot_font(0).is_none()
            && let Some(id) = self.font_bank.find_family(primary_name)
        {
            let _ = self.font_bank.bind_slot(0, id);
        }
        for (idx, fb) in engine.game_config.fallback_fonts.iter().enumerate() {
            let fb_slot = idx + 1;
            let name = fb.as_str().trim();
            if !name.is_empty()
                && !self.pinned_font_slots.contains(&fb_slot)
                && self.font_bank.slot_font(fb_slot).is_none()
                && let Some(id) = self.font_bank.find_family(name)
            {
                let _ = self.font_bank.bind_slot(fb_slot, id);
            }
        }
    }

    /// Rasterize a dynamic text run using [`FontBank`] and upload it to the active renderer
    /// under `TextureRef::DynamicText { picture_id, revision }`.
    pub fn rasterize_text_texture(
        &mut self,
        picture_id: i32,
        revision: u64,
        text: &str,
        selector: FontSelector<'_>,
        style: TextStyle,
    ) -> Result<RasterizedText, WebHostError> {
        let unbound_secondary_slot = matches!(
            selector,
            FontSelector::Slot(slot) if slot > 0 && self.font_bank.slot_font(slot).is_none()
        );
        if !self.fallback_font_registered
            && !self.glyph_fallback_needed
            && (self.font_bank.has_missing_glyphs(text) || unbound_secondary_slot)
        {
            self.glyph_fallback_needed = true;
        }
        let raster = self.font_bank.rasterize_text(text, selector, style)?;
        self.renderer.upload_rgba_texture(
            TextureRef::DynamicText {
                picture_id,
                revision,
            },
            raster.image.width,
            raster.image.height,
            raster.image.as_bytes(),
        )?;
        Ok(raster)
    }

    /// Auto-discover and register bundled `.ttf`/`.otf`/`.ttc`/`.wolfx` fonts from the mounted VFS.
    ///
    /// Idempotent per mount (re-calling after fonts were already autoloaded for the current VFS
    /// returns the cached face count without re-reading or duplicating faces). Bundled VFS fonts
    /// do not set `fallback_font_registered`, so missing glyphs (e.g. CJK characters absent from a
    /// bundled Latin-only font) can still trigger lazy host fallback loading.
    pub fn autoload_vfs_fonts(&mut self) -> usize {
        if self.vfs_fonts_autoloaded {
            return self.vfs_autoloaded_font_faces;
        }
        let Some(vfs) = self.assets.vfs() else {
            return 0;
        };
        let mut font_paths: Vec<String> = vfs
            .entries()
            .into_iter()
            .filter(|entry| is_font_asset_path(&entry.path))
            .map(|entry| entry.path)
            .collect();
        font_paths.sort();

        let mut loaded = 0usize;
        for path in font_paths {
            let Ok(raw) = self.assets.read_vfs_bytes(&path) else {
                continue;
            };
            let plain = if is_wolfx(&raw) {
                match decrypt_wolfx(&raw, &[]) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        self.push_diagnostic(Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "font_autoload_skipped",
                            format!("{path}: {err}"),
                            None,
                        ));
                        continue;
                    }
                }
            } else {
                raw
            };
            if wolf_media::is_placeholder_notdef_font(&plain) {
                self.push_diagnostic(Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "font_autoload_skipped",
                    format!("{path}: placeholder/notdef font ignored"),
                    None,
                ));
                continue;
            }
            match self.register_font_bytes_internal(plain, None, false) {
                Ok(ids) => {
                    self.vfs_autoloaded_font_ids.extend(ids.iter().copied());
                    if let Some(&first_id) = ids.first() {
                        register_vfs_font_path_aliases(&mut self.font_bank, &path, first_id);
                        self.bind_unbound_game_config_fonts();
                    }
                    loaded += ids.len();
                }
                Err(err) => self.push_diagnostic(Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "font_autoload_skipped",
                    format!("{path}: {err}"),
                    None,
                )),
            }
        }
        self.vfs_fonts_autoloaded = true;
        self.vfs_autoloaded_font_faces = loaded;
        loaded
    }

    /// Evict bundled VFS fonts loaded for the prior mount, unbind non-pinned game font slots, and
    /// clear the glyph bitmap cache while preserving host-registered overlay/fallback fonts.
    pub(super) fn clear_vfs_autoloaded_fonts(&mut self) {
        if !self.vfs_autoloaded_font_ids.is_empty() {
            let vfs_ids = std::mem::take(&mut self.vfs_autoloaded_font_ids);
            self.font_bank.retain_faces(|id| !vfs_ids.contains(&id));
        }
        for slot in 0..WOLF_FONT_SLOT_COUNT {
            if !self.pinned_font_slots.contains(&slot) {
                self.font_bank.unbind_slot(slot);
            }
        }
        self.font_bank.clear_cache();
    }

    /// Synchronize WOLF Pro runtime font overrides (`SysS[62..=65]` + `SysS[67]`) into
    /// [`FontBank`] slots `0..=4`.
    ///
    /// Host-pinned slots (e.g., Retrom's `overlayFont` pinned to slot `0`) are never overwritten.
    /// When the overrides have not changed since the previous tick, this performs zero heap
    /// allocations and zero `FontBank` lookups.
    pub(super) fn sync_runtime_font_slots(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let overrides = engine.font_slot_overrides_all();
        let game_defaults = game_font_default_refs(&engine.game_config);
        apply_font_slot_overrides(
            &mut self.font_bank,
            &self.pinned_font_slots,
            &game_defaults,
            &mut self.runtime_font_slot_overrides,
            overrides,
        );
    }
}

pub(super) fn game_font_default_refs(
    game_config: &wolf_data::GameConfig,
) -> [Option<&str>; WOLF_FONT_SLOT_COUNT] {
    std::array::from_fn(|slot| {
        let default_name = if slot == 0 {
            game_config.font.as_str().trim()
        } else {
            game_config
                .fallback_fonts
                .get(slot - 1)
                .map_or("", |s| s.as_str().trim())
        };
        (!default_name.is_empty()).then_some(default_name)
    })
}

fn extract_game_font_defaults(
    engine: &wolf_core::engine::WolfEngine,
) -> [Option<String>; WOLF_FONT_SLOT_COUNT] {
    let refs = game_font_default_refs(&engine.game_config);
    std::array::from_fn(|idx| refs[idx].map(str::to_owned))
}

fn apply_font_slot_overrides(
    font_bank: &mut FontBank,
    pinned_font_slots: &BTreeSet<usize>,
    game_defaults: &[Option<&str>; WOLF_FONT_SLOT_COUNT],
    cached_overrides: &mut [Option<String>; WOLF_FONT_SLOT_COUNT],
    overrides: [Option<&str>; WOLF_FONT_SLOT_COUNT],
) {
    for (slot, current) in overrides.into_iter().enumerate() {
        if cached_overrides[slot].as_deref() == current {
            continue;
        }
        cached_overrides[slot] = current.map(str::to_owned);
        if pinned_font_slots.contains(&slot) {
            continue;
        }
        let target_family = current.or(game_defaults[slot]);
        if let Some(family) = target_family
            && let Some(id) = font_bank.find_family(family)
        {
            let _ = font_bank.bind_slot(slot, id);
        }
    }
}

fn register_vfs_font_path_aliases(font_bank: &mut FontBank, vfs_path: &str, id: FontId) {
    let file_name = vfs_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(vfs_path)
        .trim();
    if file_name.is_empty() {
        return;
    }
    let bytes = file_name.as_bytes();
    let stripped = if bytes.len() > 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".wolfx") {
        &file_name[..bytes.len() - 6]
    } else {
        file_name
    };
    let _ = font_bank.register_family_alias_if_absent(stripped, id);
    if let Some(stem) = Path::new(stripped).file_stem().and_then(|s| s.to_str()) {
        let _ = font_bank.register_family_alias_if_absent(stem, id);
    }
}

fn is_font_asset_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let stripped = if bytes.len() > 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".wolfx") {
        &path[..bytes.len() - 6]
    } else {
        path
    };
    Path::new(stripped).extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("ttf")
            || ext.eq_ignore_ascii_case("otf")
            || ext.eq_ignore_ascii_case("ttc")
    })
}
