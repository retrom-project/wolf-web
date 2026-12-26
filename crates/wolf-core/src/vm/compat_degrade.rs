//! Structured Compat-mode error classification and risk grading for non-fatal VM opcode
//! degradation (`#104`).
//!
//! Native WOLF RPG Editor (`Game.exe` / Browser Woditor) tolerates malformed command arguments,
//! out-of-range camera/transfer/picture parameters, and missing runtime resources by skipping
//! the offending command instead of aborting the entire game session. In [`ExecutionMode::Compat`],
//! [`classify_compat_opcode_error`] maps recoverable opcode errors into structured warning
//! diagnostics classified by [`CompatDegradeRisk`]:
//! - [`CompatDegradeRisk::Cosmetic`]: visual/audio/formatting degradation unlikely to break progression
//! - [`CompatDegradeRisk::AssetMissing`]: missing graphic/audio/external asset lookup
//! - [`CompatDegradeRisk::LogicHazard`]: control-flow, variable/DB, scene/actor, or save degradation
//!   that could cause downstream soft-locks — surfaced directly in [`crate::stuck::StuckDetector`]'s
//!   `recent_events` ring buffer.

use super::VmError;
use crate::audio::AudioError;
use crate::host::HostError;
use crate::picture::PictureError;
use crate::save::SaveError;
use crate::scene::SceneError;
use crate::world::WorldError;
use serde::{Deserialize, Serialize};

/// Progression risk tier assigned to a Compat-mode VM degradation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompatDegradeRisk {
    /// Visual, audio, or optional external extension degradation unlikely to affect game logic.
    Cosmetic,
    /// Missing image/audio/media asset reference.
    AssetMissing,
    /// Control-flow, variable/DB, scene/transfer, or save degradation that may trigger soft-locks.
    LogicHazard,
}

impl CompatDegradeRisk {
    /// Canonical lowercase identifier for diagnostics & telemetry export.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cosmetic => "cosmetic",
            Self::AssetMissing => "assetMissing",
            Self::LogicHazard => "logicHazard",
        }
    }
}

/// Cumulative counts of Compat-mode degradations partitioned by [`CompatDegradeRisk`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatDegradeCounts {
    pub cosmetic: u64,
    pub asset_missing: u64,
    pub logic_hazard: u64,
}

impl CompatDegradeCounts {
    /// Increments the counter matching `risk` by `delta`.
    #[inline]
    pub fn record_n(&mut self, risk: CompatDegradeRisk, delta: u64) {
        match risk {
            CompatDegradeRisk::Cosmetic => self.cosmetic = self.cosmetic.saturating_add(delta),
            CompatDegradeRisk::AssetMissing => {
                self.asset_missing = self.asset_missing.saturating_add(delta);
            }
            CompatDegradeRisk::LogicHazard => {
                self.logic_hazard = self.logic_hazard.saturating_add(delta);
            }
        }
    }

    /// Increments the counter matching `risk` by `1`.
    #[inline]
    pub fn record(&mut self, risk: CompatDegradeRisk) {
        self.record_n(risk, 1);
    }
}

/// Classifies any structured runtime/host diagnostic code into a [`CompatDegradeRisk`] tier.
pub fn classify_diagnostic_risk(code: &str) -> CompatDegradeRisk {
    match code {
        "INVALID_PICTURE_ARGS"
        | "UNSUPPORTED_PICTURE_COMMAND"
        | "PICTURE_LIMIT_EXCEEDED"
        | "PICTURE_OVERFLOW"
        | "INVALID_PICTURE_STATE"
        | "UNSUPPORTED_AUDIO_COMMAND"
        | "INVALID_140_ARGS"
        | "AUDIO_LIMIT_EXCEEDED"
        | "AUDIO_COMPAT_DEGRADED"
        | "RICH_TEXT_COMPAT_DEGRADED"
        | "UNSUPPORTED_VIDEO_CODEC"
        | "VIDEO_DECODE_ERROR"
        | "WOLF_GPU_DEVICE_LOST"
        | "WOLF_GPU_DEVICE_RECOVERED"
        | "WOLF_GPU_BACKEND_FALLBACK"
        | "WOLF_GPU_UNCAPTURED_ERROR"
        | "WOLF_AUDIO_RENDER_ERROR"
        | "WOLF_SOUNDFONT_LOAD_ERROR"
        | "WOLF_HAPTIC_ERROR"
        | "WOLF_ASSET_CACHE_DEGRADED"
        | "WOLF_RENDERER_PROBE_FALLBACK"
        | "NATIVE_SAV_CDB_OVERLAY_FALLBACK"
        | "NATIVE_SAV_TILE_FLAGS_LENGTH_MISMATCH"
        | "NATIVE_SAV_TILE_BUFFER_LENGTH_MISMATCH"
        | "NATIVE_SAV_INVALID_PICTURE_SPEC"
        | "NATIVE_SAV_TEXT_PICTURE_LAYOUT_FAILED"
        | "NATIVE_SAV_UNSUPPORTED_PICTURE_TYPE" => CompatDegradeRisk::Cosmetic,
        "WOLF_VIDEO_NOT_FOUND" => CompatDegradeRisk::AssetMissing,
        other => classify_fault_risk(other),
    }
}

