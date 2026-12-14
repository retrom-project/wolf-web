//! Deterministic headless software [`RenderScene`] rasterizer for unit & snapshot tests.
//!
//! Implements IDA-verified byte-space DxLib two-pass RGB tinting, Normal/Add/Sub/Multiply
//! blending, screen tone/flash, screen mask clipping, rotated/mirrored/free-corner quads,
//! and `tr_ink` mask transitions so CPU tests verify exact mathematical expectations.

use crate::RenderError;
use crate::filter::{
    apply_color_op_rgb_u8, apply_conversion_filters_rgba_region, apply_hsb_rgba_slice_mode,
    blur_rgba_region_scaled,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, DynamicRgbaImage, GradientSpec, QuadGeometry,
    RenderScene, ScreenFlash, ScreenMaskOp, TextureRef, TransitionKind, TransitionState, UvRect,
};

/// Immutable RGBA8 pixel texture stored in CPU memory for software testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareTexture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl SoftwareTexture {
    /// Creates a validated RGBA8 texture (`rgba.len() == width * height * 4`).
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, RenderError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| RenderError::InvalidDimensions("texture size overflow".into()))?;
        if width == 0 || height == 0 || rgba.len() != expected {
            return Err(RenderError::InvalidDimensions(format!(
                "expected {expected} bytes for {width}x{height} texture, got {}",
                rgba.len()
            )));
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    /// Creates a solid-color RGBA8 texture.
    pub fn solid(width: u32, height: u32, color: [u8; 4]) -> Result<Self, RenderError> {
        let count = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| RenderError::InvalidDimensions("texture size overflow".into()))?;
        Ok(Self {
            width,
            height,
            rgba: color.repeat(count),
        })
    }

    /// Generates an exact IDA-verified `<GRADX/Y>` RGBA8 texture from [`GradientSpec`] as a
    /// compact 1D strip (`tex_w × 1` for horizontal, `1 × tex_h` for vertical, clamped to
    /// `<= 4096` texels along the gradient axis so arbitrary dimensions never exceed VRAM budgets).
    pub fn from_gradient(spec: &GradientSpec) -> Result<Self, RenderError> {
        const MAX_STRIP_TEXELS: u32 = 4096;
        if spec.is_empty() {
            return Ok(Self {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 0],
            });
        }
        match spec.axis {
            wolf_core::render_scene::GradientAxis::Horizontal => {
                let tex_w = spec.width.clamp(1, MAX_STRIP_TEXELS);
                let mut rgba = vec![0u8; tex_w as usize * 4];
                for x in 0..tex_w {
                    let src_x = ((u64::from(x) * u64::from(spec.width)) / u64::from(tex_w)) as u32;
                    let rgb = spec.sample_rgb(src_x, 0);
                    let at = x as usize * 4;
                    rgba[at..at + 3].copy_from_slice(&rgb);
                    rgba[at + 3] = 255;
                }
                Ok(Self {
                    width: tex_w,
                    height: 1,
                    rgba,
                })
            }
            wolf_core::render_scene::GradientAxis::Vertical => {
                let tex_h = spec.height.clamp(1, MAX_STRIP_TEXELS);
                let mut rgba = vec![0u8; tex_h as usize * 4];
                for y in 0..tex_h {
                    let src_y = ((u64::from(y) * u64::from(spec.height)) / u64::from(tex_h)) as u32;
                    let rgb = spec.sample_rgb(0, src_y);
                    let at = y as usize * 4;
                    rgba[at..at + 3].copy_from_slice(&rgb);
                    rgba[at + 3] = 255;
                }
                Ok(Self {
                    width: 1,
                    height: tex_h,
                    rgba,
                })
            }
        }
    }

    #[inline]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        [
            self.rgba[at],
            self.rgba[at + 1],
            self.rgba[at + 2],
            self.rgba[at + 3],
        ]
    }
}

/// Output RGBA8 framebuffer produced by [`SoftwareRenderer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareSurface {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl SoftwareSurface {
    /// Creates an RGBA8 framebuffer initialized to `clear_color`.
    pub fn new(width: u32, height: u32, clear_color: [u8; 4]) -> Result<Self, RenderError> {
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidDimensions(
                "viewport must be non-zero".into(),
            ));
        }
        let count = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| RenderError::InvalidDimensions("surface overflow".into()))?;
        Ok(Self {
            width,
            height,
            rgba: clear_color.repeat(count),
        })
    }

    /// Reads pixel `(x, y)` as `[r, g, b, a]`.
    #[inline]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        [
            self.rgba[at],
            self.rgba[at + 1],
            self.rgba[at + 2],
            self.rgba[at + 3],
        ]
    }

    /// Converts this surface into a [`SoftwareTexture`] (e.g., for screen capture storage).
    pub fn to_texture(&self) -> SoftwareTexture {
        SoftwareTexture {
            width: self.width,
            height: self.height,
            rgba: self.rgba.clone(),
        }
    }
}

/// Texture lookup store for [`SoftwareRenderer`].
///
/// Automatically resolves [`TextureRef::SolidWhite`] and [`TextureRef::Gradient`];
/// external images, text textures, videos, and screen captures are registered explicitly.
#[derive(Debug, Default, Clone)]
pub struct SoftwareTextureStore {
    textures: BTreeMap<TextureRef, SoftwareTexture>,
}

