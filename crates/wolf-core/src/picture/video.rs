//! Video picture frame advancement and host decoder lifecycle synchronization for
//! [`PictureManager`].

use super::{PictureError, PictureManager, PictureSource};
use crate::host::VideoCommand;
use std::collections::{BTreeMap, BTreeSet};

impl PictureManager {
    /// Increments the video frame index of a video picture without resetting its tweens.
    pub fn advance_video_frame(&mut self, id: i32, frame_index: u64) -> Result<(), PictureError> {
        let entry = self
            .pictures
            .get_mut(&id)
            .ok_or_else(|| PictureError::InvalidArgs(format!("absent picture {id}")))?;
        match &mut entry.source {
            PictureSource::Video {
                frame_index: slot, ..
            } => {
                *slot = frame_index;
                Ok(())
            }
            _ => Err(PictureError::InvalidArgs(format!(
                "picture {id} is not a video picture"
            ))),
        }
    }

    /// Updates a video picture's pixel dimensions (when non-zero) and advances its frame counter.
    ///
    /// Returns `Some(new_frame_index)` if `id` is currently a video picture, or `None` if the
    /// slot was closed or overwritten before the frame arrived.
    pub fn update_video_frame(&mut self, id: i32, size: [u32; 2]) -> Option<u64> {
        let entry = self.pictures.get_mut(&id)?;
        match &mut entry.source {
            PictureSource::Video {
                frame_index,
                size: cur_size,
                ..
            } => {
                if size[0] > 0 && size[1] > 0 {
                    *cur_size = size;
                }
                *frame_index = frame_index.saturating_add(1);
                Some(*frame_index)
            }
            _ => None,
        }
    }

    /// Synchronizes visible video pictures against the host decoder set, returning deterministic
    /// [`VideoCommand::Close`] and [`VideoCommand::Open`] deltas for the current frame.
    pub fn sync_video_commands(&mut self) -> Vec<VideoCommand> {
        let mut desired: BTreeMap<i32, (String, bool, u64)> = BTreeMap::new();
        for (&id, entry) in &self.pictures {
            if entry.pending || entry.deleted() {
                continue;
            }
            if let PictureSource::Video {
                path,
                looping,
                generation,
                ..
            } = &entry.source
            {
                desired.insert(id, (path.clone(), *looping, *generation));
            }
        }

        let mut cmds = Vec::new();
        let to_close: Vec<i32> = self
            .active_host_videos
            .iter()
            .filter_map(|(&id, active)| (desired.get(&id) != Some(active)).then_some(id))
            .collect();
        for id in to_close {
            self.active_host_videos.remove(&id);
            cmds.push(VideoCommand::Close { picture_id: id });
        }

        let mut newly_opened = BTreeSet::new();
        for (id, spec) in desired {
            if let std::collections::btree_map::Entry::Vacant(e) = self.active_host_videos.entry(id)
            {
                cmds.push(VideoCommand::Open {
                    picture_id: id,
                    path: spec.0.clone(),
                    looping: spec.1,
                });
                e.insert(spec);
                newly_opened.insert(id);
                // Re-apply non-default playback controls on newly opened/restored videos.
                if let Some(entry) = self.pictures.get_mut(&id)
                    && let PictureSource::Video {
                        speed_pct,
                        paused,
                        volume_pct,
                        position_ms,
                        seek_dirty,
                        ..
                    } = &mut entry.source
                {
                    if *speed_pct > 0 && *speed_pct != 100 {
                        cmds.push(VideoCommand::SetSpeed {
                            picture_id: id,
                            speed_pct: *speed_pct,
                        });
                    }
                    if *paused {
                        cmds.push(VideoCommand::SetPaused {
                            picture_id: id,
                            paused: true,
                        });
                    }
                    if *volume_pct != 100 {
                        cmds.push(VideoCommand::SetVolume {
                            picture_id: id,
                            volume_pct: *volume_pct,
                        });
                    }
                    if *seek_dirty {
                        cmds.push(VideoCommand::SeekMs {
                            picture_id: id,
                            time_ms: (*position_ms).max(0) as u64,
                        });
                        *seek_dirty = false;
                    }
                }
            }
        }
        for cmd in self.pending_video_commands.drain(..) {
            let pid = match &cmd {
                VideoCommand::Open { picture_id, .. }
                | VideoCommand::Seek { picture_id, .. }
                | VideoCommand::SeekMs { picture_id, .. }
                | VideoCommand::SetPaused { picture_id, .. }
                | VideoCommand::SetSpeed { picture_id, .. }
                | VideoCommand::SetVolume { picture_id, .. }
                | VideoCommand::Close { picture_id } => *picture_id,
            };
            if self.active_host_videos.contains_key(&pid) && !newly_opened.contains(&pid) {
                cmds.push(cmd);
            }
        }
        cmds
    }

    /// Emits [`VideoCommand::Close`] for every currently open host video decoder and clears the
    /// active set (used on `ReturnToTitle` and `Exit`).
    pub fn close_all_videos(&mut self) -> Vec<VideoCommand> {
        self.pending_video_commands.clear();
        let ids: Vec<i32> = self.active_host_videos.keys().copied().collect();
        self.active_host_videos.clear();
        ids.into_iter()
            .map(|picture_id| VideoCommand::Close { picture_id })
            .collect()
    }
}