/// Classified Compat-mode opcode degradation entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompatDegradation {
    pub(super) code: String,
    pub(super) message: String,
    pub(super) risk: CompatDegradeRisk,
}

/// Classifies a direct [`super::Vm::handle_fault`] diagnostic code into a [`CompatDegradeRisk`].
pub(super) fn classify_fault_risk(code: &str) -> CompatDegradeRisk {
    match code {
        "OPTIONAL_EXTERNAL_OPCODE"
        | "UNSUPPORTED_290_SUBMODE"
        | "UNSUPPORTED_MAP_EFFECT_MODE"
        | "UNSUPPORTED_TRANSITION_KIND" => CompatDegradeRisk::Cosmetic,
        // Pure missing visual/audio/font/mask/inline-media assets: absence degrades presentation
        // without altering VM control flow, variables, databases, or save progression.
        "MISSING_PICTURE_ASSET"
        | "MISSING_AUDIO_ASSET"
        | "MISSING_SCENE_IMAGE"
        | "MISSING_TRANSITION_MASK"
        | "MISSING_FONT"
        | "MISSING_INLINE_ICON"
        | "MISSING_INLINE_IMAGE"
        | "NATIVE_SAV_MISSING_PICTURE_ASSET"
        | "WORLD_MISSING_MEDIA_ASSET" => CompatDegradeRisk::AssetMissing,
        // Missing script/data/persistence targets that alter control flow, table state, or file
        // expectations MUST remain `LogicHazard` so `StuckDetector` captures downstream soft-locks:
        // - `MISSING_PROGRAM` / `MISSING_COMMON_EVENT` / `MISSING_MAP_EVENT_PAGE`: skips script execution.
        // - `IMPORT_DATABASE_MISSING_CSV` / `XY_256_MISSING_CSV`: leaves DB/XY tables unpopulated.
        // - `PRO_1000_COPY_MISSING_SOURCE`: omits expected output file for downstream existence/load checks.
        // - `SAVE_SLOT_MISSING` / `MISSING_SAVE_STORE`: alters save/load progression and `Sys[24]` branches.
        // - `MISSING_TILE_BUFFER`: drops `op=242` tile/collision mutations.
        "MISSING_PROGRAM"
        | "MISSING_COMMON_EVENT"
        | "MISSING_MAP_EVENT_PAGE"
        | "IMPORT_DATABASE_MISSING_CSV"
        | "XY_256_MISSING_CSV"
        | "PRO_1000_COPY_MISSING_SOURCE"
        | "SAVE_SLOT_MISSING"
        | "MISSING_SAVE_STORE"
        | "MISSING_TILE_BUFFER" => CompatDegradeRisk::LogicHazard,
        other => classify_fallback_fault_risk(other),
    }
}

/// Conservative fallback risk for unenumerated structural, arithmetic, or opcode faults.
const fn classify_fallback_fault_risk(_code: &str) -> CompatDegradeRisk {
    CompatDegradeRisk::LogicHazard
}

/// Returns `true` when `opcode` is a pure visual/audio/font/mask presentation command whose
/// missing external file lookup (`HostError::NotFound`) degrades presentation without breaking
/// VM control flow, data tables, or file/save progression.
///
/// Data/file/CSV/script/save opcodes (`122` string file read, `130` map transfer, `220..=222`
/// save I/O, `240..=242` map chip/tileset data, `250..=252` DB CSV import, `255..=257` XY CSV
/// import, `1000` Pro file copy/delete) return `false` so missing files are graded as
/// [`CompatDegradeRisk::LogicHazard`] and surfaced to [`crate::stuck::StuckDetector`].
const fn is_pure_media_asset_opcode(opcode: u32) -> bool {
    matches!(opcode, 101 | 102 | 140 | 150 | 151 | 160..=162 | 280 | 290)
}

