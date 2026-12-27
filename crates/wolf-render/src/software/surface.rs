//! CPU RGBA8 texture, surface framebuffer, and texture lookup store for [`super::SoftwareRenderer`].

use crate::RenderError;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use wolf_core::render_scene::{DynamicRgbaImage, GradientAxis, GradientSpec, TextureRef};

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
            GradientAxis::Horizontal => {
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
            GradientAxis::Vertical => {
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

/// Output RGBA8 framebuffer produced by [`super::SoftwareRenderer`].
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

    /// Resizes (if needed) and fills this surface in place with `clear_color`, reusing the
    /// existing RGBA backing allocation when dimensions remain unchanged.
    pub fn reset(
        &mut self,
        width: u32,
        height: u32,
        clear_color: [u8; 4],
    ) -> Result<(), RenderError> {
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidDimensions(
                "viewport must be non-zero".into(),
            ));
        }
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| RenderError::InvalidDimensions("surface overflow".into()))?;
        self.width = width;
        self.height = height;
        if self.rgba.len() != byte_len {
            self.rgba.resize(byte_len, 0);
        }
        if clear_color == [0, 0, 0, 0] {
            self.rgba.fill(0);
        } else {
            for px in self.rgba.as_chunks_mut::<4>().0 {
                *px = clear_color;
            }
        }
        Ok(())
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

/// Texture lookup store for [`super::SoftwareRenderer`].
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

    /// Removes all cached screen and map capture textures (e.g., on reset / `ReturnToTitle`).
    pub fn clear_captures(&mut self) {
        self.textures.retain(|k, _| {
            !matches!(
                k,
                TextureRef::ScreenCapture { .. } | TextureRef::MapCapture { .. }
            )
        });
    }

    /// Removes all cached textures (including static `ImagePath`, dynamic text, captures, videos,
    /// gradients, and dynamic RGBA images) so a same-session VFS remount never serves stale pixels.
    pub fn clear(&mut self) {
        self.textures.clear();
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
