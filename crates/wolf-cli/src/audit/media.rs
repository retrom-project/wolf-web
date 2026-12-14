use wolf_data::{Database, RawCommand};
use wolf_vfs::WolfVfs;

use super::commands::GameAuditContext;
use super::fonts_assets::{AssetAuditContext, contains_wolf_var_escape};
use super::report::AuditReport;
use super::rich_text::for_each_inline_se_arg;
use super::tables::strip_150_cut_prefix;
use super::types::{AudioCodecAudit, VideoCompatAudit};

/// Extracts a normalized lowercase file extension from a static asset path, stripping any
/// trailing `.wolfx` encryption wrapper (e.g. `BGM/theme.ogg.wolfx` -> `"ogg"`).
fn extract_media_extension(raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('<')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || contains_wolf_var_escape(trimmed)
    {
        return None;
    }
    let norm = trimmed.replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or(&norm);
    let lower = base.to_ascii_lowercase();
    let inner = lower.strip_suffix(".wolfx").unwrap_or(&lower);
    let (_, ext) = inner.rsplit_once('.')?;
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext.to_owned())
    } else {
        None
    }
}

/// Returns `true` when a VFS path resides inside a standard audio directory (`BGM/`, `BGS/`, `SE/`,
/// `ME/`, `Sound/`, `Audio/`, `Music/`, `Voice/`, `SFX/`), used to disambiguate `.mp4`/`.webm`
/// containers between audio-only assets and video pictures during VFS scans.
fn is_vfs_audio_dir(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let stripped = lower.strip_prefix("data/").unwrap_or(&lower);
    let Some((dir, _)) = stripped.split_once('/') else {
        return false;
    };
    matches!(
        dir,
        "bgm" | "bgs" | "se" | "me" | "sound" | "audio" | "music" | "voice" | "sfx"
    )
}

/// Supported pure-Rust `wasm32`-clean `wolf-media` audio extensions (synced with `wolf-media`):
/// `ogg`, `oga`, `opus`, `flac`, `m4a`, `aac`, `mp3`, `wav`, `mid`/`midi` (`MidiSynth`),
/// plus `mp4` when referenced in an audio context (`allow_mp4_audio`).
pub fn is_supported_audio_extension(ext: &str, allow_mp4_audio: bool) -> bool {
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ogg" | "oga" | "opus" | "flac" | "m4a" | "aac" | "mp3" | "wav" | "mid" | "midi"
    ) || (allow_mp4_audio && lower == "mp4")
}

/// Known unsupported or exotic audio extensions detected during VFS scans.
pub fn is_known_unsupported_audio_extension(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "wma"
            | "aif"
            | "aiff"
            | "aifc"
            | "ape"
            | "wv"
            | "mpc"
            | "amr"
            | "ac3"
            | "dts"
            | "ra"
            | "ram"
            | "au"
            | "snd"
            | "caf"
            | "spx"
            | "mod"
            | "s3m"
            | "xm"
            | "it"
            | "rmi"
            | "kar"
            | "m4b"
            | "m4r"
            | "mka"
            | "alac"
    )
}

/// Browser-playable video container extensions: HTML `<video>` (`mp4`, `webm`, `m4v`) plus
/// Ogg Theora/Vorbis (`ogv`) decoded via the lazy-loaded `wolf-ogv.wasm` worker.
pub fn is_browser_native_video_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "webm" | "m4v" | "ogv"
    )
}

/// Windows/desktop video container extensions that are incompatible with browser playback
/// (`avi`, `wmv`, `mpg`, `mpeg`, `mkv`, `mov`, etc.).
pub fn is_browser_incompatible_video_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "avi"
            | "wmv"
            | "mpg"
            | "mpeg"
            | "mkv"
            | "mov"
            | "asf"
            | "flv"
            | "rm"
            | "rmvb"
            | "vob"
            | "divx"
    )
}

