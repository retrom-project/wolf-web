//! Read-only, strictly on-demand runtime telemetry and privacy-safe game binary metadata
//! snapshot for the Diagnostics HUD and sanitized diagnostic report export.
//!
//! Zero per-frame allocation or serialization occurs unless explicitly queried via
//! [`WebHostBridge::telemetry_snapshot`]. Every exported string field is constructed from a
//! fixed enum/allowlist (never free-form diagnostic messages, filesystem paths, URLs, save
//! variable strings, or player text input).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use wolf_core::host::{Diagnostic, DiagnosticSeverity};
use wolf_core::stuck::StuckDetectorSummary;
use wolf_core::vm::{CompatDegradeCounts, classify_diagnostic_risk};
use wolf_vfs::{ArchiveProfile, WolfVersionHint, WolfVersionInfo};

use super::{WOLF_HOST_ABI, WebHostBridge};

/// Maximum deduplicated recent diagnostics included in a telemetry snapshot.
pub const MAX_RECENT_TELEMETRY_DIAGNOSTICS: usize = 20;
/// Maximum accepted ASCII character length for a structured diagnostic code.
const MAX_DIAGNOSTIC_CODE_LEN: usize = 64;

/// GPU ordinary texture cache usage and eviction counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextureCacheTelemetry {
    pub used_bytes: usize,
    pub budget_bytes: usize,
    pub resident_entries: usize,
    pub hits: u64,
    pub eviction_count: u64,
}

/// Dynamic small-texture shelf atlas usage and utilization ratio (`0.0..=1.0`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextureAtlasTelemetry {
    pub enabled: bool,
    pub active_pages: usize,
    pub max_pages: usize,
    pub resident_bytes: usize,
    pub packed_entries: usize,
    pub utilization: f64,
}

/// GPU-baked conversion filter cache usage and hit/miss counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BakedFilterCacheTelemetry {
    pub used_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
    pub evictions: u64,
}

/// Allowlisted, privacy-safe summary of one deduplicated runtime diagnostic (zero free text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SanitizedDiagnosticEntry {
    pub code: String,
    pub severity: String,
    pub risk: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opcode: Option<u32>,
    pub count: u32,
}

/// Graded Compat-mode degradation totals and bounded recent deduplicated diagnostic metadata.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatTelemetry {
    pub cosmetic: u64,
    pub asset_missing: u64,
    pub logic_hazard: u64,
    pub recent: Vec<SanitizedDiagnosticEntry>,
}

/// Strictly binary/structural game metadata derived from mounted archive & `Game.dat` headers.
///
/// Intentionally omits free-form titles, host paths, filenames, and encryption keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_header_version: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_version: Option<i16>,
    pub wolf_generation: String,
    pub is_utf8: bool,
    pub had_guidelines_notice: bool,
    pub archive_format: String,
    pub encryption_profiles: Vec<String>,
    pub archive_count: usize,
    pub has_wolfx_files: bool,
    pub inferred_encoding: String,
}

/// Complete on-demand, privacy-safe runtime telemetry snapshot exported to the browser worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeTelemetrySnapshot {
    pub wolf_web_version: String,
    pub abi: String,
    pub backend: String,
    pub device_recovery_count: u32,
    pub frames: u64,
    pub target_fps: u32,
    pub viewport: [u32; 2],
    pub render_scale: u32,
    pub texture_cache: TextureCacheTelemetry,
    pub texture_atlas: TextureAtlasTelemetry,
    pub baked_filter_cache: BakedFilterCacheTelemetry,
    pub soundfont_status: String,
    pub compat: CompatTelemetry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck_detector: Option<StuckDetectorSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_metadata: Option<GameMetadataTelemetry>,
}

fn sanitize_diagnostic_code(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 2
        || bytes.len() > MAX_DIAGNOSTIC_CODE_LEN
        || !bytes[0].is_ascii_uppercase()
        || !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
    {
        return "UNKNOWN_CODE".to_owned();
    }
    trimmed.to_owned()
}

fn extract_opcode_from_message(message: &str) -> Option<u32> {
    let rest = message.strip_prefix("op=")?;
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let after = rest.as_bytes().get(digits_len).copied();
    if !matches!(after, None | Some(b':' | b' ')) {
        return None;
    }
    rest[..digits_len].parse::<u32>().ok()
}

