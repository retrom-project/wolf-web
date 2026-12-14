//! Unified multi-layer virtual filesystem (`WolfVfs`) mounting loose files,
//! single `Data.wolf`, split `Data/*.wolf`, and patch overlay layers with
//! Windows case-insensitive NFC path resolution and streaming on-demand reads.

use crate::crypto::{
    BasicDataKind, ProDxArcKey, derive_pro_dxarc_key, unprotect_basic_data,
    unprotect_database_project,
};
use crate::dxa::{
    ArchiveLimits, ArchiveOptions, ArchiveProfile, DxaArchive, DxaEntry, WolfVersionHint,
};
use crate::error::{Result, VfsError};
use crate::path::{lookup_key, normalize_path, strip_data_prefix};
use crate::source::{MemorySource, RandomAccessSource};
use crate::wolfx::{decrypt_wolfx, is_wolfx};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Layer precedence for mounted VFS sources (higher wins on path collision).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MountPriority {
    /// Base `.wolf` / `.dxa` archives (lowest precedence).
    Archive = 10,
    /// Loose files alongside archives (overrides archives, matching WOLF engine behavior).
    Loose = 20,
    /// External patch / translation overlay (highest precedence).
    PatchOverlay = 30,
}

/// Summary metadata for a mounted archive inside `WolfVfs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountedArchiveInfo {
    pub mount_name: String,
    pub prefix: Option<String>,
    pub priority: MountPriority,
    pub profile: ArchiveProfile,
    pub entry_count: usize,
}

/// Public metadata for an effective file visible through `WolfVfs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VfsEntry {
    pub path: String,
    pub size: u64,
    pub mount_name: String,
    pub priority: MountPriority,
    pub archive_profile: Option<ArchiveProfile>,
}

/// High-level version and layout report derived strictly from mounted binary headers and structure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WolfVersionInfo {
    pub primary_hint: WolfVersionHint,
    pub profiles: Vec<ArchiveProfile>,
    pub archive_count: usize,
    pub is_split_archive: bool,
    pub has_game_ini: bool,
    pub has_wolfx_files: bool,
    pub total_entries: usize,
}

struct MountedArchive {
    mount_name: String,
    prefix: Option<String>,
    priority: MountPriority,
    archive: DxaArchive,
}

#[derive(Clone)]
enum EntryBacking {
    Archive {
        archive_index: usize,
        inner_key: String,
    },
    Loose {
        source: Arc<dyn RandomAccessSource>,
        max_bytes: usize,
    },
}

#[derive(Clone)]
struct IndexedEntry {
    path: String,
    size: u64,
    mount_id: usize,
    mount_name: String,
    priority: MountPriority,
    backing: EntryBacking,
}

/// Unified streaming WOLF virtual filesystem.
///
/// Supports mounting loose `RandomAccessSource`s, single `Data.wolf`, split `Data/*.wolf`,
/// and patch overlay layers in priority order with Windows case-insensitive NFC lookup
/// and seamless `Data/...` vs relative asset path resolution.
pub struct WolfVfs {
    options: ArchiveOptions,
    next_mount_id: usize,
    archives: Vec<MountedArchive>,
    /// Keyed by `lookup_key(&entry.path)` -> highest-priority winner for that exact normalized path.
    index: BTreeMap<String, IndexedEntry>,
}

impl Default for WolfVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl WolfVfs {
    pub fn new() -> Self {
        Self::with_options(ArchiveOptions::default())
    }

    pub fn with_options(options: ArchiveOptions) -> Self {
        Self {
            options,
            next_mount_id: 0,
            archives: Vec::new(),
            index: BTreeMap::new(),
        }
    }

    pub fn options(&self) -> &ArchiveOptions {
        &self.options
    }

    pub fn limits(&self) -> &ArchiveLimits {
        &self.options.limits
    }

    fn alloc_mount_id(&mut self) -> usize {
        let id = self.next_mount_id;
        self.next_mount_id += 1;
        id
    }

    fn apply_pro_dxarc_key(&mut self, derived: ProDxArcKey) {
        match derived {
            ProDxArcKey::V1KeyString(key_string) => {
                self.options
                    .extra_v8_key_strings
                    .insert(0, ("wolf-pro-v1".to_owned(), key_string));
            }
            ProDxArcKey::V2WolfCrypt {
                key_string,
                pro_key,
            } => {
                self.options
                    .extra_v8_key_strings
                    .insert(0, ("wolf-pro-v2".to_owned(), key_string));
                if self.options.pro_key.is_none() {
                    self.options.pro_key = Some(pro_key);
                }
            }
            ProDxArcKey::ChaCha20 { key, nonce } => {
                if self.options.chacha_key.is_none() {
                    self.options.chacha_key = Some((key, nonce));
                }
            }
        }
    }