fn record_audio_ref(
    audit: &mut AudioCodecAudit,
    game_label: &str,
    source_tag: &str,
    raw_path: &str,
    explicit_audio_context: bool,
    detail_fn: impl FnOnce() -> String,
) {
    let Some(ext) = extract_media_extension(raw_path) else {
        return;
    };
    let allow_mp4 = explicit_audio_context || is_vfs_audio_dir(raw_path);
    if is_supported_audio_extension(&ext, allow_mp4) {
        let detail = detail_fn();
        audit
            .supported_extensions
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .supported_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    } else if explicit_audio_context || is_known_unsupported_audio_extension(&ext) {
        let detail = detail_fn();
        audit
            .unsupported_extensions
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .unsupported_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    }
}

fn record_video_ref(
    audit: &mut VideoCompatAudit,
    game_label: &str,
    source_tag: &str,
    raw_path: &str,
    detail_fn: impl FnOnce() -> String,
) {
    let Some(ext) = extract_media_extension(raw_path) else {
        return;
    };
    if is_browser_native_video_extension(&ext) {
        let detail = detail_fn();
        audit
            .browser_native
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .browser_native_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    } else if is_browser_incompatible_video_extension(&ext) {
        let detail = detail_fn();
        audit
            .browser_incompatible
            .entry(ext.clone())
            .or_default()
            .record(game_label, || detail.clone());
        audit
            .browser_incompatible_by_source
            .entry(format!("{source_tag}:{ext}"))
            .or_default()
            .record(game_label, || detail);
    }
}

pub(super) fn audit_vfs_media_codecs(report: &mut AuditReport, game_label: &str, vfs: &WolfVfs) {
    for entry in vfs.entries() {
        let path = &entry.path;
        let Some(ext) = extract_media_extension(path) else {
            continue;
        };
        let in_audio_dir = is_vfs_audio_dir(path);
        if is_supported_audio_extension(&ext, in_audio_dir)
            || is_known_unsupported_audio_extension(&ext)
        {
            record_audio_ref(
                &mut report.audio_codec_audit,
                game_label,
                "vfs",
                path,
                false,
                || format!("{game_label}:vfs:{path}"),
            );
        }
        if is_browser_incompatible_video_extension(&ext)
            || (is_browser_native_video_extension(&ext) && !in_audio_dir)
        {
            record_video_ref(
                &mut report.video_compat_audit,
                game_label,
                "vfs",
                path,
                || format!("{game_label}:vfs:{path}"),
            );
        }
    }
}

fn db_get_int_field(
    ty: &wolf_data::DatabaseType,
    row: &wolf_data::DatabaseRow,
    field_idx: usize,
) -> Option<i32> {
    if let Some(&code) = ty.fields.get(field_idx) {
        if (1000..2000).contains(&code) {
            return row.integers.get((code - 1000) as usize).copied();
        }
        return None;
    }
    row.integers.get(field_idx).copied()
}

fn db_get_str_field<'a>(
    ty: &wolf_data::DatabaseType,
    row: &'a wolf_data::DatabaseRow,
    field_idx: usize,
) -> Option<&'a str> {
    if let Some(&code) = ty.fields.get(field_idx) {
        if code >= 2000 {
            return row
                .strings
                .get((code - 2000) as usize)
                .map(|s| s.text.as_str());
        }
        return None;
    }
    row.strings.get(field_idx).map(|s| s.text.as_str())
}