fn severity_label(severity: DiagnosticSeverity) -> &'static str {
    match severity {
        DiagnosticSeverity::Warning => "warning",
        DiagnosticSeverity::Error => "error",
    }
}

fn dedup_recent_diagnostics(diagnostics: &VecDeque<Diagnostic>) -> Vec<SanitizedDiagnosticEntry> {
    let mut deduped: Vec<SanitizedDiagnosticEntry> = Vec::new();
    for diag in diagnostics {
        let code = sanitize_diagnostic_code(&diag.code);
        let severity = severity_label(diag.severity);
        let risk = classify_diagnostic_risk(&code).as_str();
        let opcode = extract_opcode_from_message(&diag.message);
        let add = diag.count.max(1);
        if let Some(pos) = deduped
            .iter()
            .position(|e| e.code == code && e.severity == severity && e.opcode == opcode)
        {
            let mut entry = deduped.remove(pos);
            entry.count = entry.count.saturating_add(add);
            deduped.push(entry);
        } else {
            deduped.push(SanitizedDiagnosticEntry {
                code,
                severity: severity.to_owned(),
                risk: risk.to_owned(),
                opcode,
                count: add,
            });
        }
    }
    if deduped.len() > MAX_RECENT_TELEMETRY_DIAGNOSTICS {
        let keep_from = deduped.len() - MAX_RECENT_TELEMETRY_DIAGNOSTICS;
        deduped.drain(..keep_from);
    }
    deduped
}

const fn wolf_version_hint_label(hint: WolfVersionHint) -> &'static str {
    match hint {
        WolfVersionHint::V2_01 => "v2.01",
        WolfVersionHint::V2_10 => "v2.10",
        WolfVersionHint::V2_20 => "v2.20",
        WolfVersionHint::V2_225 => "v2.225",
        WolfVersionHint::V3_00 => "v3.00",
        WolfVersionHint::V3_14 => "v3.14",
        WolfVersionHint::V3_31 => "v3.31",
        WolfVersionHint::V3_50 => "v3.50",
        WolfVersionHint::Pro => "pro",
        WolfVersionHint::ChaCha20 => "chacha20",
        WolfVersionHint::Unencrypted => "unencrypted",
        WolfVersionHint::Loose => "loose",
        WolfVersionHint::Unknown => "unknown",
    }
}

const fn archive_profile_label(profile: &ArchiveProfile) -> &'static str {
    match profile {
        ArchiveProfile::DxaV5 { .. } => "dxa_v5",
        ArchiveProfile::DxaV6 { .. } => "dxa_v6",
        ArchiveProfile::DxaV8Key7 { .. } => "dxa_v8_key7",
        ArchiveProfile::DxaV8WolfCrypt {
            crypt_version,
            pro_protected,
        } => {
            if *pro_protected || *crypt_version >= 1000 {
                "dxa_v8_pro"
            } else {
                "dxa_v8_wolfcrypt"
            }
        }
        ArchiveProfile::DxaV8ChaCha20 { .. } => "dxa_v8_chacha20",
        ArchiveProfile::DxaV8Plain => "dxa_v8_plain",
    }
}

fn build_game_metadata(
    version: Option<&WolfVersionInfo>,
    engine: Option<&wolf_core::engine::WolfEngine>,
) -> Option<GameMetadataTelemetry> {
    if version.is_none() && engine.is_none() {
        return None;
    }
    let (wolf_generation, archive_format, encryption_profiles, archive_count, has_wolfx_files) =
        if let Some(info) = version {
            let format = if info.archive_count == 0 {
                "loose"
            } else if info.is_split_archive {
                "split_dxa"
            } else {
                "single_dxa"
            };
            let mut profiles: Vec<String> = Vec::new();
            for prof in &info.profiles {
                let label = archive_profile_label(prof);
                if !profiles.iter().any(|p| p == label) {
                    profiles.push(label.to_owned());
                }
            }
            (
                wolf_version_hint_label(info.primary_hint).to_owned(),
                format.to_owned(),
                profiles,
                info.archive_count,
                info.has_wolfx_files,
            )
        } else {
            (
                "unknown".to_owned(),
                "unknown".to_owned(),
                Vec::new(),
                0,
                false,
            )
        };

    let (
        binary_header_version,
        behavior_version,
        is_utf8,
        had_guidelines_notice,
        inferred_encoding,
    ) = if let Some(eng) = engine {
        (
            eng.game_config.native_version_word(),
            eng.game_config.behavior_version_word(),
            eng.game_config.is_utf8,
            eng.game_config.had_guidelines_notice,
            eng.inferred_encoding().as_str().to_owned(),
        )
    } else {
        (None, None, false, false, "auto".to_owned())
    };

    Some(GameMetadataTelemetry {
        binary_header_version,
        behavior_version,
        wolf_generation,
        is_utf8,
        had_guidelines_notice,
        archive_format,
        encryption_profiles,
        archive_count,
        has_wolfx_files,
        inferred_encoding,
    })
}

