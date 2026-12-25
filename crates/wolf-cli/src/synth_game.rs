//! Deterministic, 100% pure-Rust synthetic WOLF RPG Editor acceptance game generator.
//!
//! Produces a self-contained runnable STORED `.zip` with ZERO third-party copyrighted assets
//! exercising:
//! - Multi-face `.ttc` font (`Data/Font/SynthQuad.ttc`, 4 distinct SFNT faces sharing 1 buffer)
//! - DXA v8 (`huffman_kb = 12`) archive (`Data.wolf`) with streaming WAV BGM & `.ogv` video
//! - Mixed-encoding PC native `Save/SaveData01.sav` (Map 1) + mapless `Save/System.sav`
//! - `op=123 0x500` POV D-Pad, `op=160 kind=-2`, `op=1000 sub=0/1`, `op=255`/`op=256` XY array CSV
//! - Dedicated `Map002.mps` (`LogicHazard -> StuckDetector`) trigger room reachable via Choice 4.

mod binary;
mod dxa;
mod font;
mod media;
mod native_sav;
mod ogv_fixture;
mod script;

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime};

use binary::{
    DbRow, DbTypeSpec, build_common_events, build_database, build_game_dat, build_sys_database,
    build_tileset_data,
};
use dxa::{DxaInputMember, SYNTH_DXA_HUFFMAN_KB, build_dxa_v8_huffman};
use font::{SYNTH_TTC_FAMILIES, build_synth_multi_face_ttc};
use media::{
    build_banner_png, build_base_tileset_png, build_hero_png, build_wav_bgm, build_wipe_mask_png,
};
use native_sav::{build_synth_save01, build_synth_system_sav};
use ogv_fixture::SYNTH_OGV_BYTES;
use script::{build_map0, build_map1, build_map2_hazard_room};

/// Default WAV BGM length (seconds): `4s @ 22.05 kHz stereo 16-bit` = ~352 KiB, well above
/// `2 * 12 KiB = 24 KiB` to exercise DXA v8 segmented edge-Huffman streaming while staying compact.
pub const DEFAULT_SYNTH_BGM_SECONDS: u32 = 4;

/// Configuration options for [`build_synth_game_zip`] / [`build_synth_game_entries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynthGameOptions {
    /// Duration of the generated 16-bit stereo 22.05 kHz PCM WAV BGM in seconds (`>= 1`).
    pub bgm_seconds: u32,
}

impl Default for SynthGameOptions {
    fn default() -> Self {
        Self {
            bgm_seconds: DEFAULT_SYNTH_BGM_SECONDS,
        }
    }
}

/// Single ZIP member summary emitted in [`SynthGameReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthEntrySummary {
    pub path: String,
    pub size_bytes: usize,
}

/// Structured summary returned by [`build_synth_game_zip`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthGameReport {
    pub output: String,
    pub total_bytes: u64,
    pub entry_count: usize,
    pub dxa_huffman_kb: u8,
    pub ttc_faces: usize,
    pub bgm_seconds: u32,
    pub entries: Vec<SynthEntrySummary>,
}