pub(super) fn audit_sysdb_cmp3x_features(
    report: &mut AuditReport,
    asset_ctx: &mut AssetAuditContext<'_>,
    game_label: &str,
    sys_db: &Database,
) {
    // 1. SysDB[0] (`マップ設定`): field 3 (`ﾙｰﾌﾟ:1横2縦3両方`) non-zero map loop axes (#57).
    if let Some(map_ty) = sys_db.types.first() {
        for (map_id, row) in map_ty.rows.iter().enumerate() {
            if let Some(loop_mode) = db_get_int_field(map_ty, row, 3)
                && matches!(loop_mode, 1..=3)
            {
                let map_file = db_get_str_field(map_ty, row, 0)
                    .or_else(|| row.strings.first().map(|s| s.text.as_str()))
                    .unwrap_or("")
                    .trim();
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry(format!("sysdb0:looping_map:mode={loop_mode}"))
                    .or_default()
                    .record(game_label, || {
                        format!("{game_label}:SysDB[0][{map_id}]({map_file}) loop={loop_mode}")
                    });
            }
        }
    }

    // 2. SysDB[9] (`影グラフィック`): non-empty shadow sheet paths (0-based lookup + VFS reachability).
    if let Some(shadow_ty) = sys_db.types.get(9) {
        for (row_id, row) in shadow_ty.rows.iter().enumerate() {
            let path = db_get_str_field(shadow_ty, row, 0)
                .or_else(|| row.strings.first().map(|s| s.text.as_str()))
                .unwrap_or("")
                .trim();
            if !path.is_empty() {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("sysdb9:shadow_sheet".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{game_label}:SysDB[9][{row_id}]={path}")
                    });
                asset_ctx.check_static_path_allow_backslash(
                    &mut report.asset_audit,
                    "sysdb_shadow",
                    path,
                    || format!("{game_label}:SysDB[9][{row_id}]"),
                );
            }
        }
    }
}

pub(super) fn record_cmp3x_game_signals(
    report: &mut AuditReport,
    game_label: &str,
    game_ctx: GameAuditContext,
) {
    // Sys[52..=57] key/pad binding writes & SysS[1..=6] label reads (`ハトに逃げられました。`).
    for idx in 52..=57 {
        if let Some(wr) = report.sys_vars_write.get(&idx)
            && wr.games.contains(game_label)
        {
            let sample = wr.sample.clone();
            report
                .wolf3x_compat_audit
                .signals
                .entry("sys52_57:binding_write".to_owned())
                .or_default()
                .record(game_label, || sample);
            break;
        }
    }
    for raw_addr in 9_900_001..=9_900_006 {
        if let Some(rd) = report.high_sys_vars_read.get(&raw_addr)
            && rd.games.contains(game_label)
        {
            let sample = rd.sample.clone();
            report
                .wolf3x_compat_audit
                .signals
                .entry("syss1_6:label_read".to_owned())
                .or_default()
                .record(game_label, || sample);
            break;
        }
    }
    // Sys[84] reads on non-standard HD resolutions (`wolf_screen_size_class == -1`, `Rewot 16`).
    if game_ctx.is_nonstandard_screen_class
        && let Some(rd) = report.sys_vars_read.get(&84)
        && rd.games.contains(game_label)
    {
        let sample = rd.sample.clone();
        report
            .wolf3x_compat_audit
            .signals
            .entry("sys84:nonstandard_screen_class".to_owned())
            .or_default()
            .record(game_label, || sample);
    }
}