    fn insert_entry(&mut self, entry: IndexedEntry) {
        let key = lookup_key(&entry.path);
        let replace = match self.index.get(&key) {
            None => true,
            Some(existing) => {
                (entry.priority, entry.mount_id) >= (existing.priority, existing.mount_id)
            }
        };
        if replace {
            self.index.insert(key, entry);
        }
    }

    /// Mounts an already-opened `DxaArchive` with an optional directory `prefix`
    /// (for example `Some("BasicData")` for split `Data/BasicData.wolf`, or `None` for single `Data.wolf`).
    pub fn mount_archive(
        &mut self,
        mount_name: impl Into<String>,
        prefix: Option<&str>,
        archive: DxaArchive,
        priority: MountPriority,
    ) -> Result<()> {
        let mount_name = mount_name.into();
        let mount_id = self.alloc_mount_id();
        let norm_prefix = match prefix {
            Some(p) if !p.is_empty() => Some(normalize_path(p)?),
            _ => None,
        };

        let archive_index = self.archives.len();
        let mut to_insert = Vec::with_capacity(archive.len());
        for entry in archive.entries() {
            let virtual_path = match &norm_prefix {
                Some(p) => normalize_path(&format!("{p}/{}", entry.path))?,
                None => entry.path.clone(),
            };
            to_insert.push(IndexedEntry {
                path: virtual_path,
                size: entry.size,
                mount_id,
                mount_name: mount_name.clone(),
                priority,
                backing: EntryBacking::Archive {
                    archive_index,
                    inner_key: lookup_key(&entry.path),
                },
            });
        }

        self.archives.push(MountedArchive {
            mount_name,
            prefix: norm_prefix,
            priority,
            archive,
        });

        for item in to_insert {
            self.insert_entry(item);
        }
        Ok(())
    }

    /// Opens and mounts a `.wolf` / `.dxa` archive from a `RandomAccessSource`.
    pub fn mount_archive_source(
        &mut self,
        mount_name: impl Into<String>,
        prefix: Option<&str>,
        source: Arc<dyn RandomAccessSource>,
        priority: MountPriority,
    ) -> Result<ArchiveProfile> {
        let archive = DxaArchive::open(source, &self.options)?;
        let profile = archive.profile().clone();
        self.mount_archive(mount_name, prefix, archive, priority)?;
        Ok(profile)
    }

    /// Mounts a single loose file backed by a lazy `RandomAccessSource`.
    pub fn mount_loose_source(
        &mut self,
        virtual_path: &str,
        source: Arc<dyn RandomAccessSource>,
        mount_name: impl Into<String>,
        priority: MountPriority,
    ) -> Result<()> {
        let normalized = normalize_path(virtual_path)?;
        let mount_id = self.alloc_mount_id();
        let size = source.len();
        self.insert_entry(IndexedEntry {
            path: normalized,
            size,
            mount_id,
            mount_name: mount_name.into(),
            priority,
            backing: EntryBacking::Loose {
                source,
                max_bytes: self.options.limits.max_member_bytes,
            },
        });
        Ok(())
    }

    /// Mounts an in-memory loose file buffer.
    pub fn mount_loose_bytes(
        &mut self,
        virtual_path: &str,
        bytes: impl Into<Arc<[u8]>>,
        mount_name: impl Into<String>,
        priority: MountPriority,
    ) -> Result<()> {
        let source = Arc::new(MemorySource::new(bytes));
        self.mount_loose_source(virtual_path, source, mount_name, priority)
    }

