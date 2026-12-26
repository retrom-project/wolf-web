//! Split-borrowable [`VfsAssetStore`] and per-tick [`TickAssetHost`] adapters for [`WolfVfs`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::sync::Arc;

use wolf_core::host::{AssetHost, HostError};
use wolf_core::render_scene::{RenderScene, ScreenMaskOp, TextureRef, TransitionKind};
use wolf_media::{AudioByteSource, RgbaImage, decode_image, probe_image_dimensions};
use wolf_render::software::{SoftwareSurface, SoftwareTexture};
use wolf_vfs::{RandomAccessSource, WolfVfs, decrypt_wolfx, is_wolfx};

const MAX_STAGED_RAW_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STAGED_RAW_IMAGE_ENTRIES: usize = 64;

/// Bounded FIFO staging buffer passing decrypted compressed image bytes from
/// [`AssetHost::image_dimensions`] to same-frame scene texture upload so newly loaded images
/// are read from VFS once and decoded once instead of twice.
#[derive(Default)]
pub(super) struct StagedRawImageCache {
    entries: HashMap<String, Vec<u8>>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl StagedRawImageCache {
    pub(super) fn insert(&mut self, key: String, bytes: Vec<u8>) {
        if bytes.is_empty() || bytes.len() > MAX_STAGED_RAW_IMAGE_BYTES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.len());
        }
        while self.entries.len() >= MAX_STAGED_RAW_IMAGE_ENTRIES
            || self.total_bytes + bytes.len() > MAX_STAGED_RAW_IMAGE_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
        self.total_bytes += bytes.len();
        self.entries.insert(key.clone(), bytes);
        self.order.push_back(key);
    }

    pub(super) fn take(&mut self, key: &str) -> Option<Vec<u8>> {
        let removed = self.entries.remove(key)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.len());
        Some(removed)
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

use super::audio::audio_extension_hint;
use super::scene_render::{CaptureKey, collect_capture_replay_order};
use crate::error::WebHostError;
use crate::renderer::{SoftwareTarget, sample_surface_pixel_rgb};

/// Adapter bridging a `wolf-vfs` [`RandomAccessSource`] to `wolf-media`'s [`AudioByteSource`].
pub(super) struct VfsAudioByteSource(pub(super) Arc<dyn RandomAccessSource>);

impl AudioByteSource for VfsAudioByteSource {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_at(offset, buf).map_err(io::Error::other)
    }
}

/// Split-borrowable [`AssetHost`] adapter wrapping [`WolfVfs`] and a bounded image-dimension cache.
pub struct VfsAssetStore {
    pub(super) vfs: Option<WolfVfs>,
    pub(super) image_dim_cache: HashMap<String, [u32; 2]>,
    pub(super) staged_raw_images: StagedRawImageCache,
    pub(super) last_pixel_surface: Option<Arc<SoftwareSurface>>,
    last_pixel_scale: u32,
}

impl Default for VfsAssetStore {
    fn default() -> Self {
        Self {
            vfs: None,
            image_dim_cache: HashMap::new(),
            staged_raw_images: StagedRawImageCache::default(),
            last_pixel_surface: None,
            last_pixel_scale: 1,
        }
    }
}

impl VfsAssetStore {
    /// Create an empty unmounted [`VfsAssetStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrow the mounted [`WolfVfs`], if any.
    #[inline]
    pub fn vfs(&self) -> Option<&WolfVfs> {
        self.vfs.as_ref()
    }

    /// Replace the mounted [`WolfVfs`] and clear cached image dimensions.
    pub fn set_vfs(&mut self, vfs: WolfVfs) {
        self.vfs = Some(vfs);
        self.image_dim_cache.clear();
        self.staged_raw_images.clear();
        self.last_pixel_surface = None;
        self.last_pixel_scale = 1;
    }

