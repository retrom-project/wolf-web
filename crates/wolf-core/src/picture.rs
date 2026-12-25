//! Pure state machine for WOLF pictures (`150`/`290`), screen tone/flash (`151`), and
//! transitions (`160..162`), emitting GPU-ready [`crate::render_scene::RenderScene`] draw lists
//! with ZERO CPU pixel blending.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_media.rs`, `native_media/screen.rs`:
//! `A18DF0`, `98A2F0`, `996470`, `996B80`, `964370`, `9652B0`, `A1AF40`).

mod command_150;
mod command_150_ops;
mod effects_290;
mod entry;
mod queries;
mod render;
mod shapes;
mod transitions;
mod tweens;
mod video;

pub use entry::{CaptureRequest, PictureSource, ShapeKind};
pub use tweens::{ScreenToneFlash, SwingState};

use crate::host::VideoCommand;
use crate::render_scene::{BlendMode, DynamicRgbaImage, PictureFilter, SceneZoom, ScreenMaskOp};
use crate::rich_text::TextReveal;
use entry::{PictureEntry, QueuedCommand, TransitionSlot};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;
use tweens::{
    AxisTween, BlurTween, ColorTransition, FrameAnimation, Geometry, HsbTween, ZoomTween,
};

const MAX_DURATION: i32 = 1_000_000;
/// Active picture slot cap (`65_536` accommodates large map-linked picture layers such as
/// 90x93 procedural farm/village maps while still bounding memory against runaway scripts).
const MAX_PICTURES: usize = 65_536;
const MAX_QUEUED: usize = 16_384;
/// Native WOLF RPG Editor concurrent movie picture limit (`wolf-rs` `native_services.rs:426`).
pub const MAX_ACTIVE_VIDEOS: usize = 8;

/// Errors returned by [`PictureManager`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PictureError {
    #[error("invalid picture/media arguments: {0}")]
    InvalidArgs(String),
    #[error("unsupported media command or flag: {0}")]
    Unsupported(String),
    #[error("picture state limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("invalid coordinate or numeric overflow: {0}")]
    Overflow(String),
    #[error("invalid serialized picture state: {0}")]
    InvalidState(String),
    #[error("asset dimension lookup failed: {0}")]
    AssetLookup(String),
}

/// Outcome of executing a picture/transition command (`150`/`151`/`160..162`/`290`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaOutcome {
    /// Command applied immediately (or enqueued via its delay parameter).
    Applied,
    /// Native `AL=0`: retain the command PC and retry on a later host tick (e.g. `161`/`162` while transition active).
    Retry,
}

const fn default_next_text_revision() -> u64 {
    1
}

const fn default_base_screen_scale() -> u32 {
    1
}

const fn default_true() -> bool {
    true
}

