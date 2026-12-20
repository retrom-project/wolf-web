//! WOLF opcode `140` (Sound) decoding, SystemDB audio row resolution, and automatic map audio.

use super::{AudioError, AudioSpec, MapAudioRequest};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::host::AudioBus;
use crate::world::{DatabaseBank, DatabaseValue, VarContext, WorldError, WorldState};
use wolf_data::RawCommand;

/// Parameters for resolving a SystemDB audio row into an [`AudioSpec`].
#[derive(Debug, Clone, Copy)]
pub(super) struct DbAudioQuery {
    pub bus: AudioBus,
    pub row: i32,
    pub duration: i32,
    pub group: i32,
    pub seek_ms: u32,
    pub pan: i16,
    pub zero_is_default: bool,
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

pub(super) fn stop_spec(
    bus: AudioBus,
    duration: i32,
    group: i32,
    action: u8,
    seek_ms: u32,
    pan: i16,
) -> AudioSpec {
    AudioSpec {
        bus,
        row: -1,
        path: None,
        volume: 0,
        duration,
        group,
        action,
        seek_ms,
        pan,
        pitch: 100,
        loop_start_ms: 0,
    }
}

pub(super) fn parse_140_spec(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
    zero_is_default: bool,
) -> Result<Option<AudioSpec>, AudioError> {
    let Some(&raw_flags) = cmd.args.first() else {
        return Err(AudioError::InvalidArgs("140 missing flags operand".into()));
    };
    let flags = raw_flags as u32;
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
        return Ok(Some(stop_spec(bus, 0, 0, 3, 0, 0)));
    }
    if cmd.args.len() > 9 {
        return Err(AudioError::InvalidArgs(format!(
            "140 operand count {} outside 1..=9",
            cmd.args.len()
        )));
    }
    let mut resolved = Vec::with_capacity(cmd.args.len());
    resolved.push(raw_flags);
    for &arg in &cmd.args[1..] {
        resolved.push(world.resolve_operand(arg, ctx)?);
    }
    if action > 3 {
        return Err(AudioError::Unsupported(format!(
            "unsupported 140 action {action}"
        )));
    }
    let duration = resolved.get(1).copied().unwrap_or(0);
    let seek_ms = resolved.get(3).copied().unwrap_or(0).max(0) as u32;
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
        return Ok(Some(stop_spec(bus, duration, group, action, seek_ms, pan)));
    }

    if matches!(source, 0 | 0x0100_0000) {
        if direct_row < 0 {
            // Native WOLF treats negative variable-selected DB rows `< -1` (e.g. `-2` for unvoiced
            // dialogue lines) as a silent no-op without disturbing active voices on the bus.
            return Ok(None);
        }
        return match lookup_db_audio_spec(
            &world.databases,
            DbAudioQuery {
                bus,
                row: direct_row,
                duration,
                group,
                seek_ms,
                pan,
                zero_is_default,
            },
        ) {
            Ok(mut spec) => {
                spec.action = action;
                Ok(Some(spec))
            }
            // Out-of-range SysDB audio row degrades to a silent no-op rather than aborting the VM.
            Err(AudioError::World(
                WorldError::MissingCell(_)
                | WorldError::MissingType { .. }
                | WorldError::MissingBank(_),
            )) => Ok(None),
            Err(err) => Err(err),
        };
    }

    let common = FileAudioCommon {
        bus,
        duration,
        group,
        action,
        seek_ms,
        pan,
        zero_is_default,
    };
    parse_140_file_spec(cmd, world, ctx, &resolved, common).map(Some)
}

#[derive(Debug, Clone, Copy)]
struct FileAudioCommon {
    bus: AudioBus,
    duration: i32,
    group: i32,
    action: u8,
    seek_ms: u32,
    pan: i16,
    zero_is_default: bool,
}

fn parse_140_file_spec(
    cmd: &RawCommand,
    world: &WorldState,
    ctx: VarContext,
    resolved: &[i32],
    common: FileAudioCommon,
) -> Result<AudioSpec, AudioError> {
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
        return Ok(stop_spec(
            common.bus,
            common.duration,
            common.group,
            common.action,
            common.seek_ms,
            common.pan,
        ));
    }
    let mut volume = resolved[4];
    if common.zero_is_default && volume == 0 {
        volume = 100;
    }
    let volume = volume.clamp(0, 100);
    let pitch = resolved[5];
    let loop_start = if common.bus != AudioBus::Se {
        resolved.get(6).copied().unwrap_or(0)
    } else {
        0
    };
    if pitch > 1_000_000 || loop_start < -1 {
        return Err(AudioError::InvalidArgs(format!(
            "140 invalid file metadata vol={volume} pitch={pitch} loop={loop_start}"
        )));
    }
    Ok(AudioSpec {
        bus: common.bus,
        row: -2,
        path: Some(expanded_path),
        volume,
        duration: common.duration,
        group: common.group,
        action: common.action,
        seek_ms: common.seek_ms,
        pan: common.pan,
        pitch: if pitch <= 0 {
            100
        } else {
            (pitch as u32).clamp(50, 200)
        },
        loop_start_ms: loop_start.max(0) as u32,
    })
}

pub(super) fn lookup_db_audio_spec(
    databases: &DatabaseBank,
    query: DbAudioQuery,
) -> Result<AudioSpec, AudioError> {
    let type_id = match query.bus {
        AudioBus::Bgm => 1,
        AudioBus::Bgs => 2,
        AudioBus::Se => 3,
    };
    let row_idx = query.row as usize;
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
    if query.zero_is_default && volume == 0 && !path.is_empty() {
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
        bus: query.bus,
        row: query.row,
        path: if path.is_empty() { None } else { Some(path) },
        volume,
        duration: query.duration,
        group: query.group,
        action: 0,
        seek_ms: query.seek_ms,
        pan: query.pan,
        pitch: if pitch <= 0 {
            100
        } else {
            (pitch as u32).clamp(50, 200)
        },
        loop_start_ms: loop_start.max(0) as u32,
    })
}