impl WebHostBridge {
    /// Captures a read-only, privacy-sanitized runtime telemetry and game binary metadata snapshot
    /// on demand (zero cost when uncalled).
    pub fn telemetry_snapshot(&self) -> RuntimeTelemetrySnapshot {
        let texture_cache =
            self.renderer
                .texture_cache_stats()
                .map_or_else(TextureCacheTelemetry::default, |s| TextureCacheTelemetry {
                    used_bytes: s.resident_bytes,
                    budget_bytes: s.max_bytes,
                    resident_entries: s.resident_entries,
                    hits: s.hits,
                    eviction_count: s.evictions,
                });
        let texture_atlas =
            self.renderer
                .atlas_stats()
                .map_or_else(TextureAtlasTelemetry::default, |s| TextureAtlasTelemetry {
                    enabled: s.enabled,
                    active_pages: s.allocated_pages,
                    max_pages: s.max_pages,
                    resident_bytes: s.resident_bytes,
                    packed_entries: s.packed_entries,
                    utilization: s.utilization(),
                });
        let baked_filter_cache = self.renderer.baked_filter_telemetry().map_or_else(
            BakedFilterCacheTelemetry::default,
            |(used_bytes, stats)| {
                let lookups = stats.hits.saturating_add(stats.misses);
                let hit_rate = if lookups == 0 {
                    0.0
                } else {
                    (stats.hits as f64 / lookups as f64).clamp(0.0, 1.0)
                };
                BakedFilterCacheTelemetry {
                    used_bytes,
                    hits: stats.hits,
                    misses: stats.misses,
                    hit_rate,
                    evictions: stats.evictions,
                }
            },
        );

        let mut diag_counts = CompatDegradeCounts::default();
        for diag in &self.diagnostics {
            let risk = classify_diagnostic_risk(&diag.code);
            diag_counts.record_n(risk, u64::from(diag.count.max(1)));
        }
        let vm_counts = self.engine.as_ref().map_or_else(
            CompatDegradeCounts::default,
            wolf_core::engine::WolfEngine::compat_degrade_counts,
        );
        let compat = CompatTelemetry {
            cosmetic: diag_counts.cosmetic.max(vm_counts.cosmetic),
            asset_missing: diag_counts.asset_missing.max(vm_counts.asset_missing),
            logic_hazard: diag_counts.logic_hazard.max(vm_counts.logic_hazard),
            recent: dedup_recent_diagnostics(&self.diagnostics),
        };

        RuntimeTelemetrySnapshot {
            wolf_web_version: env!("CARGO_PKG_VERSION").to_owned(),
            abi: WOLF_HOST_ABI.to_owned(),
            backend: self.renderer.backend_kind().display_name().to_owned(),
            device_recovery_count: self.device_recovery_count,
            frames: self.frames,
            target_fps: self.target_fps(),
            viewport: self.viewport,
            render_scale: self.render_scale,
            texture_cache,
            texture_atlas,
            baked_filter_cache,
            soundfont_status: if self.soundfont_loaded {
                "loaded".to_owned()
            } else {
                "none".to_owned()
            },
            compat,
            stuck_detector: self
                .engine
                .as_ref()
                .map(wolf_core::engine::WolfEngine::stuck_detector_summary),
            game_metadata: build_game_metadata(self.mount_version.as_ref(), self.engine.as_ref()),
        }
    }
}

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod tests;
