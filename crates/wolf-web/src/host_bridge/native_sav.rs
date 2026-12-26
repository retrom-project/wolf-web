//! PC native WOLF `.sav` export orchestration for [`WebHostBridge`].

use serde::{Deserialize, Serialize};
use wolf_core::engine::EngineError;
use wolf_core::native_sav::{
    DEFAULT_EXPORT_ENCRYPTION_MODE, DEFAULT_EXPORT_SAVE_VERSION, NativeSavExportOptions,
    NativeSavExportResult, decode_native_sav_with_encoding, decrypt_native_sav, encode_native_sav,
    export_snapshot_to_native_sav_with_metadata,
};
use wolf_core::save::EngineSnapshot;
use wolf_core::world::DatabaseBank;

use super::WebHostBridge;
use crate::error::WebHostError;
use crate::save_store::{base64_encode, normalize_save_path, slot_save_path};

/// Request parameters for exporting a PC native WOLF `.sav` binary from [`WebHostBridge`].
///
/// When both `slot` and `path` are `None`, exports the live booted engine state. When `slot` or
/// `path` is set, reads that entry from [`crate::WebSaveStore`] and converts `WLFWEB01` snapshots
/// (or returns/re-encodes existing native `.sav` files) into a PC native `.sav` binary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSavHostExportRequest {
    /// Optional numbered save slot (`0..=99`) inside `WebSaveStore` (`Save/SaveDataNN.sav`).
    #[serde(default)]
    pub slot: Option<u32>,
    /// Optional virtual save path inside `WebSaveStore` (e.g. `"save/savedata01.sav"`).
    #[serde(default)]
    pub path: Option<String>,
    /// Optional WOLF `.sav` schema version override (inferred from booted game when omitted).
    #[serde(default)]
    pub save_version: Option<u16>,
    /// Optional encryption mode override (`0..=3`; inferred from booted game when omitted).
    #[serde(default)]
    pub encryption_mode: Option<u8>,
    /// Optional UTF-8 flag override (inferred from booted game when omitted).
    #[serde(default)]
    pub is_utf8: Option<bool>,
    /// Optional `.sav` header title override.
    #[serde(default)]
    pub title: Option<String>,
}

/// Host payload for exporting a PC native WOLF `.sav` binary, carrying `midEventLossyWarning`
/// so frontends can advise using the in-game save menu (`op=220`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSavHostExport {
    /// Canonical RFC 4648 base64-encoded encrypted PC native `.sav` binary.
    pub data: String,
    /// Unencoded byte length of the encrypted `.sav` binary.
    pub byte_length: usize,
    /// `true` when exported mid-event with an active VM call stack or blocking event wait.
    pub mid_event_lossy_warning: bool,
    /// Suggested PC `.sav` filename (e.g. `"SaveData01.sav"`).
    pub filename: String,
}

/// Maps a game's `(is_utf8, Game.dat word[18] native_version_word)` to a guaranteed-loadable
/// `(save_version, encryption_mode)` pair, verified across WOLF 2.x and 3.00–3.73+ `Game.exe`
/// binaries. Conservative lower bounds are chosen where sub-minor point releases bumped `sver`
/// within the same `word[18]` (e.g., `3.641`=`155` vs `3.649`=`156`, `3.707`=`158` vs `3.726`=`160`),
/// because newer `Game.exe` builds are forward-compatible with older `sver` values while older
/// `Game.exe` builds fail on unrecognized newer `sver` fields.
pub(crate) fn infer_native_sav_version_and_mode(is_utf8: bool, ver: i16) -> (u16, u8) {
    if !is_utf8 && ver < 300 {
        return (128, 0x00);
    }
    match ver {
        v if v <= 0 => (DEFAULT_EXPORT_SAVE_VERSION, DEFAULT_EXPORT_ENCRYPTION_MODE),
        1..=314 => (138, 0x01),
        315..=316 => (139, 0x01),
        317..=330 => (140, 0x01),
        331..=334 => (144, 0x02),
        335..=349 => (146, 0x02),
        350..=359 => (147, 0x03),
        360 => (153, 0x03),
        361..=364 => (155, 0x03),
        365..=367 => (156, 0x03),
        368..=370 => (158, 0x03),
        371..=372 => (159, 0x03),
        _ => (160, 0x03),
    }
}