impl SoftwareTextureStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, key: TextureRef, texture: SoftwareTexture) {
        if let TextureRef::Video { picture_id, .. } = key {
            self.remove_video(picture_id);
        }
        self.textures.insert(key, texture);
    }

    /// Removes any cached video frame texture for `picture_id`.
    pub fn remove_video(&mut self, picture_id: i32) {
        self.textures.retain(
            |k, _| !matches!(k, TextureRef::Video { picture_id: pid, .. } if *pid == picture_id),
        );
    }

    /// Removes all cached video frame textures (e.g., on `ReturnToTitle`).
    pub fn clear_videos(&mut self) {
        self.textures
            .retain(|k, _| !matches!(k, TextureRef::Video { .. }));
    }

    pub fn insert_image(&mut self, path: impl Into<String>, texture: SoftwareTexture) {
        self.textures
            .insert(TextureRef::ImagePath(path.into()), texture);
    }

    pub fn insert_capture(&mut self, capture_id: u64, texture: SoftwareTexture) {
        self.textures
            .insert(TextureRef::ScreenCapture { capture_id }, texture);
    }

    /// Stores a frozen map-only framebuffer snapshot (`<MAP_SCREENSHOT>`) under
    /// `TextureRef::MapCapture { capture_id }`.
    pub fn insert_map_capture(&mut self, capture_id: u64, texture: SoftwareTexture) {
        self.textures
            .insert(TextureRef::MapCapture { capture_id }, texture);
    }

    /// Stores a dynamically synthesized RGBA8 image (`<XY_IMAGE>`/`<XYN_IMAGE>`) under
    /// `TextureRef::DynamicRgba { image_id }`.
    pub fn insert_dynamic_rgba(&mut self, image_id: u64, texture: SoftwareTexture) {
        self.textures
            .insert(TextureRef::DynamicRgba { image_id }, texture);
    }

    /// Synchronizes `TextureRef::DynamicRgba` entries with `dynamic_images`: uploads new or
    /// updated dynamic images and evicts stale IDs no longer referenced by the active scene.
    pub fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), RenderError> {
        self.textures.retain(|k, _| {
            !matches!(k, TextureRef::DynamicRgba { image_id } if !dynamic_images.contains_key(image_id))
        });
        for (&image_id, img) in dynamic_images {
            let key = TextureRef::DynamicRgba { image_id };
            let unchanged = self.textures.get(&key).is_some_and(|existing| {
                existing.width == img.width
                    && existing.height == img.height
                    && existing.rgba == img.rgba
            });
            if !unchanged {
                let tex = SoftwareTexture::new(img.width, img.height, img.rgba.clone())?;
                self.textures.insert(key, tex);
            }
        }
        Ok(())
    }

    /// Evicts any `TextureRef::DynamicRgba` entries whose IDs are not in `active_ids`.
    pub fn retain_dynamic_rgba(&mut self, active_ids: &BTreeSet<u64>) {
        self.textures.retain(|k, _| {
            !matches!(k, TextureRef::DynamicRgba { image_id } if !active_ids.contains(image_id))
        });
    }

    /// Removes all cached dynamic RGBA8 textures (e.g., on reset / `ReturnToTitle`).
    pub fn clear_dynamic_rgba(&mut self) {
        self.textures
            .retain(|k, _| !matches!(k, TextureRef::DynamicRgba { .. }));
    }

    pub fn resolve(&self, key: &TextureRef) -> Result<Cow<'_, SoftwareTexture>, RenderError> {
        if let Some(tex) = self.textures.get(key) {
            return Ok(Cow::Borrowed(tex));
        }
        if let TextureRef::Video { picture_id, .. } = key
            && let Some(tex) = self.textures.iter().find_map(|(k, v)| match k {
                TextureRef::Video {
                    picture_id: pid, ..
                } if pid == picture_id => Some(v),
                _ => None,
            })
        {
            return Ok(Cow::Borrowed(tex));
        }
        match key {
            TextureRef::SolidWhite => Ok(Cow::Owned(SoftwareTexture {
                width: 1,
                height: 1,
                rgba: vec![255, 255, 255, 255],
            })),
            TextureRef::Gradient(spec) => Ok(Cow::Owned(SoftwareTexture::from_gradient(spec)?)),
            other => Err(RenderError::MissingTexture(format!("{other:?}"))),
        }
    }
}

/// Exact IDA-verified byte-space DxLib two-pass tint & blend equation (`99FA9D`/`99FDD1`/`9A1A1E`).
///
/// Pass 1 modulates `source` by negative tint `(255 + tint.min(0)).clamp(0, 255) / 255` and
/// blends into `destination` using `mode`.
/// Pass 2 adds raw `source * alpha * tint.max(0) / 65025` regardless of `mode`.
#[inline]
pub fn tinted_channel(destination: u8, source: u8, alpha: u32, mode: BlendMode, tint: i16) -> u8 {
    let tint = i32::from(tint);
    let base = u32::from(source) * (255 + tint.min(0)).clamp(0, 255) as u32 / 255;
    let first = match mode {
        BlendMode::Sub => u32::from(destination).saturating_sub((base * alpha + 127) / 255),
        BlendMode::Add => (u32::from(destination) + (base * alpha + 127) / 255).min(255),
        BlendMode::Multiply => {
            (u32::from(destination) * (255 * (255 - alpha) + base * alpha) + 32512) / 65025
        }
        BlendMode::Normal => (base * alpha + u32::from(destination) * (255 - alpha) + 127) / 255,
    };
    let positive = (u64::from(source) * u64::from(alpha) * tint.max(0) as u64 + 32512) / 65025;
    (u64::from(first) + positive).min(255) as u8
}

/// Applies IDA-verified screen tone (`151` / `native_media/screen.rs:77-87`) in place.
pub fn apply_screen_tone(surface: &mut SoftwareSurface, tone: [i16; 4]) {
    if tone[0] == 0 && tone[1] == 0 && tone[2] == 0 {
        return;
    }
    let tables: [[u8; 256]; 3] = std::array::from_fn(|c| {
        std::array::from_fn(|value| {
            let t = i32::from(tone[c]);
            let dark = (value as i32 * (255 + t.min(0)).clamp(0, 255) + 127) / 255;
            (dark + t.max(0)).clamp(0, 255) as u8
        })
    });
    for pixel in surface.rgba.as_chunks_mut::<4>().0 {
        for (c, channel) in pixel[..3].iter_mut().enumerate() {
            *channel = tables[c][*channel as usize];
        }
    }
}

/// Applies IDA-verified screen flash (`A41408..A414D6`) in place.
pub fn apply_screen_flash(surface: &mut SoftwareSurface, flash: ScreenFlash) {
    if flash.alpha == 0 {
        return;
    }
    let alpha = i32::from(flash.alpha);
    for pixel in surface.rgba.as_chunks_mut::<4>().0 {
        for (c, channel) in pixel[..3].iter_mut().enumerate() {
            *channel =
                ((i32::from(*channel) * (255 - alpha) + i32::from(flash.rgb[c]) * alpha + 127)
                    / 255) as u8;
        }
    }
}

