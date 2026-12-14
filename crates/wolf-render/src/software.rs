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
mod tests {
    use super::*;
    use wolf_core::picture::PictureManager;
    use wolf_core::render_scene::{RenderLayer, UvRect};

    #[test]
    fn additive_and_multiply_two_pass_tint_matches_wolf_rs_exact_vectors() {
        // From wolf-rs native_media tests:
        // dst = [100,100,100], src = [50,50,50], color transition +20/-20/0 => tint = [+51, -51, 0]
        // Expected: Add -> [160, 140, 150], Multiply -> [30, 16, 20]
        for (blend_code, expected) in [(1u32, [160u8, 140, 150]), (3u32, [30u8, 16, 20])] {
            let mut mgr = PictureManager::new(2, 2).unwrap();
            let mut store = SoftwareTextureStore::new();
            store.insert_image(
                "bg.png",
                SoftwareTexture::solid(1, 1, [100, 100, 100, 255]).unwrap(),
            );
            store.insert_image(
                "fg.png",
                SoftwareTexture::solid(1, 1, [50, 50, 50, 255]).unwrap(),
            );

            let bg = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
            mgr.execute(150, &bg, &bg, "bg.png", |_| Ok([1, 1]))
                .unwrap();
            let fg = [(blend_code << 8) as i32, 2, 0, 1, 1, 1, 255, 0, 0, 100, 0];
            mgr.execute(150, &fg, &fg, "fg.png", |_| Ok([1, 1]))
                .unwrap();
            let color = [16, 0, 2, 2, 20, -20, 0, 0];
            mgr.execute(290, &color, &color, "", |_| unreachable!())
                .unwrap();

            let scene = mgr.emit_render_scene(vec![]).unwrap();
            let surface = SoftwareRenderer::new()
                .render_scene(&scene, &store)
                .unwrap();
            assert_eq!(&surface.pixel(0, 0)[..3], &expected);
        }
    }

    #[test]
    fn gradient_multiply_and_add_layers_match_common14_reference() {
        let mut mgr = PictureManager::new(1280, 720).unwrap();
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "bg.png",
            SoftwareTexture::solid(1280, 720, [200, 100, 50, 255]).unwrap(),
        );

