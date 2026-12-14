//! Pure WOLF BGM/BGS/SE state machine, `duration+1` fade envelopes, retiring-slot crossfades,
//! SE group & delay queues, and SystemDB type-0 automatic map audio policy.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_audio.rs` & `native_map_audio.rs`:
//! `A18940`, `96BD80`, `96A760`, `96C3A9`, `96D2A3`, `96D33F`, `96D7A0`, `96DB00`, `9E8F08`, `9FE550`).
//! Contains zero audio-device (`cpal`) or decoder coupling; emits pure [`AudioCommand`]s.

use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::host::{AssetHost, AudioBus, AudioCommand};
use crate::world::{DatabaseBank, DatabaseValue, VarContext, WorldError, WorldState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;
use wolf_data::RawCommand;

/// Maximum simultaneous BGS channel keys (`native_audio.rs` limit).
const MAX_BGS_CHANNELS: usize = 32;
/// Maximum simultaneous queued delayed SE entries.
const MAX_DELAYED_SE: usize = 256;
/// Maximum tracked active SE voices before pruning oldest.
const MAX_ACTIVE_SE: usize = 256;
/// Automatic map transition outgoing audio fade duration (`9FE550`: 5 ticks).
const MAP_AUDIO_OUTGOING_FADE: i32 = 5;

/// Errors returned by [`AudioController`] command parsing or state updates.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AudioError {
    #[error("invalid opcode 140 arguments: {0}")]
    InvalidArgs(String),
    #[error("unsupported audio flags or source: {0}")]
    Unsupported(String),
    #[error("audio channel/queue limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("audio gain out of range: {0}")]
    GainOutOfRange(String),
    #[error("world lookup error: {0}")]
    World(#[from] WorldError),
}

/// IDA-verified `duration + 1` audio fade envelope (`96C3A9`, `96DB00..96DB30`, `9E8F08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFade {
    pub from: i32,
    pub to: i32,
    pub total: i32,
    pub remaining: i32,
}

impl AudioFade {
    /// Constructs a new fade lasting `duration + 1` ticks (`96C3A9`).
    pub const fn new(from: i32, to: i32, duration: i32) -> Self {
        let span = duration + 1;
        Self {
            from,
            to,
            total: span,
            remaining: span,
        }
    }

    /// Constructs a single-tick snap envelope (`total = 1, remaining = 0`) used by map audio (`9FE550`).
    pub const fn immediate_step(from: i32, to: i32) -> Self {
        Self {
            from,
            to,
            total: 1,
            remaining: 0,
        }
    }

    /// Evaluates the current tick volume per `96DB00..96DB30` and decrements `remaining`.
    pub fn tick(&mut self) -> i32 {
        let old = self.remaining;
        if old < 0 {
            return self.to;
        }
        let value = (i64::from(self.from) * i64::from(old) / i64::from(self.total)) as i32
            + (f64::from(self.total - old) / f64::from(self.total) * f64::from(self.to)) as i32;
        self.remaining = if old == 0 { -1 } else { old - 1 };
        value
    }

    /// Returns `true` once the fade has completed (`remaining < 0`).
    pub const fn is_done(&self) -> bool {
        self.remaining < 0
    }

    /// Retargets the destination volume while preserving `from` and active timer (`9E8F08..9E8F49`).
    pub fn retarget(&mut self, target: i32) {
        if self.remaining < 0 {
            self.total = 1;
            self.remaining = 0;
        }
        self.to = target;
    }

    /// Interpolates stereo pan alongside an active fade timer.
    pub fn interpolate_pan(&self, pan_from: i32, pan_to: i32) -> i16 {
        if self.remaining < 0 || self.total <= 0 {
            return pan_to.clamp(-255, 255) as i16;
        }
        let old = self.remaining;
        let value = (i64::from(pan_from) * i64::from(old) / i64::from(self.total)) as i32
            + (f64::from(self.total - old) / f64::from(self.total) * f64::from(pan_to)) as i32;
        value.clamp(-255, 255) as i16
    }
}

/// Converts WOLF engine volume (`0..=100`) and master volume (`0..=100`) into linear `0..=256` gain.
///
/// Preserves GamePro `96D33F..96D365` minimum SE level `1` whenever `master > 0`.
pub fn output_gain(volume: i32, master: i32, bus: AudioBus) -> Result<u16, AudioError> {
    if master < 0 {
        return Err(AudioError::GainOutOfRange(
            "negative master audio volume".into(),
        ));
    }
    let mut level = i64::from(volume.clamp(0, 100)) * i64::from(master) / 100;
    if bus == AudioBus::Se && master > 0 {
        level = level.max(1);
    }
    let gain = level * 256 / 100;
    if !(0..=256).contains(&gain) {
        return Err(AudioError::GainOutOfRange(format!(
            "computed gain {gain} exceeds 0..=256 (volume={volume}, master={master})"
        )));
    }
    Ok(gain as u16)
}

