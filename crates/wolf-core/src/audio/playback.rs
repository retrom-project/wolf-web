//! [`AudioController`] command execution, slot crossfade transitions, SE queue, and 60Hz tick loop.

use super::decode::{
    DbAudioQuery, lookup_db_audio_spec, parse_140_spec, resolve_map_audio, stop_spec,
};
use super::{
    ActiveSeVoice, AudioController, AudioError, AudioFade, AudioSpec, BackgroundSlot,
    BackgroundVoice, DelayedSe, output_gain,
};
use crate::host::{AudioBus, AudioCommand};
use crate::world::{VarContext, WorldError, WorldState};
use wolf_data::RawCommand;

/// Maximum simultaneous BGS channel keys (`native_audio.rs` limit).
const MAX_BGS_CHANNELS: usize = 32;
/// Maximum simultaneous queued delayed SE entries.
const MAX_DELAYED_SE: usize = 256;
/// Maximum tracked active SE voices before pruning oldest.
const MAX_ACTIVE_SE: usize = 256;
/// Automatic map transition outgoing audio fade duration (`9FE550`: 5 ticks).
const MAP_AUDIO_OUTGOING_FADE: i32 = 5;

impl AudioController {
    /// Decodes and executes WOLF opcode `140` (Sound) against `world`.
    pub fn execute_command(
        &mut self,
        cmd: &RawCommand,
        world: &WorldState,
        ctx: VarContext,
    ) -> Result<(), AudioError> {
        if cmd.opcode != 140 {
            return Err(AudioError::InvalidArgs(format!(
                "expected opcode 140, got {}",
                cmd.opcode
            )));
        }
        self.sync_master_volumes(world)?;
        if let Some(spec) = parse_140_spec(cmd, world, ctx, self.zero_is_default)? {
            self.apply_spec(spec, false)?;
        }
        Ok(())
    }

    /// Plays a movement-route SE (SysDB type 3, `se_group = 1`, zero delay) per `native_audio.rs`.
    pub fn play_route_se(&mut self, world: &WorldState, row: i32) -> Result<(), AudioError> {
        self.play_db_se(world, row, 1)
    }

    /// Plays a built-in UI/system SE from `SysDB` type 3 (e.g. `102` Choice confirm/move/cancel
    /// from `Sys[17..=19]`, `se_group = 0`, zero delay). Negative or out-of-range rows are silent no-ops.
    pub fn play_system_se(&mut self, world: &WorldState, row: i32) -> Result<(), AudioError> {
        self.play_db_se(world, row, 0)
    }

    fn play_db_se(&mut self, world: &WorldState, row: i32, group: i32) -> Result<(), AudioError> {
        self.sync_master_volumes(world)?;
        if row < 0 {
            return Ok(());
        }
        let spec = match lookup_db_audio_spec(
            &world.databases,
            DbAudioQuery {
                bus: AudioBus::Se,
                row,
                duration: 0,
                group,
                seek_ms: 0,
                pan: 0,
                zero_is_default: self.zero_is_default,
            },
        ) {
            Ok(spec) => spec,
            Err(AudioError::World(
                WorldError::MissingCell(_)
                | WorldError::MissingType { .. }
                | WorldError::MissingBank(_),
            )) => return Ok(()),
            Err(err) => return Err(err),
        };
        self.apply_spec(spec, false)
    }

    /// Applies automatic map BGM/BGS settings from `SysDB` type 0 (`9FE550`) for `map_id`.
    pub fn apply_map_audio(&mut self, world: &WorldState, map_id: u32) -> Result<(), AudioError> {
        self.sync_master_volumes(world)?;
        let requests = resolve_map_audio(&world.databases, map_id)?;
        for req in requests {
            let spec = if req.row == -1 {
                stop_spec(req.bus, MAP_AUDIO_OUTGOING_FADE, 0, 0, 0, 0)
            } else if req.row == -3 {
                let path = req.path.unwrap_or_default();
                if path.is_empty() {
                    stop_spec(req.bus, MAP_AUDIO_OUTGOING_FADE, 0, 0, 0, 0)
                } else {
                    AudioSpec {
                        bus: req.bus,
                        row: -2,
                        path: Some(path),
                        volume: 100,
                        duration: MAP_AUDIO_OUTGOING_FADE,
                        group: 0,
                        action: 0,
                        seek_ms: 0,
                        pan: 0,
                        pitch: 100,
                        loop_start_ms: 0,
                    }
                }
            } else {
                lookup_db_audio_spec(
                    &world.databases,
                    DbAudioQuery {
                        bus: req.bus,
                        row: req.row,
                        duration: MAP_AUDIO_OUTGOING_FADE,
                        group: 0,
                        seek_ms: 0,
                        pan: 0,
                        zero_is_default: self.zero_is_default,
                    },
                )?
            };
            self.apply_spec(spec, true)?;
        }
        Ok(())
    }

