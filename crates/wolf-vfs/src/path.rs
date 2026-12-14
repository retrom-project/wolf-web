use crate::error::{Result, VfsError};
use unicode_normalization::UnicodeNormalization;

/// Normalizes a WOLF virtual asset path to forward slashes without leading `./` or `/`.
/// Rejects path traversal (`..`), NUL, control characters, and empty segments.
pub fn normalize_path(input: &str) -> Result<String> {
    let replaced = input.replace('\\', "/");
    let trimmed = replaced.trim_start_matches("./");
    if trimmed.is_empty() {
        return Err(VfsError::InvalidPath {
            path: input.to_owned(),
            reason: "empty path",
        });
    }
    if trimmed.starts_with('/') {
        return Err(VfsError::InvalidPath {
            path: input.to_owned(),
            reason: "absolute path not allowed",
        });
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(VfsError::InvalidPath {
            path: input.to_owned(),
            reason: "control character in path",
        });
    }

    let mut segments = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(VfsError::InvalidPath {
                path: input.to_owned(),
                reason: "parent traversal not allowed",
            });
        }
        segments.push(part);
    }

    if segments.is_empty() {
        return Err(VfsError::InvalidPath {
            path: input.to_owned(),
            reason: "path resolves to empty",
        });
    }

    Ok(segments.join("/"))
}

/// Case-insensitive, NFC-normalized lookup key matching Windows WOLF path resolution.
pub fn lookup_key(normalized: &str) -> String {
    normalized.nfc().flat_map(char::to_lowercase).collect()
}

/// Strips an optional leading `Data/` prefix (case-insensitive) when resolving relative
/// script paths against mounted `Data` archives or directories.
pub fn strip_data_prefix(normalized: &str) -> &str {
    if normalized.len() > 5 && normalized.as_bytes()[..5].eq_ignore_ascii_case(b"data/") {
        &normalized[5..]
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests;
