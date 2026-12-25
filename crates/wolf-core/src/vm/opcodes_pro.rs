//! WOLF Pro extended opcode `1000` (`GamePro.exe` `sub_6F4020`: screenshot, mkdir, file copy,
//! file delete, freeze).

use super::step::{StepContext, StepFrame};
use super::{Vm, VmError};
use crate::host::{
    Diagnostic, DiagnosticSeverity, HapticCommand, ProScreenshotFormat, ProScreenshotRequest,
    push_diagnostic_dedup,
};
use crate::save::SaveError;

/// Maximum virtual screenshot saves queued within a single 60Hz tick (`op=1000 sub=0/4`).
const MAX_PRO_SCREENSHOTS_PER_TICK: usize = 4;
/// Maximum gamepad haptic commands queued within a single 60Hz tick (`op=1000 sub=9`).
const MAX_HAPTIC_COMMANDS_PER_TICK: usize = 8;

impl Vm {
    /// `1000`: WOLF Pro extended operations (`GamePro.exe` `0xa40210..0xa41b40`, `args[0]` = submode):
    /// - `0`: Capture current framebuffer as JPEG (quality 85, `0xa4029a`) to virtual [`crate::host::SaveStore`].
    /// - `1`: Virtual directory creation (`strings[0]`, recorded in `WorldState::virtual_dirs`).
    /// - `2`: Copy file (`strings[0]` -> `strings[1]`) backed by virtual [`crate::host::SaveStore`]
    ///   (with VFS read fallback for pre-bundled sources).
    /// - `3`: Delete file (`strings[0]`) from [`crate::host::SaveStore`] (rejecting `Data/` &
    ///   `BasicData/` per native `GamePro.exe` `0x6f49f2`).
    /// - `4`: Capture current framebuffer as PNG (`0xa41276`) to virtual [`crate::host::SaveStore`].
    /// - `5`: Millisecond processing-stop wait (`args[1]`, `処理停止ウェイト`), accumulated into
    ///   `pending_pro_freeze_ms` matching `dword_15340E4 = (dword + delta).max(0)`.
    /// - `9`: Gamepad vibration (`0xa41adc`: `args[1]` power `<=0` stop / `1..=1000`, `args[2]`
    ///   duration ms `>=0`), emitted as [`HapticCommand`] for Web Gamepad Haptics.
    /// - `6` (desktop exe restart) / `7..=8` (`.wolfx` archive load/unload) / `_`: desktop-only
    ///   external submodes, degraded cleanly via `OPTIONAL_EXTERNAL_OPCODE`.
    pub(super) fn exec_pro_feature_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let submode = frame.cmd.args.first().copied().unwrap_or(-1);
        match submode {
            0 => self.exec_pro_screenshot_1000(
                frame,
                step,
                ProScreenshotFormat::Jpeg { quality: 85 },
            )?,
            1 => self.exec_pro_mkdir_1000(frame, step)?,
            2 => self.exec_pro_copy_file_1000(frame, step)?,
            3 => self.exec_pro_delete_file_1000(frame, step)?,
            4 => self.exec_pro_screenshot_1000(frame, step, ProScreenshotFormat::Png)?,
            5 => {
                let raw_delta = frame.cmd.args.get(1).copied().unwrap_or(0);
                let delta_ms = step.world.resolve_operand(raw_delta, frame.ctx)?;
                self.pending_pro_freeze_ms = self
                    .pending_pro_freeze_ms
                    .saturating_add(i64::from(delta_ms))
                    .clamp(0, 60_000);
                self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            }
            9 => self.exec_pro_vibration_1000(frame, step)?,
            _ => {
                return self.handle_fault(
                    frame.fiber_idx,
                    "OPTIONAL_EXTERNAL_OPCODE",
                    format!("optional external/extension opcode 1000 (submode={submode}) skipped"),
                    format!("{:?}@{}", frame.prog_id, frame.pc),
                    step.report,
                );
            }
        }
        Ok(())
    }

    fn exec_pro_screenshot_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
        format: ProScreenshotFormat,
    ) -> Result<(), VmError> {
        let dst_raw = frame.cmd.strings.first().map_or("", |s| s.text.as_str());
        let dst_expanded = step.world.expand_text(dst_raw, frame.ctx)?;
        let candidate = if dst_expanded.trim().is_empty() {
            match format {
                ProScreenshotFormat::Jpeg { .. } => "Save/ScreenShot.jpg".to_owned(),
                ProScreenshotFormat::Png => "Save/ScreenShot.png".to_owned(),
            }
        } else {
            dst_expanded
        };
        let Some(dst_norm) = normalize_pro_file_path(&candidate) else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_INVALID_PATH",
                    format!("1000 screenshot rejected invalid path {candidate:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        if is_protected_pro_write_path(&dst_norm) {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_SCREENSHOT_PROTECTED",
                    format!("1000 screenshot rejected protected path {dst_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        }
        // Native `GamePro.exe` (`0xa4029a` / `0xa41276`) auto-creates parent directories before save.
        step.world.record_virtual_parent_dirs(&dst_norm);
        let req = ProScreenshotRequest {
            path: dst_norm,
            format,
        };
        if !self.pending_pro_screenshots.contains(&req) {
            if self.pending_pro_screenshots.len() < MAX_PRO_SCREENSHOTS_PER_TICK {
                self.pending_pro_screenshots.push(req);
            } else {
                push_diagnostic_dedup(
                    &mut step.report.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "PRO_1000_SCREENSHOT_LIMIT",
                        format!(
                            "1000 screenshot per-tick limit ({MAX_PRO_SCREENSHOTS_PER_TICK}) exceeded; dropped {:?}",
                            req.path
                        ),
                        Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                    ),
                );
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    fn exec_pro_vibration_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        // `GamePro.exe 3.735` `0xa41adc..0xa41b0f`:
        // `args[1]` = power (`<= 0` -> StopJoypadVibration(1, -1), `> 0` -> min(power, 1000));
        // `args[2]` = duration_ms (`>= 0`, StartJoypadVibration(1, power, dur_ms, -1)).
        let raw_power = frame.cmd.args.get(1).copied().unwrap_or(0);
        let raw_duration = frame.cmd.args.get(2).copied().unwrap_or(0);
        let power = step.world.resolve_operand(raw_power, frame.ctx)?;
        let duration_ms = step.world.resolve_operand(raw_duration, frame.ctx)?;
        let cmd = if power <= 0 || duration_ms <= 0 {
            HapticCommand::Stop
        } else {
            HapticCommand::Rumble {
                power: power.min(1000) as u16,
                duration_ms: (duration_ms as u32).min(60_000),
            }
        };
        if self.pending_haptic_commands.len() >= MAX_HAPTIC_COMMANDS_PER_TICK {
            self.pending_haptic_commands.remove(0);
        }
        self.pending_haptic_commands.push(cmd);
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    fn exec_pro_mkdir_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let dir_raw = frame.cmd.strings.first().map_or("", |s| s.text.as_str());
        let dir_expanded = step.world.expand_text(dir_raw, frame.ctx)?;
        let trimmed = dir_expanded.trim().trim_end_matches(['/', '\\']);
        let Some(dir_norm) = normalize_pro_file_path(trimmed) else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_INVALID_PATH",
                    format!("1000 mkdir rejected invalid path {dir_expanded:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        if is_protected_pro_delete_path(&dir_norm) || is_protected_pro_write_path(&dir_norm) {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_MKDIR_PROTECTED",
                    format!("1000 mkdir rejected protected path {dir_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        }
        step.world.record_virtual_dir(&dir_norm);
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    fn exec_pro_copy_file_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let src_raw = frame.cmd.strings.first().map_or("", |s| s.text.as_str());
        let dst_raw = frame.cmd.strings.get(1).map_or("", |s| s.text.as_str());
        let src_expanded = step.world.expand_text(src_raw, frame.ctx)?;
        let dst_expanded = step.world.expand_text(dst_raw, frame.ctx)?;
        let (Some(src_norm), Some(dst_norm)) = (
            normalize_pro_file_path(&src_expanded),
            normalize_pro_file_path(&dst_expanded),
        ) else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_INVALID_PATH",
                    format!(
                        "1000 copy rejected invalid path ({src_expanded:?} -> {dst_expanded:?})"
                    ),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        if is_protected_pro_write_path(&dst_norm) {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_COPY_PROTECTED",
                    format!("1000 copy rejected protected destination path {dst_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        }
        let Some(store) = step.subs.save_store.as_deref_mut() else {
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        let bytes = read_pro_file_bytes(
            store,
            match step.subs.assets.as_mut() {
                Some(h) => Some(&mut **h),
                None => None,
            },
            &src_norm,
        )?;
        if let Some(data) = bytes {
            if let Some(slot) = parse_pro_numbered_save_slot(&dst_norm) {
                store.write_slot(slot, &data).map_err(SaveError::Host)?;
            } else {
                store
                    .write_named(&dst_norm, &data)
                    .map_err(SaveError::Host)?;
            }
            step.world.record_virtual_parent_dirs(&dst_norm);
            if let Some(cache) = step.subs.save_read_cache.as_deref_mut() {
                cache.clear();
            }
        } else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_COPY_MISSING_SOURCE",
                    format!("1000 copy source file not found: {src_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }

    fn exec_pro_delete_file_1000(
        &mut self,
        frame: &StepFrame<'_>,
        step: &mut StepContext<'_, '_>,
    ) -> Result<(), VmError> {
        let target_raw = frame.cmd.strings.first().map_or("", |s| s.text.as_str());
        let target_expanded = step.world.expand_text(target_raw, frame.ctx)?;
        let Some(target_norm) = normalize_pro_file_path(&target_expanded) else {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_INVALID_PATH",
                    format!("1000 delete rejected invalid path {target_expanded:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        };
        if is_protected_pro_delete_path(&target_norm) {
            push_diagnostic_dedup(
                &mut step.report.diagnostics,
                Diagnostic::new(
                    DiagnosticSeverity::Warning,
                    "PRO_1000_DELETE_PROTECTED",
                    format!("1000 delete rejected protected path {target_norm:?}"),
                    Some(format!("{:?}@{}", frame.prog_id, frame.pc)),
                ),
            );
            self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
            return Ok(());
        }
        if let Some(store) = step.subs.save_store.as_deref_mut() {
            if let Some(slot) = parse_pro_numbered_save_slot(&target_norm) {
                store.delete_slot(slot).map_err(SaveError::Host)?;
            }
            store.delete_named(&target_norm).map_err(SaveError::Host)?;
            if let Some(stripped) = strip_save_prefix_ci(&target_norm) {
                store.delete_named(stripped).map_err(SaveError::Host)?;
            }
            if let Some(cache) = step.subs.save_read_cache.as_deref_mut() {
                cache.clear();
            }
        }
        self.set_frame_pc(frame.fiber_idx, frame.pc + 1);
        Ok(())
    }
}

/// Normalizes a relative path for WOLF Pro `op=1000` file operations, rejecting traversal (`..`),
/// absolute paths, drive letters (`:`), Windows `%` env expansion, and control bytes (`sub_4075E0`).
fn normalize_pro_file_path(raw: &str) -> Option<String> {
    if raw.contains('%') {
        return None;
    }
    crate::host::normalize_virtual_path(raw).ok()
}

fn is_protected_pro_write_path(normalized: &str) -> bool {
    crate::host::is_protected_write_path(normalized)
}

/// Native `GamePro.exe` `0x6f49f2` refuses deleting any path inside `Data/` (or `BasicData/`).
fn is_protected_pro_delete_path(normalized: &str) -> bool {
    let lower = normalized.to_ascii_lowercase();
    lower == "data"
        || lower.starts_with("data/")
        || lower == "basicdata"
        || lower.starts_with("basicdata/")
}

fn strip_save_prefix_ci(normalized: &str) -> Option<&str> {
    let (head, rest) = normalized.split_once('/')?;
    if head.eq_ignore_ascii_case("save") && !rest.is_empty() {
        Some(rest)
    } else {
        None
    }
}

/// Matches root numbered save slot files (`Save/SaveData01.sav` or `SaveData01.sav`, slot `>= 1`).
fn parse_pro_numbered_save_slot(normalized: &str) -> Option<u32> {
    let lower = normalized.to_ascii_lowercase();
    let filename = lower.strip_prefix("save/").unwrap_or(&lower);
    if filename.contains('/') {
        return None;
    }
    let stem = filename.strip_prefix("savedata")?.strip_suffix(".sav")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok().filter(|&slot| slot > 0)
}

fn read_pro_file_bytes(
    store: &dyn crate::host::SaveStore,
    assets: Option<&mut dyn crate::host::AssetHost>,
    normalized: &str,
) -> Result<Option<Vec<u8>>, SaveError> {
    if let Some(slot) = parse_pro_numbered_save_slot(normalized)
        && let Some(bytes) = store.read_slot(slot)?
    {
        return Ok(Some(bytes));
    }
    if let Some(bytes) = store.read_named(normalized)? {
        return Ok(Some(bytes));
    }
    if let Some(stripped) = strip_save_prefix_ci(normalized)
        && let Some(bytes) = store.read_named(stripped)?
    {
        return Ok(Some(bytes));
    }
    if !normalized.to_ascii_lowercase().starts_with("save/") {
        let prefixed = format!("Save/{normalized}");
        if let Some(bytes) = store.read_named(&prefixed)? {
            return Ok(Some(bytes));
        }
    }
    if let Some(host) = assets {
        if host.exists(normalized) {
            return Ok(Some(host.read_bytes(normalized)?));
        }
        let lower = normalized.to_ascii_lowercase();
        if !lower.starts_with("data/") {
            let data_prefixed = format!("Data/{normalized}");
            if host.exists(&data_prefixed) {
                return Ok(Some(host.read_bytes(&data_prefixed)?));
            }
        }
    }
    Ok(None)
}
