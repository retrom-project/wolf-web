//! Structured Compat-mode error classification for non-fatal VM opcode degradation (`#104`).
//!
//! Native WOLF RPG Editor (`Game.exe` / Browser Woditor) tolerates malformed command arguments,
//! out-of-range camera/transfer/picture parameters, and missing runtime resources by skipping
//! the offending command instead of aborting the entire game session. In [`ExecutionMode::Compat`],
//! [`classify_compat_opcode_error`] maps recoverable opcode errors into structured warning
//! diagnostics while keeping [`ExecutionMode::Strict`] and engine safety caps fatal.

use super::VmError;
use crate::audio::AudioError;
use crate::picture::PictureError;
use crate::save::SaveError;
use crate::scene::SceneError;

/// Classifies an opcode-level [`VmError`] for [`crate::host::ExecutionMode::Compat`] degradation.
///
/// Returns `Some((diagnostic_code, message))` for recoverable script/content errors so the VM
/// emits a deduplicated warning diagnostic and advances past the offending instruction.
/// Returns `None` for hard VM safety caps (`CallDepthExceeded`, `LoopDepthExceeded`,
/// `FiberLimitExceeded`) that must always abort runaway execution.
pub(super) fn classify_compat_opcode_error(opcode: u32, err: &VmError) -> Option<(String, String)> {
    match err {
        VmError::CallDepthExceeded(_)
        | VmError::LoopDepthExceeded(_)
        | VmError::FiberLimitExceeded(_) => None,
        VmError::StrictFault { code, message, .. } => Some((code.clone(), message.clone())),
        VmError::MissingProgram(prog) => Some((
            "MISSING_PROGRAM".to_owned(),
            format!("op={opcode}: target program {prog:?} not found"),
        )),
        VmError::MissingCommonEvent(target) => Some((
            "MISSING_COMMON_EVENT".to_owned(),
            format!("op={opcode}: target common event {target:?} not found"),
        )),
        VmError::Picture(perr) => {
            let code = match perr {
                PictureError::InvalidArgs(_) => "INVALID_PICTURE_ARGS",
                PictureError::Unsupported(_) => "UNSUPPORTED_PICTURE_COMMAND",
                PictureError::LimitExceeded(_) => "PICTURE_LIMIT_EXCEEDED",
                PictureError::Overflow(_) => "PICTURE_OVERFLOW",
                PictureError::InvalidState(_) => "INVALID_PICTURE_STATE",
                PictureError::AssetLookup(_) => "MISSING_PICTURE_ASSET",
            };
            Some((code.to_owned(), format!("op={opcode}: {perr}")))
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
            Some((code.to_owned(), format!("op={opcode}: {serr}")))
        }
        VmError::Audio(aerr) => {
            let code = match aerr {
                AudioError::Unsupported(_) => "UNSUPPORTED_AUDIO_COMMAND",
                AudioError::InvalidArgs(_) => "INVALID_140_ARGS",
                AudioError::LimitExceeded(_) => "AUDIO_LIMIT_EXCEEDED",
                _ => "AUDIO_COMPAT_DEGRADED",
            };
            Some((code.to_owned(), format!("op={opcode}: {aerr}")))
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
            Some((code.to_owned(), format!("op={opcode}: {serr}")))
        }
        VmError::RichText(rerr) => Some((
            "RICH_TEXT_COMPAT_DEGRADED".to_owned(),
            format!("op={opcode}: {rerr}"),
        )),
        VmError::World(werr) => Some((
            "WORLD_COMPAT_DEGRADED".to_owned(),
            format!("op={opcode}: {werr}"),
        )),
        VmError::Arithmetic(aerr) => Some((
            "ARITHMETIC_COMPAT_DEGRADED".to_owned(),
            format!("op={opcode}: {aerr}"),
        )),
    }
}
