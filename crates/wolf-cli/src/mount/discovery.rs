use std::fs;
use std::path::{Path, PathBuf};

fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn dir_contains_file_ci(dir: &Path, expected_name: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_file())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(expected_name))
        {
            return true;
        }
    }
    false
}

fn data_dir_has_game_marker(data_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(data_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if ft.is_file() {
            // Matches `Data/BasicData.wolf` as well as any split `Data/*.wolf` archive.
            if Path::new(name)
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wolf"))
            {
                return true;
            }
        } else if ft.is_dir()
            && name.eq_ignore_ascii_case("BasicData")
            && dir_contains_file_ci(&entry.path(), "Game.dat")
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `path` is a directory containing any standard WOLF RPG Editor game root
/// layout marker (matched ASCII case-insensitively):
/// - `Data.wolf`
/// - `Data/BasicData.wolf` or `Data/*.wolf`
/// - `Data/BasicData/Game.dat`
/// - `BasicData/Game.dat`
/// - `Game.dat`
/// - `Game.exe`
/// - `GamePro.exe`
pub fn is_game_directory(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };

    let mut data_dirs = Vec::new();
    let mut basic_data_dirs = Vec::new();

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if ft.is_file() {
            if name.eq_ignore_ascii_case("Data.wolf")
                || name.eq_ignore_ascii_case("Game.dat")
                || name.eq_ignore_ascii_case("Game.exe")
                || name.eq_ignore_ascii_case("GamePro.exe")
            {
                return true;
            }
        } else if ft.is_dir() {
            if name.eq_ignore_ascii_case("Data") {
                data_dirs.push(entry.path());
            } else if name.eq_ignore_ascii_case("BasicData") {
                basic_data_dirs.push(entry.path());
            }
        }
    }

    if basic_data_dirs
        .iter()
        .any(|dir| dir_contains_file_ci(dir, "Game.dat"))
    {
        return true;
    }
    data_dirs.iter().any(|dir| data_dir_has_game_marker(dir))
}

fn scan_corpus_dir(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read corpus directory '{}': {e}", dir.display()))?;
    let mut children: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .collect();
    children.sort();

    for child in children {
        let Ok(meta) = fs::symlink_metadata(&child) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            if is_zip_path(&child) {
                out.push(child);
            }
        } else if meta.is_dir() {
            if is_game_directory(&child) {
                // Stop descending immediately once a game root directory is matched.
                out.push(child);
            } else if recursive {
                scan_corpus_dir(&child, true, out)?;
            }
        }
    }
    Ok(())
}

/// Discovers game targets (`.zip` archives and unpacked WOLF game directories) under `root`.
///
/// Supports:
/// - a single `.zip` file (`Ok(vec![root])`);
/// - a single unpacked game root directory (`is_game_directory(root)` -> `Ok(vec![root])`);
/// - a mixed corpus directory containing `.zip` files and/or unpacked game subdirectories;
/// - optional `recursive` descent into non-game subdirectories, stopping descent immediately
///   once a game root directory is matched (skipping symlinks and non-game directories).
///
/// Returned paths are deterministically sorted.
pub fn discover_corpus_targets(root: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
    if !root.exists() {
        return Err(format!("corpus path does not exist: {}", root.display()));
    }
    if root.is_file() {
        if is_zip_path(root) {
            return Ok(vec![root.to_path_buf()]);
        }
        return Err(format!(
            "corpus path is neither a directory nor a .zip archive: {}",
            root.display()
        ));
    }
    if !root.is_dir() {
        return Err(format!(
            "corpus path is not a directory or .zip archive: {}",
            root.display()
        ));
    }
    if is_game_directory(root) {
        return Ok(vec![root.to_path_buf()]);
    }

    let mut targets = Vec::new();
    scan_corpus_dir(root, recursive, &mut targets)?;
    targets.sort();
    Ok(targets)
}