/// Synthesizes all deterministic relative paths and byte payloads for the synthetic test ZIP.
pub fn build_synth_game_entries(
    options: &SynthGameOptions,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let base_tile = build_base_tileset_png()?;
    let hero_png = build_hero_png()?;
    let banner_png = build_banner_png()?;
    let wipe_mask = build_wipe_mask_png()?;
    let ttc_bytes = build_synth_multi_face_ttc();

    let wav_bgm = build_wav_bgm(options.bgm_seconds.max(1));
    let media_wolf = build_dxa_v8_huffman(
        &[
            DxaInputMember {
                dir_name: b"BGM",
                file_name: b"stream_theme.wav",
                payload: &wav_bgm,
            },
            DxaInputMember {
                dir_name: b"Movie",
                file_name: b"test_clip.ogv",
                payload: SYNTH_OGV_BYTES,
            },
        ],
        SYNTH_DXA_HUFFMAN_KB,
    );

    let udb_fields = [1000u32, 2000];
    let udb_rows: [DbRow<'_>; 1] = [(&[0], &[b""])];
    let udb_specs: [DbTypeSpec<'_>; 1] = [(&udb_fields, &udb_rows)];

    let cdb_rows: [DbRow<'_>; 1] = [(&[1], &[b"init"])];
    let cdb_specs: [DbTypeSpec<'_>; 1] = [(&udb_fields, &cdb_rows)];

    let mut exe_stub = vec![0u8; 64];
    exe_stub[0] = b'M';
    exe_stub[1] = b'Z';

    Ok(vec![
        ("Game.exe".to_owned(), exe_stub),
        ("Data/BasicData/Game.dat".to_owned(), build_game_dat()),
        (
            "Data/BasicData/SysDatabase.dat".to_owned(),
            build_sys_database(),
        ),
        (
            "Data/BasicData/DataBase.dat".to_owned(),
            build_database(&udb_specs),
        ),
        (
            "Data/BasicData/CDataBase.dat".to_owned(),
            build_database(&cdb_specs),
        ),
        (
            "Data/BasicData/CommonEvent.dat".to_owned(),
            build_common_events(),
        ),
        (
            "Data/BasicData/TileSetData.dat".to_owned(),
            build_tileset_data(),
        ),
        ("Data/MapData/Map000.mps".to_owned(), build_map0()),
        ("Data/MapData/Map001.mps".to_owned(), build_map1()),
        (
            "Data/MapData/Map002.mps".to_owned(),
            build_map2_hazard_room(),
        ),
        ("Data/MapChip/base.png".to_owned(), base_tile),
        ("Data/CharaChip/hero.png".to_owned(), hero_png),
        ("Data/Picture/banner.png".to_owned(), banner_png),
        ("Data/Picture/wipe_mask.png".to_owned(), wipe_mask),
        ("Data/Font/SynthQuad.ttc".to_owned(), ttc_bytes),
        ("Data.wolf".to_owned(), media_wolf),
        (
            "Data/xy_seed.csv".to_owned(),
            "\u{FEFF}Array Data,\r\n101,202,\r\n303,404,\r\n"
                .as_bytes()
                .to_vec(),
        ),
        ("Save/SaveData01.sav".to_owned(), build_synth_save01()),
        ("Save/System.sav".to_owned(), build_synth_system_sav()),
    ])
}

/// Writes the deterministic synthetic acceptance game to `output` as an uncompressed STORED ZIP.
pub fn build_synth_game_zip(
    output: &Path,
    options: &SynthGameOptions,
) -> Result<SynthGameReport, String> {
    let entries = build_synth_game_entries(options)?;
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create output dir {}: {e}", parent.display()))?;
    }

    let file =
        File::create(output).map_err(|e| format!("failed to create {}: {e}", output.display()))?;
    let mut writer = zip::ZipWriter::new(file);
    let zip_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(DateTime::default())
        .unix_permissions(0o644);

    let mut summaries = Vec::with_capacity(entries.len());
    for (rel, data) in &entries {
        writer
            .start_file(rel, zip_opts)
            .map_err(|e| format!("zip start_file '{rel}' failed: {e}"))?;
        writer
            .write_all(data)
            .map_err(|e| format!("zip write '{rel}' failed: {e}"))?;
        summaries.push(SynthEntrySummary {
            path: rel.clone(),
            size_bytes: data.len(),
        });
    }
    writer
        .finish()
        .map_err(|e| format!("zip finish '{}' failed: {e}", output.display()))?;

    let total_bytes = fs::metadata(output)
        .map_err(|e| format!("failed to stat {}: {e}", output.display()))?
        .len();

    Ok(SynthGameReport {
        output: output.display().to_string(),
        total_bytes,
        entry_count: summaries.len(),
        dxa_huffman_kb: SYNTH_DXA_HUFFMAN_KB,
        ttc_faces: SYNTH_TTC_FAMILIES.len(),
        bgm_seconds: options.bgm_seconds.max(1),
        entries: summaries,
    })
}

/// Formats a [`SynthGameReport`] for human-readable CLI output.
pub fn format_synth_game_report_human(report: &SynthGameReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Built synthetic acceptance game: {} ({} bytes, {} entries, dxa_huffman_kb={}, ttc_faces={}, bgm={}s)",
        report.output,
        report.total_bytes,
        report.entry_count,
        report.dxa_huffman_kb,
        report.ttc_faces,
        report.bgm_seconds,
    );
    for entry in &report.entries {
        let _ = writeln!(out, "  - {:36} {:>9} bytes", entry.path, entry.size_bytes);
    }
    out
}

#[cfg(test)]
mod tests;