/// Decoded WOLF opcode `140` / map-audio / route-SE request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSpec {
    pub bus: AudioBus,
    /// SysDB row index (`>= 0`), `-1` for stop, or `-2` for direct file path.
    pub row: i32,
    pub path: Option<String>,
    pub volume: i32,
    pub duration: i32,
    /// SE group (`0` = replace same path, `> 0` = independent group, `-1` = all) or BGS channel.
    pub group: i32,
    /// `0` = play/stop, `1` = preload, `2` = release.
    pub action: u8,
    pub seek_ms: u32,
    pub pan: i16,
    pub pitch: u32,
    pub loop_start_ms: u32,
}

/// Map automatic BGM/BGS request decoded from SystemDB type 0 (`9FE550`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapAudioRequest {
    pub bus: AudioBus,
    /// `-1` = stop, `-3` = explicit file in `path`, `>= 0` = SysDB row.
    pub row: i32,
    pub path: Option<String>,
}

/// Reads automatic map BGM/BGS settings from `SysDB` type 0 (`9FE550`).
///
/// Fields `1`/`2` store BGM/BGS row selectors (`-2` keep, `-1` stop, `-3` explicit file in
/// fields `5`/`6`, `>= 0` database row).
pub fn resolve_map_audio(
    databases: &DatabaseBank,
    map_id: u32,
) -> Result<Vec<MapAudioRequest>, AudioError> {
    let row = map_id as usize;
    let mut requests = Vec::with_capacity(2);
    for (idx, bus) in [(0usize, AudioBus::Bgm), (1usize, AudioBus::Bgs)] {
        let selector = match databases.get(DatabaseAddress {
            kind: DatabaseKind::System,
            type_id: 0,
            row,
            field: idx + 1,
        })? {
            DatabaseValue::Number(n) => n,
            DatabaseValue::Text(_) => {
                return Err(AudioError::InvalidArgs(format!(
                    "map {map_id} audio selector field {} is not numeric",
                    idx + 1
                )));
            }
        };
        if selector == -2 {
            // 9FE633 / 9FE7D0: keep active channel & fade intact.
            continue;
        }
        if selector < -3 {
            return Err(AudioError::Unsupported(format!(
                "unsupported map audio selector {selector}"
            )));
        }
        let path = if selector == -3 {
            match databases.get(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row,
                field: idx + 5,
            })? {
                DatabaseValue::Text(p) => Some(p),
                DatabaseValue::Number(_) => {
                    return Err(AudioError::InvalidArgs(format!(
                        "map {map_id} explicit audio file field {} is not text",
                        idx + 5
                    )));
                }
            }
        } else {
            None
        };
        requests.push(MapAudioRequest {
            bus,
            row: selector,
            path,
        });
    }
    Ok(requests)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BackgroundVoice {
    voice_id: u64,
    spec: AudioSpec,
    fade: AudioFade,
    level: i32,
    master: i32,
    pan_from: i16,
    last_gain: u16,
    last_pan: i16,
    last_pitch: u32,
    /// Deterministic 60Hz ticks elapsed since this voice started (for `124 0x3000 sel=3/4` ms).
    #[serde(default)]
    elapsed_ticks: u64,
}

impl BackgroundVoice {
    fn same_track(&self, other: &AudioSpec) -> bool {
        self.spec.row == other.row && self.spec.path == other.path
    }