    /// Update the cached rendered framebuffer used by [`AssetHost::screen_pixel_rgb`].
    pub fn set_pixel_surface(&mut self, surface: Option<Arc<SoftwareSurface>>, render_scale: u32) {
        self.last_pixel_surface = surface;
        self.last_pixel_scale = render_scale.clamp(1, 4);
    }

    /// Read raw bytes from the mounted VFS.
    pub fn read_vfs_bytes(&self, path: &str) -> Result<Vec<u8>, WebHostError> {
        let vfs = self
            .vfs
            .as_ref()
            .ok_or_else(|| WebHostError::Host(HostError::NotFound(path.to_owned())))?;
        Ok(vfs.read_bytes(path)?)
    }

    /// Open a streaming random-access source from the mounted VFS (zero full-file RAM for
    /// loose files, uncompressed DXA members, and edge-Huffman-only DXA members).
    pub fn open_vfs_source(&self, path: &str) -> Result<Arc<dyn RandomAccessSource>, WebHostError> {
        let vfs = self
            .vfs
            .as_ref()
            .ok_or_else(|| WebHostError::Host(HostError::NotFound(path.to_owned())))?;
        Ok(vfs.open_wolfx_source(path, &[])?)
    }
}

impl AssetHost for VfsAssetStore {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        let vfs = self
            .vfs
            .as_ref()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))?;
        vfs.read_wolfx(path, &[]).map_err(|err| match err {
            wolf_vfs::VfsError::NotFound(p) => HostError::NotFound(p),
            wolf_vfs::VfsError::BudgetExceeded { .. } => HostError::BudgetExceeded(err.to_string()),
            other => HostError::Io(other.to_string()),
        })
    }

    fn exists(&self, path: &str) -> bool {
        self.vfs.as_ref().is_some_and(|vfs| vfs.exists(path))
    }

    fn is_pro_mode(&self) -> bool {
        self.vfs.as_ref().is_some_and(WolfVfs::is_pro_mode)
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        let key = path.to_ascii_lowercase();
        if let Some(&dims) = self.image_dim_cache.get(&key) {
            return Ok(dims);
        }
        let raw = AssetHost::read_bytes(self, path)?;
        let dims = probe_image_dimensions(&raw).map_err(|err| HostError::Io(err.to_string()))?;
        self.image_dim_cache.insert(key.clone(), dims);
        self.staged_raw_images.insert(key, raw);
        Ok(dims)
    }

    fn video_dimensions(&mut self, path: &str) -> Result<Option<[u32; 2]>, HostError> {
        let key = path.to_ascii_lowercase();
        if let Some(&dims) = self.image_dim_cache.get(&key) {
            return Ok(Some(dims));
        }
        if super::video::is_ogv_path(path) {
            let source = self.open_vfs_source(path).map_err(|err| match err {
                WebHostError::Host(h) => h,
                WebHostError::Vfs(wolf_vfs::VfsError::NotFound(p)) => HostError::NotFound(p),
                other => HostError::Io(other.to_string()),
            })?;
            let head = super::video::read_source_range(
                source.as_ref(),
                0,
                super::video::OGV_HEADER_PROBE_BYTES,
            )
            .map_err(|err| HostError::Io(err.to_string()))?;
            if let Some(dims) = wolf_core::video_probe::probe_video_dimensions(&head) {
                self.image_dim_cache.insert(key, dims);
                return Ok(Some(dims));
            }
            return Ok(None);
        }
        let raw = AssetHost::read_bytes(self, path)?;
        if let Some(dims) = wolf_core::video_probe::probe_video_dimensions(&raw) {
            self.image_dim_cache.insert(key, dims);
            return Ok(Some(dims));
        }
        Ok(None)
    }

    fn list_paths(&self) -> Vec<String> {
        self.vfs.as_ref().map_or_else(Default::default, |vfs| {
            vfs.entries().into_iter().map(|e| e.path).collect()
        })
    }

    fn decode_image_rgba(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        let plain = if is_wolfx(bytes) {
            decrypt_wolfx(bytes, &[]).map_err(|err| HostError::Io(err.to_string()))?
        } else {
            bytes.to_vec()
        };
        let img = decode_image(&plain).map_err(|err| HostError::Io(err.to_string()))?;
        Ok(Some((img.width, img.height, img.pixels)))
    }

    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        let img = RgbaImage::new(width, height, rgba.to_vec())
            .map_err(|err| HostError::InvalidArgument(err.to_string()))?;
        let png = img
            .encode_png()
            .map_err(|err| HostError::Io(err.to_string()))?;
        Ok(Some(png))
    }

    fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
        let vfs = self
            .vfs
            .as_ref()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))?;
        let src = vfs.open_wolfx_source(path, &[]).map_err(|err| match err {
            wolf_vfs::VfsError::NotFound(p) => HostError::NotFound(p),
            wolf_vfs::VfsError::BudgetExceeded { .. } => HostError::BudgetExceeded(err.to_string()),
            other => HostError::Io(other.to_string()),
        })?;
        let hint = audio_extension_hint(path);
        let audio_src: Arc<dyn AudioByteSource> = Arc::new(VfsAudioByteSource(src));
        Ok(wolf_media::audio_duration_ms_from_source(audio_src, hint).ok())
    }

    fn screen_pixel_rgb(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        let surface = self.last_pixel_surface.as_deref()?;
        sample_surface_pixel_rgb(surface, x, y, self.last_pixel_scale)
    }
}

