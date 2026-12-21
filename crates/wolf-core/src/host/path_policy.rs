//! Single authoritative relative path normalization, write-protection, and save-slot key
//! policy shared across `wolf-core`, `wolf-web`, and `wolf-cli` (#98, #100).

use super::HostError;

/// Single authoritative relative-path normalizer used by all WOLF file/save entries (#100).
///
/// Trims outer whitespace, converts `\` to `/`, collapses `.` and empty interior segments, and
/// rejects empty paths, paths > 4096 bytes, control chars (`< 0x20`, `0x7F`, `\0`), drive letters
/// (`:`), leading/trailing slashes, and `..` traversal. Preserves case (use
/// [`normalize_save_store_key`] for case-insensitive [`super::SaveStore`] keys).
pub fn normalize_virtual_path(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return Err(HostError::InvalidArgument(format!(
            "virtual path must be 1..=4096 bytes: {raw:?}"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || c.is_control() || c == ':')
    {
        return Err(HostError::InvalidArgument(format!(
            "virtual path contains forbidden characters: {raw:?}"
        )));
    }
    let cleaned = trimmed.replace('\\', "/");
    if cleaned.starts_with('/') || cleaned.ends_with('/') {
        return Err(HostError::InvalidArgument(format!(
            "virtual path must be relative without leading/trailing slash: {raw:?}"
        )));
    }
    let mut parts = Vec::new();
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(HostError::InvalidArgument(format!(
                    "virtual path contains traversal segment: {raw:?}"
                )));
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(HostError::InvalidArgument(format!(
            "virtual path resolves to empty: {raw:?}"
        )));
    }
    Ok(parts.join("/"))
}

/// Normalizes a virtual directory path for `op=122 0x700` (`dir_list`), allowing `""` (root) and
/// stripping trailing slashes while rejecting leading slashes, `..`, `:`, and control chars (#97, #100).
pub fn normalize_virtual_dir_path(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 4096 {
        return Err(HostError::InvalidArgument(format!(
            "directory path exceeds 4096 bytes: {raw:?}"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || c.is_control() || c == ':')
    {
        return Err(HostError::InvalidArgument(format!(
            "directory path contains forbidden characters: {raw:?}"
        )));
    }
    let cleaned = trimmed.replace('\\', "/");
    if cleaned.starts_with('/') {
        return Err(HostError::InvalidArgument(format!(
            "directory path must not start with slash: {raw:?}"
        )));
    }
    let stripped = cleaned.trim_end_matches('/');
    if stripped.is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for seg in stripped.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(HostError::InvalidArgument(format!(
                    "directory path contains traversal segment: {raw:?}"
                )));
            }
            other => parts.push(other.to_lowercase()),
        }
    }
    Ok(parts.join("/"))
}

/// Single authoritative [`super::SaveStore`] key normalizer shared across `InMemorySaveStore`,
/// `DirSaveStore`, and `WebSaveStore` (#98, #100).
///
/// Always produces lowercase `/`-separated relative keys with NO implicit `"save/"` prefix so
/// writes like `Data/3DObj/M_MAP.png` and `Save/CommonData.sav` resolve identically on web and CLI.
pub fn normalize_save_store_key(raw: &str) -> Result<String, HostError> {
    normalize_virtual_path(raw).map(|p| p.to_lowercase())
}

/// Single authoritative write-protection check used by all WOLF entries and [`super::SaveStore`]
/// implementations (#100).
///
/// Blocks writes/deletes targeting `BasicData/*.dat` (at any `basicdata/` depth, including
/// dotfile names such as `BasicData/.dat`) and any `*.project` file (including `.project`).
/// Custom non-`.dat` files under `Data/BasicData/` (e.g. `DestinyDrive.program`) remain writable.
pub fn is_protected_write_path(normalized: &str) -> bool {
    let lower = normalized.to_ascii_lowercase();
    let in_basic_data = lower.starts_with("basicdata/")
        || lower.starts_with("data/basicdata/")
        || lower.contains("/basicdata/");
    // Byte-suffix check intentionally catches dotfile names like `BasicData/.dat` and `.project`
    // where `std::path::Path::extension()` returns `None` (#100).
    (in_basic_data && lower.as_bytes().ends_with(b".dat"))
        || lower.as_bytes().ends_with(b".project")
}

/// Canonical virtual [`super::SaveStore`] key for a WOLF numbered save slot (`1 -> "save/savedata01.sav"`).
pub fn slot_save_path(slot: u32) -> String {
    format!("save/savedata{slot:02}.sav")
}

/// Extracts a WOLF numbered save slot ONLY from exact top-level `save/savedata<digits>.sav`
/// keys so nested paths like `foo/savedata01.sav` never report phantom slots (#98).
pub fn parse_slot_number(normalized_path: &str) -> Option<u32> {
    let stem = normalized_path
        .strip_prefix("save/savedata")?
        .strip_suffix(".sav")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok()
}