/// Pure-data WOLF picture, screen effect, and transition manager.
///
/// Tracks all picture state, delay queues, tweens, triangle swing, 9-slice specs,
/// `<GRADX/Y>` specs, screen tone/flash, screen mask operations, and transitions,
/// emitting a [`crate::render_scene::RenderScene`] draw list each frame without touching RGBA pixel buffers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PictureManager {
    width: u32,
    height: u32,
    pictures: BTreeMap<i32, PictureEntry>,
    queued: Vec<QueuedCommand>,
    screen: ScreenToneFlash,
    scene_zoom: ZoomTween,
    screen_shake: [f32; 2],
    camera_offset: [i32; 2],
    screen_mask_ops: Vec<ScreenMaskOp>,
    transition: TransitionSlot,
    next_capture_id: u64,
    #[serde(default = "default_next_text_revision")]
    next_text_revision: u64,
    #[serde(default = "default_next_text_revision")]
    next_video_generation: u64,
    pending_captures: Vec<CaptureRequest>,
    #[serde(skip)]
    pending_text_reveal: Option<TextReveal>,
    /// Currently open host video decoders tracked across ticks:
    /// `picture_id -> (path, looping, generation)`.
    #[serde(skip)]
    active_host_videos: BTreeMap<i32, (String, bool, u64)>,
    /// Map-layer HSB filter (`290` `0xB2`/`0xC2`, reset by `0xA2`).
    #[serde(default)]
    map_hsb_filter: HsbTween,
    /// Map-layer Gaussian blur filter (`290` `0xD2`, reset by `0xA2`).
    #[serde(default)]
    map_blur_filter: BlurTween,
    /// Full-screen output HSB filter (`290` `0x102`/`0x112`, reset by `0xA2`).
    #[serde(default)]
    screen_hsb_filter: HsbTween,
    /// Full-screen output Gaussian blur filter (`290` `0x122`, reset by `0xA2`).
    #[serde(default)]
    screen_blur_filter: BlurTween,
    /// WOLF base screen magnification (`Game.dat` `configuration[32]` / `configuration[21]`, `1..=3`,
    /// also mirrored into `Sys[119]`). `<SCREENSHOT>` captures at `[width * scale, height * scale]`.
    #[serde(default = "default_base_screen_scale")]
    base_screen_scale: u32,
    /// Whether `PictureSource::DynamicText` honors rotation (`true` on WOLF 3.x `is_utf8`,
    /// `false` on WOLF 2.x `Thicc Rogue.exe` `0x4907df`/`0x490888`).
    #[serde(default = "default_true")]
    allow_text_picture_rotation: bool,
    /// Whether `PictureSource::DynamicText` coordinates snap to integer pixel boundaries
    /// (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
    #[serde(default)]
    snap_text_coords: bool,
    /// One-shot `Sys[123]` (`次表示ﾋﾟｸﾁｬ拡縮くっきり(1=YES)`) flag applied to the next newly
    /// created picture (`op=150` operation 0), then cleared automatically.
    #[serde(default)]
    next_picture_sharp: bool,
    /// Whether `290[mask]` mode 9 (`0x93`) map tile masking (`dword_14AD7BC`) is enabled.
    #[serde(default)]
    map_masked: bool,
    /// Monotonic ID generator for `<XY_IMAGE>` / `<XYN_IMAGE>` dynamic RGBA textures.
    #[serde(default = "default_next_text_revision")]
    next_dynamic_image_id: u64,
    /// Staged `<XY_IMAGE>` / `<XYN_IMAGE>` bitmap consumed by the next `op=150` call.
    #[serde(skip)]
    pending_dynamic_rgba: Option<DynamicRgbaImage>,
    /// Queued runtime video playback control commands (`290[pic] 0x120/0x130/0x140`) drained by `sync_video_commands`.
    #[serde(skip)]
    pending_video_commands: Vec<VideoCommand>,
}

impl PictureManager {
    /// Creates a new manager for the given logical viewport dimensions.
    pub fn new(width: u32, height: u32) -> Result<Self, PictureError> {
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 16_000_000 {
            return Err(PictureError::InvalidArgs(
                "viewport dimensions exceed supported bounds".into(),
            ));
        }
        Ok(Self {
            width,
            height,
            pictures: BTreeMap::new(),
            queued: Vec::new(),
            screen: ScreenToneFlash::default(),
            scene_zoom: ZoomTween::default(),
            screen_shake: [0.0, 0.0],
            camera_offset: [0, 0],
            screen_mask_ops: Vec::new(),
            transition: TransitionSlot::default(),
            next_capture_id: 1,
            next_text_revision: 1,
            next_video_generation: 1,
            pending_captures: Vec::new(),
            pending_text_reveal: None,
            active_host_videos: BTreeMap::new(),
            map_hsb_filter: HsbTween::default(),
            map_blur_filter: BlurTween::default(),
            screen_hsb_filter: HsbTween::default(),
            screen_blur_filter: BlurTween::default(),
            base_screen_scale: 1,
            allow_text_picture_rotation: true,
            snap_text_coords: false,
            next_picture_sharp: false,
            map_masked: false,
            next_dynamic_image_id: 1,
            pending_dynamic_rgba: None,
            pending_video_commands: Vec::new(),
        })
    }

