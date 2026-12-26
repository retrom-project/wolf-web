use std::fmt;

use serde::{Deserialize, Serialize};
use wolf_data::TextEncoding;
use wolf_vfs::{VfsEntry, WolfVersionHint, WolfVersionInfo};

/// OGV size threshold above which a game is marked `has_heavy_media = true` (2 MiB).
pub const HEAVY_OGV_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;

/// Orthogonal WOLF RPG Editor generation bucket derived solely from mounted VFS headers and
/// parsed `Game.dat` metadata (without decompressing large media assets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum GenerationBucket {
    #[serde(rename = "G5-ProChaCha")]
    G5ProChaCha,
    #[serde(rename = "G4-WolfCrypt35")]
    G4WolfCrypt35,
    #[serde(rename = "G3-Early3x")]
    G3Early3x,
    #[serde(rename = "G2-MultiCJK2x")]
    G2MultiCjk2x,
    #[serde(rename = "G1-Classic2x")]
    G1Classic2x,
    #[default]
    #[serde(rename = "Unknown")]
    Unknown,
}

impl GenerationBucket {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::G5ProChaCha => "G5-ProChaCha",
            Self::G4WolfCrypt35 => "G4-WolfCrypt35",
            Self::G3Early3x => "G3-Early3x",
            Self::G2MultiCjk2x => "G2-MultiCJK2x",
            Self::G1Classic2x => "G1-Classic2x",
            Self::Unknown => "Unknown",
        }
    }
}

impl fmt::Display for GenerationBucket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lightweight summary of media and pre-bundled native save entries derived solely from
/// `WolfVfs::entries()` metadata (zero decompression).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSummary {
    pub has_midi: bool,
    pub ogv_count: usize,
    pub max_ogv_bytes: u64,
    pub wolfx_font_count: usize,
    pub prebundled_native_sav_count: usize,
}

impl MediaSummary {
    pub fn from_entries(entries: &[VfsEntry]) -> Self {
        let mut summary = Self::default();
        for entry in entries {
            summary.record_entry(&entry.path, entry.size);
        }
        summary
    }

    pub fn record_entry(&mut self, path: &str, size: u64) {
        let norm = path.replace('\\', "/");
        let trimmed = norm.trim_start_matches('/');
        let lower = trimmed.to_ascii_lowercase();
        let ext = std::path::Path::new(trimmed)
            .extension()
            .and_then(|s| s.to_str());
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("mid") || e.eq_ignore_ascii_case("midi")) {
            self.has_midi = true;
        }
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("ogv")) {
            self.ogv_count += 1;
            self.max_ogv_bytes = self.max_ogv_bytes.max(size);
        }
        if lower.ends_with(".ttf.wolfx")
            || lower.ends_with(".otf.wolfx")
            || lower.ends_with(".ttc.wolfx")
        {
            self.wolfx_font_count += 1;
        }
        if (lower.starts_with("save/") || lower.starts_with("data/save/"))
            && ext.is_some_and(|e| e.eq_ignore_ascii_case("sav"))
        {
            self.prebundled_native_sav_count += 1;
        }
    }
}

/// Generation bucket and lightweight heavy-media fingerprint attached to [`crate::inspect::GameReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameFingerprint {
    pub generation_bucket: GenerationBucket,
    pub has_heavy_media: bool,
    pub media_summary: MediaSummary,
}

/// Classifies a game into one of the five orthogonal WOLF generation buckets (or `Unknown`)
/// strictly from `WolfVersionHint` + parsed `Game.dat` header metadata.
pub fn classify_generation_bucket(
    primary_hint: WolfVersionHint,
    game_dat_parsed: bool,
    game_is_utf8: bool,
    native_version_word: Option<i16>,
    effective_encoding: TextEncoding,
) -> GenerationBucket {
    let is_multi_cjk_2x = matches!(
        effective_encoding,
        TextEncoding::Gbk | TextEncoding::Big5 | TextEncoding::Cp1252
    );
    match primary_hint {
        WolfVersionHint::Pro | WolfVersionHint::ChaCha20 => GenerationBucket::G5ProChaCha,
        WolfVersionHint::V3_31 | WolfVersionHint::V3_50 => GenerationBucket::G4WolfCrypt35,
        WolfVersionHint::V3_00 | WolfVersionHint::V3_14 => GenerationBucket::G3Early3x,
        WolfVersionHint::Loose | WolfVersionHint::Unencrypted => {
            if !game_dat_parsed {
                GenerationBucket::Unknown
            } else if game_is_utf8 || native_version_word.is_some_and(|w| w >= 300) {
                GenerationBucket::G3Early3x
            } else if is_multi_cjk_2x {
                GenerationBucket::G2MultiCjk2x
            } else {
                GenerationBucket::G1Classic2x
            }
        }
        WolfVersionHint::V2_01
        | WolfVersionHint::V2_10
        | WolfVersionHint::V2_20
        | WolfVersionHint::V2_225 => {
            if is_multi_cjk_2x {
                GenerationBucket::G2MultiCjk2x
            } else {
                GenerationBucket::G1Classic2x
            }
        }
        WolfVersionHint::Unknown => GenerationBucket::Unknown,
    }
}

/// Computes a [`GameFingerprint`] solely from `WolfVersionInfo`, `vfs.entries()`, and parsed
/// `Game.dat` header flags without decompressing any asset payloads.
pub fn compute_game_fingerprint(
    vfs_version: &WolfVersionInfo,
    entries: &[VfsEntry],
    game_dat_parsed: bool,
    game_is_utf8: bool,
    native_version_word: Option<i16>,
    effective_encoding: TextEncoding,
) -> GameFingerprint {
    let generation_bucket = classify_generation_bucket(
        vfs_version.primary_hint,
        game_dat_parsed,
        game_is_utf8,
        native_version_word,
        effective_encoding,
    );
    let media_summary = MediaSummary::from_entries(entries);
    let has_heavy_media =
        media_summary.max_ogv_bytes > HEAVY_OGV_THRESHOLD_BYTES || media_summary.has_midi;
    GameFingerprint {
        generation_bucket,
        has_heavy_media,
        media_summary,
    }
}

#[cfg(test)]
mod tests;