    /// Mounts a complete WOLF game package represented as `(relative_path, RandomAccessSource)` pairs
    /// (for example from a ZIP archive or browser/Retrom Content I/O manifest).
    ///
    /// Structural layout handling (zero game-specific rules):
    /// - Automatically strips a single wrapper root folder if every entry shares it
    ///   (e.g. `<folder>/Data.wolf` + `<folder>/Game.ini`).
    /// - Opens `Data.wolf` (at package root) with `prefix = None` at `MountPriority::Archive`.
    /// - Opens split `Data/<Stem>.wolf` with `prefix = Some(<Stem>)` at `MountPriority::Archive`.
    /// - Mounts all non-archive files lazily at `MountPriority::Loose`.
    pub fn mount_package_sources(
        &mut self,
        entries: Vec<(String, Arc<dyn RandomAccessSource>)>,
    ) -> Result<()> {
        let mut normalized: Vec<(String, Arc<dyn RandomAccessSource>)> =
            Vec::with_capacity(entries.len());
        for (raw_path, src) in entries {
            let trimmed = raw_path.trim_end_matches(['/', '\\']);
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(norm) = normalize_path(trimmed) {
                normalized.push((norm, src));
            }
        }

        // Detect and unwrap a single top-level wrapper directory (e.g. `SubDir/Data.wolf`).
        let unwrapped = unwrap_game_root_prefix(normalized);

        // Sort deterministically so mount order is reproducible across filesystems/ZIP central dirs.
        let mut sorted = unwrapped;
        sorted.sort_by(|a, b| a.0.cmp(&b.0));

        // Pre-scan for WOLF Pro key containers (`GameFile.wolf` or legacy `GameFile.data`,
        // at root or under `Data/`) before mounting any `.wolf` archive so derived keys are
        // active for `DxaArchive::open`.
        for (path, src) in &sorted {
            if is_pro_key_file(path) {
                let len = usize::try_from(src.len()).unwrap_or(usize::MAX);
                if len <= self.options.limits.max_metadata_bytes {
                    let bytes = src.read_vec_at(0, len, self.options.limits.max_metadata_bytes)?;
                    if let Ok(derived) = derive_pro_dxarc_key(&bytes) {
                        self.apply_pro_dxarc_key(derived);
                        break;
                    }
                }
            }
        }

        // Mount archives first, then loose files.
        let mut loose_files = Vec::new();
        for (path, src) in sorted {
            if is_pro_key_file(&path) {
                // Special WOLF Pro key container — never mount as a DXA archive.
                continue;
            }
            let lower = path.to_ascii_lowercase();
            if lower == "data.wolf" {
                self.mount_archive_source(&path, None, src, MountPriority::Archive)?;
            } else if let Some(rest) = strip_prefix_ignore_ascii_case(&path, "data/")
                && rest.to_ascii_lowercase().ends_with(".wolf")
                && !rest.contains('/')
            {
                let stem = &rest[..rest.len() - 5];
                self.mount_archive_source(&path, Some(stem), src, MountPriority::Archive)?;
            } else {
                loose_files.push((path, src));
            }
        }

        for (path, src) in loose_files {
            self.mount_loose_source(&path, src, "loose", MountPriority::Loose)?;
        }

        Ok(())
    }

    /// Mounts a patch overlay package represented as `(relative_path, RandomAccessSource)` pairs
    /// at `MountPriority::PatchOverlay` (overriding both loose files and archives).
    pub fn mount_patch_sources(
        &mut self,
        mount_name: impl Into<String>,
        entries: Vec<(String, Arc<dyn RandomAccessSource>)>,
    ) -> Result<()> {
        let mount_name = mount_name.into();
        let mut sorted = Vec::with_capacity(entries.len());
        for (raw_path, src) in entries {
            let trimmed = raw_path.trim_end_matches(['/', '\\']);
            if trimmed.is_empty() {
                continue;
            }
            sorted.push((normalize_path(trimmed)?, src));
        }
        sorted.sort_by(|a, b| a.0.cmp(&b.0));

        for (path, src) in sorted {
            self.mount_loose_source(&path, src, mount_name.clone(), MountPriority::PatchOverlay)?;
        }
        Ok(())
    }