fn apply_native_export_overrides(
    mut opts: NativeSavExportOptions,
    req: &NativeSavHostExportRequest,
) -> Result<NativeSavExportOptions, WebHostError> {
    if let Some(ver) = req.save_version {
        if ver == 0 {
            return Err(WebHostError::InvalidConfig(
                "saveVersion must be non-zero".into(),
            ));
        }
        opts.save_version = ver;
    }
    if let Some(mode) = req.encryption_mode {
        if mode > 0x03 {
            return Err(WebHostError::InvalidConfig(format!(
                "unsupported native sav encryptionMode {mode} (expected 0..=3)"
            )));
        }
        opts.encryption_mode = mode;
    }
    if let Some(is_utf8) = req.is_utf8 {
        opts.is_utf8 = is_utf8;
    }
    if let Some(ref title) = req.title {
        opts.title = Some(title.clone());
    }
    Ok(opts)
}

fn resolve_native_export_target(
    req: &NativeSavHostExportRequest,
) -> Result<Option<(String, String)>, WebHostError> {
    if req.slot.is_some() && req.path.is_some() {
        return Err(WebHostError::InvalidConfig(
            "exportNativeSave accepts either slot or path, not both".into(),
        ));
    }
    if let Some(slot) = req.slot {
        let filename = if slot == 0 {
            "SaveData.sav".to_owned()
        } else {
            format!("SaveData{slot:02}.sav")
        };
        return Ok(Some((slot_save_path(slot), filename)));
    }
    let Some(ref raw_path) = req.path else {
        return Ok(None);
    };
    let norm = normalize_save_path(raw_path)?;
    let base = raw_path
        .trim()
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("SaveData01.sav")
        .to_owned();
    let filename = if base.to_ascii_lowercase().ends_with(".sav") {
        base
    } else {
        format!("{base}.sav")
    };
    Ok(Some((norm, filename)))
}