pub(super) struct TickAssetHost<'a> {
    pub assets: &'a mut VfsAssetStore,
    pub has_rendered_frame: bool,
    pub last_scene: &'a RenderScene,
    pub captured_scenes: &'a BTreeMap<u64, RenderScene>,
    pub captured_map_scenes: &'a BTreeMap<u64, RenderScene>,
    pub gpu_text_textures: &'a BTreeMap<(i32, u64), SoftwareTexture>,
    pub gpu_video_textures: &'a BTreeMap<i32, SoftwareTexture>,
    pub lazy_surface: RefCell<Option<Arc<SoftwareSurface>>>,
}

impl TickAssetHost<'_> {
    fn populate_static_textures(&self, sw: &mut SoftwareTarget, scene: &RenderScene) {
        let vfs = self.assets.vfs();
        let _ = sw.sync_dynamic_images(&scene.dynamic_images);
        for (key, tex) in self.gpu_text_textures {
            let tex_ref = TextureRef::DynamicText {
                picture_id: key.0,
                revision: key.1,
            };
            let _ = sw.upload_rgba_texture(tex_ref, tex.width, tex.height, &tex.rgba);
        }
        let mut upload_if_needed = |tex_ref: &TextureRef| match tex_ref {
            TextureRef::ImagePath(path) if !sw.has_texture(tex_ref) => {
                if let Some(raw) = vfs.and_then(|v| v.read_wolfx(path, &[]).ok())
                    && let Ok(img) = decode_image(&raw)
                {
                    let _ = sw.upload_rgba_texture(
                        tex_ref.clone(),
                        img.width,
                        img.height,
                        img.as_bytes(),
                    );
                } else {
                    let _ = sw.upload_rgba_texture(tex_ref.clone(), 1, 1, &[0, 0, 0, 0]);
                }
            }
            TextureRef::Video { picture_id, .. } if !sw.has_texture(tex_ref) => {
                if let Some(tex) = self.gpu_video_textures.get(picture_id) {
                    let _ =
                        sw.upload_rgba_texture(tex_ref.clone(), tex.width, tex.height, &tex.rgba);
                } else {
                    let _ = sw.upload_rgba_texture(tex_ref.clone(), 1, 1, &[0, 0, 0, 0]);
                }
            }
            TextureRef::DynamicText { .. } if !sw.has_texture(tex_ref) => {
                let _ = sw.upload_rgba_texture(tex_ref.clone(), 1, 1, &[0, 0, 0, 0]);
            }
            _ => {}
        };
        for quad in &scene.quads {
            upload_if_needed(&quad.texture);
        }
        if let Some(tr) = &scene.transition {
            upload_if_needed(&tr.captured);
            if let TransitionKind::Mask { texture } = &tr.kind {
                upload_if_needed(texture);
            }
        }
        for op in &scene.screen_mask_ops {
            if let ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } =
                op
            {
                upload_if_needed(texture);
            }
        }
    }

    fn render_lazy_pixel_surface(&self) -> Option<Arc<SoftwareSurface>> {
        let mut sw = SoftwareTarget::new();
        let mut visited = BTreeSet::new();
        let mut replay_order = Vec::new();
        collect_capture_replay_order(
            self.last_scene,
            self.captured_scenes,
            self.captured_map_scenes,
            &mut visited,
            &mut replay_order,
        );
        for cap_key in replay_order {
            match cap_key {
                CaptureKey::Screen(capture_id) => {
                    if let Some(prev) = self.captured_scenes.get(&capture_id) {
                        self.populate_static_textures(&mut sw, prev);
                        if sw.render_scene(prev).is_ok() {
                            let _ = sw.capture_screen(capture_id);
                        }
                    }
                }
                CaptureKey::Map(capture_id) => {
                    if let Some(prev) = self.captured_map_scenes.get(&capture_id) {
                        self.populate_static_textures(&mut sw, prev);
                        let _ = sw.capture_map_scene(capture_id, prev);
                    }
                }
            }
        }
        self.populate_static_textures(&mut sw, self.last_scene);
        for id in self.last_scene.collect_screen_capture_ids() {
            if !sw.has_texture(&TextureRef::ScreenCapture { capture_id: id }) {
                let _ = sw.capture_screen(id);
            }
        }
        for id in self.last_scene.collect_map_capture_ids() {
            if !sw.has_texture(&TextureRef::MapCapture { capture_id: id }) {
                let _ = sw.upload_rgba_texture(
                    TextureRef::MapCapture { capture_id: id },
                    1,
                    1,
                    &[0, 0, 0, 255],
                );
            }
        }
        sw.render_scene(self.last_scene).ok()?;
        sw.last_surface_arc()
    }
}