    /// Convenience desktop/CLI helper to mount a host filesystem directory lazily via `FileSource`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn mount_host_dir(
        &mut self,
        root: impl AsRef<std::path::Path>,
        priority: MountPriority,
    ) -> Result<()> {
        use crate::source::FileSource;
        let root = root.as_ref();
        if !root.is_dir() {
            return Err(VfsError::Io(format!(
                "mount path '{}' is not a directory",
                root.display()
            )));
        }

        let mut collected = Vec::new();
        collect_host_files(root, root, &mut collected)?;

        let mut sources = Vec::with_capacity(collected.len());
        for (rel, full) in collected {
            let src: Arc<dyn RandomAccessSource> = Arc::new(FileSource::open(&full)?);
            sources.push((rel, src));
        }

        match priority {
            MountPriority::PatchOverlay => self.mount_patch_sources("host-patch", sources),
            MountPriority::Archive | MountPriority::Loose => self.mount_package_sources(sources),
        }
    }

    /// Resolves a virtual path using Windows case-insensitive NFC folding, seamlessly handling
    /// both `BasicData/...` and `Data/BasicData/...` lookups while respecting layer priority.
    fn resolve(&self, path: &str) -> Result<Option<&IndexedEntry>> {
        let norm = normalize_path(path)?;
        let exact_key = lookup_key(&norm);
        let alt_key = if norm.len() > 5 && norm.as_bytes()[..5].eq_ignore_ascii_case(b"data/") {
            lookup_key(strip_data_prefix(&norm))
        } else {
            lookup_key(&format!("data/{norm}"))
        };

        let exact = self.index.get(&exact_key);
        let alt = if alt_key != exact_key {
            self.index.get(&alt_key)
        } else {
            None
        };

        let chosen = match (exact, alt) {
            (Some(a), Some(b)) => {
                if (b.priority, b.mount_id) > (a.priority, a.mount_id) {
                    Some(b)
                } else {
                    Some(a)
                }
            }
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        Ok(chosen)
    }

    fn read_indexed(&self, entry: &IndexedEntry) -> Result<Vec<u8>> {
        match &entry.backing {
            EntryBacking::Archive {
                archive_index,
                inner_key,
            } => {
                let mounted = &self.archives[*archive_index];
                let dxa_entry: &DxaEntry = mounted
                    .archive
                    .get(inner_key)
                    .ok_or_else(|| VfsError::NotFound(entry.path.clone()))?;
                mounted.archive.read_entry(dxa_entry)
            }
            EntryBacking::Loose { source, max_bytes } => {
                let len = usize::try_from(source.len()).map_err(|_| VfsError::BudgetExceeded {
                    kind: "loose file size",
                    actual: source.len(),
                    limit: *max_bytes as u64,
                })?;
                source.read_vec_at(0, len, *max_bytes)
            }
        }
    }

    /// Reads the exact raw bytes of a mounted asset (archive member or loose file) on demand.
    pub fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let entry = self
            .resolve(path)?
            .ok_or_else(|| VfsError::NotFound(path.to_owned()))?;
        self.read_indexed(entry)
    }

    /// Reads a BasicData `.dat` asset and removes any encrypted guidelines notice or
    /// WOLF Pro / v2.0x inner `.dat` protection so `wolf-data` receives a clean payload.
    pub fn read_basic_data(&self, path: &str, kind: BasicDataKind) -> Result<Vec<u8>> {
        let raw = self.read_bytes(path)?;
        unprotect_basic_data(&raw, kind)
    }

    /// Reads a BasicData `.dat` or `.project` asset, inferring `BasicDataKind` / Pro `.project`
    /// protection from its filename when applicable.
    pub fn read_basic_data_auto(&self, path: &str) -> Result<Vec<u8>> {
        let raw = self.read_bytes(path)?;
        if let Some(kind) = BasicDataKind::from_path(path) {
            unprotect_basic_data(&raw, kind)
        } else if path.to_ascii_lowercase().ends_with(".project") {
            Ok(unprotect_database_project(&raw))
        } else {
            Ok(raw)
        }
    }

    /// Reads an asset and transparently decrypts it if it carries the `WOLFX` container magic.
    pub fn read_wolfx(&self, path: &str, candidate_keys: &[&[u8]]) -> Result<Vec<u8>> {
        let raw = self.read_bytes(path)?;
        if is_wolfx(&raw) {
            decrypt_wolfx(&raw, candidate_keys)
        } else {
            Ok(raw)
        }
    }

    /// Returns `true` if `path` exists in any mounted layer (case-insensitive NFC, `Data/`-aware).
    pub fn exists(&self, path: &str) -> bool {
        matches!(self.resolve(path), Ok(Some(_)))
    }

    /// Returns deduplicated, sorted effective entries across all mounted layers.
    pub fn entries(&self) -> Vec<VfsEntry> {
        // Deduplicate paths that collide across `Data/X` and `X`, keeping the highest-priority winner.
        let mut effective: BTreeMap<String, &IndexedEntry> = BTreeMap::new();
        for entry in self.index.values() {
            let dedup_key = lookup_key(strip_data_prefix(&entry.path));
            let replace = match effective.get(&dedup_key) {
                None => true,
                Some(prev) => (entry.priority, entry.mount_id) > (prev.priority, prev.mount_id),
            };
            if replace {
                effective.insert(dedup_key, entry);
            }
        }

        let mut out: Vec<VfsEntry> = effective
            .into_values()
            .map(|e| VfsEntry {
                path: e.path.clone(),
                size: e.size,
                mount_name: e.mount_name.clone(),
                priority: e.priority,
                archive_profile: match &e.backing {
                    EntryBacking::Archive { archive_index, .. } => {
                        Some(self.archives[*archive_index].archive.profile().clone())
                    }
                    EntryBacking::Loose { .. } => None,
                },
            })
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// Lists sorted virtual paths matching directory `prefix` (case-insensitive NFC).
    ///
    /// Passing `""` lists all effective entries. Passing `"MapData"` or `"Data/MapData"`
    /// matches entries under both `MapData/...` and `Data/MapData/...`.
    pub fn list(&self, prefix: &str) -> Vec<String> {
        let trimmed = prefix.trim_matches(['/', '\\']);
        if trimmed.is_empty() {
            return self.entries().into_iter().map(|e| e.path).collect();
        }
        let Ok(norm) = normalize_path(trimmed) else {
            return Vec::new();
        };
        let stripped_prefix = lookup_key(strip_data_prefix(&norm));
        let needle = format!("{stripped_prefix}/");

        let mut paths: Vec<String> = self
            .entries()
            .into_iter()
            .filter_map(|e| {
                let candidate = lookup_key(strip_data_prefix(&e.path));
                if candidate == stripped_prefix || candidate.starts_with(&needle) {
                    Some(e.path)
                } else {
                    None
                }
            })
            .collect();
        paths.sort();
        paths
    }

    /// Lists metadata for every mounted DXArchive.
    pub fn mounted_archives(&self) -> Vec<MountedArchiveInfo> {
        self.archives
            .iter()
            .map(|m| MountedArchiveInfo {
                mount_name: m.mount_name.clone(),
                prefix: m.prefix.clone(),
                priority: m.priority,
                profile: m.archive.profile().clone(),
                entry_count: m.archive.len(),
            })
            .collect()
    }

    /// Detects the WOLF RPG Editor generation and archive layout from mounted headers and structure.
    pub fn detect_wolf_version(&self) -> WolfVersionInfo {
        let mut profiles: Vec<ArchiveProfile> = Vec::new();
        for m in &self.archives {
            let p = m.archive.profile();
            if !profiles.contains(p) {
                profiles.push(p.clone());
            }
        }
        let all_entries = self.entries();
        let primary_hint = profiles
            .first()
            .map(ArchiveProfile::wolf_version_hint)
            .unwrap_or_else(|| {
                if self.archives.is_empty() && !all_entries.is_empty() {
                    WolfVersionHint::Loose
                } else {
                    WolfVersionHint::Unknown
                }
            });
        let is_split_archive = self.archives.iter().any(|m| m.prefix.is_some());
        let has_game_ini = self.exists("Game.ini");
        let has_wolfx_files = all_entries
            .iter()
            .any(|e| e.path.to_ascii_lowercase().ends_with(".wolfx"));

        WolfVersionInfo {
            primary_hint,
            profiles,
            archive_count: self.archives.len(),
            is_split_archive,
            has_game_ini,
            has_wolfx_files,
            total_entries: all_entries.len(),
        }
    }

    /// Computes a deterministic BLAKE3 hex digest for asset content identity.
    pub fn content_blake3(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Unwraps redundant packaging wrapper directories from mounted game entries:
/// 1. Strips any shared top-level wrapper folder (up to 4 levels deep) unless it is a WOLF
///    root asset directory (`Data`, `BasicData`, `MapData`).
/// 2. If the resulting root still lacks WOLF game markers (`Data.wolf`, `Data/*.wolf`,
///    `BasicData/Game.dat`, `Data/BasicData/Game.dat`, or root `Game.dat`), searches nested
///    subdirectories up to depth 4 (e.g. `Gravity/Start.exe` alongside `Gravity/Gravity/Data.wolf`
///    + `Gravity/Gravity/Game.dat`) and selects the shallowest highest-confidence game root.
fn unwrap_game_root_prefix(
    mut entries: Vec<(String, Arc<dyn RandomAccessSource>)>,
) -> Vec<(String, Arc<dyn RandomAccessSource>)> {
    if entries.is_empty() {
        return entries;
    }

    // Phase 1: unwrap trivial shared wrapper directories (up to 4 levels).
    for _ in 0..4 {
        let first_seg = match entries[0].0.split_once('/') {
            Some((seg, _)) => seg,
            None => break,
        };
        if first_seg.eq_ignore_ascii_case("data")
            || first_seg.eq_ignore_ascii_case("basicdata")
            || first_seg.eq_ignore_ascii_case("mapdata")
        {
            break;
        }
        let prefix = format!("{first_seg}/");
        if entries.iter().all(|(p, _)| p.starts_with(&prefix)) {
            entries = entries
                .into_iter()
                .map(|(p, src)| (p[prefix.len()..].to_owned(), src))
                .collect();
        } else {
            break;
        }
    }

    // Phase 2: if root already has a WOLF game marker, keep as-is.
    if root_marker_score(&entries, "") > 0 {
        return entries;
    }

    // Phase 3: bounded recursive marker search (depth <= 4) for nested game roots.
    let mut candidate_dirs: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (path, _) in &entries {
        let mut prefix = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        let max_depth = parts.len().saturating_sub(1).min(4);
        for seg in &parts[..max_depth] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if seen.insert(prefix.clone()) {
                candidate_dirs.push(prefix.clone());
            }
        }
    }

    let mut best: Option<(u8, bool, usize, String)> = None;
    for dir in candidate_dirs {
        let prefix = format!("{dir}/");
        let score = root_marker_score(&entries, &prefix);
        if score == 0 {
            continue;
        }
        let is_backup = dir
            .split('/')
            .any(|seg| seg.to_ascii_lowercase().contains("backup"));
        let depth = dir.matches('/').count() + 1;
        let better = match &best {
            None => true,
            Some((best_score, best_backup, best_depth, best_dir)) => {
                (!is_backup && *best_backup)
                    || (is_backup == *best_backup
                        && (score > *best_score
                            || (score == *best_score
                                && (depth < *best_depth
                                    || (depth == *best_depth && dir < *best_dir)))))
            }
        };
        if better {
            best = Some((score, is_backup, depth, dir));
        }
    }

    if let Some((_, _, _, dir)) = best {
        let prefix = format!("{dir}/");
        entries
            .into_iter()
            .filter_map(|(p, src)| p.strip_prefix(&prefix).map(|rest| (rest.to_owned(), src)))
            .collect()
    } else {
        entries
    }
}

fn root_marker_score(entries: &[(String, Arc<dyn RandomAccessSource>)], prefix: &str) -> u8 {
    let mut score = 0u8;
    for (path, _) in entries {
        let Some(rel) = path.strip_prefix(prefix) else {
            continue;
        };
        if rel.eq_ignore_ascii_case("Data/BasicData/Game.dat")
            || rel.eq_ignore_ascii_case("BasicData/Game.dat")
        {
            score = score.max(3);
        } else if rel.eq_ignore_ascii_case("Data.wolf")
            || (!rel.contains('/') && rel.to_ascii_lowercase().ends_with(".wolf"))
            || (strip_prefix_ignore_ascii_case(rel, "Data/").is_some_and(|rest| {
                !rest.contains('/') && rest.to_ascii_lowercase().ends_with(".wolf")
            }))
        {
            score = score.max(2);
        } else if rel.eq_ignore_ascii_case("Game.dat") {
            score = score.max(1);
        }
    }
    score
}

#[cfg(not(target_arch = "wasm32"))]
fn collect_host_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_host_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| VfsError::Io(e.to_string()))?;
            let rel_str = rel
                .to_str()
                .ok_or_else(|| VfsError::Encoding("non-UTF-8 host filename".into()))?;
            out.push((rel_str.replace('\\', "/"), path));
        }
    }
    Ok(())
}