    /// Applies an already-decoded [`AudioSpec`].
    ///
    /// When `map_audio_mode` is `true` (`9FE550`), outgoing voices fade out over `spec.duration`
    /// (5 ticks) while incoming tracks start with `AudioFade::immediate_step` (`total=1, remaining=0`).
    pub fn apply_spec(&mut self, spec: AudioSpec, map_audio_mode: bool) -> Result<(), AudioError> {
        // Action 1 = preload, 2 = release, 3 = release all preloaded audio
        match spec.action {
            1 => {
                if let Some(path) = spec.path {
                    self.preloaded_paths.insert(path.clone());
                    self.pending_commands.push(AudioCommand::Preload { path });
                }
                return Ok(());
            }
            2 => {
                if let Some(path) = spec.path {
                    self.preloaded_paths.remove(&path);
                    self.pending_commands.push(AudioCommand::Release { path });
                }
                return Ok(());
            }
            3 => {
                for path in std::mem::take(&mut self.preloaded_paths) {
                    self.pending_commands.push(AudioCommand::Release { path });
                }
                return Ok(());
            }
            0 => {}
            other => {
                return Err(AudioError::Unsupported(format!(
                    "unsupported 140 action {other}"
                )));
            }
        }

        match spec.bus {
            AudioBus::Bgm => self.apply_bgm(spec, map_audio_mode),
            AudioBus::Bgs => self.apply_bgs(spec, map_audio_mode),
            AudioBus::Se => self.apply_se(spec),
        }
    }

    fn apply_bgm(&mut self, spec: AudioSpec, map_audio_mode: bool) -> Result<(), AudioError> {
        let master = self.master_bgm;
        let next_id = self.alloc_voice_id();
        let mut used_id = false;
        let cmds = &mut self.pending_commands;
        Self::apply_background_slot(
            &mut self.bgm,
            spec,
            master,
            map_audio_mode,
            || {
                used_id = true;
                next_id
            },
            cmds,
        )?;
        if !used_id {
            self.next_voice_id = self.next_voice_id.saturating_sub(1);
        }
        Ok(())
    }

    fn apply_bgs(&mut self, spec: AudioSpec, map_audio_mode: bool) -> Result<(), AudioError> {
        let master = self.master_bgs;
        if spec.path.is_none() && spec.group == -1 {
            // Stop every active BGS channel.
            let channels: Vec<i32> = self.bgs.keys().copied().collect();
            for ch in channels {
                if let Some(slot) = self.bgs.get_mut(&ch) {
                    let mut stop_req = spec.clone();
                    stop_req.group = ch;
                    Self::apply_background_slot(
                        slot,
                        stop_req,
                        master,
                        map_audio_mode,
                        || 0,
                        &mut self.pending_commands,
                    )?;
                }
            }
            self.bgs
                .retain(|_, s| s.active.is_some() || s.retiring.is_some());
            return Ok(());
        }
        let channel = spec.group;
        if !self.bgs.contains_key(&channel) && self.bgs.len() >= MAX_BGS_CHANNELS {
            return Err(AudioError::LimitExceeded(format!(
                "simultaneous BGS channel limit ({MAX_BGS_CHANNELS})"
            )));
        }
        let next_id = self.alloc_voice_id();
        let mut used_id = false;
        let slot = self
            .bgs
            .entry(channel)
            .or_insert_with(BackgroundSlot::empty);
        Self::apply_background_slot(
            slot,
            spec,
            master,
            map_audio_mode,
            || {
                used_id = true;
                next_id
            },
            &mut self.pending_commands,
        )?;
        if !used_id {
            self.next_voice_id = self.next_voice_id.saturating_sub(1);
        }
        if slot.active.is_none() && slot.retiring.is_none() {
            self.bgs.remove(&channel);
        }
        Ok(())
    }

    fn retire_active_voice(slot: &mut BackgroundSlot, duration: i32, out: &mut Vec<AudioCommand>) {
        if let Some(mut outgoing) = slot.active.take() {
            if let Some(old_retiring) = slot.retiring.take() {
                out.push(AudioCommand::StopVoice {
                    voice_id: old_retiring.voice_id,
                });
            }
            if duration == 0 {
                out.push(AudioCommand::StopVoice {
                    voice_id: outgoing.voice_id,
                });
            } else {
                outgoing.fade = AudioFade::new(outgoing.level, 0, duration);
                slot.retiring = Some(outgoing);
            }
        }
    }