/// Applies WOLF/DxLib HSB filter (`290` `0xB2`/`0xC2`/`0x102`/`0x112`) in place across `surface`.
pub fn apply_hsb_surface_mode(surface: &mut SoftwareSurface, hsb: [f32; 3], hue_lock: bool) {
    apply_hsb_rgba_slice_mode(&mut surface.rgba, hsb, hue_lock);
}

/// Applies relative (`HueType=0`) WOLF/DxLib HSB filter in place across `surface`.
pub fn apply_hsb_surface(surface: &mut SoftwareSurface, hsb: [f32; 3]) {
    apply_hsb_surface_mode(surface, hsb, false);
}

/// Evaluates [`ScreenMaskOp`] commands into a binary byte mask buffer (`0` = drawable, `255` = clipped).
///
/// Matches GamePro `78AE8D`/`78AF20`: reads the BLUE channel (`pixel[2]`) of mask images.
pub fn build_screen_mask(
    width: u32,
    height: u32,
    ops: &[ScreenMaskOp],
    store: &SoftwareTextureStore,
) -> Result<Option<Vec<u8>>, RenderError> {
    build_screen_mask_scaled(width, height, 1, ops, store)
}

/// Evaluates [`ScreenMaskOp`] commands into a backing mask buffer scaled by `render_scale`.
pub fn build_screen_mask_scaled(
    width: u32,
    height: u32,
    render_scale: u32,
    ops: &[ScreenMaskOp],
    store: &SoftwareTextureStore,
) -> Result<Option<Vec<u8>>, RenderError> {
    if ops.is_empty() {
        return Ok(None);
    }
    let scale = i64::from(render_scale.clamp(1, 4));
    let mut mask = vec![0u8; width as usize * height as usize];
    for op in ops {
        match op {
            ScreenMaskOp::Clear => mask.fill(0),
            ScreenMaskOp::Fill => mask.fill(255),
            ScreenMaskOp::AndImage {
                texture,
                x,
                y,
                centered,
            }
            | ScreenMaskOp::OrImage {
                texture,
                x,
                y,
                centered,
            } => {
                let is_and = matches!(op, ScreenMaskOp::AndImage { .. });
                let tex = store.resolve(texture)?;
                let ox = (i64::from(*x)
                    - if *centered {
                        i64::from(tex.width / 2)
                    } else {
                        0
                    })
                    * scale;
                let oy = (i64::from(*y)
                    - if *centered {
                        i64::from(tex.height / 2)
                    } else {
                        0
                    })
                    * scale;
                let dw = i64::from(tex.width) * scale;
                let dh = i64::from(tex.height) * scale;
                for py in 0..dh {
                    let dy = oy + py;
                    if dy < 0 || dy >= i64::from(height) {
                        continue;
                    }
                    let sy = (py / scale).min(i64::from(tex.height - 1)) as u32;
                    for px in 0..dw {
                        let dx = ox + px;
                        if dx < 0 || dx >= i64::from(width) {
                            continue;
                        }
                        let sx = (px / scale).min(i64::from(tex.width - 1)) as u32;
                        let value = tex.pixel(sx, sy)[2];
                        let dst = &mut mask[dy as usize * width as usize + dx as usize];
                        if is_and {
                            *dst &= value;
                        } else {
                            *dst |= value;
                        }
                    }
                }
            }
        }
    }
    Ok(Some(mask))
}

const MAX_BAKED_FILTER_CACHE_ENTRIES: usize = 32;
const MAX_BAKED_FILTER_CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BakedFilterCacheKey {
    texture: TextureRef,
    region: [u32; 4],
    ops: Vec<ConversionFilterOp>,
    source_fingerprint: u64,
}

#[derive(Debug)]
struct BakedFilterCacheEntry {
    texture: Arc<SoftwareTexture>,
    last_used: u64,
}

#[derive(Debug, Default)]
struct BakedFilterCache {
    entries: BTreeMap<BakedFilterCacheKey, BakedFilterCacheEntry>,
    total_bytes: usize,
    access_seq: u64,
    hits: u64,
    misses: u64,
}

impl BakedFilterCache {
    fn get_or_bake(
        &mut self,
        texture_ref: &TextureRef,
        source: &SoftwareTexture,
        region: [u32; 4],
        filter_ops: &[ConversionFilterOp],
    ) -> Arc<SoftwareTexture> {
        let key = BakedFilterCacheKey {
            texture: texture_ref.clone(),
            region,
            ops: filter_ops.to_vec(),
            source_fingerprint: texture_content_fingerprint(source, region),
        };
        self.access_seq = self.access_seq.saturating_add(1);
        let seq = self.access_seq;
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = seq;
            self.hits = self.hits.saturating_add(1);
            return Arc::clone(&entry.texture);
        }
        self.misses = self.misses.saturating_add(1);
        let (bw, bh, rgba) = apply_conversion_filters_rgba_region(
            source.width,
            source.height,
            &source.rgba,
            region,
            filter_ops,
        );
        let entry_bytes = rgba.len();
        let baked = Arc::new(SoftwareTexture {
            width: bw,
            height: bh,
            rgba,
        });
        if entry_bytes <= MAX_BAKED_FILTER_CACHE_BYTES {
            while self.entries.len() >= MAX_BAKED_FILTER_CACHE_ENTRIES
                || self.total_bytes.saturating_add(entry_bytes) > MAX_BAKED_FILTER_CACHE_BYTES
            {
                let Some(lru_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(evicted) = self.entries.remove(&lru_key) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.texture.rgba.len());
                }
            }
            self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
            self.entries.insert(
                key,
                BakedFilterCacheEntry {
                    texture: Arc::clone(&baked),
                    last_used: seq,
                },
            );
        }
        baked
    }
}

fn texture_content_fingerprint(source: &SoftwareTexture, region: [u32; 4]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut h = FNV_OFFSET;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(FNV_PRIME);
    };
    mix(&mut h, u64::from(source.width));
    mix(&mut h, u64::from(source.height));
    mix(&mut h, source.rgba.len() as u64);
    let [rx, ry, rw, rh] = region;
    if rw == 0 || rh == 0 || source.width == 0 || source.height == 0 {
        return h;
    }
    // Sample a deterministic 4x4 grid inside the cropped region so updated ScreenCaptures or
    // DynamicRgba textures invalidate cleanly while static ImagePaths hit in O(1).
    let steps = 4u32;
    for sy_i in 0..steps {
        let py =
            (ry + sy_i.saturating_mul(rh.saturating_sub(1)) / (steps - 1)).min(source.height - 1);
        for sx_i in 0..steps {
            let px = (rx + sx_i.saturating_mul(rw.saturating_sub(1)) / (steps - 1))
                .min(source.width - 1);
            let p = source.pixel(px, py);
            mix(&mut h, u64::from(u32::from_le_bytes(p)));
        }
    }
    h
}

