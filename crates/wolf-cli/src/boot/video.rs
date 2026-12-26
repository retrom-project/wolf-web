//! Lazy headless video texture decoder for `wolf-cli` software renders (`#80`).
//!
//! Tracks [`VideoCommand`] playback timelines per `picture_id` at O(1) cost per tick and
//! lazily decodes Ogg Theora (`.ogv`) frames via `wolf-ogv` when a frame dump or gameplay
//! render sample actually requests `TextureRef::Video`.

use std::collections::BTreeMap;

use wolf_core::host::VideoCommand;
use wolf_ogv::{DecodeVideoResult, OgvPlayer};
use wolf_render::software::SoftwareTexture;
use wolf_vfs::WolfVfs;

use super::host::has_suffix_ci;

struct HeadlessVideoStream {
    path: String,
    looping: bool,
    paused: bool,
    speed_pct: i32,
    position_ms: f64,
    player: Option<OgvPlayer>,
    open_attempted: bool,
    open_error: Option<String>,
    last_decoded_ms: Option<f64>,
    cached_texture: Option<SoftwareTexture>,
}

impl HeadlessVideoStream {
    fn new(path: String, looping: bool) -> Self {
        Self {
            path,
            looping,
            paused: false,
            speed_pct: 100,
            position_ms: 0.0,
            player: None,
            open_attempted: false,
            open_error: None,
            last_decoded_ms: None,
            cached_texture: None,
        }
    }

    fn advance(&mut self, dt_ms: f64) {
        if self.paused || dt_ms <= 0.0 {
            return;
        }
        let scale = f64::from(self.speed_pct.max(1)) / 100.0;
        self.position_ms += dt_ms * scale;
    }

    fn resolve_texture(&mut self, vfs: &WolfVfs) -> Result<SoftwareTexture, String> {
        if !has_suffix_ci(&self.path, ".ogv") {
            return Err(format!(
                "headless CLI cannot decode non-OGV video '{}' (browser host required)",
                self.path
            ));
        }

        if !self.open_attempted {
            self.open_attempted = true;
            match vfs
                .read_bytes(&self.path)
                .map_err(|err| format!("read '{}': {err}", self.path))
                .and_then(OgvPlayer::open)
            {
                Ok(player) => self.player = Some(player),
                Err(err) => self.open_error = Some(err),
            }
        }

        if let Some(ref err) = self.open_error {
            return Err(format!("ogv '{}': {err}", self.path));
        }

        let Some(player) = self.player.as_mut() else {
            return Err(format!("ogv '{}' decoder unavailable", self.path));
        };

        let meta = player.metadata();
        let mut target_ms = self.position_ms.max(0.0);
        if self.looping && meta.duration_ms > 0.0 {
            target_ms %= meta.duration_ms;
        } else if meta.duration_ms > 0.0 {
            target_ms = target_ms.min(meta.duration_ms);
        }

        if let (Some(prev_ms), Some(tex)) = (self.last_decoded_ms, self.cached_texture.as_ref())
            && (prev_ms - target_ms).abs() < 1.0
        {
            return Ok(tex.clone());
        }

        if target_ms > 0.0 {
            let _ = player.seek_video_ms(target_ms);
        }
        match player.decode_video_frame(false) {
            Ok(DecodeVideoResult::Eof) if self.looping => {
                let _ = player.seek_video_ms(0.0);
                let _ = player.decode_video_frame(false);
            }
            Ok(
                DecodeVideoResult::DecodedFrame
                | DecodeVideoResult::DuplicateFrame
                | DecodeVideoResult::Eof,
            ) => {}
            Err(err) => return Err(format!("ogv decode '{}': {err}", self.path)),
        }

        let rgba = player.rgba_frame();
        let expected_len = (meta.width as usize)
            .saturating_mul(meta.height as usize)
            .saturating_mul(4);
        if meta.width == 0 || meta.height == 0 || rgba.len() != expected_len {
            return Err(format!("ogv '{}' produced empty frame", self.path));
        }
        let tex = SoftwareTexture::new(meta.width, meta.height, rgba.to_vec())
            .map_err(|err| err.to_string())?;
        self.last_decoded_ms = Some(target_ms);
        self.cached_texture = Some(tex.clone());
        Ok(tex)
    }
}

const MAX_RETAINED_CLOSED_VIDEO_STREAMS: usize = 16;

#[derive(Default)]
pub(super) struct HeadlessVideoManager {
    streams: BTreeMap<i32, HeadlessVideoStream>,
    /// Retains recently closed streams so `<SCREENSHOT>` replays referencing a video closed on
    /// the capture tick still resolve its last playback position cleanly.
    closed_streams: BTreeMap<i32, HeadlessVideoStream>,
}

impl HeadlessVideoManager {
    pub(super) fn apply_commands(&mut self, commands: &[VideoCommand], dt_ms: f64) {
        for cmd in commands {
            match cmd {
                VideoCommand::Open {
                    picture_id,
                    path,
                    looping,
                } => {
                    self.closed_streams.remove(picture_id);
                    self.streams.insert(
                        *picture_id,
                        HeadlessVideoStream::new(path.clone(), *looping),
                    );
                }
                VideoCommand::Close { picture_id } => {
                    if let Some(stream) = self.streams.remove(picture_id) {
                        self.closed_streams.insert(*picture_id, stream);
                        while self.closed_streams.len() > MAX_RETAINED_CLOSED_VIDEO_STREAMS {
                            let _ = self.closed_streams.pop_first();
                        }
                    }
                }
                VideoCommand::SetPaused { picture_id, paused } => {
                    if let Some(stream) = self.streams.get_mut(picture_id) {
                        stream.paused = *paused;
                    }
                }
                VideoCommand::SetSpeed {
                    picture_id,
                    speed_pct,
                } => {
                    if let Some(stream) = self.streams.get_mut(picture_id) {
                        stream.speed_pct = (*speed_pct).max(1);
                    }
                }
                VideoCommand::SeekMs {
                    picture_id,
                    time_ms,
                } => {
                    if let Some(stream) = self.streams.get_mut(picture_id) {
                        stream.position_ms = *time_ms as f64;
                        stream.last_decoded_ms = None;
                    }
                }
                VideoCommand::Seek { picture_id, frame } => {
                    if let Some(stream) = self.streams.get_mut(picture_id) {
                        stream.position_ms = (*frame as f64) * (1000.0 / 30.0);
                        stream.last_decoded_ms = None;
                    }
                }
                VideoCommand::SetVolume { .. } => {}
            }
        }
        for stream in self.streams.values_mut() {
            stream.advance(dt_ms);
        }
    }

    pub(super) fn clear(&mut self) {
        self.streams.clear();
        self.closed_streams.clear();
    }

    pub(super) fn resolve_texture(
        &mut self,
        picture_id: i32,
        vfs: &WolfVfs,
    ) -> Result<SoftwareTexture, String> {
        if let Some(stream) = self.streams.get_mut(&picture_id) {
            return stream.resolve_texture(vfs);
        }
        if let Some(stream) = self.closed_streams.get_mut(&picture_id) {
            return stream.resolve_texture(vfs);
        }
        Err(format!("video picture {picture_id} has no open stream"))
    }
}