        let bg = [0, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &bg, &bg, "bg.png", |_| Ok([1280, 720]))
            .unwrap();
        let mul_grad = [816, 999_998, 0, 1280, 720, 1, 255, 0, 0, 100, 0];
        mgr.execute(
            150,
            &mul_grad,
            &mul_grad,
            "<GRADY-555-555>",
            |_| unreachable!(),
        )
        .unwrap();
        let add_grad = [304, 999_999, 0, 1280, 720, 1, 255, 0, 0, 100, 0];
        mgr.execute(
            150,
            &add_grad,
            &add_grad,
            "<GRADY-000-725>",
            |_| unreachable!(),
        )
        .unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let surface = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!(surface.pixel(0, 0), [114, 57, 28, 255]);
        assert_eq!(surface.pixel(0, 360), [215, 86, 100, 255]);
        assert_eq!(surface.pixel(0, 719), [255, 114, 172, 255]);
    }

    #[test]
    fn nine_slice_window_renders_exact_corners_and_center() {
        let mut pixels = Vec::new();
        for row in 0..3u8 {
            for col in 0..3u8 {
                pixels.extend_from_slice(&[10 + row * 30 + col * 10, 0, 0, 255]);
            }
        }
        let mut store = SoftwareTextureStore::new();
        store.insert_image("win.png", SoftwareTexture::new(3, 3, pixels).unwrap());

        let mut mgr = PictureManager::new(20, 20).unwrap();
        let win = [48, 16000, 0, 7, 5, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &win, &win, "win.png", |_| Ok([3, 3]))
            .unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!(
            [
                frame.pixel(0, 0)[0],
                frame.pixel(6, 0)[0],
                frame.pixel(0, 4)[0],
                frame.pixel(6, 4)[0],
                frame.pixel(3, 2)[0],
            ],
            [10, 30, 70, 90, 50]
        );
    }

    #[test]
    fn rotation_and_negative_scale_mirroring_match_wolf_rs() {
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "rect.png",
            SoftwareTexture::solid(4, 2, [255, 0, 0, 255]).unwrap(),
        );
        store.insert_image(
            "asym.png",
            SoftwareTexture::new(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255]).unwrap(),
        );

        let mut mgr = PictureManager::new(12, 12).unwrap();
        let rot = [0x1000, 1, 0, 1, 1, 1, 255, 6, 6, 100, 900];
        mgr.execute(150, &rot, &rot, "rect.png", |_| Ok([4, 2]))
            .unwrap();
        let frame = SoftwareRenderer::new()
            .render_scene(&mgr.emit_render_scene(vec![]).unwrap(), &store)
            .unwrap();
        let mut pts = Vec::new();
        for y in 0..12 {
            for x in 0..12 {
                if frame.pixel(x, y)[0] != 0 {
                    pts.push((x, y));
                }
            }
        }
        assert_eq!(pts.len(), 8);
        assert_eq!(pts.iter().map(|p| p.0).min(), Some(5));
        assert_eq!(pts.iter().map(|p| p.0).max(), Some(6));
        assert_eq!(pts.iter().map(|p| p.1).min(), Some(4));
        assert_eq!(pts.iter().map(|p| p.1).max(), Some(7));

        let mut mgr2 = PictureManager::new(12, 12).unwrap();
        let mirror = [
            0x301000,
            1,
            0,
            1,
            1,
            1,
            255,
            6,
            6,
            -100,
            0,
            0,
            0x0200_0000,
            0,
            0,
            100,
            100,
            100,
            100,
        ];
        mgr2.execute(150, &mirror, &mirror, "asym.png", |_| Ok([2, 1]))
            .unwrap();
        let frame2 = SoftwareRenderer::new()
            .render_scene(&mgr2.emit_render_scene(vec![]).unwrap(), &store)
            .unwrap();
        assert_eq!(frame2.pixel(6, 6), [255, 0, 0, 255]);
        assert_eq!(frame2.pixel(5, 6), [0, 255, 0, 255]);
    }

    #[test]
    fn screen_mask_tone_flash_and_tr_ink_transition_match_wolf_rs() {
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "red.png",
            SoftwareTexture::solid(3, 1, [255, 0, 0, 255]).unwrap(),
        );
        store.insert_image(
            "blue.png",
            SoftwareTexture::solid(3, 1, [0, 0, 255, 255]).unwrap(),
        );
        store.insert_image(
            "tr_ink.png",
            SoftwareTexture::new(
                3,
                1,
                vec![0, 255, 200, 255, 128, 0, 255, 255, 255, 100, 0, 255],
            )
            .unwrap(),
        );

        let mut mgr = PictureManager::new(3, 1).unwrap();
        let pic = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &pic, &pic, "red.png", |_| Ok([3, 1]))
            .unwrap();
        let before = SoftwareRenderer::new()
            .render_scene(&mgr.emit_render_scene(vec![]).unwrap(), &store)
            .unwrap();
        mgr.execute(
            160,
            &[2, 0x10000, 4],
            &[2, 0x10000, 4],
            "tr_ink.png",
            |_| Ok([3, 1]),
        )
        .unwrap();
        mgr.execute(161, &[], &[], "", |_| unreachable!()).unwrap();
        for cap in mgr.take_pending_captures() {
            store.insert_capture(cap.capture_id, before.to_texture());
        }
        mgr.execute(150, &pic, &pic, "blue.png", |_| Ok([3, 1]))
            .unwrap();
        mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();

        mgr.tick(1).unwrap();
        let mid = SoftwareRenderer::new()
            .render_scene(&mgr.emit_render_scene(vec![]).unwrap(), &store)
            .unwrap();
        assert_eq!(
            mid.rgba,
            vec![0, 0, 255, 255, 124, 0, 131, 255, 255, 0, 0, 255]
        );

        // Screen tone (-128) & flash exact math
        let mut s = SoftwareSurface::new(1, 1, [100, 150, 200, 255]).unwrap();
        apply_screen_tone(&mut s, [-128, -128, -128, 0]);
        assert_eq!(s.rgba, vec![50, 75, 100, 255]);

        let mut f = SoftwareSurface::new(1, 1, [100, 150, 200, 255]).unwrap();
        apply_screen_flash(
            &mut f,
            ScreenFlash {
                rgb: [255, 255, 255],
                alpha: 127,
            },
        );
        assert_eq!(f.rgba, vec![177, 202, 227, 255]);
    }

    #[test]
    fn free_corners_quad_rasterizes_arbitrary_polygon() {
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "white.png",
            SoftwareTexture::solid(2, 2, [200, 100, 50, 255]).unwrap(),
        );
        let mut scene = RenderScene::new(8, 8);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(1),
            texture: TextureRef::ImagePath("white.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::FreeCorners([[1.0, 1.0], [6.0, 1.0], [7.0, 6.0], [2.0, 6.0]]),
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!(frame.pixel(4, 3), [200, 100, 50, 255]);
        assert_eq!(frame.pixel(0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn map_layer_renders_over_background_under_scene_zoom_and_screen_shake() {
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "bg.png",
            SoftwareTexture::solid(8, 8, [0, 0, 200, 255]).unwrap(),
        );
        store.insert_image(
            "tile.png",
            SoftwareTexture::solid(2, 2, [200, 40, 20, 255]).unwrap(),
        );
        store.insert_image(
            "actor.png",
            SoftwareTexture::solid(2, 2, [40, 200, 40, 128]).unwrap(),
        );

        let mut scene = RenderScene::new(8, 8);
        scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
            center: [0.0, 0.0],
            scale_percent: 200.0,
        });
        scene.screen_shake = [1.0, 0.0];
        // Background picture behind map layer
        scene.quads.push(DrawQuad {
            layer: RenderLayer::BackgroundPicture(-300_001),
            texture: TextureRef::ImagePath("bg.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Opaque map tile at (0..2, 0..2) -> zoomed 2x + shake +1 X => (1..5, 0..4)
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("tile.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 2.0,
                height: 2.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Translucent actor at (2..4, 0..2) over empty map space -> zoomed 2x + shake +1 X => (5..8, 0..4)
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapInterleaved {
                depth_y: 2,
                sub_order: 0,
            },
            texture: TextureRef::ImagePath("actor.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 2.0,
                y: 0.0,
                width: 2.0,
                height: 2.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });

        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        // Exposed left edge (x=0) shows BackgroundPicture untouched
        assert_eq!(frame.pixel(0, 0), [0, 0, 200, 255]);
        // Zoomed & shaken opaque map tile is visible at (1..5, 0..4)
        assert_eq!(frame.pixel(1, 0), [200, 40, 20, 255]);
        assert_eq!(frame.pixel(4, 3), [200, 40, 20, 255]);
        // Empty map area below tile lets BackgroundPicture show through
        assert_eq!(frame.pixel(2, 5), [0, 0, 200, 255]);
        // Translucent actor blends over BackgroundPicture (50% green + 50% blue)
        let blended = frame.pixel(5, 0);
        assert_eq!(blended, [20, 100, 120, 255]);
    }

    #[test]
    fn hsb_grayscale_hue_rotation_blur_map_and_screen_hsb_and_masked_actors() {
        use wolf_core::render_scene::QuadFilter;

        let mut store = SoftwareTextureStore::new();
        // Vivid red portrait
        store.insert_image(
            "red.png",
            SoftwareTexture::solid(8, 8, [240, 60, 60, 255]).unwrap(),
        );
        // Pure primary red
        store.insert_image(
            "pure_red.png",
            SoftwareTexture::solid(4, 4, [255, 0, 0, 255]).unwrap(),
        );
        // Pure neutral gray
        store.insert_image(
            "gray.png",
            SoftwareTexture::solid(4, 4, [128, 128, 128, 255]).unwrap(),
        );
        // Sharp vertical edge (left 8px black, right 8px white) for Gaussian blur
        let mut edge_rgba = vec![0u8; 16 * 16 * 4];
        for y in 0..16 {
            for x in 0..16 {
                let at = (y * 16 + x) * 4;
                let v = if x >= 8 { 255 } else { 0 };
                edge_rgba[at..at + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        store.insert_image("edge.png", SoftwareTexture::new(16, 16, edge_rgba).unwrap());

        // 1. Per-picture HSB: S=-255, L=-100 -> true darkened grayscale (r == g == b < 150)
        let mut s1 = RenderScene::new(8, 8);
        s1.picture_filters.insert(
            1,
            QuadFilter {
                hsb: [0.0, -255.0, -100.0],
                blur_radius: 0,
            },
        );
        s1.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(1),
            texture: TextureRef::ImagePath("red.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let f1 = SoftwareRenderer::new().render_scene(&s1, &store).unwrap();
        let px = f1.pixel(4, 4);
        assert_eq!(px[0], px[1]);
        assert_eq!(px[1], px[2]);
        assert!(
            px[0] > 50 && px[0] < 130,
            "expected darkened grayscale, got {px:?}"
        );

        // 2. Hue shift +120° maps pure red [255,0,0] -> pure green [0,255,0];
        //    S=+255 leaves neutral gray [128,128,128] strictly neutral!
        let mut s2 = RenderScene::new(8, 4);
        s2.picture_filters.insert(
            1,
            QuadFilter {
                hsb: [120.0, 0.0, 0.0],
                blur_radius: 0,
            },
        );
        s2.picture_filters.insert(
            2,
            QuadFilter {
                hsb: [0.0, 255.0, 0.0],
                blur_radius: 0,
            },
        );
        s2.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(1),
            texture: TextureRef::ImagePath("pure_red.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        s2.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(2),
            texture: TextureRef::ImagePath("gray.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 4.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let f2 = SoftwareRenderer::new().render_scene(&s2, &store).unwrap();
        assert_eq!(f2.pixel(1, 1), [0, 255, 0, 255]);
        assert_eq!(f2.pixel(5, 1), [128, 128, 128, 255]);

        // 3. Gaussian blur (amount = 5) softens sharp step edge symmetrically across x=7|8
        let mut s3 = RenderScene::new(16, 16);
        s3.picture_filters.insert(
            10,
            QuadFilter {
                hsb: [0.0, 0.0, 0.0],
                blur_radius: 5,
            },
        );
        s3.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(10),
            texture: TextureRef::ImagePath("edge.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 16.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let f3 = SoftwareRenderer::new().render_scene(&s3, &store).unwrap();
        let left_edge = f3.pixel(7, 8)[0];
        let right_edge = f3.pixel(8, 8)[0];
        assert!(
            left_edge > 20 && left_edge < 140,
            "left edge should soften: {left_edge}"
        );
        assert!(
            right_edge > 115 && right_edge < 235,
            "right edge should soften: {right_edge}"
        );
        assert!(f3.pixel(0, 8)[0] < left_edge);
        assert!(f3.pixel(15, 8)[0] > right_edge);

        // 4. map_hsb_filter desaturates ONLY map pass (not UiPicture), while masked map actor is still clipped!
        let mut s4 = RenderScene::new(12, 4);
        s4.map_hsb_filter = [0.0, -255.0, 0.0];
        s4.screen_mask_ops = vec![ScreenMaskOp::Fill];
        // Unmasked map tile (x=0..4) -> becomes grayscale [150, 150, 150]
        s4.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("red.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Masked map actor (x=4..8) -> clipped by ScreenMaskOp::Fill even under map_hsb_filter!
        s4.quads.push(DrawQuad {
            layer: RenderLayer::MapInterleaved {
                depth_y: 4,
                sub_order: 0,
            },
            texture: TextureRef::ImagePath("pure_red.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 4.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: true,
        });
        // UI picture (x=8..12) -> untouched vivid red!
        s4.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_001),
            texture: TextureRef::ImagePath("red.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 8.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let f4 = SoftwareRenderer::new().render_scene(&s4, &store).unwrap();
        let map_px = f4.pixel(1, 1);
        assert_eq!([map_px[0], map_px[1], map_px[2]], [150, 150, 150]);
        assert_eq!(f4.pixel(5, 1), [0, 0, 0, 255]); // masked actor clipped!
        assert_eq!(f4.pixel(9, 1), [240, 60, 60, 255]); // UI untouched by map_hsb_filter!

        // 5. screen_hsb_filter transforms the ENTIRE final output (including UI picture!)
        s4.screen_hsb_filter = [0.0, -255.0, 0.0];
        let f5 = SoftwareRenderer::new().render_scene(&s4, &store).unwrap();
        let ui_px = f5.pixel(9, 1);
        assert_eq!([ui_px[0], ui_px[1], ui_px[2]], [150, 150, 150]);
    }

    #[test]
    fn screenshot_2x_50_percent_darken_and_gaussian_blur_covers_full_viewport() {
        // High-contrast 32x16 captured scene: left half dark [20, 20, 40], right half bright [240, 200, 160].
        let mut cap_rgba = vec![0u8; 32 * 16 * 4];
        for y in 0..16 {
            for x in 0..32 {
                let idx = (y * 32 + x) * 4;
                let px = if x < 16 {
                    [20, 20, 40, 255]
                } else {
                    [240, 200, 160, 255]
                };
                cap_rgba[idx..idx + 4].copy_from_slice(&px);
            }
        }
        let mut store = SoftwareTextureStore::new();
        let mut mgr = PictureManager::new(32, 16).unwrap();
        mgr.set_base_screen_scale(2);
        let ss50 = [0, 91_000, 0, 1, 1, 1, 255, 0, 0, 50, 0];
        mgr.execute(150, &ss50, &ss50, "<SCREENSHOT>", |_| unreachable!())
            .unwrap();
        for cap in mgr.take_pending_captures() {
            store.insert_capture(
                cap.capture_id,
                SoftwareTexture::new(32, 16, cap_rgba.clone()).unwrap(),
            );
        }
        let darken = [
            4_267_777, 91_000, 0, 0, 0, -1_000_000, -1_000_000, 0, 0, -1_000_000, -1_000_000, 0,
            33_554_432, 0, 0, 30, 30, 30,
        ];
        mgr.execute(150, &darken, &darken, "", |_| unreachable!())
            .unwrap();
        let blur = [0x170, 0, 91_000, 91_000, 5, 0, 0];
        mgr.execute(290, &blur, &blur, "", |_| unreachable!())
            .unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();

        // Bottom-right quadrant (x=30, y=14) MUST be covered (not black/unrendered from 1/4 scaling!)
        // and darkened to ~30% of [240, 200, 160] => ~[72, 60, 48].
        let br = frame.pixel(30, 14);
        assert!(
            br[0] >= 55 && br[0] <= 85,
            "BR should be darkened screenshot: {br:?}"
        );
        assert!(
            br[1] >= 45 && br[1] <= 75,
            "BR green should be darkened: {br:?}"
        );
        // Across the step edge at x=15..16, Gaussian blur must create a smooth gradient.
        let far_left = frame.pixel(1, 8)[0];
        let edge_left = frame.pixel(15, 8)[0];
        let edge_right = frame.pixel(16, 8)[0];
        let far_right = frame.pixel(30, 8)[0];
        assert!(
            far_left < edge_left && edge_left < edge_right && edge_right < far_right,
            "expected smooth blurred gradient across step edge, got {far_left} < {edge_left} < {edge_right} < {far_right}"
        );
    }

    #[test]
    fn dxlib_hsb_hue_lock_colorize_bright_first_sat_5x_and_map_screen_blur() {
        let mut store = SoftwareTextureStore::new();
        // Blue-purple hallway floor pixel [60, 55, 95] (like Misao HD 4F corridor) + neutral gray [90, 90, 90]
        store.insert_image(
            "corridor.png",
            SoftwareTexture::solid(8, 8, [60, 55, 95, 255]).unwrap(),
        );
        store.insert_image(
            "gray.png",
            SoftwareTexture::solid(8, 8, [90, 90, 90, 255]).unwrap(),
        );
        // Sharp vertical black|white split for map & screen blur tests
        let mut split = vec![0u8; 16 * 8 * 4];
        for y in 0..8 {
            for x in 0..16 {
                let v = if x >= 8 { 255 } else { 0 };
                let at = (y * 16 + x) * 4;
                split[at..at + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        store.insert_image("split.png", SoftwareTexture::new(16, 8, split).unwrap());

        // 1. Misao HD Crimson Eye (`0x112 [0, 50, 0]` HueType=1): locks blue-purple [60,55,95] to
        //    0° crimson red with 1.98x saturation boost, while neutral gray [90,90,90] stays neutral!
        let mut s_crimson = RenderScene::new(16, 8);
        s_crimson.screen_hsb_filter = [0.0, 50.0, 0.0];
        s_crimson.screen_hsb_hue_lock = true;
        s_crimson.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("corridor.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        s_crimson.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::ImagePath("gray.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 8.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let f_crimson = SoftwareRenderer::new()
            .render_scene(&s_crimson, &store)
            .unwrap();
        let red_px = f_crimson.pixel(4, 4);
        assert!(
            red_px[0] > 105 && red_px[1] < 50 && red_px[2] < 50 && red_px[1] == red_px[2],
            "HueType=1 [0, 50, 0] must colorize blue-purple floor into deep crimson red, got {red_px:?}"
        );
        assert_eq!(
            f_crimson.pixel(12, 4),
            [90, 90, 90, 255],
            "pure neutral gray stays neutral"
        );

        // 2. HueType=1 active EVEN at (0, 0, 0) on map-only (`0xC2`), leaving UI untouched!
        let mut s_map_lock = RenderScene::new(16, 8);
        s_map_lock.map_hsb_filter = [0.0, 0.0, 0.0];
        s_map_lock.map_hsb_hue_lock = true;
        s_map_lock.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("corridor.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        s_map_lock.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_000),
            texture: TextureRef::ImagePath("corridor.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 8.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let f_map_lock = SoftwareRenderer::new()
            .render_scene(&s_map_lock, &store)
            .unwrap();
        let map_red = f_map_lock.pixel(4, 4);
        assert_eq!([map_red[0], map_red[1], map_red[2]], [95, 55, 55]); // Hue locked to 0°!
        assert_eq!(f_map_lock.pixel(12, 4), [60, 55, 95, 255]); // UI untouched!

        // 3. HueType=1 [-150, 20, -100] (210° blue-cyan darkened) & [0, 0, 100] (red+white flash)
        let cyan =
            crate::filter::apply_hsb_rgb_u8_mode([200, 80, 60], [-150.0, 20.0, -100.0], true);
        assert!(
            cyan[2] > cyan[1] && cyan[1] > cyan[0],
            "expected darkened 210° blue-cyan, got {cyan:?}"
        );
        let flash = crate::filter::apply_hsb_rgb_u8_mode([60, 55, 95], [0.0, 0.0, 100.0], true);
        assert!(
            flash[0] > 150 && flash[1] > 125 && flash[0] > flash[1] && flash[1] == flash[2],
            "expected lifted red+white flash, got {flash:?}"
        );

        // 4. Map Blur (`0xD2`) blurs ONLY map pass, leaving crisp UI untouched; Screen Blur (`0x122`) blurs UI too!
        let mut s_blur = RenderScene::new(16, 8);
        s_blur.map_blur_radius = 5;
        s_blur.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("split.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        s_blur.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_000),
            texture: TextureRef::ImagePath("split.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 4.0,
                width: 16.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let f_map_blur = SoftwareRenderer::new()
            .render_scene(&s_blur, &store)
            .unwrap();
        assert!(f_map_blur.pixel(7, 2)[0] > 20, "map pass must be blurred");
        assert_eq!(
            f_map_blur.pixel(7, 6)[0],
            0,
            "UI pass must stay crisp under map_blur_radius"
        );
        assert_eq!(
            f_map_blur.pixel(8, 6)[0],
            255,
            "UI pass must stay crisp under map_blur_radius"
        );

        s_blur.map_blur_radius = 0;
        s_blur.screen_blur_radius = 5;
        let f_screen_blur = SoftwareRenderer::new()
            .render_scene(&s_blur, &store)
            .unwrap();
        assert!(
            f_screen_blur.pixel(7, 6)[0] > 20,
            "screen_blur_radius must blur UI pass too"
        );
    }

    #[test]
    fn hidpi_render_scale_2x_preserves_high_res_portrait_and_scales_mask_and_blur() {
        let mut store = SoftwareTextureStore::new();
        // High-res 4x4 checkerboard portrait drawn into a 2x2 logical rect -> 1:1 on 2x backing!
        let mut hi_res = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                let c = if (x + y) % 2 == 0 { 240 } else { 40 };
                hi_res.extend_from_slice(&[c, 20, 20, 255]);
            }
        }
        store.insert_image(
            "portrait_2x.png",
            SoftwareTexture::new(4, 4, hi_res).unwrap(),
        );
        // 2x2 logical blue mask covering logical [4..6, 0..2] -> physical [8..12, 0..4]
        store.insert_image(
            "mask.png",
            SoftwareTexture::solid(2, 2, [0, 0, 255, 255]).unwrap(),
        );

        let mut scene = RenderScene::new(8, 6);
        scene.render_scale = 2;
        assert_eq!(scene.backing_dimensions(), [16, 12]);
        scene.screen_mask_ops = vec![
            ScreenMaskOp::Clear,
            ScreenMaskOp::OrImage {
                texture: TextureRef::ImagePath("mask.png".into()),
                x: 4,
                y: 0,
                centered: false,
            },
        ];
        // Unmasked 2x2 logical high-res portrait at [0, 0] -> physical [0..4, 0..4]
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::ImagePath("portrait_2x.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 2.0,
                height: 2.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Masked white quad over logical [4..8, 0..2] -> physical [8..12] clipped, [12..16] drawn!
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(2),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 4.0,
                y: 0.0,
                width: 4.0,
                height: 2.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: true,
        });

        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!((frame.width, frame.height), (16, 12));
        // Every individual pixel of the 4x4 high-res portrait survives 1:1 on the 2x backing surface!
        assert_eq!(frame.pixel(0, 0)[0], 240);
        assert_eq!(frame.pixel(1, 0)[0], 40);
        assert_eq!(frame.pixel(0, 1)[0], 40);
        assert_eq!(frame.pixel(1, 1)[0], 240);
        // Scaled ScreenMask clips physical [8..12, 0..4] and leaves [12..16, 0..4] white!
        assert_eq!(frame.pixel(9, 1), [0, 0, 0, 255]);
        assert_eq!(frame.pixel(11, 3), [0, 0, 0, 255]);
        assert_eq!(frame.pixel(12, 1), [255, 255, 255, 255]);
    }

    #[test]
    fn map_parallax_renders_behind_background_picture_and_map_under_zoom_and_tone() {
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "parallax.png",
            SoftwareTexture::solid(4, 4, [20, 120, 220, 255]).unwrap(),
        );
        store.insert_image(
            "bg.png",
            SoftwareTexture::solid(2, 4, [200, 30, 30, 255]).unwrap(),
        );
        store.insert_image(
            "tile.png",
            SoftwareTexture::solid(1, 1, [30, 200, 40, 255]).unwrap(),
        );

        let mut scene = RenderScene::new(4, 4);
        scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
            center: [0.0, 0.0],
            scale_percent: 200.0,
        });
        scene.screen_tone = [-20, 0, 0, 0];
        // Parallax fills viewport (affected by map zoom + tone), behind BackgroundPicture & MapTile
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapParallax,
            texture: TextureRef::ImagePath("parallax.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Negative-ID BackgroundPicture covers right half x=2..4 (unzoomed, on top of MapParallax)
        scene.quads.push(DrawQuad {
            layer: RenderLayer::BackgroundPicture(-1),
            texture: TextureRef::ImagePath("bg.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 2.0,
                y: 0.0,
                width: 2.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Map tile at (0..1, 0..1) zooms to (0..2, 0..2) on top of parallax
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("tile.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });

        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        // (0, 0): zoomed green map tile toned (-20 R: (30*235+127)/255 = 28) -> [28, 200, 40, 255]
        assert_eq!(frame.pixel(0, 0), [28, 200, 40, 255]);
        // (0, 3): blue parallax visible where neither tile nor bg covers, toned (-20 R: 18) -> [18, 120, 220, 255]
        assert_eq!(frame.pixel(0, 3), [18, 120, 220, 255]);
        // (3, 3): red BackgroundPicture sits ON TOP of parallax, toned (-20 R: 184) -> [184, 30, 30, 255]
        assert_eq!(frame.pixel(3, 3), [184, 30, 30, 255]);
    }

    #[test]
    fn wave10_map_floor_picture_layer_minus1_and_map_zoom_zero_no_dot() {
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "bg.png",
            SoftwareTexture::solid(6, 6, [10, 20, 180, 255]).unwrap(),
        );
        store.insert_image(
            "floor.png",
            SoftwareTexture::solid(6, 6, [80, 60, 40, 255]).unwrap(),
        );
        store.insert_image(
            "chara_pic.png",
            SoftwareTexture::solid(4, 4, [240, 50, 200, 255]).unwrap(),
        );
        store.insert_image(
            "desk.png",
            SoftwareTexture::solid(2, 2, [40, 220, 60, 255]).unwrap(),
        );

        // 1. Misao HD `prologue3.mps` 4-layer order:
        //    BackgroundPicture(-100_000) < MapTilePriority0 < MapFloorPicture(-2) < MapInterleaved (Priority-1 desk)
        let mk_quad = |layer: RenderLayer, path: &str, x: f32, y: f32, w: f32, h: f32| DrawQuad {
            layer,
            texture: TextureRef::ImagePath(path.into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x,
                y,
                width: w,
                height: h,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };
        let mut scene = RenderScene::new(6, 6);
        scene.quads = vec![
            mk_quad(
                RenderLayer::for_picture_id(-100_000),
                "bg.png",
                0.0,
                0.0,
                6.0,
                6.0,
            ),
            mk_quad(
                RenderLayer::MapTilePriority0,
                "floor.png",
                0.0,
                0.0,
                6.0,
                6.0,
            ),
            mk_quad(
                RenderLayer::for_picture_id(-2),
                "chara_pic.png",
                1.0,
                1.0,
                4.0,
                4.0,
            ),
            mk_quad(
                RenderLayer::MapInterleaved {
                    depth_y: 32,
                    sub_order: 100,
                },
                "desk.png",
                2.0,
                2.0,
                2.0,
                2.0,
            ),
        ];
        scene.sort_quads();
        for with_map_xform in [false, true] {
            if with_map_xform {
                scene.screen_shake = [0.0, 0.0];
                scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
                    center: [3.0, 3.0],
                    scale_percent: 100.0,
                });
            }
            let frame = SoftwareRenderer::new()
                .render_scene(&scene, &store)
                .unwrap();
            // Outer border (0,0): opaque priority-0 floor covers BackgroundPicture(-100_000)
            assert_eq!(frame.pixel(0, 0), [80, 60, 40, 255]);
            // Character region (1,1): MapFloorPicture(-2) renders ON TOP of priority-0 floor!
            assert_eq!(frame.pixel(1, 1), [240, 50, 200, 255]);
            // Desk region (2,2): Priority-1 desk renders ON TOP of MapFloorPicture(-2)!
            assert_eq!(frame.pixel(2, 2), [40, 220, 60, 255]);
        }

        // 2. Drago Noka `CE#405[280]` `scene_zoom` == 0%:
        //    Map tiles/actors vanish completely (zero stray 1px dot at zoom center!), while
        //    Layer -2 `BackgroundPicture(-100_010)` backdrop stays completely intact.
        let mut zero_scene = RenderScene::new(6, 6);
        zero_scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
            center: [3.0, 3.0],
            scale_percent: 0.0,
        });
        zero_scene.quads = vec![
            mk_quad(
                RenderLayer::for_picture_id(-100_010),
                "bg.png",
                0.0,
                0.0,
                6.0,
                6.0,
            ),
            mk_quad(
                RenderLayer::MapTilePriority0,
                "floor.png",
                0.0,
                0.0,
                6.0,
                6.0,
            ),
        ];
        zero_scene.sort_quads();
        let zero_frame = SoftwareRenderer::new()
            .render_scene(&zero_scene, &store)
            .unwrap();
        for y in 0..6 {
            for x in 0..6 {
                assert_eq!(
                    zero_frame.pixel(x, y),
                    [10, 20, 180, 255],
                    "expected pure backdrop at ({x},{y}) with 0% map zoom (no stray center dot)"
                );
            }
        }
    }

    #[test]
    fn wave11_part2_map_zoom_out_renders_tiles_outside_unzoomed_viewport_without_16_9_clipping() {
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "bg.png",
            SoftwareTexture::solid(8, 8, [10, 20, 180, 255]).unwrap(),
        );
        store.insert_image(
            "grass.png",
            SoftwareTexture::solid(4, 4, [50, 190, 60, 255]).unwrap(),
        );

        let mk_quad = |layer: RenderLayer, path: &str, x: f32, y: f32, w: f32, h: f32| DrawQuad {
            layer,
            texture: TextureRef::ImagePath(path.into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x,
                y,
                width: w,
                height: h,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };

        // 8x8 viewport with 50% zoom centered at (4, 4):
        // - Unzoomed tile at x = -4..0, y = 0..8 maps into screen x = 0..2, y = 2..6!
        // - Unzoomed tile at x = 8..12, y = 0..8 maps into screen x = 6..8, y = 2..6!
        // Under the old fixed 8x8 offscreen map_buffer blit, both tiles were clipped to empty.
        for with_map_hsb in [false, true] {
            let mut scene = RenderScene::new(8, 8);
            scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
                center: [4.0, 4.0],
                scale_percent: 50.0,
            });
            if with_map_hsb {
                scene.map_hsb_filter = [0.0, 0.0, 10.0];
            }
            scene.quads = vec![
                mk_quad(
                    RenderLayer::for_picture_id(-100_010),
                    "bg.png",
                    0.0,
                    0.0,
                    8.0,
                    8.0,
                ),
                mk_quad(
                    RenderLayer::MapTilePriority0,
                    "grass.png",
                    -4.0,
                    0.0,
                    4.0,
                    8.0,
                ),
                mk_quad(
                    RenderLayer::MapTilePriority0,
                    "grass.png",
                    8.0,
                    0.0,
                    4.0,
                    8.0,
                ),
            ];
            scene.sort_quads();
            let frame = SoftwareRenderer::new()
                .render_scene(&scene, &store)
                .unwrap();
            // Left outer tile landed at (0, 3) & (1, 3), NOT clipped to blue backdrop!
            assert!(
                frame.pixel(0, 3)[1] > 150 && frame.pixel(0, 3)[2] < 100,
                "left outer tile must render at x=0 under 50% zoom (with_map_hsb={with_map_hsb}), got {:?}",
                frame.pixel(0, 3)
            );
            // Right outer tile landed at (6, 3) & (7, 3), NOT clipped to blue backdrop!
            assert!(
                frame.pixel(7, 3)[1] > 150 && frame.pixel(7, 3)[2] < 100,
                "right outer tile must render at x=7 under 50% zoom (with_map_hsb={with_map_hsb}), got {:?}",
                frame.pixel(7, 3)
            );
            // Top border (y=0) remains pure blue backdrop.
            assert_eq!(frame.pixel(4, 0), [10, 20, 180, 255]);
        }
    }

    #[test]
    fn issue24_gradient_texture_rasterizes_as_bounded_1d_strip_without_oom() {
        let huge =
            wolf_core::render_scene::GradientSpec::parse("<GRADX-900-009>", 50_000, 480).unwrap();
        let tex = SoftwareTexture::from_gradient(&huge).unwrap();
        assert_eq!(tex.width, 4096);
        assert_eq!(tex.height, 1);
        assert_eq!(tex.rgba[0..4], [255, 0, 0, 255]);
        assert!(tex.rgba[tex.rgba.len() - 4] <= 2 && tex.rgba[tex.rgba.len() - 2] >= 253);

        let vert =
            wolf_core::render_scene::GradientSpec::parse("<GRADY-090-990>", 640, 120).unwrap();
        let vtex = SoftwareTexture::from_gradient(&vert).unwrap();
        assert_eq!(vtex.width, 1);
        assert_eq!(vtex.height, 120);
        assert_eq!(vtex.rgba[0..4], [0, 255, 0, 255]);
        let end_rgb = vert.sample_rgb(0, 119);
        assert_eq!(
            vtex.rgba[vtex.rgba.len() - 4..],
            [end_rgb[0], end_rgb[1], end_rgb[2], 255]
        );

        let empty = wolf_core::render_scene::GradientSpec::parse("<GRADX-999-000>", 0, 32).unwrap();
        let etex = SoftwareTexture::from_gradient(&empty).unwrap();
        assert_eq!((etex.width, etex.height), (1, 1));
        assert_eq!(etex.rgba, vec![0, 0, 0, 0]);
    }

    #[test]
    fn phase2_level_and_invert_filters_preserve_alpha_and_compose_with_hsb_blur() {
        use crate::filter::{
            apply_invert_rgb_f32, apply_invert_rgba_slice, apply_level_rgb_f32,
            apply_level_rgba_slice,
        };

        // 1. Unit math: Level correction `clamp(after_min + (after_max - after_min) * clamp((in - min) / max(max - min, 1e-6), 0, 1), 0, 1)`
        let neutral = apply_level_rgb_f32([0.25, 0.5, 0.75], [0, 255, 0, 255]);
        assert!((neutral[0] - 0.25).abs() < 1e-5);
        assert!((neutral[1] - 0.5).abs() < 1e-5);
        assert!((neutral[2] - 0.75).abs() < 1e-5);

        let stretched = apply_level_rgb_f32([0.2, 0.5, 0.8], [51, 204, 0, 255]);
        assert!(stretched[0] < 1e-4, "below min clamps to after_min=0");
        assert!((stretched[1] - 0.5).abs() < 1e-3, "midpoint stays 0.5");
        assert!(
            (stretched[2] - 1.0).abs() < 1e-4,
            "above max clamps to after_max=1"
        );

        let inverted_lvl = apply_level_rgb_f32([0.0, 0.5, 1.0], [0, 255, 255, 0]);
        assert!((inverted_lvl[0] - 1.0).abs() < 1e-5);
        assert!((inverted_lvl[1] - 0.5).abs() < 1e-5);
        assert!(inverted_lvl[2].abs() < 1e-5);

        // 2. Unit math: Color invert preserves alpha and is involutive.
        let inv = apply_invert_rgb_f32([0.2, 0.5, 0.9]);
        assert!((inv[0] - 0.8).abs() < 1e-5);
        assert!((inv[1] - 0.5).abs() < 1e-5);
        assert!((inv[2] - 0.1).abs() < 1e-5);
        let mut rgba = vec![50, 100, 200, 128, 10, 20, 30, 0];
        apply_invert_rgba_slice(&mut rgba);
        assert_eq!(rgba, vec![205, 155, 55, 128, 10, 20, 30, 0]);
        apply_invert_rgba_slice(&mut rgba);
        assert_eq!(rgba, vec![50, 100, 200, 128, 10, 20, 30, 0]);

        let mut lvl_rgba = vec![51, 128, 204, 200, 100, 100, 100, 0];
        apply_level_rgba_slice(&mut lvl_rgba, [51, 204, 0, 255]);
        assert_eq!(lvl_rgba[0], 0);
        assert!((i16::from(lvl_rgba[1]) - 128).abs() <= 2);
        assert_eq!(lvl_rgba[2], 255);
        assert_eq!(lvl_rgba[3], 200, "alpha must be preserved by level filter");
        assert_eq!(
            &lvl_rgba[4..8],
            &[100, 100, 100, 0],
            "alpha=0 pixels skipped"
        );

        // 3. End-to-end SoftwareRenderer: level + invert + blur compose in HSB -> Level -> Invert -> Blur order.
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "pic.png",
            SoftwareTexture::solid(4, 4, [51, 128, 204, 255]).unwrap(),
        );
        let mk_quad = |id: i32, x: f32| DrawQuad {
            layer: RenderLayer::UiPicture(id),
            texture: TextureRef::ImagePath("pic.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };
        let mut scene = RenderScene::new(12, 4);
        scene.quads = vec![mk_quad(1, 0.0), mk_quad(2, 4.0), mk_quad(3, 8.0)];
        // Pic 1: invert only -> [204, 127, 51, 255]
        scene.picture_invert.insert(1);
        // Pic 2: level [51, 204, 0, 255] -> [0, ~128, 255, 255]
        scene.picture_level.insert(2, [51, 204, 0, 255]);
        // Pic 3: level [51, 204, 0, 255] THEN invert -> [255, ~127, 0, 255] (+ blur 2 on solid stays identical)
        scene.picture_level.insert(3, [51, 204, 0, 255]);
        scene.picture_invert.insert(3);
        scene.picture_filters.insert(
            3,
            wolf_core::render_scene::QuadFilter {
                hsb: [0.0, 0.0, 0.0],
                blur_radius: 2,
            },
        );
        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!(frame.pixel(1, 1), [204, 127, 51, 255]);
        assert_eq!(frame.pixel(5, 1)[0], 0);
        assert!((i16::from(frame.pixel(5, 1)[1]) - 128).abs() <= 2);
        assert_eq!(frame.pixel(5, 1)[2], 255);
        assert_eq!(frame.pixel(5, 1)[3], 255);
        assert_eq!(frame.pixel(9, 1)[0], 255);
        assert!((i16::from(frame.pixel(9, 1)[1]) - 127).abs() <= 2);
        assert_eq!(frame.pixel(9, 1)[2], 0);
        assert_eq!(frame.pixel(9, 1)[3], 255);
    }

    #[test]
    fn phase2_map_capture_and_dynamic_rgba_upload_and_eviction() {
        use wolf_core::render_scene::DynamicRgbaImage;

        let mut store = SoftwareTextureStore::new();
        let map_tex = SoftwareTexture::solid(4, 4, [30, 140, 220, 255]).unwrap();
        store.insert_map_capture(9, map_tex);
        assert!(
            store
                .resolve(&TextureRef::MapCapture { capture_id: 9 })
                .is_ok()
        );

        let mut scene = RenderScene::new(8, 4);
        scene.dynamic_images.insert(
            101,
            DynamicRgbaImage {
                width: 2,
                height: 2,
                rgba: [[240u8, 80, 20, 255]; 4].into_iter().flatten().collect(),
            },
        );
        scene.dynamic_images.insert(
            102,
            DynamicRgbaImage {
                width: 1,
                height: 1,
                rgba: vec![10, 250, 90, 255],
            },
        );
        store.sync_dynamic_images(&scene.dynamic_images).unwrap();
        assert!(
            store
                .resolve(&TextureRef::DynamicRgba { image_id: 101 })
                .is_ok()
        );
        assert!(
            store
                .resolve(&TextureRef::DynamicRgba { image_id: 102 })
                .is_ok()
        );

        scene.quads = vec![
            DrawQuad {
                layer: RenderLayer::UiPicture(1),
                texture: TextureRef::MapCapture { capture_id: 9 },
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 4.0,
                    height: 4.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            },
            DrawQuad {
                layer: RenderLayer::UiPicture(2),
                texture: TextureRef::DynamicRgba { image_id: 101 },
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 4.0,
                    y: 0.0,
                    width: 4.0,
                    height: 4.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            },
        ];
        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!(frame.pixel(1, 1), [30, 140, 220, 255]);
        assert_eq!(frame.pixel(5, 1), [240, 80, 20, 255]);

        // Evict stale ID 102 when no longer present in `scene.dynamic_images`.
        scene.dynamic_images.remove(&102);
        store.sync_dynamic_images(&scene.dynamic_images).unwrap();
        assert!(
            store
                .resolve(&TextureRef::DynamicRgba { image_id: 101 })
                .is_ok()
        );
        assert!(
            store
                .resolve(&TextureRef::DynamicRgba { image_id: 102 })
                .is_err()
        );
    }

    #[test]
    fn phase2_smooth_scaling_and_map_smooth_zoom_bilinear_vs_nearest() {
        let mut store = SoftwareTextureStore::new();
        // 2x1 checkerboard: left pixel black, right pixel white.
        let checker = SoftwareTexture::new(2, 1, vec![0, 0, 0, 255, 255, 255, 255, 255]).unwrap();
        store.insert_image("checker.png", checker);

        // 1. Picture quad upscaled 4x: `smooth_scaling = false` is crisp nearest, `true` produces smooth gray ramp.
        let mut pic_scene = RenderScene::new(8, 2);
        pic_scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::ImagePath("checker.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 2.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let crisp = SoftwareRenderer::new()
            .render_scene(&pic_scene, &store)
            .unwrap();
        assert!(
            (0..8).all(|x| matches!(crisp.pixel(x, 0)[0], 0 | 255)),
            "default smooth_scaling=false must stay crisp nearest"
        );

        pic_scene.smooth_scaling = true;
        let smooth = SoftwareRenderer::new()
            .render_scene(&pic_scene, &store)
            .unwrap();
        assert!(
            (0..8).any(|x| {
                let r = smooth.pixel(x, 0)[0];
                r > 0 && r < 255
            }),
            "smooth_scaling=true must bilinearly interpolate upscaled picture pixels"
        );

        // 2. Map quad under 200% `scene_zoom`: `map_smooth_zoom = true` interpolates only while zoomed.
        let mut map_scene = RenderScene::new(8, 2);
        map_scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
            center: [2.0, 1.0],
            scale_percent: 200.0,
        });
        map_scene.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("checker.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 2.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        let map_crisp = SoftwareRenderer::new()
            .render_scene(&map_scene, &store)
            .unwrap();
        assert!(
            (0..8).all(|x| matches!(map_crisp.pixel(x, 0)[0], 0 | 255)),
            "map_smooth_zoom=false must keep zoomed map tiles crisp nearest"
        );
        map_scene.map_smooth_zoom = true;
        let map_smooth = SoftwareRenderer::new()
            .render_scene(&map_scene, &store)
            .unwrap();
        assert!(
            (0..8).any(|x| {
                let r = map_smooth.pixel(x, 0)[0];
                r > 0 && r < 255
            }),
            "map_smooth_zoom=true with active zoom must bilinearly interpolate zoomed map tiles"
        );
        // Without zoom (100%), even `map_smooth_zoom = true` remains crisp nearest.
        map_scene.scene_zoom = None;
        let map_unzoomed = SoftwareRenderer::new()
            .render_scene(&map_scene, &store)
            .unwrap();
        assert!(
            (0..4).all(|x| matches!(map_unzoomed.pixel(x, 0)[0], 0 | 255)),
            "unzoomed map tiles stay crisp nearest even when map_smooth_zoom=true"
        );
    }

    #[test]
    fn ordered_conversion_filter_stack_blur_then_level_differs_from_level_then_blur() {
        // 16x16 sharp vertical step: left half (x < 8) = [40, 40, 40, 255], right half = [220, 220, 220, 255].
        let mut rgba = Vec::with_capacity(16 * 16 * 4);
        for _y in 0..16 {
            for x in 0..16 {
                let v = if x < 8 { 40u8 } else { 220u8 };
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let tex = SoftwareTexture::new(16, 16, rgba).unwrap();
        let mut store = SoftwareTextureStore::new();
        store.insert_image("step.png", tex.clone());

        let mut mgr_a = PictureManager::new(16, 16).unwrap();
        let mut mgr_b = PictureManager::new(16, 16).unwrap();
        let create = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr_a
            .execute(150, &create, &create, "step.png", |_| Ok([16, 16]))
            .unwrap();
        mgr_b
            .execute(150, &create, &create, "step.png", |_| Ok([16, 16]))
            .unwrap();

        let blur = [0x170, 0, 1, 1, 4, 0, 0];
        // Level [min=100, max=160, after_min=0, after_max=255]: hard contrast threshold.
        let level = [0x1a0, 255, 1, 1, 100, 160, 0];

        // Order A: Blur(4) THEN Level -> smooth blur gets thresholded into a steep contrast ramp.
        mgr_a
            .execute(290, &blur, &blur, "", |_| unreachable!())
            .unwrap();
        mgr_a
            .execute(290, &level, &level, "", |_| unreachable!())
            .unwrap();

        // Order B: Level THEN Blur(4) -> hard 0/255 step gets blurred into a soft wide gradient.
        mgr_b
            .execute(290, &level, &level, "", |_| unreachable!())
            .unwrap();
        mgr_b
            .execute(290, &blur, &blur, "", |_| unreachable!())
            .unwrap();

        let scene_a = mgr_a.emit_render_scene(vec![]).unwrap();
        let scene_b = mgr_b.emit_render_scene(vec![]).unwrap();
        let surf_a = SoftwareRenderer::new()
            .render_scene(&scene_a, &store)
            .unwrap();
        let surf_b = SoftwareRenderer::new()
            .render_scene(&scene_b, &store)
            .unwrap();

        // Both must match `filter::apply_conversion_filters_rgba_region` pixel-for-pixel.
        let (_, _, ref_a) = apply_conversion_filters_rgba_region(
            16,
            16,
            &tex.rgba,
            [0, 0, 16, 16],
            scene_a.picture_conversion_ops(1).as_ref(),
        );
        let (_, _, ref_b) = apply_conversion_filters_rgba_region(
            16,
            16,
            &tex.rgba,
            [0, 0, 16, 16],
            scene_b.picture_conversion_ops(1).as_ref(),
        );
        assert_eq!(surf_a.rgba, ref_a);
        assert_eq!(surf_b.rgba, ref_b);

        // Near the seam (x=5..6 on dark side, x=9..10 on bright side):
        // Blur->Level pushes values below 100 all the way to 0 (and above 160 to 255),
        // whereas Level->Blur leaves intermediate grey halo pixels!
        assert!(
            surf_a.pixel(5, 8)[0] < surf_b.pixel(5, 8)[0],
            "Blur->Level must be darker at x=5 ({}) than Level->Blur ({})",
            surf_a.pixel(5, 8)[0],
            surf_b.pixel(5, 8)[0]
        );
        assert!(
            surf_a.pixel(10, 8)[0] > surf_b.pixel(10, 8)[0],
            "Blur->Level must be brighter at x=10 ({}) than Level->Blur ({})",
            surf_a.pixel(10, 8)[0],
            surf_b.pixel(10, 8)[0]
        );

        // Double `0x180` Invert cancels cleanly back to identity, and `0x1B0` clears filters.
        let inv = [0x180, 0, 1, 1, 0, 0, 0];
        let mut mgr_c = PictureManager::new(16, 16).unwrap();
        mgr_c
            .execute(150, &create, &create, "step.png", |_| Ok([16, 16]))
            .unwrap();
        mgr_c
            .execute(290, &inv, &inv, "", |_| unreachable!())
            .unwrap();
        mgr_c
            .execute(290, &inv, &inv, "", |_| unreachable!())
            .unwrap();
        let surf_c = SoftwareRenderer::new()
            .render_scene(&mgr_c.emit_render_scene(vec![]).unwrap(), &store)
            .unwrap();
        assert_eq!(
            surf_c.rgba, tex.rgba,
            "double Invert must yield exact source pixels"
        );
    }

    #[test]
    fn cmp3x_p0_video_texture_lookup_falls_back_to_active_frame_index() {
        let mut store = SoftwareTextureStore::new();
        let rgba: Vec<u8> = [20u8, 40, 80, 255].repeat(16);
        let frame97 = SoftwareTexture::new(4, 4, rgba.clone()).unwrap();
        store.insert(
            TextureRef::Video {
                picture_id: 11001,
                frame_index: 97,
            },
            frame97,
        );
        // Stale scene referencing frame 96 after frame 97 replaced it must fall back cleanly
        // to the active video frame instead of throwing `MissingTexture`.
        let mut scene = RenderScene::new(4, 4);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(11001),
            texture: TextureRef::Video {
                picture_id: 11001,
                frame_index: 96,
            },
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            uv: UvRect::FULL,
            rotation: 0.0,
            opacity: 255,
            blend: BlendMode::Normal,
            rgb_tint: [0, 0, 0],
            masked: false,
        });
        let out = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!(out.rgba, rgba);
    }

    #[test]
    fn cmp3x_commit5b_shared_endpoint_rounding_no_crack_one_to_one_and_blur_cache() {
        let mut store = SoftwareTextureStore::new();
        // 1. Shared-endpoint integer rounding eliminates 1px cracks between adjacent fractional zoomed tiles.
        let white_tile = SoftwareTexture::new(16, 16, [240u8, 240, 240, 255].repeat(256)).unwrap();
        store.insert(TextureRef::ImagePath("tile.png".into()), white_tile);
        let mut seam_scene = RenderScene::new(60, 30);
        seam_scene.clear_color = [0.0, 0.0, 0.0, 1.0];
        for i in 0..2 {
            let x = 0.4 + (i as f32) * 24.4;
            seam_scene.quads.push(DrawQuad {
                layer: RenderLayer::MapTilePriority0,
                texture: TextureRef::ImagePath("tile.png".into()),
                geometry: QuadGeometry::Rect {
                    x,
                    y: 0.4,
                    width: 24.4,
                    height: 24.4,
                },
                uv: UvRect::FULL,
                rotation: 0.0,
                opacity: 255,
                blend: BlendMode::Normal,
                rgb_tint: [0, 0, 0],
                masked: false,
            });
        }
        let renderer = SoftwareRenderer::new();
        let seam_surf = renderer.render_scene(&seam_scene, &store).unwrap();
        for px in 1..49u32 {
            assert_eq!(
                seam_surf.pixel(px, 12),
                [240, 240, 240, 255],
                "zoomed tile seam cracked at x={px}"
            );
        }

        // 2. Bounded LRU GaussianBlur cache hits across frames and invalidates on pixel change.
        let mut split_rgba = vec![0u8; 16 * 8 * 4];
        for y in 0..8 {
            for x in 0..16 {
                let off = (y * 16 + x) * 4;
                let v = if x < 8 { 20 } else { 235 };
                split_rgba[off..off + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        store.insert(
            TextureRef::ScreenCapture { capture_id: 1 },
            SoftwareTexture::new(16, 8, split_rgba).unwrap(),
        );
        let mut blur_scene = RenderScene::new(16, 8);
        blur_scene.picture_filters.insert(
            10,
            wolf_core::render_scene::QuadFilter {
                hsb: [0.0, 0.0, 0.0],
                blur_radius: 5,
            },
        );
        blur_scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(10),
            texture: TextureRef::ScreenCapture { capture_id: 1 },
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 16.0,
                height: 8.0,
            },
            uv: UvRect::FULL,
            rotation: 0.0,
            opacity: 255,
            blend: BlendMode::Normal,
            rgb_tint: [0, 0, 0],
            masked: false,
        });
        let f1 = renderer.render_scene(&blur_scene, &store).unwrap();
        let f2 = renderer.render_scene(&blur_scene, &store).unwrap();
        assert_eq!(f1.rgba, f2.rgba);
        assert_eq!(renderer.baked_filter_cache_stats(), (1, 1, 1));
        // Mutate ScreenCapture pixels -> fingerprint changes -> cache miss & fresh blur!
        store.insert(
            TextureRef::ScreenCapture { capture_id: 1 },
            SoftwareTexture::new(16, 8, [100u8, 120, 140, 255].repeat(128)).unwrap(),
        );
        let f3 = renderer.render_scene(&blur_scene, &store).unwrap();
        assert_ne!(f3.rgba, f2.rgba);
        assert_eq!(renderer.baked_filter_cache_stats(), (1, 2, 2));
    }
}