/// Headless deterministic software renderer for [`RenderScene`].
#[derive(Debug, Default)]
pub struct SoftwareRenderer {
    baked_filter_cache: Mutex<BakedFilterCache>,
}

impl Clone for SoftwareRenderer {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl SoftwareRenderer {
    pub fn new() -> Self {
        Self {
            baked_filter_cache: Mutex::new(BakedFilterCache::default()),
        }
    }

    #[cfg(test)]
    fn baked_filter_cache_stats(&self) -> (u64, u64, usize) {
        let guard = self.baked_filter_cache.lock().unwrap();
        (guard.hits, guard.misses, guard.entries.len())
    }

    /// Rasterizes a complete [`RenderScene`] into a deterministic RGBA8 [`SoftwareSurface`].
    pub fn render_scene(
        &self,
        scene: &RenderScene,
        store: &SoftwareTextureStore,
    ) -> Result<SoftwareSurface, RenderError> {
        let scale = scene.effective_render_scale();
        let scale_f = scale as f32;
        let [w, h] = scene.backing_dimensions();
        let clear = scene
            .clear_color
            .map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8);
        let mut target = SoftwareSurface::new(w, h, clear)?;
        let screen_mask = build_screen_mask_scaled(w, h, scale, &scene.screen_mask_ops, store)?;

        // `scene_zoom` and `screen_shake` are applied directly to map-pass quad geometry so
        // zoomed-out tiles (`< 100%`) outside the unzoomed viewport render cleanly without 16:9
        // offscreen clipping; allocate `map_buffer` only when map HSB or blur filters are active.
        let has_map_filter = scene.has_map_hsb_filter() || scene.has_map_blur_filter();
        let mut map_buffer = if has_map_filter {
            Some(SoftwareSurface::new(w, h, [0, 0, 0, 0])?)
        } else {
            None
        };
        let mut map_buffer_dirty = false;
        let mut map_flushed = false;
        let mut tone_applied = false;

        for quad in &scene.quads {
            if quad.opacity == 0 {
                continue;
            }
            // If map quads (`MapParallax` or `MapTilePriority0`) rendered into `map_buffer` and
            // an interleaved negative-ID picture layer (`BackgroundPicture` `<= -100_000` or
            // `MapFloorPicture` `-99_999..=-1`) arrives next, flush the preceding map segment
            // first so the picture composites cleanly in exact native order without double-zooming.
            let is_interleaved_map_pic = matches!(
                quad.layer,
                wolf_core::render_scene::RenderLayer::BackgroundPicture(_)
                    | wolf_core::render_scene::RenderLayer::MapFloorPicture(_)
                    | wolf_core::render_scene::RenderLayer::MapAttachedPicture(_)
            );
            if is_interleaved_map_pic
                && map_buffer_dirty
                && let Some(map_surf) = map_buffer.as_mut()
            {
                blit_map_surface(&mut target, map_surf, scene);
                map_surf.rgba.fill(0);
                map_buffer_dirty = false;
            }
            if !quad.layer.is_map_pass() && !map_flushed && !is_interleaved_map_pic {
                if let Some(map_surf) = map_buffer.take()
                    && map_buffer_dirty
                {
                    blit_map_surface(&mut target, &map_surf, scene);
                }
                map_buffer_dirty = false;
                map_flushed = true;
            }
            if !quad.layer.affected_by_screen_tone() && !tone_applied {
                if let Some(map_surf) = map_buffer.take()
                    && map_buffer_dirty
                {
                    blit_map_surface(&mut target, &map_surf, scene);
                }
                map_buffer_dirty = false;
                map_flushed = true;
                apply_screen_tone(&mut target, scene.screen_tone);
                tone_applied = true;
            }

            let effective_quad: Cow<'_, DrawQuad> = if quad.layer.is_map_pass() {
                let Some(q) = crate::transform_map_quad(quad, scene.scene_zoom, scene.screen_shake)
                else {
                    continue;
                };
                Cow::Owned(q)
            } else {
                Cow::Borrowed(quad)
            };
            let tex = resolve_scene_texture(store, scene, &effective_quad.texture)?;
            let mask_ref = if effective_quad.masked {
                screen_mask.as_deref()
            } else {
                None
            };
            let filter_ops = scene.quad_conversion_ops(&effective_quad);
            let bilinear = quad_uses_bilinear(scene, &effective_quad);
            let scaled_quad: Cow<'_, DrawQuad> = if scale == 1 {
                effective_quad
            } else {
                let mut q = effective_quad.into_owned();
                q.geometry = match q.geometry {
                    QuadGeometry::Rect {
                        x,
                        y,
                        width,
                        height,
                    } => QuadGeometry::Rect {
                        x: x * scale_f,
                        y: y * scale_f,
                        width: width * scale_f,
                        height: height * scale_f,
                    },
                    QuadGeometry::FreeCorners(corners) => QuadGeometry::FreeCorners(
                        corners.map(|[cx, cy]| [cx * scale_f, cy * scale_f]),
                    ),
                };
                Cow::Owned(q)
            };
            if quad.layer.is_map_pass()
                && let Some(map_surf) = map_buffer.as_mut()
            {
                rasterize_quad(
                    map_surf,
                    &tex,
                    &scaled_quad,
                    mask_ref,
                    &filter_ops,
                    bilinear,
                    Some(&self.baked_filter_cache),
                );
                map_buffer_dirty = true;
                continue;
            }
            rasterize_quad(
                &mut target,
                &tex,
                &scaled_quad,
                mask_ref,
                &filter_ops,
                bilinear,
                Some(&self.baked_filter_cache),
            );
        }

        if let Some(map_surf) = map_buffer.take()
            && map_buffer_dirty
        {
            blit_map_surface(&mut target, &map_surf, scene);
        }
        if !tone_applied {
            apply_screen_tone(&mut target, scene.screen_tone);
        }
        if let Some(flash) = scene.screen_flash {
            apply_screen_flash(&mut target, flash);
        }
        if scene.has_screen_blur_filter() {
            let (_, _, blurred) = blur_rgba_region_scaled(
                target.width,
                target.height,
                &target.rgba,
                [0, 0, target.width, target.height],
                scene.screen_blur_radius,
                scale,
            );
            target.rgba = blurred;
        }
        if scene.has_screen_hsb_filter() {
            apply_hsb_surface_mode(
                &mut target,
                scene.screen_hsb_filter,
                scene.screen_hsb_hue_lock,
            );
        }
        if let Some(transition) = &scene.transition {
            apply_transition(&mut target, transition, store)?;
        }

        Ok(target)
    }
}