fn is_pro_key_file(path: &str) -> bool {
    path.eq_ignore_ascii_case("gamefile.wolf")
        || path.eq_ignore_ascii_case("data/gamefile.wolf")
        || path.eq_ignore_ascii_case("gamefile.data")
        || path.eq_ignore_ascii_case("data/gamefile.data")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_precedence_and_data_prefix_aliasing() {
        let mut vfs = WolfVfs::new();
        vfs.mount_loose_bytes(
            "BasicData/Game.dat",
            b"archive-ver".as_slice(),
            "Data.wolf",
            MountPriority::Archive,
        )
        .unwrap();
        vfs.mount_loose_bytes(
            "Data/BasicData/Game.dat",
            b"loose-ver".as_slice(),
            "loose",
            MountPriority::Loose,
        )
        .unwrap();
        // Loose beats Archive regardless of whether caller uses `Data/` prefix or not!
        assert_eq!(vfs.read_bytes("BasicData/Game.dat").unwrap(), b"loose-ver");
        assert_eq!(
            vfs.read_bytes("Data/BasicData/Game.dat").unwrap(),
            b"loose-ver"
        );
        assert_eq!(vfs.read_bytes(r"BASICDATA\game.dat").unwrap(), b"loose-ver");

        // PatchOverlay beats Loose!
        vfs.mount_loose_bytes(
            "BasicData/Game.dat",
            b"patch-ver".as_slice(),
            "zh-patch",
            MountPriority::PatchOverlay,
        )
        .unwrap();
        assert_eq!(vfs.read_bytes("BasicData/Game.dat").unwrap(), b"patch-ver");
        assert_eq!(
            vfs.read_bytes("Data/BasicData/Game.dat").unwrap(),
            b"patch-ver"
        );

        // Deduplicated listing returns single effective entry
        let listed = vfs.list("BasicData");
        assert_eq!(listed.len(), 1);
        assert_eq!(vfs.list("Data/BasicData").len(), 1);
    }

    #[test]
    fn unicode_nfc_case_insensitive_lookup() {
        let mut vfs = WolfVfs::new();
        // NFD decomposed 'é' (e + combining acute) mounted; NFC precomposed queried
        vfs.mount_loose_bytes(
            "Picture/Cafe\u{0301}.PNG",
            b"png-bytes".as_slice(),
            "loose",
            MountPriority::Loose,
        )
        .unwrap();
        assert!(vfs.exists("picture/caf\u{00e9}.png"));
        assert_eq!(
            vfs.read_bytes("Data/picture/CAF\u{00c9}.png").unwrap(),
            b"png-bytes"
        );
    }

    #[test]
    fn unwraps_single_nested_wrapper_folder_only() {
        let mut vfs = WolfVfs::new();
        let entries = vec![
            (
                "MyGame/Game.ini".to_owned(),
                Arc::new(MemorySource::new(b"[Game]".as_slice())) as Arc<dyn RandomAccessSource>,
            ),
            (
                "MyGame/Data/Font.ttf".to_owned(),
                Arc::new(MemorySource::new(b"font".as_slice())) as Arc<dyn RandomAccessSource>,
            ),
        ];
        vfs.mount_package_sources(entries).unwrap();
        assert!(vfs.exists("Game.ini"));
        assert!(vfs.exists("Data/Font.ttf"));
        assert!(vfs.exists("Font.ttf"));
    }

    #[test]
    fn skips_gamefile_wolf_as_key_container_and_extracts_pro_key() {
        // Synthetic `GameFile.wolf` (Pro ChaCha20 `0xF1` variant) + normal loose `Game.ini`.
        // Verifies `GameFile.wolf` is never treated as a DXA archive and populates `options`.
        let mut gf = vec![0u8; 128];
        gf[0] = 0xF1;
        let mut vfs = WolfVfs::new();
        let entries = vec![
            (
                "Data/GameFile.wolf".to_owned(),
                Arc::new(MemorySource::new(gf)) as Arc<dyn RandomAccessSource>,
            ),
            (
                "Game.ini".to_owned(),
                Arc::new(MemorySource::new(b"[Game]".as_slice())) as Arc<dyn RandomAccessSource>,
            ),
        ];
        vfs.mount_package_sources(entries).unwrap();
        assert!(vfs.options().chacha_key.is_some());
        assert!(vfs.exists("Game.ini"));
        assert!(!vfs.exists("Data/GameFile.wolf"));
    }

    #[test]
    fn reports_loose_version_hint_when_no_archives_mounted() {
        let mut vfs = WolfVfs::new();
        vfs.mount_loose_bytes(
            "BasicData/Game.dat",
            b"loose-game-dat".as_slice(),
            "loose",
            MountPriority::Loose,
        )
        .unwrap();
        let info = vfs.detect_wolf_version();
        assert_eq!(info.primary_hint, WolfVersionHint::Loose);
        assert_eq!(info.archive_count, 0);
        assert_eq!(info.total_entries, 1);

        let empty_vfs = WolfVfs::new();
        assert_eq!(
            empty_vfs.detect_wolf_version().primary_hint,
            WolfVersionHint::Unknown
        );
    }

    #[test]
    fn mounts_split_data_wolf_archives_with_caller_supplied_custom_v8_key() {
        let custom_key = b"caller-supplied-custom-v8-key";
        let basic_arc = crate::dxa::tests::build_synthetic_key7_v8(b"basic-payload", custom_key);
        let bgm_arc = crate::dxa::tests::build_synthetic_key7_v8(b"bgm-payload", custom_key);
        let entries = vec![
            (
                "Data/BasicData.wolf".to_owned(),
                Arc::new(MemorySource::new(basic_arc)) as Arc<dyn RandomAccessSource>,
            ),
            (
                "Data/BGM.wolf".to_owned(),
                Arc::new(MemorySource::new(bgm_arc)) as Arc<dyn RandomAccessSource>,
            ),
        ];

        // Without custom key, mounting fails cleanly with an actionable key message.
        let mut default_vfs = WolfVfs::new();
        let err = default_vfs
            .mount_package_sources(entries.clone())
            .unwrap_err();
        assert!(
            err.to_string().contains("--dxa-key"),
            "unexpected error: {err}"
        );

        // With caller-supplied custom key via ArchiveOptions, split Data/*.wolf mounts cleanly.
        let opts = ArchiveOptions {
            extra_v8_key_strings: vec![("custom".to_owned(), custom_key.to_vec())],
            ..ArchiveOptions::default()
        };
        let mut keyed_vfs = WolfVfs::with_options(opts);
        keyed_vfs.mount_package_sources(entries).unwrap();
        let ver = keyed_vfs.detect_wolf_version();
        assert!(ver.is_split_archive);
        assert_eq!(ver.archive_count, 2);
        assert_eq!(
            keyed_vfs.read_bytes("BasicData/Test.bin").unwrap(),
            b"basic-payload"
        );
        assert_eq!(
            keyed_vfs.read_bytes("Data/BGM/Test.bin").unwrap(),
            b"bgm-payload"
        );
    }

    #[test]
    fn mounts_split_data_wolf_archives_with_legacy_gamefile_data_key_container() {
        let derived_key = b"auto-gamefile-data-key";
        let mut gfd = vec![0x33u8; 17_726];
        gfd[..8].copy_from_slice(&[0xE5, 0xED, 0xA1, 0x9C, 0xBA, 0x5F, 0x9A, 0x63]);
        gfd[9] = derived_key.len() as u8;
        gfd[10..15].copy_from_slice(b"wolf\0");
        let step = (17_705usize - 1_000) / derived_key.len();
        for (i, &b) in derived_key.iter().enumerate() {
            gfd[20 + i * step] = b;
        }
        let mut rng = crate::crypto::MsvcRng::new(u32::from(gfd[4]));
        for byte in &mut gfd[10..17_725] {
            *byte ^= (rng.next_u15() >> 12) as u8;
        }
        gfd[17_725] = 0x91;

        let basic_arc = crate::dxa::tests::build_synthetic_key7_v8(b"owh-basic", derived_key);
        let bgm_arc = crate::dxa::tests::build_synthetic_key7_v8(b"owh-bgm", derived_key);
        let entries = vec![
            (
                "Data/GameFile.data".to_owned(),
                Arc::new(MemorySource::new(gfd)) as Arc<dyn RandomAccessSource>,
            ),
            (
                "Data/BasicData.wolf".to_owned(),
                Arc::new(MemorySource::new(basic_arc)) as Arc<dyn RandomAccessSource>,
            ),
            (
                "Data/BGM.wolf".to_owned(),
                Arc::new(MemorySource::new(bgm_arc)) as Arc<dyn RandomAccessSource>,
            ),
        ];

        let mut vfs = WolfVfs::new();
        vfs.mount_package_sources(entries).unwrap();
        assert!(!vfs.exists("Data/GameFile.data"));
        assert_eq!(vfs.read_bytes("BasicData/Test.bin").unwrap(), b"owh-basic");
        assert_eq!(vfs.read_bytes("BGM/Test.bin").unwrap(), b"owh-bgm");
    }

    #[test]
    fn issue28_unwraps_nested_game_root_alongside_outer_launcher_exe() {
        let entries = vec![
            (
                "Gravity/Start.exe".to_owned(),
                Arc::new(MemorySource::new(b"launcher".to_vec())) as Arc<dyn RandomAccessSource>,
            ),
            (
                "Gravity/Gravity/Game.dat".to_owned(),
                Arc::new(MemorySource::new(b"game-dat".to_vec())) as Arc<dyn RandomAccessSource>,
            ),
            (
                "Gravity/Gravity/Data/BasicData/Game.dat".to_owned(),
                Arc::new(MemorySource::new(b"basic-game-dat".to_vec()))
                    as Arc<dyn RandomAccessSource>,
            ),
            (
                "Gravity/Gravity/Data/MapData/Map000.mps".to_owned(),
                Arc::new(MemorySource::new(b"map0".to_vec())) as Arc<dyn RandomAccessSource>,
            ),
        ];

        let mut vfs = WolfVfs::new();
        vfs.mount_package_sources(entries).unwrap();
        assert_eq!(
            vfs.read_bytes("BasicData/Game.dat").unwrap(),
            b"basic-game-dat"
        );
        assert_eq!(vfs.read_bytes("MapData/Map000.mps").unwrap(), b"map0");
    }
}