    fn position_ms(&self) -> i32 {
        let elapsed_ms = self.elapsed_ticks.saturating_mul(1000) / 60;
        u64::from(self.spec.seek_ms)
            .saturating_add(elapsed_ms)
            .min(i32::MAX as u64) as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BackgroundSlot {
    active: Option<BackgroundVoice>,
    retiring: Option<BackgroundVoice>,
}

impl BackgroundSlot {
    const fn empty() -> Self {
        Self {
            active: None,
            retiring: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveSeVoice {
    voice_id: u64,
    group: i32,
    path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DelayedSe {
    remaining: i32,
    spec: AudioSpec,
    master: i32,
}

const fn default_true() -> bool {
    true
}

/// Pure deterministic WOLF audio controller emitting [`AudioCommand`]s with zero device coupling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioController {
    next_voice_id: u64,
    master_bgm: i32,
    master_bgs: i32,
    master_se: i32,
    bgm: BackgroundSlot,
    bgs: BTreeMap<i32, BackgroundSlot>,
    active_se: Vec<ActiveSeVoice>,
    delayed_se: Vec<DelayedSe>,
    pending_commands: Vec<AudioCommand>,
    /// Tracks paths currently preloaded via `140 action=1` so `action=3` ("Release All Preloaded
    /// Audio") can emit targeted `AudioCommand::Release` commands without changing `AudioCommand`.
    #[serde(default)]
    preloaded_paths: BTreeSet<String>,
    /// Whether `volume == 0` on non-empty audio specs maps to `100%` (`Game.dat configuration[39]`,
    /// defaulting to `true` on WOLF 2.x–3.4x when byte 39 is absent).
    #[serde(default = "default_true")]
    zero_is_default: bool,
    /// Transient cache of host-probed track durations in milliseconds (`124 0x3000 sel 5/6`).
    #[serde(skip)]
    duration_cache: BTreeMap<String, u32>,
}

impl Default for AudioController {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioController {
    pub fn new() -> Self {
        Self::with_zero_is_default(true)
    }

    pub fn with_zero_is_default(zero_is_default: bool) -> Self {
        Self {
            next_voice_id: 1,
            master_bgm: 100,
            master_bgs: 100,
            master_se: 100,
            bgm: BackgroundSlot::empty(),
            bgs: BTreeMap::new(),
            active_se: Vec::new(),
            delayed_se: Vec::new(),
            pending_commands: Vec::new(),
            preloaded_paths: BTreeSet::new(),
            zero_is_default,
            duration_cache: BTreeMap::new(),
        }
    }

    /// Updates the `Game.dat configuration[39]` `volume == 0 => 100%` policy.
    pub const fn set_zero_is_default(&mut self, zero_is_default: bool) {
        self.zero_is_default = zero_is_default;
    }

    /// Returns whether `volume == 0` on non-empty audio specs maps to `100%`.
    pub const fn zero_is_default(&self) -> bool {
        self.zero_is_default
    }

    fn alloc_voice_id(&mut self) -> u64 {
        let id = self.next_voice_id;
        self.next_voice_id = self.next_voice_id.saturating_add(1);
        id
    }

    /// Returns the cached master volume (`0..=100`) for `bus`.
    pub const fn master_volume(&self, bus: AudioBus) -> i32 {
        match bus {
            AudioBus::Bgm => self.master_bgm,
            AudioBus::Bgs => self.master_bgs,
            AudioBus::Se => self.master_se,
        }
    }

    /// Drains all queued [`AudioCommand`]s emitted since the last call.
    pub fn drain_commands(&mut self) -> Vec<AudioCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    /// Clears any queued [`AudioCommand`]s (used when capturing clean snapshots).
    pub fn clear_pending_commands(&mut self) {
        self.pending_commands.clear();
    }

    /// Synchronizes a restored [`AudioController`] with a live audio host after `220` Load:
    /// - Clears any stale `pending_commands`, unsynced `active_se`, `delayed_se`, and `retiring` slots;
    /// - Keeps `next_voice_id` strictly monotonic (`max(self, previous)`) to prevent voice ID collisions;
    /// - Emits `StopVoice` for every voice owned by `previous`, `SetMasterVolume`, and fresh
    ///   `StartVoice` commands with newly allocated voice IDs for each restored active BGM/BGS.
    pub fn emit_restore_sync_commands(&mut self, previous: &Self) {
        self.pending_commands.clear();
        self.next_voice_id = self.next_voice_id.max(previous.next_voice_id);
        self.active_se.clear();
        self.delayed_se.clear();
        self.bgm.retiring = None;
        for slot in self.bgs.values_mut() {
            slot.retiring = None;
        }
        self.bgs.retain(|_, slot| slot.active.is_some());

        let mut stop_ids = Vec::new();
        for slot in std::iter::once(&previous.bgm).chain(previous.bgs.values()) {
            if let Some(v) = &slot.active {
                stop_ids.push(v.voice_id);
            }
            if let Some(v) = &slot.retiring {
                stop_ids.push(v.voice_id);
            }
        }
        for se in &previous.active_se {
            stop_ids.push(se.voice_id);
        }
        for voice_id in stop_ids {
            self.pending_commands
                .push(AudioCommand::StopVoice { voice_id });
        }
        self.pending_commands.push(AudioCommand::SetMasterVolume {
            bgm: self.master_bgm.clamp(0, 100) as u8,
            bgs: self.master_bgs.clamp(0, 100) as u8,
            se: self.master_se.clamp(0, 100) as u8,
        });

        let mut next_id = self.next_voice_id;
        for slot in std::iter::once(&mut self.bgm).chain(self.bgs.values_mut()) {
            if let Some(v) = slot.active.as_mut()
                && let Some(path) = &v.spec.path
            {
                let fresh_id = next_id;
                next_id = next_id.saturating_add(1);
                v.voice_id = fresh_id;
                self.pending_commands.push(AudioCommand::StartVoice {
                    voice_id: fresh_id,
                    bus: v.spec.bus,
                    path: path.clone(),
                    gain: v.last_gain,
                    pan: v.last_pan,
                    pitch: v.last_pitch,
                    seek_ms: v.spec.seek_ms,
                    loop_start_ms: v.spec.loop_start_ms,
                    looping: true,
                });
            }
        }
        self.next_voice_id = next_id;
    }

    /// Peeks at queued [`AudioCommand`]s without clearing them.
    pub fn pending_commands(&self) -> &[AudioCommand] {
        &self.pending_commands
    }

    /// Returns the currently active BGM path, if any.
    pub fn active_bgm_path(&self) -> Option<&str> {
        self.bgm
            .active
            .as_ref()
            .and_then(|v| v.spec.path.as_deref())
    }

    /// Returns the currently active BGM voice ID, if any.
    pub fn active_bgm_voice_id(&self) -> Option<u64> {
        self.bgm.active.as_ref().map(|v| v.voice_id)
    }

    /// Returns the retiring BGM voice ID, if a crossfade/fade-out is in progress.
    pub fn retiring_bgm_voice_id(&self) -> Option<u64> {
        self.bgm.retiring.as_ref().map(|v| v.voice_id)
    }

    /// Returns the currently active BGS path on `channel`, if any.
    pub fn active_bgs_path(&self, channel: i32) -> Option<&str> {
        self.bgs
            .get(&channel)
            .and_then(|s| s.active.as_ref())
            .and_then(|v| v.spec.path.as_deref())
    }

    fn primary_bgs_voice(&self) -> Option<&BackgroundVoice> {
        self.bgs
            .get(&0)
            .and_then(|s| s.active.as_ref())
            .or_else(|| self.bgs.values().find_map(|s| s.active.as_ref()))
    }

    /// Returns the currently active BGM SysDB row ID (`>= 0`), or `-1` if silent or direct-file.
    pub fn active_bgm_row(&self) -> i32 {
        self.bgm
            .active
            .as_ref()
            .filter(|v| v.spec.row >= 0)
            .map_or(-1, |v| v.spec.row)
    }

    /// Returns the primary active BGS SysDB row ID (`>= 0`), or `-1` if silent or direct-file.
    pub fn active_bgs_row(&self) -> i32 {
        self.primary_bgs_voice()
            .filter(|v| v.spec.row >= 0)
            .map_or(-1, |v| v.spec.row)
    }

    /// Returns the deterministic playback position (ms) of the active BGM, or `0` if silent.
    pub fn active_bgm_position_ms(&self) -> i32 {
        self.bgm
            .active
            .as_ref()
            .map_or(0, BackgroundVoice::position_ms)
    }

    /// Returns the deterministic playback position (ms) of the primary active BGS, or `0` if silent.
    pub fn active_bgs_position_ms(&self) -> i32 {
        self.primary_bgs_voice()
            .map_or(0, BackgroundVoice::position_ms)
    }

    /// Returns the primary active BGS path (channel `0` preferred), if any.
    pub fn active_primary_bgs_path(&self) -> Option<&str> {
        self.primary_bgs_voice()
            .and_then(|v| v.spec.path.as_deref())
    }

    /// Resolves and caches total duration in milliseconds for `path` via [`AssetHost::audio_duration_ms`].
    fn resolve_duration_ms(
        &mut self,
        path: &str,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> i32 {
        if let Some(&cached) = self.duration_cache.get(path) {
            return cached as i32;
        }
        if let Some(host) = assets {
            let candidates = [
                path.to_owned(),
                path.strip_prefix("Data/")
                    .or_else(|| path.strip_prefix("data/"))
                    .unwrap_or(path)
                    .to_owned(),
            ];
            for cand in candidates {
                if cand.is_empty() {
                    continue;
                }
                if let Ok(Some(ms)) = host.audio_duration_ms(&cand) {
                    self.duration_cache.insert(path.to_owned(), ms);
                    return ms as i32;
                }
            }
        }
        0
    }

    /// Returns the total duration (ms) of the currently active BGM (`op=124 0x3000 sel 5`), or `0`.
    pub fn active_bgm_duration_ms(&mut self, assets: Option<&mut (dyn AssetHost + '_)>) -> i32 {
        let Some(path) = self.active_bgm_path().map(str::to_owned) else {
            return 0;
        };
        self.resolve_duration_ms(&path, assets)
    }

    /// Returns the total duration (ms) of the active BGS on `channel` (`Sys[99]`, `op=124 0x3000 sel 6`), or `0`.
    pub fn active_bgs_duration_ms(
        &mut self,
        channel: i32,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> i32 {
        let path = self
            .active_bgs_path(channel)
            .or_else(|| {
                (channel == 0)
                    .then(|| self.active_primary_bgs_path())
                    .flatten()
            })
            .map(str::to_owned);
        let Some(path) = path else {
            return 0;
        };
        self.resolve_duration_ms(&path, assets)
    }

    /// Returns the current active BGM stereo pan (`-255..=255`, defaulting to `0` when silent; `Sys[93]`).
    pub fn active_bgm_pan(&self) -> i32 {
        self.bgm
            .active
            .as_ref()
            .map_or(0, |v| i32::from(v.last_pan))
    }

    /// Returns the current active BGS stereo pan on `channel` (`-255..=255`, defaulting to `0`; `Sys[94]`).
    pub fn active_bgs_pan(&self, channel: i32) -> i32 {
        self.bgs
            .get(&channel)
            .and_then(|s| s.active.as_ref())
            .map_or(0, |v| i32::from(v.last_pan))
    }

    /// Returns the current active BGM track volume (`0..=100`, defaulting to `100` when silent).
    pub fn active_bgm_volume(&self) -> i32 {
        self.bgm.active.as_ref().map_or(100, |v| v.spec.volume)
    }

    /// Returns the current active BGM playback pitch/tempo (`50..=200`, defaulting to `100` when silent).
    pub fn active_bgm_pitch(&self) -> i32 {
        self.bgm
            .active
            .as_ref()
            .map_or(100, |v| v.spec.pitch as i32)
    }

    /// Returns the current active BGS track volume on `channel` (`0..=100`, defaulting to `100` when silent).
    pub fn active_bgs_volume(&self, channel: i32) -> i32 {
        self.bgs
            .get(&channel)
            .and_then(|s| s.active.as_ref())
            .map_or(100, |v| v.spec.volume)
    }

    /// Returns the current active BGS playback pitch/tempo on `channel` (`50..=200`, defaulting to `100` when silent).
    pub fn active_bgs_pitch(&self, channel: i32) -> i32 {
        self.bgs
            .get(&channel)
            .and_then(|s| s.active.as_ref())
            .map_or(100, |v| v.spec.pitch as i32)
    }

    /// Synchronizes WOLF engine-owned audio status variables into `world.systems`:
    /// `Sys[93]` (active BGM pan), `Sys[94]` (active BGS pan on channel `Sys[99]`),
    /// `Sys[95]` (active BGM volume), `Sys[96]` (active BGM pitch/tempo),
    /// `Sys[97]` (active BGS volume on channel `Sys[99]`), `Sys[98]` (active BGS pitch on channel `Sys[99]`),
    /// `SysS[33]` (active BGM file path), and `SysS[34]` (active BGS file path).
    pub fn sync_to_world(&self, world: &mut WorldState) {
        let bgs_ch = world.systems.number(99).max(0);
        world.systems.set_number(93, self.active_bgm_pan());
        world.systems.set_number(94, self.active_bgs_pan(bgs_ch));
        world.systems.set_number(95, self.active_bgm_volume());
        world.systems.set_number(96, self.active_bgm_pitch());
        world.systems.set_number(97, self.active_bgs_volume(bgs_ch));
        world.systems.set_number(98, self.active_bgs_pitch(bgs_ch));
        world.dirty_audio_sys_vars = 0;
        let _ = world
            .systems
            .set_string(33, self.active_bgm_path().unwrap_or("").to_owned());
        let bgs_path = self
            .active_bgs_path(bgs_ch)
            .or_else(|| {
                (bgs_ch == 0)
                    .then(|| self.active_primary_bgs_path())
                    .flatten()
            })
            .unwrap_or("");
        let _ = world.systems.set_string(34, bgs_path.to_owned());
    }

    /// Synchronizes master volumes (`Sys[100]=BGM`, `Sys[101]=BGS`, `Sys[102]=SE`) and
    /// script-driven live track overrides (`Sys[93]`/`Sys[95..=96]` BGM pan/vol/pitch,
    /// `Sys[94]`/`Sys[97..=98]` BGS pan/vol/pitch on channel `Sys[99]`) from `world.systems`,
    /// updating active voices immediately.
    pub fn sync_master_volumes(&mut self, world: &WorldState) -> Result<(), AudioError> {
        let bgm = world.systems.number(100).clamp(0, 100);
        let bgs = world.systems.number(101).clamp(0, 100);
        let se = world.systems.number(102).clamp(0, 100);
        if bgm != self.master_bgm || bgs != self.master_bgs || se != self.master_se {
            self.master_bgm = bgm;
            self.master_bgs = bgs;
            self.master_se = se;
            self.pending_commands.push(AudioCommand::SetMasterVolume {
                bgm: bgm as u8,
                bgs: bgs as u8,
                se: se as u8,
            });
            Self::refresh_slot_master(&mut self.bgm, bgm, &mut self.pending_commands)?;
            for slot in self.bgs.values_mut() {
                Self::refresh_slot_master(slot, bgs, &mut self.pending_commands)?;
            }
        }

        // Apply script writes to `Sys[93]` (BGM pan), `Sys[95]` (BGM vol) & `Sys[96]` (BGM pitch),
        // tracked unambiguously by `WorldState::dirty_audio_sys_vars` (set by `write_system_number`,
        // cleared by `sync_to_world`).
        let dirty = world.dirty_audio_sys_vars;
        if (dirty & 0x13) != 0
            && let Some(voice) = self.bgm.active.as_mut()
        {
            let new_vol = ((dirty & 0x01) != 0).then(|| world.systems.number(95).clamp(0, 100));
            let new_pitch =
                ((dirty & 0x02) != 0).then(|| world.systems.number(96).clamp(50, 200) as u32);
            let new_pan =
                ((dirty & 0x10) != 0).then(|| world.systems.number(93).clamp(-255, 255) as i16);
            Self::apply_live_track_params(
                voice,
                new_vol,
                new_pitch,
                new_pan,
                self.master_bgm,
                &mut self.pending_commands,
            )?;
        }

        // Apply script writes to `Sys[94]` (BGS pan), `Sys[97]` (BGS vol) & `Sys[98]` (BGS pitch)
        // on channel `Sys[99]`.
        if (dirty & 0x2C) != 0 {
            let bgs_ch = world.systems.number(99).max(0);
            if let Some(voice) = self.bgs.get_mut(&bgs_ch).and_then(|s| s.active.as_mut()) {
                let new_vol = ((dirty & 0x04) != 0).then(|| world.systems.number(97).clamp(0, 100));
                let new_pitch =
                    ((dirty & 0x08) != 0).then(|| world.systems.number(98).clamp(50, 200) as u32);
                let new_pan =
                    ((dirty & 0x20) != 0).then(|| world.systems.number(94).clamp(-255, 255) as i16);
                Self::apply_live_track_params(
                    voice,
                    new_vol,
                    new_pitch,
                    new_pan,
                    self.master_bgs,
                    &mut self.pending_commands,
                )?;
            }
        }
        Ok(())
    }

    fn apply_live_track_params(
        voice: &mut BackgroundVoice,
        new_vol: Option<i32>,
        new_pitch: Option<u32>,
        new_pan: Option<i16>,
        master: i32,
        out: &mut Vec<AudioCommand>,
    ) -> Result<(), AudioError> {
        if let Some(vol) = new_vol {
            voice.spec.volume = vol;
            voice.level = vol;
            voice.fade = AudioFade::immediate_step(vol, vol);
        }
        if let Some(pitch) = new_pitch {
            voice.spec.pitch = pitch;
        }
        if let Some(pan) = new_pan {
            voice.spec.pan = pan;
            voice.pan_from = pan;
        }
        voice.master = master;
        let gain = output_gain(voice.level, master, voice.spec.bus)?;
        let pitch = voice.spec.pitch;
        let pan = new_pan.unwrap_or(voice.last_pan);
        if gain != voice.last_gain || pitch != voice.last_pitch || pan != voice.last_pan {
            voice.last_gain = gain;
            voice.last_pitch = pitch;
            voice.last_pan = pan;
            out.push(AudioCommand::UpdateVoice {
                voice_id: voice.voice_id,
                gain,
                pan,
                pitch,
            });
        }
        Ok(())
    }

    fn refresh_slot_master(
        slot: &mut BackgroundSlot,
        master: i32,
        out: &mut Vec<AudioCommand>,
    ) -> Result<(), AudioError> {
        for voice in slot.active.iter_mut().chain(slot.retiring.iter_mut()) {
            voice.master = master;
            let gain = output_gain(voice.level, master, voice.spec.bus)?;
            if gain != voice.last_gain {
                voice.last_gain = gain;
                out.push(AudioCommand::UpdateVoice {
                    voice_id: voice.voice_id,
                    gain,
                    pan: voice.last_pan,
                    pitch: voice.last_pitch,
                });
            }
        }
        Ok(())
    }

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
        self.sync_master_volumes(world)?;
        if row < 0 {
            return Ok(());
        }
        let spec = match lookup_db_audio_spec(
            &world.databases,
            AudioBus::Se,
            row,
            0,
            1,
            0,
            0,
            self.zero_is_default,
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

    /// Plays a built-in UI/system SE from `SysDB` type 3 (e.g. `102` Choice confirm/move/cancel
    /// from `Sys[17..=19]`, `se_group = 0`, zero delay). Negative or out-of-range rows are silent no-ops.
    pub fn play_system_se(&mut self, world: &WorldState, row: i32) -> Result<(), AudioError> {
        self.sync_master_volumes(world)?;
        if row < 0 {
            return Ok(());
        }
        let spec = match lookup_db_audio_spec(
            &world.databases,
            AudioBus::Se,
            row,
            0,
            0,
            0,
            0,
            self.zero_is_default,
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
                AudioSpec {
                    bus: req.bus,
                    row: -1,
                    path: None,
                    volume: 0,
                    duration: MAP_AUDIO_OUTGOING_FADE,
                    group: 0,
                    action: 0,
                    seek_ms: 0,
                    pan: 0,
                    pitch: 100,
                    loop_start_ms: 0,
                }
            } else if req.row == -3 {
                let path = req.path.unwrap_or_default();
                if path.is_empty() {
                    AudioSpec {
                        bus: req.bus,
                        row: -1,
                        path: None,
                        volume: 0,
                        duration: MAP_AUDIO_OUTGOING_FADE,
                        group: 0,
                        action: 0,
                        seek_ms: 0,
                        pan: 0,
                        pitch: 100,
                        loop_start_ms: 0,
                    }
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
                    req.bus,
                    req.row,
                    MAP_AUDIO_OUTGOING_FADE,
                    0,
                    0,
                    0,
                    self.zero_is_default,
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
                    let mut stop_spec = spec.clone();
                    stop_spec.group = ch;
                    Self::apply_background_slot(
                        slot,
                        stop_spec,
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

    fn apply_background_slot(
        slot: &mut BackgroundSlot,
        spec: AudioSpec,
        master: i32,
        map_audio_mode: bool,
        mut alloc_id: impl FnMut() -> u64,
        out: &mut Vec<AudioCommand>,
    ) -> Result<(), AudioError> {
        // Stop request
        if spec.path.is_none() {
            if let Some(mut active) = slot.active.take() {
                if let Some(old_retiring) = slot.retiring.take() {
                    out.push(AudioCommand::StopVoice {
                        voice_id: old_retiring.voice_id,
                    });
                }
                if spec.duration == 0 {
                    out.push(AudioCommand::StopVoice {
                        voice_id: active.voice_id,
                    });
                } else {
                    active.fade = AudioFade::new(active.level, 0, spec.duration);
                    slot.retiring = Some(active);
                }
            }
            return Ok(());
        }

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
        if let Some(retiring) = slot.retiring.as_ref()
            && spec.seek_ms == 0
            && retiring.same_track(&spec)
        {
            let mut promoted = slot.retiring.take().unwrap();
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
        if let Some(mut outgoing) = slot.active.take() {
            if let Some(old_retiring) = slot.retiring.take() {
                out.push(AudioCommand::StopVoice {
                    voice_id: old_retiring.voice_id,
                });
            }
            if spec.duration == 0 {
                out.push(AudioCommand::StopVoice {
                    voice_id: outgoing.voice_id,
                });
            } else {
                outgoing.fade = AudioFade::new(outgoing.level, 0, spec.duration);
                slot.retiring = Some(outgoing);
            }
        }

        // Start the fresh incoming voice.
        let path = spec.path.clone().unwrap();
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
        out.push(AudioCommand::StartVoice {
            voice_id,
            bus: spec.bus,
            path,
            gain: initial_gain,
            pan: spec.pan,
            pitch: spec.pitch,
            seek_ms: spec.seek_ms,
            loop_start_ms: spec.loop_start_ms,
            looping: true,
        });
        slot.active = Some(BackgroundVoice {
            voice_id,
            last_pan: spec.pan,
            pan_from: spec.pan,
            last_pitch: spec.pitch,
            spec,
            fade,
            level: initial_level,
            master,
            last_gain: initial_gain,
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
                let done = slot.retiring.take().unwrap();
                out.push(AudioCommand::StopVoice {
                    voice_id: done.voice_id,
                });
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

fn parse_140_spec(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
    zero_is_default: bool,
) -> Result<Option<AudioSpec>, AudioError> {
    if cmd.args.is_empty() {
        return Err(AudioError::InvalidArgs("140 missing flags operand".into()));
    }
    let flags = cmd.args[0] as u32;
    let source = flags & 0x0f00_0000;
    let kind = ((flags >> 4) & 15) as u8;
    let action = (flags & 15) as u8;
    let bus = match kind {
        0 => AudioBus::Bgm,
        1 => AudioBus::Bgs,
        2 => AudioBus::Se,
        other => {
            return Err(AudioError::Unsupported(format!(
                "unsupported 140 audio kind {other}"
            )));
        }
    };
    if action == 3 {
        // Action 3 = Release All Preloaded Audio (takes no target/duration/path).
        return Ok(Some(AudioSpec {
            bus,
            row: -1,
            path: None,
            volume: 0,
            duration: 0,
            group: 0,
            action: 3,
            seek_ms: 0,
            pan: 0,
            pitch: 100,
            loop_start_ms: 0,
        }));
    }
    if cmd.args.len() > 9 {
        return Err(AudioError::InvalidArgs(format!(
            "140 operand count {} outside 1..=9",
            cmd.args.len()
        )));
    }
    let mut resolved = Vec::with_capacity(cmd.args.len());
    resolved.push(cmd.args[0]);
    for &arg in &cmd.args[1..] {
        resolved.push(world.resolve_operand(arg, ctx)?);
    }
    if action > 3 {
        return Err(AudioError::Unsupported(format!(
            "unsupported 140 action {action}"
        )));
    }
    let duration = resolved.get(1).copied().unwrap_or(0);
    let seek_ms = resolved.get(3).copied().unwrap_or(0);
    let pan = resolved.get(7).copied().unwrap_or(0).clamp(-255, 255) as i16;
    let group = match bus {
        AudioBus::Se => resolved.get(6).copied().unwrap_or(0),
        AudioBus::Bgs => resolved.get(8).copied().unwrap_or(0),
        AudioBus::Bgm => 0,
    };
    if !(0..=1_000_000).contains(&duration) || group < -1 {
        return Err(AudioError::InvalidArgs(format!(
            "140 invalid duration={duration} or group={group}"
        )));
    }

    let direct_row = match source {
        0 => ((flags >> 8) & 0xFFFF) as i32,
        0x0100_0000 => *resolved.get(2).ok_or_else(|| {
            AudioError::InvalidArgs("140 variable row source requires at least 3 operands".into())
        })?,
        0x0200_0000 => -2,
        // WOLF encodes stop / fade-out sound commands as signed `-1 << 8` (`0xFFFF_FFxx` /
        // `0x0FFF_FFxx`), which sign-extends into nibble `0x0F00_0000`.
        0x0f00_0000 => -1,
        other => {
            return Err(AudioError::Unsupported(format!(
                "unsupported 140 source {other:#x}"
            )));
        }
    };

    let is_stop = matches!(direct_row, -1 | 65535) && source != 0x0200_0000;
    if is_stop {
        return Ok(Some(AudioSpec {
            bus,
            row: -1,
            path: None,
            volume: 0,
            duration,
            group,
            action,
            seek_ms: seek_ms.max(0) as u32,
            pan,
            pitch: 100,
            loop_start_ms: 0,
        }));
    }

    if matches!(source, 0 | 0x0100_0000) {
        if direct_row < 0 {
            // Native WOLF treats negative variable-selected DB rows `< -1` (e.g. `-2` for unvoiced
            // dialogue lines) as a silent no-op without disturbing active voices on the bus.
            return Ok(None);
        }
        match lookup_db_audio_spec(
            &world.databases,
            bus,
            direct_row,
            duration,
            group,
            seek_ms.max(0) as u32,
            pan,
            zero_is_default,
        ) {
            Ok(mut spec) => {
                spec.action = action;
                return Ok(Some(spec));
            }
            // Out-of-range SysDB audio row degrades to a silent no-op rather than aborting the VM.
            Err(AudioError::World(
                WorldError::MissingCell(_)
                | WorldError::MissingType { .. }
                | WorldError::MissingBank(_),
            )) => return Ok(None),
            Err(err) => return Err(err),
        }
    }

    // Explicit file source (`0x0200_0000`)
    if resolved.len() < 6 {
        return Err(AudioError::InvalidArgs(
            "140 file source requires volume and pitch args".into(),
        ));
    }
    let raw_path = cmd
        .strings
        .first()
        .ok_or_else(|| AudioError::InvalidArgs("140 file source missing path string".into()))?
        .as_str();
    let expanded_path = world.expand_text(raw_path, ctx)?;
    if expanded_path.is_empty() {
        return Ok(Some(AudioSpec {
            bus,
            row: -1,
            path: None,
            volume: 0,
            duration,
            group,
            action,
            seek_ms: seek_ms.max(0) as u32,
            pan,
            pitch: 100,
            loop_start_ms: 0,
        }));
    }
    let mut volume = resolved[4];
    if zero_is_default && volume == 0 {
        volume = 100;
    }
    let volume = volume.clamp(0, 100);
    let pitch = resolved[5];
    let loop_start = if bus != AudioBus::Se {
        resolved.get(6).copied().unwrap_or(0)
    } else {
        0
    };
    if pitch > 1_000_000 || loop_start < -1 {
        return Err(AudioError::InvalidArgs(format!(
            "140 invalid file metadata vol={volume} pitch={pitch} loop={loop_start}"
        )));
    }
    Ok(Some(AudioSpec {
        bus,
        row: -2,
        path: Some(expanded_path),
        volume,
        duration,
        group,
        action,
        seek_ms: seek_ms.max(0) as u32,
        pan,
        pitch: if pitch <= 0 { 100 } else { pitch as u32 },
        loop_start_ms: loop_start.max(0) as u32,
    }))
}

#[allow(clippy::too_many_arguments)]
fn lookup_db_audio_spec(
    databases: &DatabaseBank,
    bus: AudioBus,
    row: i32,
    duration: i32,
    group: i32,
    seek_ms: u32,
    pan: i16,
    zero_is_default: bool,
) -> Result<AudioSpec, AudioError> {
    let type_id = match bus {
        AudioBus::Bgm => 1,
        AudioBus::Bgs => 2,
        AudioBus::Se => 3,
    };
    let row_idx = row as usize;
    let path = match databases.get(DatabaseAddress {
        kind: DatabaseKind::System,
        type_id,
        row: row_idx,
        field: 0,
    })? {
        DatabaseValue::Text(s) => s,
        DatabaseValue::Number(_) => {
            return Err(AudioError::InvalidArgs(
                "140 audio database path is not text".into(),
            ));
        }
    };
    let read_num = |field: usize| -> Result<i32, AudioError> {
        match databases.get(DatabaseAddress {
            kind: DatabaseKind::System,
            type_id,
            row: row_idx,
            field,
        })? {
            DatabaseValue::Number(n) => Ok(n),
            DatabaseValue::Text(_) => Err(AudioError::InvalidArgs(format!(
                "140 audio database field {field} is not numeric"
            ))),
        }
    };
    let mut volume = read_num(1)?;
    let pitch = read_num(2)?;
    let loop_start = read_num(3)?;
    if zero_is_default && volume == 0 && !path.is_empty() {
        volume = 100;
    }
    // Real WOLF games sometimes author SysDB audio rows with volume > 100 (e.g. 130) and
    // pitch == 0 (default 100%); clamp volume to the DxLib 0..=100 effective ceiling.
    volume = volume.clamp(0, 100);
    if pitch > 1_000_000 || loop_start < -1 {
        return Err(AudioError::InvalidArgs(format!(
            "140 database metadata out of bounds vol={volume} pitch={pitch} loop={loop_start}"
        )));
    }
    Ok(AudioSpec {
        bus,
        row,
        path: if path.is_empty() { None } else { Some(path) },
        volume,
        duration,
        group,
        action: 0,
        seek_ms,
        pan,
        pitch: if pitch <= 0 { 100 } else { pitch as u32 },
        loop_start_ms: loop_start.max(0) as u32,
    })
}

#[cfg(test)]
mod tests;