fn blit_map_surface(target: &mut SoftwareSurface, map: &SoftwareSurface, scene: &RenderScene) {
    let scale = scene.effective_render_scale();
    if map.width == 0 || map.height == 0 {
        return;
    }
    let mut map_tex = map.to_texture();
    if scene.has_map_blur_filter() {
        let (_, _, blurred) = blur_rgba_region_scaled(
            map_tex.width,
            map_tex.height,
            &map_tex.rgba,
            [0, 0, map_tex.width, map_tex.height],
            scene.map_blur_radius,
            scale,
        );
        map_tex.rgba = blurred;
    }
    if scene.has_map_hsb_filter() {
        apply_hsb_rgba_slice_mode(
            &mut map_tex.rgba,
            scene.map_hsb_filter,
            scene.map_hsb_hue_lock,
        );
    }
    rasterize_axis_aligned(
        target,
        &map_tex,
        [0, 0, map.width, map.height],
        [0, 0, map.width as i32, map.height as i32],
        255,
        BlendMode::Normal,
        [0, 0, 0],
        None,
        &[],
        false,
    );
}

fn resolve_scene_texture<'a>(
    store: &'a SoftwareTextureStore,
    scene: &RenderScene,
    key: &TextureRef,
) -> Result<Cow<'a, SoftwareTexture>, RenderError> {
    match store.resolve(key) {
        Ok(tex) => Ok(tex),
        Err(RenderError::MissingTexture(_)) => {
            if let TextureRef::DynamicRgba { image_id } = key
                && let Some(img) = scene.dynamic_images.get(image_id)
            {
                return Ok(Cow::Owned(SoftwareTexture::new(
                    img.width,
                    img.height,
                    img.rgba.clone(),
                )?));
            }
            Err(RenderError::MissingTexture(format!("{key:?}")))
        }
        Err(err) => Err(err),
    }
}

fn quad_uses_bilinear(scene: &RenderScene, quad: &DrawQuad) -> bool {
    if matches!(quad.texture, TextureRef::SolidWhite) {
        return false;
    }
    let map_zoomed = scene
        .scene_zoom
        .is_some_and(|z| (z.scale_percent - 100.0).abs() > 1e-3);
    if quad.layer.is_map_pass() {
        scene.map_smooth_zoom && map_zoomed
    } else if quad.layer.picture_id().is_some() {
        scene.smooth_scaling
    } else {
        false
    }
}