impl WebHostBridge {
    /// Return `true` when the booted engine currently has an active mid-event VM call stack or
    /// blocking event wait that PC native `.sav` export cannot serialize losslessly.
    pub fn has_active_mid_event_stack(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|engine| engine.create_snapshot().has_active_mid_event_stack())
    }

    /// Infer target PC native `.sav` export defaults from the booted game's encoding and version
    /// (`WOLF 2.x` -> `sver=128, mode=0x00, legacy MBCS`; `WOLF 3.x` -> exact conservative tier).
    pub fn default_native_sav_export_options(&self) -> NativeSavExportOptions {
        let mut opts = NativeSavExportOptions::default();
        let Some(engine) = self.engine.as_ref() else {
            return opts;
        };
        opts.is_utf8 = engine.world.is_utf8;
        opts.text_encoding = engine.world.text_encoding;
        let ver = engine.game_config.native_version_word().unwrap_or(0);
        let (save_version, encryption_mode) = infer_native_sav_version_and_mode(opts.is_utf8, ver);
        opts.save_version = save_version;
        opts.encryption_mode = encryption_mode;
        opts
    }

    /// Export the live booted engine snapshot as an encrypted PC native WOLF `.sav` binary with
    /// fidelity metadata (`mid_event_lossy_warning`).
    pub fn export_native_sav(
        &self,
        opts: &NativeSavExportOptions,
    ) -> Result<NativeSavExportResult, WebHostError> {
        let Some(engine) = self.engine.as_ref() else {
            return Err(WebHostError::InvalidConfig(
                "wolf engine is not booted".into(),
            ));
        };
        let snapshot = engine.create_snapshot();
        export_snapshot_to_native_sav_with_metadata(&snapshot, opts)
            .map_err(|err| WebHostError::Engine(EngineError::Save(err)))
    }

    /// Export the live booted engine snapshot as a JSON-friendly base64 PC native `.sav` payload
    /// carrying `midEventLossyWarning` metadata for frontend UI banners.
    pub fn export_native_sav_payload(
        &self,
        opts: &NativeSavExportOptions,
    ) -> Result<NativeSavHostExport, WebHostError> {
        let exported = self.export_native_sav(opts)?;
        Ok(NativeSavHostExport {
            byte_length: exported.bytes.len(),
            data: base64_encode(&exported.bytes),
            mid_event_lossy_warning: exported.mid_event_lossy_warning,
            filename: "SaveData01.sav".to_owned(),
        })
    }

    /// Export either the live booted engine state or a specific [`crate::WebSaveStore`] slot/path
    /// as a PC native WOLF `.sav` binary using engine-inferred defaults and optional overrides.
    pub fn export_native_sav_with_request(
        &self,
        req: &NativeSavHostExportRequest,
    ) -> Result<NativeSavHostExport, WebHostError> {
        let target = resolve_native_export_target(req)?;
        let default_opts = self.default_native_sav_export_options();
        let validated_opts = apply_native_export_overrides(default_opts.clone(), req)?;
        let has_override = req.save_version.is_some()
            || req.encryption_mode.is_some()
            || req.is_utf8.is_some()
            || req.title.is_some();

        let Some((norm_path, filename)) = target else {
            return self.export_native_sav_payload(&validated_opts);
        };
        let Some(raw) = self.save_store.read_file(&norm_path)? else {
            return Err(WebHostError::InvalidConfig(format!(
                "save entry not found: {norm_path}"
            )));
        };

        if decrypt_native_sav(raw).is_some() {
            let bytes = if has_override {
                let template = self
                    .engine
                    .as_ref()
                    .map_or_else(DatabaseBank::default, |e| e.world.databases.clone());
                let decoded =
                    decode_native_sav_with_encoding(raw, &template, default_opts.text_encoding)
                        .ok_or_else(|| {
                            WebHostError::InvalidConfig(format!(
                                "failed to decode native sav entry: {norm_path}"
                            ))
                        })?;
                // Seed from the source `.sav`'s own schema/encryption/encoding/header so partial
                // overrides (e.g. `{ path, title }`) never clobber untouched native metadata.
                let mut source_base = NativeSavExportOptions {
                    save_version: decoded.save_version,
                    encryption_mode: raw[8],
                    is_utf8: decoded.is_utf8,
                    text_encoding: default_opts.text_encoding,
                    ..NativeSavExportOptions::default()
                };
                if raw.len() >= 20 {
                    source_base.header_seed.copy_from_slice(&raw[..20]);
                }
                let reencode_opts = apply_native_export_overrides(source_base, req)?;
                encode_native_sav(&decoded, &reencode_opts)
                    .map_err(|err| WebHostError::Engine(EngineError::Save(err)))?
            } else {
                raw.to_vec()
            };
            return Ok(NativeSavHostExport {
                byte_length: bytes.len(),
                data: base64_encode(&bytes),
                mid_event_lossy_warning: false,
                filename,
            });
        }

        let snapshot = EngineSnapshot::decode(raw)
            .map_err(|err| WebHostError::Engine(EngineError::Save(err)))?;
        let exported = export_snapshot_to_native_sav_with_metadata(&snapshot, &validated_opts)
            .map_err(|err| WebHostError::Engine(EngineError::Save(err)))?;
        Ok(NativeSavHostExport {
            byte_length: exported.bytes.len(),
            data: base64_encode(&exported.bytes),
            mid_event_lossy_warning: exported.mid_event_lossy_warning,
            filename,
        })
    }
}
