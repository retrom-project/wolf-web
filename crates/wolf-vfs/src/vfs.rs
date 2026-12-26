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
use crate::source::{CountingReadSource, MemorySource, RandomAccessSource};
use crate::wolfx::{decrypt_wolfx, is_wolfx};
use encoding_rs::{BIG5, GBK, SHIFT_JIS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// Cumulative decoded/returned asset bytes read through `read_*` and `open_*source`.
    decoded_bytes: Arc<AtomicU64>,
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
            decoded_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Cumulative decoded/returned asset bytes read via `read_*` or `open_*source`.
    pub fn decoded_bytes(&self) -> u64 {
        self.decoded_bytes.load(Ordering::Relaxed)
    }

    pub fn options(&self) -> &ArchiveOptions {
        &self.options
    }

    pub fn limits(&self) -> &ArchiveLimits {
        &self.options.limits
    }

    /// Returns `true` when a WOLF Pro encryption key container (`GameFile.wolf` / `GameFile.data`)
    /// or explicit Pro key is active on this VFS.
    pub fn is_pro_mode(&self) -> bool {
        self.options.pro_key.is_some()
            || self.options.chacha_key.is_some()
            || self
                .options
                .extra_v8_key_strings
                .iter()
                .any(|(label, _)| label.starts_with("wolf-pro-"))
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
    ///
    /// On a non-ASCII miss, falls back to legacy CJK byte round-trip candidates (`Shift_JIS <->
    /// GBK/Big5`) so mixed-encoding asset references from localized WOLF 2.x `.dat` files resolve
    /// against their true archive/filesystem entries without mutating valid exact matches.
    fn resolve(&self, path: &str) -> Result<Option<&IndexedEntry>> {
        if let Some(entry) = self.resolve_direct(path)? {
            return Ok(Some(entry));
        }
        if !path.is_ascii() {
            for candidate in legacy_cjk_path_candidates(path) {
                if let Ok(Some(entry)) = self.resolve_direct(&candidate) {
                    return Ok(Some(entry));
                }
            }
        }
        Ok(None)
    }

    fn resolve_direct(&self, path: &str) -> Result<Option<&IndexedEntry>> {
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
        let bytes = match &entry.backing {
            EntryBacking::Archive {
                archive_index,
                inner_key,
            } => {
                let mounted = &self.archives[*archive_index];
                let dxa_entry: &DxaEntry = mounted
                    .archive
                    .get(inner_key)
                    .ok_or_else(|| VfsError::NotFound(entry.path.clone()))?;
                mounted.archive.read_entry(dxa_entry)?
            }
            EntryBacking::Loose { source, max_bytes } => {
                let len = usize::try_from(source.len()).map_err(|_| VfsError::BudgetExceeded {
                    kind: "loose file size",
                    actual: source.len(),
                    limit: *max_bytes as u64,
                })?;
                source.read_vec_at(0, len, *max_bytes)?
            }
        };
        self.decoded_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    fn open_source_raw(&self, path: &str) -> Result<Arc<dyn RandomAccessSource>> {
        let entry = self
            .resolve(path)?
            .ok_or_else(|| VfsError::NotFound(path.to_owned()))?;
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
                mounted.archive.open_entry_source(dxa_entry)
            }
            EntryBacking::Loose { source, .. } => Ok(Arc::clone(source)),
        }
    }

    /// Opens a streaming random-access view over a mounted asset without materializing
    /// uncompressed or edge-Huffman-only archive members (or loose files) in RAM.
    pub fn open_source(&self, path: &str) -> Result<Arc<dyn RandomAccessSource>> {
        let raw = self.open_source_raw(path)?;
        Ok(Arc::new(CountingReadSource::new(
            raw,
            Arc::clone(&self.decoded_bytes),
        )))
    }

    /// Opens a streaming random-access view over an asset, transparently decrypting it
    /// into a `MemorySource` only if its leading bytes carry the `WOLFX` container magic.
    pub fn open_wolfx_source(
        &self,
        path: &str,
        candidate_keys: &[&[u8]],
    ) -> Result<Arc<dyn RandomAccessSource>> {
        let src = self.open_source_raw(path)?;
        let mut magic = [0u8; 8];
        let n = src.read_at(0, &mut magic)?;
        let inner: Arc<dyn RandomAccessSource> = if is_wolfx(&magic[..n]) {
            let len = usize::try_from(src.len()).map_err(|_| VfsError::BudgetExceeded {
                kind: "wolfx file size",
                actual: src.len(),
                limit: self.options.limits.max_member_bytes as u64,
            })?;
            let raw = src.read_vec_at(0, len, self.options.limits.max_member_bytes)?;
            let plain = decrypt_wolfx(&raw, candidate_keys)?;
            Arc::new(MemorySource::new(plain))
        } else {
            src
        };
        Ok(Arc::new(CountingReadSource::new(
            inner,
            Arc::clone(&self.decoded_bytes),
        )))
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
        let fallback_hint = if self.archives.is_empty() && !all_entries.is_empty() {
            WolfVersionHint::Loose
        } else {
            WolfVersionHint::Unknown
        };
        let primary_hint = profiles
            .first()
            .map_or(fallback_hint, ArchiveProfile::wolf_version_hint);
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
        let Some((first_seg, _)) = entries[0].0.split_once('/') else {
            break;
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

/// Generates fallback candidate paths by round-tripping `path` across legacy WOLF 2.x CJK
/// codepages (`Shift_JIS <-> GBK/Big5`).
///
/// Localized WOLF 2.x `.dat` files sometimes contain GBK/Big5 filenames inside a file decoded as
/// CP932 (or vice versa), including multibyte trail byte `0x5C` (`\`) that may have been decoded
/// after a halfwidth katakana byte (`0xA1..=0xDF`) and optionally slash-normalized to `/`.
fn legacy_cjk_path_candidates(path: &str) -> Vec<String> {
    let mut inputs = vec![path.to_owned()];
    // If a caller already normalized `\` -> `/` on a misdecoded CP932 path where a GBK/Big5
    // `0x5C` trail byte followed a halfwidth katakana (`0xA1..=0xDF`), also try restoring `\`
    // immediately after halfwidth katakana characters.
    if path.contains('/') {
        let mut restored = String::with_capacity(path.len());
        let mut prev_hw_kana = false;
        let mut changed = false;
        for ch in path.chars() {
            if ch == '/' && prev_hw_kana {
                restored.push('\\');
                changed = true;
                prev_hw_kana = false;
            } else {
                restored.push(ch);
                prev_hw_kana = ('\u{FF61}'..='\u{FF9F}').contains(&ch);
            }
        }
        if changed {
            inputs.push(restored);
        }
    }

    let pairs = [
        (SHIFT_JIS, GBK),
        (SHIFT_JIS, BIG5),
        (GBK, SHIFT_JIS),
        (BIG5, SHIFT_JIS),
    ];
    let mut out = Vec::new();
    for src in &inputs {
        for (enc_from, dec_to) in pairs {
            let (raw_bytes, _, had_unmappable) = enc_from.encode(src);
            if had_unmappable {
                continue;
            }
            let (decoded, _, had_errors) = dec_to.decode(&raw_bytes);
            if !had_errors && decoded != path && !out.iter().any(|c: &String| c == decoded.as_ref())
            {
                out.push(decoded.into_owned());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests;