pub(super) fn audit_sysdb_audio(audit: &mut AudioCodecAudit, game_label: &str, sys_db: &Database) {
    // 1. SysDB[1] (BGM), SysDB[2] (BGS), SysDB[3] (SE): field 0 holds the audio path.
    for (type_id, src_tag) in [(1usize, "sysdb_bgm"), (2, "sysdb_bgs"), (3, "sysdb_se")] {
        let Some(ty) = sys_db.types.get(type_id) else {
            continue;
        };
        for (ri, row) in ty.rows.iter().enumerate() {
            let path = db_get_str_field(ty, row, 0)
                .or_else(|| row.strings.first().map(|s| s.text.as_str()))
                .unwrap_or("")
                .trim();
            if !path.is_empty() {
                record_audio_ref(audit, game_label, src_tag, path, true, || {
                    format!("{game_label}:SysDB[{type_id}][{ri}]={path}")
                });
            }
        }
    }

    // 2. SysDB[0] (Map Settings): fields 1/2 hold BGM/BGS selectors (-3 = explicit file in
    //    fields 5/6, >= 0 = SysDB[1]/SysDB[2] row index, matching `audio.rs::resolve_map_audio`).
    let Some(map_ty) = sys_db.types.first() else {
        return;
    };
    for (map_id, row) in map_ty.rows.iter().enumerate() {
        for (sel_field, path_field, table_id, src_tag) in [
            (1usize, 5usize, 1usize, "map_bgm"),
            (2usize, 6usize, 2usize, "map_bgs"),
        ] {
            let Some(sel) = db_get_int_field(map_ty, row, sel_field) else {
                continue;
            };
            let resolved_path: Option<&str> = if sel == -3 {
                db_get_str_field(map_ty, row, path_field)
                    .and_then(|s| s.lines().next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            } else if sel >= 0 {
                sys_db.types.get(table_id).and_then(|audio_ty| {
                    let audio_row = audio_ty.rows.get(sel as usize)?;
                    db_get_str_field(audio_ty, audio_row, 0)
                        .or_else(|| audio_row.strings.first().map(|s| s.text.as_str()))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
            } else {
                None
            };
            if let Some(path) = resolved_path {
                record_audio_ref(audit, game_label, src_tag, path, true, || {
                    format!("{game_label}:SysDB[0]:map#{map_id}({src_tag},sel={sel})={path}")
                });
            }
        }
    }
}

pub(super) fn audit_command_media_codecs(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
) {
    match cmd.opcode {
        140 => {
            let flags = cmd.args.first().copied().unwrap_or(0) as u32;
            let source = flags & 0x0F00_0000;
            let action = flags & 0x0F;
            let kind = (flags >> 4) & 0x0F;
            let bus = match kind {
                0 => "bgm",
                1 => "bgs",
                2 => "se",
                _ => "other",
            };
            if action != 3
                && source == 0x0200_0000
                && let Some(s) = cmd.strings.first()
            {
                let raw = s.text.trim();
                if !raw.is_empty() {
                    record_audio_ref(
                        &mut report.audio_codec_audit,
                        game_label,
                        "op140",
                        raw,
                        true,
                        || format!("{loc_prefix}[{ci}]:op=140({bus})={raw}"),
                    );
                }
            }
        }
        150 => {
            let flags = cmd.args.first().copied().unwrap_or(0) as u32;
            let operation = flags & 0x0F;
            let variant = (flags >> 4) & 0x0F;
            if operation == 0
                && matches!(variant, 0 | 3)
                && let Some(s) = cmd.strings.first()
            {
                let raw = s.text.trim();
                let stripped = strip_150_cut_prefix(raw).unwrap_or(raw).trim();
                if !stripped.is_empty() {
                    record_video_ref(
                        &mut report.video_compat_audit,
                        game_label,
                        "op150",
                        stripped,
                        || format!("{loc_prefix}[{ci}]:op=150={stripped}"),
                    );
                }
            }
        }
        _ => {}
    }

    // Inline rich-text `\se[<VOL=.../FREQ=...>SE/foo.ogg]` sound references (WOLF 3.5+).
    if matches!(cmd.opcode, 101 | 102 | 122 | 150) {
        for s in &cmd.strings {
            if !s.text.contains("\\se[") {
                continue;
            }
            for_each_inline_se_arg(&s.text, |arg| {
                let trimmed = arg.trim();
                let path = if trimmed.starts_with('<') {
                    trimmed.find('>').map_or("", |gt| trimmed[gt + 1..].trim())
                } else {
                    trimmed
                };
                if !path.is_empty() {
                    record_audio_ref(
                        &mut report.audio_codec_audit,
                        game_label,
                        "rt_se",
                        path,
                        true,
                        || format!("{loc_prefix}[{ci}](op={}):\\se[{arg}]", cmd.opcode),
                    );
                }
            });
        }
    }
}