    fn apply_background_slot(
        slot: &mut BackgroundSlot,
        spec: AudioSpec,
        master: i32,
        map_audio_mode: bool,
        mut alloc_id: impl FnMut() -> u64,
        out: &mut Vec<AudioCommand>,
    ) -> Result<(), AudioError> {
        // Stop request
        let Some(path) = spec.path.clone() else {
            Self::retire_active_voice(slot, spec.duration, out);
            return Ok(());
        };

        // Same active track & seek_ms == 0 -> retarget in place without restarting audio stream.
        if let Some(active) = slot.active.as_mut()
            && spec.seek_ms == 0
            && active.same_track(&spec)
        {
            active.pan_from = active.last_pan;
            active.spec.volume = spec.volume;
            active.spec.pan = spec.pan;
            active.spec.pitch = spec.pitch;
            if spec.duration == 0 || map_audio_mode {
                active.fade.retarget(spec.volume);
            } else {
                active.fade = AudioFade::new(active.level, spec.volume, spec.duration);
            }
            if active.spec.pitch != active.last_pitch {
                active.last_pitch = active.spec.pitch;
                out.push(AudioCommand::UpdateVoice {
                    voice_id: active.voice_id,
                    gain: active.last_gain,
                    pan: active.last_pan,
                    pitch: active.last_pitch,
                });
            }
            return Ok(());
        }

        // Same track sitting in `retiring` slot & seek_ms == 0 -> promote retiring voice back to active!
        if spec.seek_ms == 0
            && slot
                .retiring
                .as_ref()
                .is_some_and(|retiring| retiring.same_track(&spec))
            && let Some(mut promoted) = slot.retiring.take()
        {
            if let Some(mut outgoing) = slot.active.take() {
                if spec.duration == 0 {
                    out.push(AudioCommand::StopVoice {
                        voice_id: outgoing.voice_id,
                    });
                } else {
                    outgoing.fade = AudioFade::new(outgoing.level, 0, spec.duration);
                    slot.retiring = Some(outgoing);
                }
            }
            promoted.pan_from = promoted.last_pan;
            promoted.spec.volume = spec.volume;
            promoted.spec.pan = spec.pan;
            promoted.spec.pitch = spec.pitch;
            promoted.fade = if map_audio_mode {
                AudioFade::immediate_step(promoted.level, spec.volume)
            } else {
                AudioFade::new(promoted.level, spec.volume, spec.duration)
            };
            slot.active = Some(promoted);
            return Ok(());
        }

        // Move any existing active voice to retiring (stopping any older retiring voice first).
        Self::retire_active_voice(slot, spec.duration, out);

        // Start the fresh incoming voice.
        let voice_id = alloc_id();
        let (initial_level, fade) = if map_audio_mode {
            (
                spec.volume,
                AudioFade::immediate_step(spec.volume, spec.volume),
            )
        } else if spec.duration == 0 {
            (spec.volume, AudioFade::new(spec.volume, spec.volume, 0))
        } else {
            (0, AudioFade::new(0, spec.volume, spec.duration))
        };
        let initial_gain = output_gain(initial_level, master, spec.bus)?;
        let pan = spec.pan;
        let pitch = spec.pitch;
        out.push(AudioCommand::StartVoice {
            voice_id,
            bus: spec.bus,
            path,
            gain: initial_gain,
            pan,
            pitch,
            seek_ms: spec.seek_ms,
            loop_start_ms: spec.loop_start_ms,
            looping: true,
        });
        slot.active = Some(BackgroundVoice {
            voice_id,
            spec,
            fade,
            level: initial_level,
            master,
            pan_from: pan,
            last_gain: initial_gain,
            last_pan: pan,
            last_pitch: pitch,
            elapsed_ticks: 0,
        });
        Ok(())
    }

    fn apply_se(&mut self, spec: AudioSpec) -> Result<(), AudioError> {
        // Stop SE request
        if spec.path.is_none() {
            if spec.group == -1 {
                for voice in self.active_se.drain(..) {
                    self.pending_commands.push(AudioCommand::StopVoice {
                        voice_id: voice.voice_id,
                    });
                }
                self.delayed_se.clear();
                self.pending_commands.push(AudioCommand::StopAllSe);
            } else {
                let target_group = spec.group;
                let mut i = 0;
                while i < self.active_se.len() {
                    if self.active_se[i].group == target_group {
                        let removed = self.active_se.remove(i);
                        self.pending_commands.push(AudioCommand::StopVoice {
                            voice_id: removed.voice_id,
                        });
                    } else {
                        i += 1;
                    }
                }
                self.delayed_se.retain(|d| d.spec.group != target_group);
            }
            return Ok(());
        }

        // Delayed SE (`duration > 0`) queues until countdown reaches zero (`96D2A3`).
        if spec.duration > 0 {
            if self.delayed_se.len() >= MAX_DELAYED_SE {
                return Err(AudioError::LimitExceeded(format!(
                    "delayed SE queue limit ({MAX_DELAYED_SE})"
                )));
            }
            self.delayed_se.push(DelayedSe {
                remaining: spec.duration,
                spec,
                master: self.master_se,
            });
            return Ok(());
        }

        self.fire_se(spec, self.master_se)
    }