fn apply_transition(
    target: &mut SoftwareSurface,
    transition: &TransitionState,
    store: &SoftwareTextureStore,
) -> Result<(), RenderError> {
    if transition.black_backdrop {
        for pixel in target.rgba.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
    let captured = store.resolve(&transition.captured)?;
    match &transition.kind {
        TransitionKind::Fade => {
            rasterize_axis_aligned(
                target,
                &captured,
                [0, 0, captured.width, captured.height],
                [0, 0, target.width as i32, target.height as i32],
                u32::from(transition.opacity),
                BlendMode::Normal,
                [0, 0, 0],
                None,
                &[],
                false,
            );
        }
        TransitionKind::Mask { texture } => {
            let mask = store.resolve(texture)?;
            let (tw, th) = (target.width, target.height);
            let (mw, mh) = (mask.width, mask.height);
            let (cw, ch) = (captured.width, captured.height);
            for y in 0..th {
                let my = (u64::from(y) * u64::from(mh) / u64::from(th)) as u32;
                let cy = (u64::from(y) * u64::from(ch) / u64::from(th)) as u32;
                for x in 0..tw {
                    let mx = (u64::from(x) * u64::from(mw) / u64::from(tw)) as u32;
                    let cx = (u64::from(x) * u64::from(cw) / u64::from(tw)) as u32;
                    let mask_red = mask.pixel(mx, my)[0];
                    let alpha =
                        TransitionState::evaluate_mask_alpha(mask_red, transition.ink_offset);
                    let old_px = captured.pixel(cx, cy);
                    let at = (y as usize * tw as usize + x as usize) * 4;
                    let dst = &mut target.rgba[at..at + 4];
                    for c in 0..3 {
                        let old = f32::from(old_px[c]);
                        let new = f32::from(dst[c]);
                        dst[c] = (old * alpha + new * (1.0 - alpha))
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                    dst[3] = 255;
                }
            }
        }
    }
    Ok(())
}

fn rasterize_quad(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    quad: &DrawQuad,
    screen_mask: Option<&[u8]>,
    filter_ops: &[ConversionFilterOp],
    bilinear: bool,
    filter_cache: Option<&Mutex<BakedFilterCache>>,
) {
    if filter_ops.iter().any(|op| op.is_blur()) {
        let sw = source.width as f32;
        let sh = source.height as f32;
        let u_lo = quad.uv.u_min.min(quad.uv.u_max);
        let u_hi = quad.uv.u_min.max(quad.uv.u_max);
        let v_lo = quad.uv.v_min.min(quad.uv.v_max);
        let v_hi = quad.uv.v_min.max(quad.uv.v_max);
        let sx0 = (u_lo * sw).round().clamp(0.0, sw) as u32;
        let sy0 = (v_lo * sh).round().clamp(0.0, sh) as u32;
        let sx1 = (u_hi * sw).round().clamp(0.0, sw) as u32;
        let sy1 = (v_hi * sh).round().clamp(0.0, sh) as u32;
        let src_w = sx1
            .saturating_sub(sx0)
            .max(1)
            .min(source.width.saturating_sub(sx0));
        let src_h = sy1
            .saturating_sub(sy0)
            .max(1)
            .min(source.height.saturating_sub(sy0));
        let region = [sx0, sy0, src_w, src_h];
        let cacheable = !matches!(quad.texture, TextureRef::Video { .. });
        let filtered_arc = if cacheable
            && let Some(cache_mutex) = filter_cache
            && let Ok(mut cache) = cache_mutex.lock()
        {
            Some(cache.get_or_bake(&quad.texture, source, region, filter_ops))
        } else {
            None
        };
        let owned_tex;
        let filtered_ref: &SoftwareTexture = if let Some(ref arc) = filtered_arc {
            arc.as_ref()
        } else {
            let (bw, bh, rgba) = apply_conversion_filters_rgba_region(
                source.width,
                source.height,
                &source.rgba,
                region,
                filter_ops,
            );
            owned_tex = SoftwareTexture {
                width: bw,
                height: bh,
                rgba,
            };
            &owned_tex
        };
        let mut remapped = quad.clone();
        remapped.uv = UvRect {
            u_min: if quad.uv.u_min <= quad.uv.u_max {
                0.0
            } else {
                1.0
            },
            v_min: if quad.uv.v_min <= quad.uv.v_max {
                0.0
            } else {
                1.0
            },
            u_max: if quad.uv.u_min <= quad.uv.u_max {
                1.0
            } else {
                0.0
            },
            v_max: if quad.uv.v_min <= quad.uv.v_max {
                1.0
            } else {
                0.0
            },
        };
        rasterize_quad(
            target,
            filtered_ref,
            &remapped,
            screen_mask,
            &[],
            bilinear,
            None,
        );
        return;
    }

    match quad.geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } if quad.rotation == 0.0 && width > 0.0 && height > 0.0 => {
            let sw = source.width as f32;
            let sh = source.height as f32;
            let sx0 = (quad.uv.u_min * sw).round().clamp(0.0, sw) as u32;
            let sy0 = (quad.uv.v_min * sh).round().clamp(0.0, sh) as u32;
            let sx1 = (quad.uv.u_max * sw).round().clamp(0.0, sw) as u32;
            let sy1 = (quad.uv.v_max * sh).round().clamp(0.0, sh) as u32;
            let src_w = sx1.saturating_sub(sx0).max(1).min(source.width - sx0);
            let src_h = sy1.saturating_sub(sy0).max(1).min(source.height - sy0);
            // Shared-endpoint integer rounding: adjacent fractional zoomed tiles `[x, x + w]`
            // and `[x + w, x + 2w]` round their shared boundary `(x + w).round()` identically,
            // eliminating 1px black vertical/horizontal cracks between zoomed map tiles.
            let x0 = x.round() as i32;
            let y0 = y.round() as i32;
            let dst_w = ((x + width).round() as i32 - x0).max(1);
            let dst_h = ((y + height).round() as i32 - y0).max(1);
            rasterize_axis_aligned(
                target,
                source,
                [sx0, sy0, src_w, src_h],
                [x0, y0, dst_w, dst_h],
                u32::from(quad.opacity),
                quad.blend,
                quad.rgb_tint,
                screen_mask,
                filter_ops,
                bilinear,
            );
        }
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => {
            if width.abs() < 0.0001 || height.abs() < 0.0001 {
                return;
            }
            let cx = f64::from(x) + f64::from(width) * 0.5;
            let cy = f64::from(y) + f64::from(height) * 0.5;
            let (sin, cos) = f64::from(quad.rotation).sin_cos();
            let half_x =
                (f64::from(width) * cos).abs() * 0.5 + (f64::from(height) * sin).abs() * 0.5;
            let half_y =
                (f64::from(width) * sin).abs() * 0.5 + (f64::from(height) * cos).abs() * 0.5;
            let left = (cx - half_x).floor().max(0.0) as u32;
            let top = (cy - half_y).floor().max(0.0) as u32;
            let right = (cx + half_x).ceil().clamp(0.0, f64::from(target.width)) as u32;
            let bottom = (cy + half_y).ceil().clamp(0.0, f64::from(target.height)) as u32;
            let uv_bounds = quad_uv_texel_bounds(source, quad.uv);

            for py in top..bottom {
                for px in left..right {
                    let idx = py as usize * target.width as usize + px as usize;
                    if screen_mask.is_some_and(|m| m[idx] != 0) {
                        continue;
                    }
                    let dx = f64::from(px) + 0.5 - cx;
                    let dy = f64::from(py) + 0.5 - cy;
                    let u = (dx * cos + dy * sin) / f64::from(width) + 0.5;
                    let v = (-dx * sin + dy * cos) / f64::from(height) + 0.5;
                    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                        continue;
                    }
                    let tu =
                        f64::from(quad.uv.u_min) + u * f64::from(quad.uv.u_max - quad.uv.u_min);
                    let tv =
                        f64::from(quad.uv.v_min) + v * f64::from(quad.uv.v_max - quad.uv.v_min);
                    let sampled = if bilinear {
                        sample_bilinear(
                            source,
                            tu * f64::from(source.width) - 0.5,
                            tv * f64::from(source.height) - 0.5,
                            uv_bounds,
                        )
                    } else {
                        let sx = (tu * f64::from(source.width))
                            .clamp(0.0, f64::from(source.width - 1))
                            as u32;
                        let sy = (tv * f64::from(source.height))
                            .clamp(0.0, f64::from(source.height - 1))
                            as u32;
                        source.pixel(sx, sy)
                    };
                    let src = sample_with_filters(sampled, filter_ops);
                    blend_pixel(
                        &mut target.rgba[idx * 4..idx * 4 + 4],
                        src,
                        u32::from(quad.opacity),
                        quad.blend,
                        quad.rgb_tint,
                    );
                }
            }
        }
        QuadGeometry::FreeCorners(_) => {
            let corners = quad.geometry.to_corners(quad.rotation);
            let uv0 = [quad.uv.u_min, quad.uv.v_min];
            let uv1 = [quad.uv.u_max, quad.uv.v_min];
            let uv2 = [quad.uv.u_max, quad.uv.v_max];
            let uv3 = [quad.uv.u_min, quad.uv.v_max];
            // Same triangulation as quad.wgsl: (0, 1, 3) and (3, 1, 2).
            rasterize_triangle(
                target,
                source,
                [corners[0], corners[1], corners[3]],
                [uv0, uv1, uv3],
                quad,
                screen_mask,
                filter_ops,
                bilinear,
            );
            rasterize_triangle(
                target,
                source,
                [corners[3], corners[1], corners[2]],
                [uv3, uv1, uv2],
                quad,
                screen_mask,
                filter_ops,
                bilinear,
            );
        }
    }
}