    pub const fn viewport(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    /// Clears transient screen-transition freeze/fade state (`op=160/161/162`) and queued
    /// renderer capture requests that must never persist across `op=220` Save/Load (#78).
    pub fn clear_transient_transitions(&mut self) {
        self.transition = TransitionSlot::default();
        self.pending_captures.clear();
    }

    /// Configures WOLF's base screen magnification (`1..=3`) used when sizing `<SCREENSHOT>` captures.
    pub fn set_base_screen_scale(&mut self, scale: u32) {
        self.base_screen_scale = scale.clamp(1, 3);
    }

    /// Returns the active WOLF base screen magnification (`1..=3`).
    pub const fn base_screen_scale(&self) -> u32 {
        self.base_screen_scale
    }

    /// Configures whether `DynamicText` pictures honor rotation (`true` for WOLF 3.x UTF-8,
    /// `false` for WOLF 2.x per `Thicc Rogue.exe` `0x4907df`/`0x490888` vs `GamePro.exe` `0x99baa2`).
    pub fn set_allow_text_picture_rotation(&mut self, allow: bool) {
        self.allow_text_picture_rotation = allow;
    }

    /// Returns whether `DynamicText` pictures honor rotation.
    pub const fn allow_text_picture_rotation(&self) -> bool {
        self.allow_text_picture_rotation
    }

    /// Configures whether `DynamicText` picture coordinates snap to integer pixel boundaries
    /// (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
    pub fn set_snap_text_coords(&mut self, snap: bool) {
        self.snap_text_coords = snap;
    }

    /// Returns whether `DynamicText` picture coordinates snap to integer pixel boundaries.
    pub const fn snap_text_coords(&self) -> bool {
        self.snap_text_coords
    }

    /// Sets the one-shot `Sys[123]` (`次表示ﾋﾟｸﾁｬ拡縮くっきり(1=YES)`) flag consumed by the next
    /// `op=150` picture creation.
    pub fn set_next_picture_sharp(&mut self, sharp: bool) {
        self.next_picture_sharp = sharp;
    }

    /// Returns whether the one-shot `Sys[123]` sharp scaling flag is pending for the next creation.
    pub const fn next_picture_sharp(&self) -> bool {
        self.next_picture_sharp
    }

    /// Re-measures and updates all live and queued `DynamicText` picture layouts (e.g. after a
    /// late/lazy host fallback font finishes loading), returning the number of updated entries.
    pub fn relayout_dynamic_text(
        &mut self,
        mut relayout: impl FnMut(&str, &TextReveal) -> Option<TextReveal>,
    ) -> usize {
        let mut updated = 0usize;
        for entry in self.pictures.values_mut() {
            if entry.deleted() {
                continue;
            }
            let Some(old_reveal) = entry.text_reveal.as_ref() else {
                continue;
            };
            let PictureSource::DynamicText {
                source_text,
                revision,
                size,
                ..
            } = &mut entry.source
            else {
                continue;
            };
            if let Some(new_reveal) = relayout(source_text, old_reveal) {
                *size = [new_reveal.width, new_reveal.height];
                *revision = self.next_text_revision;
                self.next_text_revision = self.next_text_revision.saturating_add(1);
                entry.text_reveal = Some(new_reveal);
                updated += 1;
            }
        }
        for queued in &mut self.queued {
            if let Some(old_reveal) = queued.text_reveal.as_ref()
                && let Some(new_reveal) = relayout(&queued.text, old_reveal)
            {
                queued.text_reveal = Some(new_reveal);
                updated += 1;
            }
        }
        updated
    }

    /// Effective draw/hit-test rotation in WOLF 0.1° units:
    /// - 9-slice windows (`PictureSource::NineSlice`) NEVER rotate in WOLF 2.x or 3.x.
    /// - `DynamicText` pictures suppress rotation in WOLF 2.x (`!allow_text_picture_rotation`),
    ///   while honoring rotation in WOLF 3.x (`is_utf8 == true`).
    #[inline]
    fn effective_rotation(&self, entry: &PictureEntry, raw_rotation: i32) -> i32 {
        match &entry.source {
            PictureSource::NineSlice(_) => 0,
            PictureSource::DynamicText { .. } if !self.allow_text_picture_rotation => 0,
            _ => raw_rotation,
        }
    }

    pub fn set_camera_offset(&mut self, offset: [i32; 2]) {
        self.camera_offset = offset;
    }

    pub const fn camera_offset(&self) -> [i32; 2] {
        self.camera_offset
    }

    /// Returns the active non-neutral [`SceneZoom`] (`290` `0x02`), if any.
    pub fn current_scene_zoom(&self) -> Option<SceneZoom> {
        if self.scene_zoom.is_neutral() {
            None
        } else {
            let z = self.scene_zoom.current();
            Some(SceneZoom {
                center: [z[0], z[1]],
                scale_percent: z[2],
            })
        }
    }

    pub fn set_screen_shake(&mut self, shake: [f32; 2]) {
        self.screen_shake = shake;
    }

    pub const fn screen_shake(&self) -> [f32; 2] {
        self.screen_shake
    }

    /// Returns whether `290[mask]` mode 9 map tile masking is enabled (`dword_14AD7BC`).
    pub fn map_masked(&self) -> bool {
        self.map_masked
    }

    /// Stages a pre-built `<XY_IMAGE>` / `<XYN_IMAGE>` RGBA bitmap for the next `op=150` call.
    pub fn set_pending_dynamic_rgba(&mut self, image: Option<DynamicRgbaImage>) {
        self.pending_dynamic_rgba = image;
    }

    /// Drains any pending framebuffer capture requests (`<SCREENSHOT>` / `161` / `162`).
    pub fn take_pending_captures(&mut self) -> Vec<CaptureRequest> {
        std::mem::take(&mut self.pending_captures)
    }

    pub(super) fn allocate_video_generation(&mut self) -> u64 {
        let generation = self.next_video_generation.max(1);
        self.next_video_generation = generation.saturating_add(1);
        generation
    }

    pub(super) fn allocate_dynamic_image_id(&mut self) -> u64 {
        let id = self.next_dynamic_image_id.max(1);
        self.next_dynamic_image_id = id.saturating_add(1);
        id
    }

    pub(super) fn allocate_capture(&mut self) -> u64 {
        let id = self.next_capture_id;
        self.next_capture_id = self.next_capture_id.saturating_add(1);
        self.pending_captures.push(CaptureRequest {
            capture_id: id,
            viewport: [self.width, self.height],
        });
        id
    }

    pub(super) fn allocate_text_revision(&mut self) -> u64 {
        let rev = self.next_text_revision.max(1);
        self.next_text_revision = rev.saturating_add(1);
        rev
    }

    /// Ensures text texture revisions and video decoder generations stay strictly monotonic across
    /// save-slot restores so downstream GPU texture caches never serve stale entries and open
    /// host video decoders are cleanly closed/reopened.
    pub fn ensure_monotonic_revisions(&mut self, previous: &Self) {
        self.next_text_revision = self
            .next_text_revision
            .max(previous.next_text_revision)
            .max(1);
        if previous.next_text_revision > 1 {
            let mut next = self.next_text_revision;
            for entry in self.pictures.values_mut() {
                if let PictureSource::DynamicText { revision, .. } = &mut entry.source {
                    *revision = next;
                    next = next.saturating_add(1);
                }
            }
            self.next_text_revision = next;
        }

        self.next_video_generation = self
            .next_video_generation
            .max(previous.next_video_generation)
            .max(1);
        let mut next_gen = self.next_video_generation;
        for entry in self.pictures.values_mut() {
            if let PictureSource::Video {
                frame_index,
                generation,
                ..
            } = &mut entry.source
            {
                *frame_index = 0;
                *generation = next_gen;
                next_gen = next_gen.saturating_add(1);
            }
        }
        self.next_video_generation = next_gen;
        self.active_host_videos = previous.active_host_videos.clone();

        self.next_dynamic_image_id = self
            .next_dynamic_image_id
            .max(previous.next_dynamic_image_id)
            .max(1);
        if previous.next_dynamic_image_id > 1 {
            let mut next_dyn = self.next_dynamic_image_id;
            for entry in self.pictures.values_mut() {
                if let PictureSource::DynamicRgba { image_id, .. } = &mut entry.source {
                    *image_id = next_dyn;
                    next_dyn = next_dyn.saturating_add(1);
                }
            }
            self.next_dynamic_image_id = next_dyn;
        }
    }

    /// Restores a static image picture imported from a PC native WOLF `.sav` Section 6 entry.
    pub(crate) fn restore_native_image_picture(&mut self, spec: NativeImagePicRestore) {
        if self.pictures.len() >= MAX_PICTURES {
            return;
        }
        let cols = spec.div[0].clamp(1, 4096);
        let rows = spec.div[1].clamp(1, 4096);
        let frames = if cols > 1 || rows > 1 {
            let total = cols.saturating_mul(rows).max(1);
            let base = spec.pattern.clamp(1, total);
            Some(FrameAnimation {
                columns: cols,
                rows,
                base,
                first: base,
                last: base,
                current: base,
                remaining: 0,
                duration: 0,
                mode: 0,
            })
        } else {
            None
        };
        let geom = Geometry {
            x: spec.pos[0],
            y: spec.pos[1],
            scale: spec.scale[0].clamp(0, 10_000),
            scale_y: spec.scale[1].clamp(0, 10_000),
            rotation: spec.rotation,
            opacity: spec.opacity.clamp(0, 255),
            color: spec
                .color
                .map(|c| (f64::from(c.clamp(0, 200) - 100) * 2.55) as i32),
        };
        let entry = PictureEntry {
            source: PictureSource::Image {
                path: spec.path.clone(),
                sheet_size: [spec.sheet_size[0].max(1), spec.sheet_size[1].max(1)],
                crop: None,
            },
            frames,
            text_reveal: None,
            path: spec.path,
            anchor: if spec.anchor <= 8 { spec.anchor } else { 0 },
            blend: spec.blend,
            from: geom,
            to: geom,
            duration: 0,
            remaining: 0,
            deleting: false,
            swing: None,
            scale_effect: AxisTween::constant([100, 100]),
            zoom: ZoomTween::default(),
            scale_pulse: None,
            offset_effect: AxisTween::zero(),
            opacity_effect: AxisTween::zero(),
            color_effect: None,
            color_flash: None,
            color_overlay: None,
            color_transition: ColorTransition::default(),
            pending: false,
            masked: spec.masked,
            map_relative: spec.map_relative,
            from_corners: None,
            to_corners: None,
            rot_scale_offset: AxisTween::zero(),
            rotation_effect: AxisTween::zero(),
            conversion_filters: PictureFilter::default(),
            draw_priority: 0,
            sharp: false,
            attached_actor: None,
            ignore_map_zoom: false,
            attached_offset: [0, 0],
            attached_actor_present: true,
            attached_actor_orphaned: false,
            elapsed_frames: 0,
        };
        self.pictures.insert(spec.id, entry);
    }

    /// Restores a dynamic text picture imported from a PC native WOLF `.sav` Section 6 entry.
    pub(crate) fn restore_native_text_picture(&mut self, spec: NativeTextPicRestore) {
        if self.pictures.len() >= MAX_PICTURES {
            return;
        }
        let revision = self.next_text_revision;
        self.next_text_revision = self.next_text_revision.saturating_add(1);
        let size = [
            spec.reveal.canvas_size[0].max(1),
            spec.reveal.canvas_size[1].max(1),
        ];
        let geom = Geometry {
            x: spec.pos[0],
            y: spec.pos[1],
            scale: spec.scale[0].clamp(0, 10_000),
            scale_y: spec.scale[1].clamp(0, 10_000),
            rotation: spec.rotation,
            opacity: spec.opacity.clamp(0, 255),
            color: spec
                .color
                .map(|c| (f64::from(c.clamp(0, 200) - 100) * 2.55) as i32),
        };
        let entry = PictureEntry {
            source: PictureSource::DynamicText {
                picture_id: spec.id,
                source_text: spec.source_text.clone(),
                revision,
                size,
            },
            frames: None,
            text_reveal: Some(spec.reveal),
            path: spec.source_text,
            anchor: if spec.anchor <= 8 { spec.anchor } else { 0 },
            blend: spec.blend,
            from: geom,
            to: geom,
            duration: 0,
            remaining: 0,
            deleting: false,
            swing: None,
            scale_effect: AxisTween::constant([100, 100]),
            zoom: ZoomTween::default(),
            scale_pulse: None,
            offset_effect: AxisTween::zero(),
            opacity_effect: AxisTween::zero(),
            color_effect: None,
            color_flash: None,
            color_overlay: None,
            color_transition: ColorTransition::default(),
            pending: false,
            masked: spec.masked,
            map_relative: spec.map_relative,
            from_corners: None,
            to_corners: None,
            rot_scale_offset: AxisTween::zero(),
            rotation_effect: AxisTween::zero(),
            conversion_filters: PictureFilter::default(),
            draw_priority: 0,
            sharp: false,
            attached_actor: None,
            ignore_map_zoom: false,
            attached_offset: [0, 0],
            attached_actor_present: true,
            attached_actor_orphaned: false,
            elapsed_frames: 0,
        };
        self.pictures.insert(spec.id, entry);
    }

    /// Restores active map/scene zoom from a PC native WOLF `.sav` Section 2 entry.
    pub(crate) fn set_native_scene_zoom(&mut self, center: [i32; 2], percent: i32) {
        if percent > 0 && percent != 100 {
            let clamped = [center[0], center[1], percent.clamp(1, 10_000)];
            self.scene_zoom = ZoomTween {
                from: clamped,
                to: clamped,
                duration: 0,
                remaining: 0,
            };
        }
    }
}

/// Parameters for restoring a static image picture from a PC native `.sav` file.
pub(crate) struct NativeImagePicRestore {
    pub id: i32,
    pub path: String,
    pub sheet_size: [u32; 2],
    pub anchor: u32,
    pub blend: BlendMode,
    pub pos: [i32; 2],
    pub div: [i32; 2],
    pub pattern: i32,
    pub opacity: i32,
    pub scale: [i32; 2],
    pub rotation: i32,
    pub color: [i32; 3],
    pub map_relative: bool,
    pub masked: bool,
}

/// Parameters for restoring a dynamic text picture from a PC native `.sav` file.
pub(crate) struct NativeTextPicRestore {
    pub id: i32,
    pub source_text: String,
    pub reveal: TextReveal,
    pub anchor: u32,
    pub blend: BlendMode,
    pub pos: [i32; 2],
    pub opacity: i32,
    pub scale: [i32; 2],
    pub rotation: i32,
    pub color: [i32; 3],
    pub map_relative: bool,
    pub masked: bool,
}

pub(super) fn validate_duration(duration: i32) -> Result<(), PictureError> {
    if !(0..=MAX_DURATION).contains(&duration) {
        Err(PictureError::InvalidArgs(
            "duration outside supported range 0..=1_000_000".into(),
        ))
    } else {
        Ok(())
    }
}

/// IDA-verified fractional anchor factors `(fx, fy)` (`Game.exe` `sub_48FE00`
/// `0x490986..0x490b48`, `0x491358..0x4913f7`, `0x491570..0x491758`).
///
/// Native WOLF computes picture screen edges in floating point using these exact
/// `0.0 / 0.5 / 1.0` factors before applying `floor` (implemented via a `+10000`
/// integer-truncation bias), so odd-dimensioned centered pictures round down to
/// `floor(pos - dim / 2.0)` rather than integer-truncating `dim / 2`.
pub fn anchor_factors(anchor: u32) -> (f64, f64) {
    match anchor {
        1 => (0.5, 0.5),
        2 => (0.0, 1.0),
        3 => (1.0, 0.0),
        4 => (1.0, 1.0),
        5 => (0.5, 0.0),
        6 => (0.5, 1.0),
        7 => (0.0, 0.5),
        8 => (1.0, 0.5),
        _ => (0.0, 0.0),
    }
}

/// IDA-verified picture anchor offset (`98C5DC` jump table + extended middle-left/right).
pub fn anchor_offset(anchor: u32, width: u32, height: u32) -> (i32, i32) {
    let (w, h) = (width as i32, height as i32);
    match anchor {
        1 => (w / 2, h / 2),
        2 => (0, h),
        3 => (w, 0),
        4 => (w, h),
        5 => (w / 2, 0),
        6 => (w / 2, h),
        7 => (0, h / 2),
        8 => (w, h / 2),
        _ => (0, 0),
    }
}

/// Case-specific `_loop.` / `_LOOP.` check for looping video picture names (`9851F0`).
pub fn native_loop_name(path: &str) -> bool {
    path.contains("_loop.") || path.contains("_LOOP.")
}

#[cfg(test)]
mod tests;