impl AssetHost for TickAssetHost<'_> {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.assets.read_bytes(path)
    }

    fn exists(&self, path: &str) -> bool {
        self.assets.exists(path)
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        self.assets.image_dimensions(path)
    }

    fn video_dimensions(&mut self, path: &str) -> Result<Option<[u32; 2]>, HostError> {
        self.assets.video_dimensions(path)
    }

    fn list_paths(&self) -> Vec<String> {
        self.assets.list_paths()
    }

    fn decode_image_rgba(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, HostError> {
        self.assets.decode_image_rgba(bytes)
    }

    fn encode_png_rgba(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        self.assets.encode_png_rgba(width, height, rgba)
    }

    fn audio_duration_ms(&mut self, path: &str) -> Result<Option<u32>, HostError> {
        self.assets.audio_duration_ms(path)
    }

    fn is_pro_mode(&self) -> bool {
        self.assets.is_pro_mode()
    }

    fn screen_pixel_rgb(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        if self.assets.last_pixel_surface.is_some() {
            return self.assets.screen_pixel_rgb(x, y);
        }
        if !self.has_rendered_frame {
            return None;
        }
        let [vw, vh] = self.last_scene.viewport;
        if x < 0 || y < 0 || x >= vw as i32 || y >= vh as i32 {
            return None;
        }
        let scale = self.last_scene.effective_render_scale();
        let mut slot = self.lazy_surface.borrow_mut();
        if slot.is_none() {
            *slot = self.render_lazy_pixel_surface();
        }
        let surface = slot.as_deref()?;
        sample_surface_pixel_rgb(surface, x, y, scale)
    }
}