    fn fire_se(&mut self, spec: AudioSpec, master: i32) -> Result<(), AudioError> {
        let Some(path) = spec.path.clone() else {
            return Ok(());
        };
        // Group 0 replaces an existing voice playing the exact same path; nonzero groups stack independently.
        if spec.group == 0 {
            let mut i = 0;
            while i < self.active_se.len() {
                if self.active_se[i].group == 0 && self.active_se[i].path == path {
                    let removed = self.active_se.remove(i);
                    self.pending_commands.push(AudioCommand::StopVoice {
                        voice_id: removed.voice_id,
                    });
                } else {
                    i += 1;
                }
            }
        }
        if self.active_se.len() >= MAX_ACTIVE_SE {
            let oldest = self.active_se.remove(0);
            self.pending_commands.push(AudioCommand::StopVoice {
                voice_id: oldest.voice_id,
            });
        }
        let voice_id = self.alloc_voice_id();
        let gain = output_gain(spec.volume, master, AudioBus::Se)?;
        self.pending_commands.push(AudioCommand::StartVoice {
            voice_id,
            bus: AudioBus::Se,
            path: path.clone(),
            gain,
            pan: spec.pan,
            pitch: spec.pitch,
            seek_ms: spec.seek_ms,
            loop_start_ms: 0,
            looping: false,
        });
        self.active_se.push(ActiveSeVoice {
            voice_id,
            group: spec.group,
            path,
        });
        Ok(())
    }

    /// Advances all active/retiring fades and delayed SE timers by one 60Hz tick (`96D7A0`).
    pub fn tick(&mut self) -> Result<(), AudioError> {
        Self::tick_slot(&mut self.bgm, &mut self.pending_commands)?;
        for slot in self.bgs.values_mut() {
            Self::tick_slot(slot, &mut self.pending_commands)?;
        }
        self.bgs
            .retain(|_, s| s.active.is_some() || s.retiring.is_some());

        // Delayed SE decrements AFTER checking `remaining == 0` (matching native `96D2A3`).
        let mut ready = Vec::new();
        let mut still_waiting = Vec::with_capacity(self.delayed_se.len());
        for mut entry in self.delayed_se.drain(..) {
            if entry.remaining <= 0 {
                ready.push(entry);
            } else {
                entry.remaining -= 1;
                still_waiting.push(entry);
            }
        }
        self.delayed_se = still_waiting;
        for entry in ready {
            self.fire_se(entry.spec, entry.master)?;
        }
        Ok(())
    }

    fn tick_slot(slot: &mut BackgroundSlot, out: &mut Vec<AudioCommand>) -> Result<(), AudioError> {
        if let Some(active) = slot.active.as_mut() {
            Self::tick_voice(active, out)?;
        }
        if let Some(retiring) = slot.retiring.as_mut() {
            Self::tick_voice(retiring, out)?;
            if retiring.fade.is_done() {
                let voice_id = retiring.voice_id;
                slot.retiring = None;
                out.push(AudioCommand::StopVoice { voice_id });
            }
        }
        Ok(())
    }

    fn tick_voice(
        voice: &mut BackgroundVoice,
        out: &mut Vec<AudioCommand>,
    ) -> Result<(), AudioError> {
        voice.elapsed_ticks = voice.elapsed_ticks.saturating_add(1);
        if voice.fade.is_done() {
            return Ok(());
        }
        let pan = voice
            .fade
            .interpolate_pan(i32::from(voice.pan_from), i32::from(voice.spec.pan));
        let level = voice.fade.tick();
        voice.level = level;
        let gain = output_gain(level, voice.master, voice.spec.bus)?;
        if gain != voice.last_gain || pan != voice.last_pan || voice.spec.pitch != voice.last_pitch
        {
            voice.last_gain = gain;
            voice.last_pan = pan;
            voice.last_pitch = voice.spec.pitch;
            out.push(AudioCommand::UpdateVoice {
                voice_id: voice.voice_id,
                gain,
                pan,
                pitch: voice.last_pitch,
            });
        }
        Ok(())
    }
}