#[inline]
fn sample_with_filters(mut src: [u8; 4], filter_ops: &[ConversionFilterOp]) -> [u8; 4] {
    if filter_ops.is_empty() || src[3] == 0 {
        return src;
    }
    let mut rgb = [src[0], src[1], src[2]];
    for &op in filter_ops {
        rgb = apply_color_op_rgb_u8(rgb, op);
    }
    src[0] = rgb[0];
    src[1] = rgb[1];
    src[2] = rgb[2];
    src
}

fn quad_uv_texel_bounds(source: &SoftwareTexture, uv: UvRect) -> [u32; 4] {
    let sw = source.width as f32;
    let sh = source.height as f32;
    let u_lo = uv.u_min.min(uv.u_max);
    let u_hi = uv.u_min.max(uv.u_max);
    let v_lo = uv.v_min.min(uv.v_max);
    let v_hi = uv.v_min.max(uv.v_max);
    let x0 = (u_lo * sw).floor().clamp(0.0, (source.width - 1) as f32) as u32;
    let y0 = (v_lo * sh).floor().clamp(0.0, (source.height - 1) as f32) as u32;
    let x1 = ((u_hi * sw).ceil().max(1.0) as u32)
        .saturating_sub(1)
        .clamp(x0, source.width - 1);
    let y1 = ((v_hi * sh).ceil().max(1.0) as u32)
        .saturating_sub(1)
        .clamp(y0, source.height - 1);
    [x0, y0, x1, y1]
}

#[inline]
fn sample_bilinear(source: &SoftwareTexture, fx: f64, fy: f64, bounds: [u32; 4]) -> [u8; 4] {
    let [bx0, by0, bx1, by1] = bounds;
    let cx = fx.clamp(f64::from(bx0), f64::from(bx1));
    let cy = fy.clamp(f64::from(by0), f64::from(by1));
    let x0 = (cx.floor() as u32).clamp(bx0, bx1);
    let x1 = (x0 + 1).min(bx1);
    let y0 = (cy.floor() as u32).clamp(by0, by1);
    let y1 = (y0 + 1).min(by1);
    let tx = (cx - f64::from(x0)).clamp(0.0, 1.0);
    let ty = (cy - f64::from(y0)).clamp(0.0, 1.0);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    let p00 = source.pixel(x0, y0);
    let p10 = source.pixel(x1, y0);
    let p01 = source.pixel(x0, y1);
    let p11 = source.pixel(x1, y1);
    std::array::from_fn(|c| {
        let v = f64::from(p00[c]) * w00
            + f64::from(p10[c]) * w10
            + f64::from(p01[c]) * w01
            + f64::from(p11[c]) * w11;
        v.round().clamp(0.0, 255.0) as u8
    })
}

#[allow(clippy::too_many_arguments)]
fn rasterize_axis_aligned(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    src_rect: [u32; 4],
    dst_rect: [i32; 4],
    opacity: u32,
    mode: BlendMode,
    tint: [i16; 3],
    screen_mask: Option<&[u8]>,
    filter_ops: &[ConversionFilterOp],
    bilinear: bool,
) {
    let [sx0, sy0, sw, sh] = src_rect;
    let [dx0, dy0, dw, dh] = dst_rect;
    if opacity == 0 || sw == 0 || sh == 0 || dw <= 0 || dh <= 0 {
        return;
    }
    let left = i64::from(dx0).clamp(0, i64::from(target.width));
    let right = (i64::from(dx0) + i64::from(dw)).clamp(0, i64::from(target.width));
    let top = i64::from(dy0).clamp(0, i64::from(target.height));
    let bottom = (i64::from(dy0) + i64::from(dh)).clamp(0, i64::from(target.height));
    if left >= right || top >= bottom {
        return;
    }

    // 1:1 unscaled axis-aligned fast path: at exact integer scale (`dw == sw && dh == sh`),
    // bilinear sampling `(x + 0.5) * 1.0 - 0.5 == x` reduces bit-identically to direct texel
    // lookup, skipping 4-tap f64 bilinear math and transparently skipping `alpha == 0` pixels.
    let one_to_one = dw as u32 == sw && dh as u32 == sh;
    if one_to_one {
        let target_w = target.width as usize;
        let src_w_stride = source.width as usize;
        let direct_normal = filter_ops.is_empty()
            && screen_mask.is_none()
            && opacity == 255
            && mode == BlendMode::Normal
            && tint == [0, 0, 0];
        for py in top..bottom {
            let sy = sy0 as usize + (py - i64::from(dy0)) as usize;
            let src_row_off = sy * src_w_stride;
            let dst_row_off = (py as usize) * target_w;
            let sx_start = sx0 as usize + (left - i64::from(dx0)) as usize;
            let span = (right - left) as usize;
            if direct_normal {
                let dst_base = (dst_row_off + left as usize) * 4;
                let src_base = (src_row_off + sx_start) * 4;
                for i in 0..span {
                    let sb = src_base + i * 4;
                    let a = source.rgba[sb + 3];
                    if a == 0 {
                        continue;
                    }
                    let db = dst_base + i * 4;
                    if a == 255 {
                        target.rgba[db..db + 4].copy_from_slice(&source.rgba[sb..sb + 4]);
                    } else {
                        let src = [source.rgba[sb], source.rgba[sb + 1], source.rgba[sb + 2], a];
                        blend_pixel(
                            &mut target.rgba[db..db + 4],
                            src,
                            255,
                            BlendMode::Normal,
                            [0, 0, 0],
                        );
                    }
                }
            } else {
                for i in 0..span {
                    let px = left as usize + i;
                    let idx = dst_row_off + px;
                    if screen_mask.is_some_and(|m| m[idx] != 0) {
                        continue;
                    }
                    let sb = (src_row_off + sx_start + i) * 4;
                    let a = source.rgba[sb + 3];
                    if a == 0 {
                        continue;
                    }
                    let sampled = [source.rgba[sb], source.rgba[sb + 1], source.rgba[sb + 2], a];
                    let src = sample_with_filters(sampled, filter_ops);
                    blend_pixel(
                        &mut target.rgba[idx * 4..idx * 4 + 4],
                        src,
                        opacity,
                        mode,
                        tint,
                    );
                }
            }
        }
        return;
    }

    let bounds = [sx0, sy0, sx0 + sw - 1, sy0 + sh - 1];

    for py in top..bottom {
        let sy_nearest = sy0
            + ((py - i64::from(dy0)) as u64 * u64::from(sh) / dh as u64).min(u64::from(sh - 1))
                as u32;
        let fy_linear = f64::from(sy0)
            + ((py - i64::from(dy0)) as f64 + 0.5) * f64::from(sh) / f64::from(dh)
            - 0.5;
        for px in left..right {
            let idx = (py as usize) * (target.width as usize) + (px as usize);
            if screen_mask.is_some_and(|m| m[idx] != 0) {
                continue;
            }
            let sampled = if bilinear {
                let fx_linear = f64::from(sx0)
                    + ((px - i64::from(dx0)) as f64 + 0.5) * f64::from(sw) / f64::from(dw)
                    - 0.5;
                sample_bilinear(source, fx_linear, fy_linear, bounds)
            } else {
                let sx = sx0
                    + ((px - i64::from(dx0)) as u64 * u64::from(sw) / dw as u64)
                        .min(u64::from(sw - 1)) as u32;
                source.pixel(sx, sy_nearest)
            };
            if sampled[3] == 0 {
                continue;
            }
            let src = sample_with_filters(sampled, filter_ops);
            blend_pixel(
                &mut target.rgba[idx * 4..idx * 4 + 4],
                src,
                opacity,
                mode,
                tint,
            );
        }
    }
}

fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (p[0] - a[0]) * (b[1] - a[1]) - (p[1] - a[1]) * (b[0] - a[0])
}

#[allow(clippy::too_many_arguments)]
fn rasterize_triangle(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    v: [[f32; 2]; 3],
    uvs: [[f32; 2]; 3],
    quad: &DrawQuad,
    screen_mask: Option<&[u8]>,
    filter_ops: &[ConversionFilterOp],
    bilinear: bool,
) {
    let area = edge(v[0], v[1], v[2]);
    if area.abs() < 1e-6 {
        return;
    }
    let min_x = v[0][0].min(v[1][0]).min(v[2][0]).floor().max(0.0) as u32;
    let min_y = v[0][1].min(v[1][1]).min(v[2][1]).floor().max(0.0) as u32;
    let max_x = v[0][0]
        .max(v[1][0])
        .max(v[2][0])
        .ceil()
        .clamp(0.0, target.width as f32) as u32;
    let max_y = v[0][1]
        .max(v[1][1])
        .max(v[2][1])
        .ceil()
        .clamp(0.0, target.height as f32) as u32;
    let uv_bounds = quad_uv_texel_bounds(source, quad.uv);

    for py in min_y..max_y {
        for px in min_x..max_x {
            let p = [px as f32 + 0.5, py as f32 + 0.5];
            let w0 = edge(v[1], v[2], p) / area;
            let w1 = edge(v[2], v[0], p) / area;
            let w2 = edge(v[0], v[1], p) / area;
            if w0 < -1e-5 || w1 < -1e-5 || w2 < -1e-5 {
                continue;
            }
            let idx = py as usize * target.width as usize + px as usize;
            if screen_mask.is_some_and(|m| m[idx] != 0) {
                continue;
            }
            let u = (w0 * uvs[0][0] + w1 * uvs[1][0] + w2 * uvs[2][0]).clamp(0.0, 1.0);
            let vt = (w0 * uvs[0][1] + w1 * uvs[1][1] + w2 * uvs[2][1]).clamp(0.0, 1.0);
            let sampled = if bilinear {
                sample_bilinear(
                    source,
                    f64::from(u) * f64::from(source.width) - 0.5,
                    f64::from(vt) * f64::from(source.height) - 0.5,
                    uv_bounds,
                )
            } else {
                let sx = ((u * source.width as f32).floor() as i32)
                    .clamp(0, source.width as i32 - 1) as u32;
                let sy = ((vt * source.height as f32).floor() as i32)
                    .clamp(0, source.height as i32 - 1) as u32;
                source.pixel(sx, sy)
            };
            let src = sample_with_filters(sampled, filter_ops);
            blend_pixel(
                &mut target.rgba[idx * 4..idx * 4 + 4],
                src,
                u32::from(quad.opacity),
                quad.blend,
                quad.rgb_tint,
            );
        }
    }
}

#[inline]
fn blend_pixel(dst: &mut [u8], src: [u8; 4], opacity: u32, mode: BlendMode, tint: [i16; 3]) {
    let alpha = (u32::from(src[3]) * opacity + 127) / 255;
    if alpha == 0 {
        return;
    }
    let da = u32::from(dst[3]);
    if da == 255 {
        for c in 0..3 {
            dst[c] = tinted_channel(dst[c], src[c], alpha, mode, tint[c]);
        }
        return;
    }
    // Straight-alpha Porter-Duff compositing onto a non-opaque buffer (e.g. offscreen map layer
    // under scene_zoom / screen_shake), matching GamePro / wolf-rs native_scene_render.rs.
    let out = alpha * 255 + da * (255 - alpha);
    if out == 0 {
        return;
    }
    for c in 0..3 {
        let t = i32::from(tint[c]);
        let base = u32::from(src[c]) * (255 + t.min(0)).clamp(0, 255) as u32 / 255;
        let d = u32::from(dst[c]);
        let numerator = match mode {
            BlendMode::Add => base * alpha * 255 + d * da * 255,
            BlendMode::Sub => (d * da * 255).saturating_sub(base * alpha * 255),
            BlendMode::Multiply => (base * d / 255) * alpha * 255 + d * da * (255 - alpha),
            BlendMode::Normal => base * alpha * 255 + d * da * (255 - alpha),
        };
        let first = ((numerator + out / 2) / out).min(255);
        let positive = (u64::from(src[c]) * u64::from(alpha) * t.max(0) as u64 + 32512) / 65025;
        dst[c] = (u64::from(first) + positive).min(255) as u8;
    }
    dst[3] = ((out + 127) / 255) as u8;
}

#[cfg(test)]
mod tests;