/// Classifies an opcode-level [`VmError`] for [`crate::host::ExecutionMode::Compat`] degradation.
///
/// Returns `Some(CompatDegradation)` for recoverable script/content errors so the VM emits a
/// deduplicated warning diagnostic, records [`CompatDegradeRisk::LogicHazard`] items into the
/// stuck-detector recent-events ring buffer, and advances past the offending instruction.
/// Returns `None` for hard VM safety caps (`CallDepthExceeded`, `LoopDepthExceeded`,
/// `FiberLimitExceeded`) that must always abort runaway execution.
pub(super) fn classify_compat_opcode_error(
    opcode: u32,
    err: &VmError,
) -> Option<CompatDegradation> {
    match err {
        VmError::CallDepthExceeded(_)
        | VmError::LoopDepthExceeded(_)
        | VmError::FiberLimitExceeded(_) => None,
        VmError::StrictFault { code, message, .. } => Some(CompatDegradation {
            code: code.clone(),
            message: message.clone(),
            risk: classify_fault_risk(code),
        }),
        VmError::MissingProgram(prog) => Some(CompatDegradation {
            code: "MISSING_PROGRAM".to_owned(),
            message: format!("op={opcode}: target program {prog:?} not found"),
            risk: CompatDegradeRisk::LogicHazard,
        }),
        VmError::MissingCommonEvent(target) => Some(CompatDegradation {
            code: "MISSING_COMMON_EVENT".to_owned(),
            message: format!("op={opcode}: target common event {target:?} not found"),
            risk: CompatDegradeRisk::LogicHazard,
        }),
        VmError::Picture(perr) => {
            let (code, risk) = match perr {
                PictureError::AssetLookup(_) => {
                    ("MISSING_PICTURE_ASSET", CompatDegradeRisk::AssetMissing)
                }
                PictureError::InvalidArgs(_) => {
                    ("INVALID_PICTURE_ARGS", CompatDegradeRisk::Cosmetic)
                }
                PictureError::Unsupported(_) => {
                    ("UNSUPPORTED_PICTURE_COMMAND", CompatDegradeRisk::Cosmetic)
                }
                PictureError::LimitExceeded(_) => {
                    ("PICTURE_LIMIT_EXCEEDED", CompatDegradeRisk::Cosmetic)
                }
                PictureError::Overflow(_) => ("PICTURE_OVERFLOW", CompatDegradeRisk::Cosmetic),
                PictureError::InvalidState(_) => {
                    ("INVALID_PICTURE_STATE", CompatDegradeRisk::Cosmetic)
                }
            };
            Some(CompatDegradation {
                code: code.to_owned(),
                message: format!("op={opcode}: {perr}"),
                risk,
            })
        }
        VmError::Scene(serr) => {
            let code = match serr {
                SceneError::InvalidCommand { .. } => "INVALID_SCENE_COMMAND",
                SceneError::UnknownActor(_) => "UNKNOWN_SCENE_ACTOR",
                SceneError::MissingTileBuffer => "MISSING_TILE_BUFFER",
                SceneError::InvalidConfig(_) => "INVALID_SCENE_CONFIG",
                SceneError::World(_) => "SCENE_WORLD_DEGRADED",
                _ => "SCENE_COMPAT_DEGRADED",
            };
            Some(CompatDegradation {
                code: code.to_owned(),
                message: format!("op={opcode}: {serr}"),
                risk: CompatDegradeRisk::LogicHazard,
            })
        }
        VmError::Audio(aerr) => {
            let code = match aerr {
                AudioError::Unsupported(_) => "UNSUPPORTED_AUDIO_COMMAND",
                AudioError::InvalidArgs(_) => "INVALID_140_ARGS",
                AudioError::LimitExceeded(_) => "AUDIO_LIMIT_EXCEEDED",
                _ => "AUDIO_COMPAT_DEGRADED",
            };
            Some(CompatDegradation {
                code: code.to_owned(),
                message: format!("op={opcode}: {aerr}"),
                risk: CompatDegradeRisk::Cosmetic,
            })
        }
        VmError::Save(serr) => {
            let code = match serr {
                SaveError::InvalidCommand { .. } => "INVALID_SAVE_COMMAND",
                SaveError::InvalidTarget(_) => "INVALID_SAVE_TARGET",
                SaveError::MissingOrForeignSlot(_) => "SAVE_SLOT_MISSING",
                SaveError::CorruptSnapshot(_) => "CORRUPT_SAVE_SNAPSHOT",
                SaveError::MissingSaveStore => "MISSING_SAVE_STORE",
                _ => "SAVE_COMPAT_DEGRADED",
            };
            Some(CompatDegradation {
                code: code.to_owned(),
                message: format!("op={opcode}: {serr}"),
                risk: CompatDegradeRisk::LogicHazard,
            })
        }
        VmError::RichText(rerr) => Some(CompatDegradation {
            code: "RICH_TEXT_COMPAT_DEGRADED".to_owned(),
            message: format!("op={opcode}: {rerr}"),
            risk: CompatDegradeRisk::Cosmetic,
        }),
        VmError::World(werr) => {
            let (code, risk) = match werr {
                WorldError::Host(HostError::NotFound(_)) if is_pure_media_asset_opcode(opcode) => {
                    ("WORLD_MISSING_MEDIA_ASSET", CompatDegradeRisk::AssetMissing)
                }
                _ => ("WORLD_COMPAT_DEGRADED", CompatDegradeRisk::LogicHazard),
            };
            Some(CompatDegradation {
                code: code.to_owned(),
                message: format!("op={opcode}: {werr}"),
                risk,
            })
        }
        VmError::Arithmetic(aerr) => Some(CompatDegradation {
            code: "ARITHMETIC_COMPAT_DEGRADED".to_owned(),
            message: format!("op={opcode}: {aerr}"),
            risk: CompatDegradeRisk::LogicHazard,
        }),
    }
}

#[cfg(test)]
mod tests;
