//! Multi-generation streaming DXArchive (`DXA` v3/v4/v5, v6, and v8) reader built directly
//! on `RandomAccessSource` (`read_at`).
//!
//! Only archive headers and directory metadata are loaded at open time; individual members
//! are sought, decrypted, and decompressed on demand with strict size budgets.

use crate::compression::{decode_dx_huffman, decode_dx_lz, decode_segmented_huffman};
use crate::crypto::{
    aes_body_len_for_version, crypt_addresses, derive_classic_dxa_key12, derive_dxa8_key7,
    init_wolf_crypt_key, wolf_chacha20_xor, wolf_crypt_xor, xor_cyclic_12, xor_cyclic_7, WolfAes,
    WOLF_CHACHA20_V1_KEY, WOLF_CHACHA20_V1_NONCE, WOLF_V201_CLASSIC_SOURCE,
    WOLF_V210_CLASSIC_SOURCE, WOLF_V220_CLASSIC_SOURCE, WOLF_V2225_KEY_STRING,
    WOLF_V300_KEY_STRING, WOLF_V314_KEY_STRING, WOLF_V331_KEY_STRING, WOLF_V350_KEY_STRING,
};
use crate::error::{Result, VfsError};
use crate::path::{lookup_key, normalize_path};
use crate::source::RandomAccessSource;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Resource limits enforced while opening and reading a DXArchive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveLimits {
    pub max_metadata_bytes: usize,
    pub max_member_bytes: usize,
    pub max_total_decoded_bytes: u64,
    pub max_entries: usize,
    pub max_depth: usize,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_metadata_bytes: 32 << 20,
            max_member_bytes: 256 << 20,
            max_total_decoded_bytes: 4 << 30,
            max_entries: 100_000,
            max_depth: 64,
        }
    }
}

/// Optional archive-opening configuration (limits plus caller-supplied custom keys).
#[derive(Debug, Clone, Default)]
pub struct ArchiveOptions {
    pub limits: ArchiveLimits,
    /// Additional 12-byte classic DXA v3/v5/v6 source keys `(label, source_bytes)`.
    pub extra_classic_keys: Vec<(String, Vec<u8>)>,
    /// Additional DXA v8 key strings `(label, key_bytes)`.
    pub extra_v8_key_strings: Vec<(String, Vec<u8>)>,
    /// Optional 4-byte WOLF Pro key for `crypt_version >= 1000`.
    pub pro_key: Option<[u8; 4]>,
    /// Optional ChaCha20 `(key, nonce)` override for `crypt_version == 0x64` / `0xC8`.
    pub chacha_key: Option<([u8; 32], [u8; 12])>,
}

/// High-level WOLF RPG Editor generation inferred from archive headers and encryption profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WolfVersionHint {
    V2_01,
    V2_10,
    V2_20,
    V2_225,
    V3_00,
    V3_14,
    V3_31,
    V3_50,
    Pro,
    ChaCha20,
    Unencrypted,
    /// Unpacked loose `Data/` directory with no `.wolf` archive containers.
    Loose,
    Unknown,
}

/// Detected DXArchive container format and encryption profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveProfile {
    DxaV5 {
        format_version: u16,
        key_label: String,
    },
    DxaV6 {
        key_label: String,
    },
    DxaV8Key7 {
        crypt_version: u16,
        key_label: String,
    },
    DxaV8WolfCrypt {
        crypt_version: u16,
        pro_protected: bool,
    },
    DxaV8ChaCha20 {
        crypt_version: u16,
    },
    DxaV8Plain,
}

impl ArchiveProfile {
    /// Returns the WOLF RPG Editor generation implied by this archive's binary header/key profile.
    pub fn wolf_version_hint(&self) -> WolfVersionHint {
        match self {
            Self::DxaV5 { key_label, .. } => match key_label.as_str() {
                "wolf-v2.01" => WolfVersionHint::V2_01,
                "wolf-v2.10" => WolfVersionHint::V2_10,
                _ => WolfVersionHint::Unknown,
            },
            Self::DxaV6 { key_label } => match key_label.as_str() {
                "wolf-v2.20" => WolfVersionHint::V2_20,
                _ => WolfVersionHint::Unknown,
            },
            Self::DxaV8Key7 { crypt_version, .. } => match *crypt_version {
                0x0000 => WolfVersionHint::V2_225,
                0x012C => WolfVersionHint::V3_00,
                0x013A => WolfVersionHint::V3_14,
                _ => WolfVersionHint::Unknown,
            },
            Self::DxaV8WolfCrypt {
                crypt_version,
                pro_protected,
            } => {
                if *pro_protected || *crypt_version >= 1000 {
                    WolfVersionHint::Pro
                } else {
                    match *crypt_version {
                        0x014B => WolfVersionHint::V3_31,
                        0x015E => WolfVersionHint::V3_50,
                        _ => WolfVersionHint::Unknown,
                    }
                }
            }
            Self::DxaV8ChaCha20 { .. } => WolfVersionHint::ChaCha20,
            Self::DxaV8Plain => WolfVersionHint::Unencrypted,
        }
    }
}

/// Metadata for a single file member inside a `DxaArchive`.
#[derive(Debug, Clone, Serialize)]
pub struct DxaEntry {
    pub path: String,
    pub raw_name: Vec<u8>,
    pub attributes: u64,
    pub times: [u64; 3],
    pub data_offset: u64,
    pub size: u64,
    pub lz_size: Option<u64>,
    pub huffman_size: Option<u64>,
    /// Uppercase filename + uppercase parent directory names (bottom-up) for DXA v8 7-byte per-file keys.
    #[serde(skip)]
    pub(crate) upper_key_components: Vec<Vec<u8>>,
}

enum DxaCipher {
    /// DXA v3/v4/v5: 12-byte XOR indexed by file-absolute byte offset.
    ClassicV5([u8; 12]),
    /// DXA v6: 12-byte XOR indexed from byte 0 of each region/member.
    ClassicV6([u8; 12]),
    /// DXA v8 standard (`flags == 0`, `0x12C`, `0x13A`): 7-byte CRC key derived per member.
    V8Key7(Vec<u8>),
    /// DXA v8 WolfCrypt (`0x14B`, `0x15E`, Pro `>= 1000`): outer XOR + AES body prefix + inner XOR.
    V8WolfCrypt {
        crypt_version: u16,
        outer_key: Box<[u8; 768]>,
        inner_key: Box<[u8; 768]>,
        aes: WolfAes,
        body_len: u64,
        archive_len: u64,
    },
    /// DXA v8 ChaCha20 (`0x64` / `0xC8`).
    V8ChaCha20 {
        key: [u8; 32],
        nonce: [u8; 12],
    },
    /// Unencrypted DXA v8 (`DXA_FLAG_NO_KEY`).
    V8Plain,
}

/// Streaming read-only DXArchive supporting DXA v3/v4/v5, v6, and v8.
pub struct DxaArchive {
    source: Arc<dyn RandomAccessSource>,
    profile: ArchiveProfile,
    cipher: DxaCipher,
    huffman_kb: u8,
    data_start: u64,
    data_end: u64,
    limits: ArchiveLimits,
    /// Keyed by `lookup_key(&entry.path)` for case-insensitive NFC lookups.
    entries: BTreeMap<String, DxaEntry>,
}

fn corrupt(detail: impl Into<String>) -> VfsError {
    VfsError::CorruptArchive {
        context: "dxa",
        detail: detail.into(),
    }
}

fn slice_range(data: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    let end = at
        .checked_add(len)
        .ok_or_else(|| corrupt("metadata slice offset overflow"))?;
    data.get(at..end)
        .ok_or_else(|| corrupt(format!("metadata range {at}..{end} out of bounds ({})", data.len())))
}

fn read_u16_le(data: &[u8], at: usize) -> Result<u16> {
    let b = slice_range(data, at, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32_le(data: &[u8], at: usize) -> Result<u32> {
    let b = slice_range(data, at, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64_le(data: &[u8], at: usize) -> Result<u64> {
    let b = slice_range(data, at, 8)?;
    Ok(u64::from_le_bytes(b.try_into().unwrap()))
}

fn decode_entry_name(raw: &[u8], code_page: u32) -> Result<String> {
    if raw.is_ascii() {
        return Ok(std::str::from_utf8(raw)
            .map_err(|e| VfsError::Encoding(e.to_string()))?
            .to_owned());
    }

    let primary = match code_page {
        65001 => {
            if let Ok(s) = std::str::from_utf8(raw) {
                return Ok(s.to_owned());
            }
            encoding_rs::SHIFT_JIS
        }
        936 => encoding_rs::GBK,
        950 => encoding_rs::BIG5,
        _ => encoding_rs::SHIFT_JIS,
    };

    if let Some(s) = primary.decode_without_bom_handling_and_without_replacement(raw) {
        return Ok(s.into_owned());
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return Ok(s.to_owned());
    }
    for enc in [encoding_rs::GBK, encoding_rs::BIG5, encoding_rs::SHIFT_JIS] {
        if let Some(s) = enc.decode_without_bom_handling_and_without_replacement(raw) {
            return Ok(s.into_owned());
        }
    }

    let (cow, _) = primary.decode_without_bom_handling(raw);
    Ok(cow.into_owned())
}

#[derive(Clone, Copy)]
enum IndexLayout {
    V5, // 16-byte dir, 44-byte file (u32 offsets)
    V6, // 32-byte dir, 64-byte file (u64 offsets, no huffman_size)
    V8, // 32-byte dir, 72-byte file (u64 offsets + huffman_size)
}

#[allow(clippy::too_many_arguments)]
fn parse_directory_index(
    meta: &[u8],
    file_start: usize,
    dir_start: usize,
    data_start: u64,
    data_end: u64,
    huffman_kb: u8,
    code_page: u32,
    layout: IndexLayout,
    store_upper_keys: bool,
    limits: &ArchiveLimits,
) -> Result<BTreeMap<String, DxaEntry>> {
    let names = slice_range(meta, 0, file_start)?;
    let files = slice_range(meta, file_start, dir_start.saturating_sub(file_start))?;
    let dirs = &meta[dir_start..];

    let (dir_rec_size, file_rec_size) = match layout {
        IndexLayout::V5 => (16usize, 44usize),
        IndexLayout::V6 => (32usize, 64usize),
        IndexLayout::V8 => (32usize, 72usize),
    };

    let mut entries: BTreeMap<String, DxaEntry> = BTreeMap::new();
    let mut seen_dirs = BTreeSet::new();
    let mut seen_files = BTreeSet::new();
    let mut stack: Vec<(usize, String, Vec<Vec<u8>>, usize)> =
        vec![(0, String::new(), Vec::new(), 0)];
    let mut total_decoded = 0u64;
    let mut total_records = 0usize;

    while let Some((dir_off, parent_path, parent_upper_dirs, depth)) = stack.pop() {
        if depth > limits.max_depth {
            return Err(corrupt(format!("directory depth exceeds {}", limits.max_depth)));
        }
        if !seen_dirs.insert(dir_off) {
            return Err(corrupt(format!("directory cycle at offset {dir_off}")));
        }
        if dir_off % dir_rec_size != 0 {
            return Err(corrupt(format!("unaligned directory record offset {dir_off}")));
        }

        let d = slice_range(dirs, dir_off, dir_rec_size)?;
        let (count, first_file) = match layout {
            IndexLayout::V5 => (read_u32_le(d, 8)? as usize, read_u32_le(d, 12)? as usize),
            IndexLayout::V6 | IndexLayout::V8 => (
                usize::try_from(read_u64_le(d, 16)?)
                    .map_err(|_| corrupt("directory entry count overflow"))?,
                usize::try_from(read_u64_le(d, 24)?)
                    .map_err(|_| corrupt("file table offset overflow"))?,
            ),
        };

        if first_file % file_rec_size != 0 {
            return Err(corrupt(format!("unaligned file record offset {first_file}")));
        }
        total_records = total_records
            .checked_add(count)
            .ok_or_else(|| corrupt("entry count overflow"))?;
        if total_records > limits.max_entries {
            return Err(VfsError::BudgetExceeded {
                kind: "dxa entries",
                actual: total_records as u64,
                limit: limits.max_entries as u64,
            });
        }
        let table_bytes = count
            .checked_mul(file_rec_size)
            .ok_or_else(|| corrupt("file table byte length overflow"))?;
        slice_range(files, first_file, table_bytes)?;

        for i in 0..count {
            let rec_off = first_file + i * file_rec_size;
            if !seen_files.insert(rec_off) {
                return Err(corrupt(format!(
                    "file record at {rec_off} referenced by multiple directories"
                )));
            }
            let f = slice_range(files, rec_off, file_rec_size)?;

            let (name_addr, attrs, times, data_addr, size, lz_size, huffman_size) = match layout {
                IndexLayout::V5 => {
                    let n_addr = read_u32_le(f, 0)? as usize;
                    let attrs = u64::from(read_u32_le(f, 4)?);
                    let times = [
                        read_u64_le(f, 8)?,
                        read_u64_le(f, 16)?,
                        read_u64_le(f, 24)?,
                    ];
                    let d_addr = u64::from(read_u32_le(f, 32)?);
                    let sz = u64::from(read_u32_le(f, 36)?);
                    let pz = read_u32_le(f, 40)?;
                    let lz = if pz == u32::MAX {
                        None
                    } else {
                        Some(u64::from(pz))
                    };
                    (n_addr, attrs, times, d_addr, sz, lz, None)
                }
                IndexLayout::V6 => {
                    let n_addr = usize::try_from(read_u64_le(f, 0)?)
                        .map_err(|_| corrupt("name offset overflow"))?;
                    let attrs = read_u64_le(f, 8)?;
                    let times = [
                        read_u64_le(f, 16)?,
                        read_u64_le(f, 24)?,
                        read_u64_le(f, 32)?,
                    ];
                    let d_addr = read_u64_le(f, 40)?;
                    let sz = read_u64_le(f, 48)?;
                    let pz = read_u64_le(f, 56)?;
                    let lz = if pz == u64::MAX { None } else { Some(pz) };
                    (n_addr, attrs, times, d_addr, sz, lz, None)
                }
                IndexLayout::V8 => {
                    let n_addr = usize::try_from(read_u64_le(f, 0)?)
                        .map_err(|_| corrupt("name offset overflow"))?;
                    let attrs = read_u64_le(f, 8)?;
                    let times = [
                        read_u64_le(f, 16)?,
                        read_u64_le(f, 24)?,
                        read_u64_le(f, 32)?,
                    ];
                    let d_addr = read_u64_le(f, 40)?;
                    let sz = read_u64_le(f, 48)?;
                    let pz = read_u64_le(f, 56)?;
                    let hz = read_u64_le(f, 64)?;
                    let lz = if pz == u64::MAX { None } else { Some(pz) };
                    let huff = if hz == u64::MAX { None } else { Some(hz) };
                    (n_addr, attrs, times, d_addr, sz, lz, huff)
                }
            };

            if (attrs & 0x400) != 0 {
                return Err(corrupt("reparse point / symlink attribute in archive"));
            }

            let padded_words = usize::from(read_u16_le(names, name_addr)?);
            let padded_bytes = padded_words
                .checked_mul(4)
                .ok_or_else(|| corrupt("name length overflow"))?;
            let upper_off = name_addr
                .checked_add(4)
                .ok_or_else(|| corrupt("name offset overflow"))?;
            let orig_off = upper_off
                .checked_add(padded_bytes)
                .ok_or_else(|| corrupt("name offset overflow"))?;

            let upper_raw_padded = slice_range(names, upper_off, padded_bytes)?;
            let orig_raw_padded = slice_range(names, orig_off, padded_bytes)?;

            let orig_nul = orig_raw_padded
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| corrupt("unterminated entry filename"))?;
            let orig_raw = &orig_raw_padded[..orig_nul];
            let upper_nul = upper_raw_padded
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(upper_raw_padded.len());
            let upper_raw = &upper_raw_padded[..upper_nul];

            let name = decode_entry_name(orig_raw, code_page)?;
            if name.is_empty() || name.contains(['/', '\\']) {
                return Err(corrupt(format!("invalid archive name component: {name:?}")));
            }

            let full_path = if parent_path.is_empty() {
                normalize_path(&name)?
            } else {
                normalize_path(&format!("{parent_path}/{name}"))?
            };

            // Directory entry
            if (attrs & 0x10) != 0 {
                let child_dir_off = usize::try_from(data_addr)
                    .map_err(|_| corrupt("child directory offset overflow"))?;
                let mut next_upper = parent_upper_dirs.clone();
                if store_upper_keys {
                    next_upper.push(upper_raw.to_vec());
                }
                stack.push((child_dir_off, full_path, next_upper, depth + 1));
                continue;
            }

            total_decoded = total_decoded
                .checked_add(size)
                .ok_or_else(|| corrupt("cumulative decoded size overflow"))?;
            if size > limits.max_member_bytes as u64 {
                return Err(VfsError::BudgetExceeded {
                    kind: "dxa member size",
                    actual: size,
                    limit: limits.max_member_bytes as u64,
                });
            }
            if total_decoded > limits.max_total_decoded_bytes {
                return Err(VfsError::BudgetExceeded {
                    kind: "dxa total decoded size",
                    actual: total_decoded,
                    limit: limits.max_total_decoded_bytes,
                });
            }

            if lz_size.is_some_and(|s| s > limits.max_member_bytes as u64)
                || huffman_size.is_some_and(|s| s > limits.max_member_bytes as u64)
            {
                return Err(VfsError::BudgetExceeded {
                    kind: "dxa compressed member size",
                    actual: lz_size.unwrap_or(0).max(huffman_size.unwrap_or(0)),
                    limit: limits.max_member_bytes as u64,
                });
            }

            let abs_offset = data_start
                .checked_add(data_addr)
                .ok_or_else(|| corrupt("member offset overflow"))?;

            let stored_len = compute_stored_len(size, lz_size, huffman_size, huffman_kb)?;
            let member_end = abs_offset
                .checked_add(stored_len)
                .ok_or_else(|| corrupt("member end offset overflow"))?;
            if abs_offset < data_start || member_end > data_end {
                return Err(corrupt(format!(
                    "member '{full_path}' range {abs_offset}..{member_end} outside data region {data_start}..{data_end}"
                )));
            }

            let mut upper_key_components = Vec::new();
            if store_upper_keys {
                upper_key_components.push(upper_raw.to_vec());
                for dir_upper in parent_upper_dirs.iter().rev() {
                    upper_key_components.push(dir_upper.clone());
                }
            }

            let key = lookup_key(&full_path);
            let entry = DxaEntry {
                path: full_path,
                raw_name: orig_raw.to_vec(),
                attributes: attrs,
                times,
                data_offset: abs_offset,
                size,
                lz_size,
                huffman_size,
                upper_key_components,
            };
            entries.insert(key, entry);
        }
    }

    Ok(entries)
}

fn compute_stored_len(
    size: u64,
    lz_size: Option<u64>,
    huffman_size: Option<u64>,
    huffman_kb: u8,
) -> Result<u64> {
    let intermediate = lz_size.unwrap_or(size);
    if let Some(h) = huffman_size {
        let edge = u64::from(huffman_kb).saturating_mul(1024);
        let middle = if huffman_kb != 255 {
            intermediate.saturating_sub(edge.saturating_mul(2))
        } else {
            0
        };
        h.checked_add(middle)
            .ok_or_else(|| corrupt("stored member size overflow"))
    } else {
        Ok(intermediate)
    }
}

impl DxaArchive {
    /// Opens a DXArchive (auto-detecting DXA v3/v4/v5, v6, and v8 generations) from a
    /// random-access source, reading ONLY header and directory metadata.
    pub fn open(source: Arc<dyn RandomAccessSource>, options: &ArchiveOptions) -> Result<Self> {
        let file_len = source.len();
        if file_len < 24 {
            return Err(VfsError::UnsupportedArchive(format!(
                "archive too small ({file_len} bytes)"
            )));
        }

        let probe_len = (file_len.min(64)) as usize;
        let mut probe = [0u8; 64];
        source.read_exact_at(0, &mut probe[..probe_len])?;

        // DXA v8 always has plaintext magic `DX\x08\x00` in bytes 0..4.
        if probe_len >= 64 && &probe[0..4] == b"DX\x08\x00" {
            return Self::open_v8(source, probe, options);
        }

        // Otherwise try classic encrypted DXA v3/v4/v5 or v6 (header encrypted with 12-byte key).
        Self::open_classic(source, &probe[..probe_len], options)
    }

    fn open_v8(
        source: Arc<dyn RandomAccessSource>,
        mut header: [u8; 64],
        options: &ArchiveOptions,
    ) -> Result<Self> {
        let file_len = source.len();
        let limits = options.limits;

        let code_page = u32::from_le_bytes(header[40..44].try_into().unwrap());
        let flags = u32::from_le_bytes(header[44..48].try_into().unwrap());
        let huffman_kb = header[48];
        let p15: [u8; 15] = header[49..64].try_into().unwrap();
        let crypt_version = (flags >> 16) as u16;
        let no_key = (flags & 0x0001) != 0;
        let no_head_press = (flags & 0x0002) != 0;

        if no_key {
            let meta_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            let data_start = u64::from_le_bytes(header[8..16].try_into().unwrap());
            let name_start = u64::from_le_bytes(header[16..24].try_into().unwrap());
            let file_start =
                usize::try_from(u64::from_le_bytes(header[24..32].try_into().unwrap()))
                    .map_err(|_| corrupt("file_start overflow"))?;
            let dir_start =
                usize::try_from(u64::from_le_bytes(header[32..40].try_into().unwrap()))
                    .map_err(|_| corrupt("dir_start overflow"))?;
            Self::validate_v8_bounds(
                file_len,
                data_start,
                name_start,
                file_start,
                dir_start,
                meta_len,
                &limits,
            )?;
            let meta_stored = (file_len - name_start) as usize;
            let raw_meta = source.read_vec_at(name_start, meta_stored, limits.max_metadata_bytes)?;
            let meta = Self::decompress_v8_meta(&raw_meta, meta_len, no_head_press, &limits)?;
            let entries = parse_directory_index(
                &meta,
                file_start,
                dir_start,
                data_start,
                name_start,
                huffman_kb,
                code_page,
                IndexLayout::V8,
                false,
                &limits,
            )?;
            return Ok(Self {
                source,
                profile: ArchiveProfile::DxaV8Plain,
                cipher: DxaCipher::V8Plain,
                huffman_kb,
                data_start,
                data_end: name_start,
                limits,
                entries,
            });
        }

        // ChaCha20 variant (crypt_version == 0x64 or 0xC8)
        if crypt_version == 0x64 || crypt_version == 0xC8 {
            let (cc_key, cc_nonce) = options
                .chacha_key
                .unwrap_or((WOLF_CHACHA20_V1_KEY, WOLF_CHACHA20_V1_NONCE));
            let meta_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            let data_start = u64::from_le_bytes(header[8..16].try_into().unwrap());
            let name_start = u64::from_le_bytes(header[16..24].try_into().unwrap());
            let file_start =
                usize::try_from(u64::from_le_bytes(header[24..32].try_into().unwrap()))
                    .map_err(|_| corrupt("file_start overflow"))?;
            let dir_start =
                usize::try_from(u64::from_le_bytes(header[32..40].try_into().unwrap()))
                    .map_err(|_| corrupt("dir_start overflow"))?;
            Self::validate_v8_bounds(
                file_len,
                data_start,
                name_start,
                file_start,
                dir_start,
                meta_len,
                &limits,
            )?;
            let meta_stored = (file_len - name_start) as usize;
            let mut raw_meta =
                source.read_vec_at(name_start, meta_stored, limits.max_metadata_bytes)?;
            wolf_chacha20_xor(&cc_key, &cc_nonce, name_start, &mut raw_meta);
            let meta = Self::decompress_v8_meta(&raw_meta, meta_len, no_head_press, &limits)?;
            let entries = parse_directory_index(
                &meta,
                file_start,
                dir_start,
                data_start,
                name_start,
                huffman_kb,
                code_page,
                IndexLayout::V8,
                false,
                &limits,
            )?;
            return Ok(Self {
                source,
                profile: ArchiveProfile::DxaV8ChaCha20 { crypt_version },
                cipher: DxaCipher::V8ChaCha20 {
                    key: cc_key,
                    nonce: cc_nonce,
                },
                huffman_kb,
                data_start,
                data_end: name_start,
                limits,
                entries,
            });
        }

        // WolfCrypt v3.31 (0x14B), v3.50 (0x15E), or Pro v2/v3 (> 1000): non-zero p15 or crypt_version >= 0x14B
        // (Pro v1 `crypt_version == 1000` with zero `p15` uses the standard DXA v8 7-byte keystream).
        let uses_wolf_crypt =
            p15 != [0u8; 15] || (crypt_version >= 0x14B && crypt_version != 1000);
        if uses_wolf_crypt {
            crypt_addresses(&mut header, &p15, crypt_version);
            let meta_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            let data_start = u64::from_le_bytes(header[8..16].try_into().unwrap());
            let name_start = u64::from_le_bytes(header[16..24].try_into().unwrap());
            let file_start = usize::try_from(u64::from_le_bytes(header[24..32].try_into().unwrap()))
                .map_err(|_| corrupt("file_start overflow"))?;
            let dir_start = usize::try_from(u64::from_le_bytes(header[32..40].try_into().unwrap()))
                .map_err(|_| corrupt("dir_start overflow"))?;

            Self::validate_v8_bounds(
                file_len,
                data_start,
                name_start,
                file_start,
                dir_start,
                meta_len,
                &limits,
            )?;

            let key_str: Option<&[u8]> = match crypt_version {
                0x014B => Some(WOLF_V331_KEY_STRING),
                0x015E => Some(WOLF_V350_KEY_STRING),
                _ => options
                    .extra_v8_key_strings
                    .first()
                    .map(|(_, k)| k.as_slice()),
            };

            // Native DXArchive passes `key_str` (without `pro_key`) to the outer WolfCrypt table,
            // and passes `pro_key` to the inner WolfCrypt table, `WolfAes`, and `aes_body_len`.
            let outer_key = Box::new(init_wolf_crypt_key(
                crypt_version,
                &p15,
                None,
                true,
                key_str,
            ));
            let inner_key = Box::new(init_wolf_crypt_key(
                crypt_version,
                &p15,
                options.pro_key.as_ref(),
                false,
                None,
            ));
            let aes = WolfAes::from_archive_header(&p15, options.pro_key.as_ref(), crypt_version);
            let body_len =
                aes_body_len_for_version(crypt_version, &p15, options.pro_key.as_ref(), file_len);
            if body_len > file_len.saturating_sub(64) {
                return Err(corrupt("AES body length exceeds archive size"));
            }

            // Streaming metadata read: ONLY `name_start..file_len` is read from the source!
            let meta_stored = (file_len - name_start) as usize;
            let mut raw_meta =
                source.read_vec_at(name_start, meta_stored, limits.max_metadata_bytes)?;

            // Outer WolfCrypt XOR applies over archive bytes `[64 .. file_len - 64)`.
            let outer_end = file_len.saturating_sub(64);
            if name_start < outer_end {
                let overlap_len = (outer_end - name_start).min(raw_meta.len() as u64) as usize;
                wolf_crypt_xor(&mut raw_meta[..overlap_len], &outer_key, name_start, crypt_version);
            }

            // When an archive is small (`64 + body_len > name_start`), native DXArchive's
            // body AES-CTR pass (`[64 .. 64 + body_len)`) overlaps the metadata region too.
            let body_aes_end = 64u64.saturating_add(body_len);
            if name_start < body_aes_end {
                let overlap_len = (body_aes_end - name_start).min(raw_meta.len() as u64) as usize;
                aes.crypt_at_byte_offset(name_start - 64, &mut raw_meta[..overlap_len]);
            }

            // AES-CTR second region starts immediately after `ceil(body_len / 16)` blocks.
            let mut meta_aes = aes.clone();
            meta_aes.seek_blocks(body_len.div_ceil(16));
            meta_aes.crypt_region(&mut raw_meta);

            // Inner WolfCrypt XOR starts at offset 0 for metadata.
            wolf_crypt_xor(&mut raw_meta, &inner_key, 0, crypt_version);

            let meta = Self::decompress_v8_meta(&raw_meta, meta_len, no_head_press, &limits)?;
            let entries = parse_directory_index(
                &meta,
                file_start,
                dir_start,
                data_start,
                name_start,
                huffman_kb,
                code_page,
                IndexLayout::V8,
                false,
                &limits,
            )?;

            return Ok(Self {
                source,
                profile: ArchiveProfile::DxaV8WolfCrypt {
                    crypt_version,
                    pro_protected: crypt_version >= 1000 || options.pro_key.is_some(),
                },
                cipher: DxaCipher::V8WolfCrypt {
                    crypt_version,
                    outer_key,
                    inner_key,
                    aes,
                    body_len,
                    archive_len: file_len,
                },
                huffman_kb,
                data_start,
                data_end: name_start,
                limits,
                entries,
            });
        }

        // Standard DXA v8 7-byte CRC keystream (WOLF v2.225 flags=0, v3.00 0x12C, v3.14 0x13A).
        let meta_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let data_start = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let name_start = u64::from_le_bytes(header[16..24].try_into().unwrap());
        let file_start = usize::try_from(u64::from_le_bytes(header[24..32].try_into().unwrap()))
            .map_err(|_| corrupt("file_start overflow"))?;
        let dir_start = usize::try_from(u64::from_le_bytes(header[32..40].try_into().unwrap()))
            .map_err(|_| corrupt("dir_start overflow"))?;

        Self::validate_v8_bounds(
            file_len,
            data_start,
            name_start,
            file_start,
            dir_start,
            meta_len,
            &limits,
        )?;

        let meta_stored = (file_len - name_start) as usize;
        let meta_enc = source.read_vec_at(name_start, meta_stored, limits.max_metadata_bytes)?;

        // Build ordered candidate key list driven by `crypt_version`.
        let mut candidates: Vec<(String, &[u8])> = Vec::new();
        match crypt_version {
            0x012C => candidates.push(("wolf-v3.00".into(), WOLF_V300_KEY_STRING)),
            0x013A => candidates.push(("wolf-v3.14".into(), WOLF_V314_KEY_STRING)),
            0x0000 => candidates.push(("wolf-v2.225".into(), WOLF_V2225_KEY_STRING)),
            _ => {}
        }
        for (label, key) in &options.extra_v8_key_strings {
            candidates.push((label.clone(), key.as_slice()));
        }
        for (label, key) in [
            ("wolf-v2.225", WOLF_V2225_KEY_STRING),
            ("wolf-v3.14", WOLF_V314_KEY_STRING),
            ("wolf-v3.00", WOLF_V300_KEY_STRING),
            ("empty", &[][..]),
        ] {
            if !candidates.iter().any(|(_, existing)| *existing == key) {
                candidates.push((label.into(), key));
            }
        }

        for (label, key_str) in candidates {
            let k7 = derive_dxa8_key7(key_str);
            let mut trial = meta_enc.clone();
            xor_cyclic_7(&mut trial, &k7, 0);
            let Ok(meta) = Self::decompress_v8_meta(&trial, meta_len, no_head_press, &limits)
            else {
                continue;
            };
            let Ok(entries) = parse_directory_index(
                &meta,
                file_start,
                dir_start,
                data_start,
                name_start,
                huffman_kb,
                code_page,
                IndexLayout::V8,
                true,
                &limits,
            ) else {
                continue;
            };

            return Ok(Self {
                source,
                profile: ArchiveProfile::DxaV8Key7 {
                    crypt_version,
                    key_label: label,
                },
                cipher: DxaCipher::V8Key7(key_str.to_vec()),
                huffman_kb,
                data_start,
                data_end: name_start,
                limits,
                entries,
            });
        }

        Err(VfsError::Decryption(format!(
            "no matching standard DXA v8 key found (crypt_version=0x{crypt_version:04x}; if this title uses a custom per-game archive key, supply it via ArchiveOptions::extra_v8_key_strings / --dxa-key)"
        )))
    }

    fn validate_v8_bounds(
        file_len: u64,
        data_start: u64,
        name_start: u64,
        file_start: usize,
        dir_start: usize,
        meta_len: usize,
        limits: &ArchiveLimits,
    ) -> Result<()> {
        if data_start < 64 || data_start > name_start || name_start >= file_len {
            return Err(corrupt(format!(
                "invalid DXA v8 region offsets: data_start={data_start}, name_start={name_start}, file_len={file_len}"
            )));
        }
        let meta_stored = file_len - name_start;
        if meta_stored > limits.max_metadata_bytes as u64 {
            return Err(VfsError::BudgetExceeded {
                kind: "dxa compressed metadata",
                actual: meta_stored,
                limit: limits.max_metadata_bytes as u64,
            });
        }
        if meta_len > limits.max_metadata_bytes {
            return Err(VfsError::BudgetExceeded {
                kind: "dxa decoded metadata",
                actual: meta_len as u64,
                limit: limits.max_metadata_bytes as u64,
            });
        }
        if file_start > dir_start || dir_start > meta_len {
            return Err(corrupt(format!(
                "invalid DXA v8 metadata table offsets: file_start={file_start}, dir_start={dir_start}, meta_len={meta_len}"
            )));
        }
        Ok(())
    }

    fn decompress_v8_meta(
        raw_meta: &[u8],
        expected_len: usize,
        no_head_press: bool,
        limits: &ArchiveLimits,
    ) -> Result<Vec<u8>> {
        let meta = if no_head_press {
            raw_meta.to_vec()
        } else {
            let huff = decode_dx_huffman(raw_meta, limits.max_metadata_bytes)?;
            decode_dx_lz(&huff, limits.max_metadata_bytes)?
        };
        if meta.len() != expected_len {
            return Err(corrupt(format!(
                "DXA v8 metadata length mismatch: got {}, expected {expected_len}",
                meta.len()
            )));
        }
        Ok(meta)
    }

    fn open_classic(
        source: Arc<dyn RandomAccessSource>,
        probe: &[u8],
        options: &ArchiveOptions,
    ) -> Result<Self> {
        let file_len = source.len();
        let limits = options.limits;

        let mut candidates: Vec<(String, [u8; 12])> = vec![
            (
                "wolf-v2.20".into(),
                derive_classic_dxa_key12(&WOLF_V220_CLASSIC_SOURCE),
            ),
            (
                "wolf-v2.10".into(),
                derive_classic_dxa_key12(&WOLF_V210_CLASSIC_SOURCE),
            ),
            (
                "wolf-v2.01".into(),
                derive_classic_dxa_key12(&WOLF_V201_CLASSIC_SOURCE),
            ),
        ];
        for (label, raw) in &options.extra_classic_keys {
            candidates.push((label.clone(), derive_classic_dxa_key12(raw)));
        }

        for (label, key12) in candidates {
            let mut hdr = probe.to_vec();
            xor_cyclic_12(&mut hdr, &key12, 0);
            if hdr.len() < 24 || &hdr[0..2] != b"DX" {
                continue;
            }
            let ver = u16::from_le_bytes([hdr[2], hdr[3]]);

            if (3..=5).contains(&ver) {
                let head_size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                let data_start = u64::from(u32::from_le_bytes(hdr[8..12].try_into().unwrap()));
                let name_start = u64::from(u32::from_le_bytes(hdr[12..16].try_into().unwrap()));
                let file_start = u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as usize;
                let dir_start = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
                let code_page = if ver >= 4 && hdr.len() >= 28 {
                    u32::from_le_bytes(hdr[24..28].try_into().unwrap())
                } else {
                    932
                };

                if data_start < 24
                    || data_start > name_start
                    || name_start.checked_add(head_size as u64) != Some(file_len)
                    || file_start > dir_start
                    || dir_start > head_size
                {
                    continue;
                }
                if head_size > limits.max_metadata_bytes {
                    return Err(VfsError::BudgetExceeded {
                        kind: "dxa v5 metadata",
                        actual: head_size as u64,
                        limit: limits.max_metadata_bytes as u64,
                    });
                }

                let mut meta = source.read_vec_at(name_start, head_size, limits.max_metadata_bytes)?;
                // DXA v3/v4/v5 XORs metadata at file-absolute offset `name_start`.
                xor_cyclic_12(&mut meta, &key12, name_start);

                let entries = parse_directory_index(
                    &meta,
                    file_start,
                    dir_start,
                    data_start,
                    name_start,
                    255,
                    code_page,
                    IndexLayout::V5,
                    false,
                    &limits,
                )?;
                return Ok(Self {
                    source,
                    profile: ArchiveProfile::DxaV5 {
                        format_version: ver,
                        key_label: label,
                    },
                    cipher: DxaCipher::ClassicV5(key12),
                    huffman_kb: 255,
                    data_start,
                    data_end: name_start,
                    limits,
                    entries,
                });
            }

            if ver == 6 && hdr.len() >= 48 {
                let head_size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                let data_start = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
                let name_start = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
                let file_start =
                    match usize::try_from(u64::from_le_bytes(hdr[24..32].try_into().unwrap())) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                let dir_start =
                    match usize::try_from(u64::from_le_bytes(hdr[32..40].try_into().unwrap())) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                let code_page = u32::from_le_bytes(hdr[40..44].try_into().unwrap());

                if data_start < 48
                    || data_start > name_start
                    || name_start.checked_add(head_size as u64) != Some(file_len)
                    || file_start > dir_start
                    || dir_start > head_size
                {
                    continue;
                }
                if head_size > limits.max_metadata_bytes {
                    return Err(VfsError::BudgetExceeded {
                        kind: "dxa v6 metadata",
                        actual: head_size as u64,
                        limit: limits.max_metadata_bytes as u64,
                    });
                }

                let mut meta = source.read_vec_at(name_start, head_size, limits.max_metadata_bytes)?;
                // DXA v6 XORs metadata starting at offset 0.
                xor_cyclic_12(&mut meta, &key12, 0);

                let entries = parse_directory_index(
                    &meta,
                    file_start,
                    dir_start,
                    data_start,
                    name_start,
                    255,
                    code_page,
                    IndexLayout::V6,
                    false,
                    &limits,
                )?;
                return Ok(Self {
                    source,
                    profile: ArchiveProfile::DxaV6 { key_label: label },
                    cipher: DxaCipher::ClassicV6(key12),
                    huffman_kb: 255,
                    data_start,
                    data_end: name_start,
                    limits,
                    entries,
                });
            }
        }

        Err(VfsError::UnsupportedArchive(
            "unrecognized archive magic or no matching DXA classic key".into(),
        ))
    }

    pub fn profile(&self) -> &ArchiveProfile {
        &self.profile
    }

    pub fn data_range(&self) -> (u64, u64) {
        (self.data_start, self.data_end)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = &DxaEntry> {
        self.entries.values()
    }

    /// Case-insensitive NFC lookup of an archive member entry.
    pub fn get(&self, path: &str) -> Option<&DxaEntry> {
        let normalized = normalize_path(path).ok()?;
        self.entries.get(&lookup_key(&normalized))
    }

    pub fn contains(&self, path: &str) -> bool {
        self.get(path).is_some()
    }

    /// Streams, decrypts, and decompresses a single archive member on demand.
    pub fn read_entry(&self, entry: &DxaEntry) -> Result<Vec<u8>> {
        let stored_len_u64 =
            compute_stored_len(entry.size, entry.lz_size, entry.huffman_size, self.huffman_kb)?;
        let stored_len = usize::try_from(stored_len_u64)
            .map_err(|_| corrupt("stored member size exceeds usize"))?;

        if stored_len > self.limits.max_member_bytes {
            return Err(VfsError::BudgetExceeded {
                kind: "dxa stored member",
                actual: stored_len as u64,
                limit: self.limits.max_member_bytes as u64,
            });
        }
        let decoded_len = usize::try_from(entry.size)
            .map_err(|_| corrupt("decoded member size exceeds usize"))?;
        if decoded_len > self.limits.max_member_bytes {
            return Err(VfsError::BudgetExceeded {
                kind: "dxa decoded member",
                actual: entry.size,
                limit: self.limits.max_member_bytes as u64,
            });
        }

        // Streaming read of ONLY this member's stored byte range.
        let mut data =
            self.source
                .read_vec_at(entry.data_offset, stored_len, self.limits.max_member_bytes)?;

        // Decrypt according to the archive's cipher profile.
        match &self.cipher {
            DxaCipher::ClassicV5(key12) => {
                xor_cyclic_12(&mut data, key12, entry.data_offset);
            }
            DxaCipher::ClassicV6(key12) => {
                xor_cyclic_12(&mut data, key12, entry.size);
            }
            DxaCipher::V8Key7(key_str) => {
                let total_len = key_str.len()
                    + entry
                        .upper_key_components
                        .iter()
                        .map(Vec::len)
                        .sum::<usize>();
                let mut key_buf = Vec::with_capacity(total_len);
                key_buf.extend_from_slice(key_str);
                for comp in &entry.upper_key_components {
                    key_buf.extend_from_slice(comp);
                }
                let k7 = derive_dxa8_key7(&key_buf);
                xor_cyclic_7(&mut data, &k7, entry.size);
            }
            DxaCipher::V8WolfCrypt {
                crypt_version,
                outer_key,
                inner_key,
                aes,
                body_len,
                archive_len,
            } => {
                let start = entry.data_offset;
                let end = start + stored_len_u64;

                // 1. Outer WolfCrypt XOR applies to archive byte range `[64 .. archive_len - 64)`.
                let outer_end = archive_len.saturating_sub(64);
                let ov_start = start.max(64);
                let ov_end = end.min(outer_end);
                if ov_start < ov_end {
                    let rel_s = (ov_start - start) as usize;
                    let rel_e = (ov_end - start) as usize;
                    wolf_crypt_xor(&mut data[rel_s..rel_e], outer_key, ov_start, *crypt_version);
                }

                // 2. AES-CTR body prefix applies to archive byte range `[64 .. 64 + body_len)`.
                let aes_end = 64u64.saturating_add(*body_len);
                let aes_s = start.max(64);
                let aes_e = end.min(aes_end);
                if aes_s < aes_e {
                    let rel_s = (aes_s - start) as usize;
                    let rel_e = (aes_e - start) as usize;
                    aes.crypt_at_byte_offset(aes_s - 64, &mut data[rel_s..rel_e]);
                }

                // 3. Inner per-member WolfCrypt XOR starts at `entry.size`.
                wolf_crypt_xor(&mut data, inner_key, entry.size, *crypt_version);
            }
            DxaCipher::V8ChaCha20 { key, nonce } => {
                wolf_chacha20_xor(key, nonce, entry.data_offset, &mut data);
            }
            DxaCipher::V8Plain => {}
        }

        // Decompress Huffman (full or segmented) if present.
        if let Some(huff_size_u64) = entry.huffman_size {
            let huff_size = usize::try_from(huff_size_u64)
                .map_err(|_| corrupt("huffman_size exceeds usize"))?;
            let inter_len = usize::try_from(entry.lz_size.unwrap_or(entry.size))
                .map_err(|_| corrupt("intermediate size exceeds usize"))?;
            data = decode_segmented_huffman(
                &data,
                huff_size,
                inter_len,
                self.huffman_kb,
                self.limits.max_member_bytes,
            )?;
        }

        // Decompress DXArchive LZ if present.
        if entry.lz_size.is_some() {
            data = decode_dx_lz(&data, decoded_len)?;
        }

        if data.len() != decoded_len {
            return Err(corrupt(format!(
                "member '{}' decoded length {} != header size {decoded_len}",
                entry.path,
                data.len()
            )));
        }

        Ok(data)
    }

    /// Looks up `path` (case-insensitive NFC) and streams/decrypts/decompresses its bytes.
    pub fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let entry = self
            .get(path)
            .ok_or_else(|| VfsError::NotFound(path.to_owned()))?;
        self.read_entry(entry)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::source::MemorySource;

    #[test]
    fn rejects_empty_and_malformed_archives() {
        for len in [0usize, 12, 24, 64, 128] {
            let src = Arc::new(MemorySource::new(vec![0u8; len]));
            assert!(DxaArchive::open(src, &ArchiveOptions::default()).is_err());
        }
    }

    #[test]
    fn opens_synthetic_unencrypted_dxa_v8_and_streams_member() {
        // Build a minimal valid DXA v8 archive (`flags = 0x0003`: NO_KEY | NO_HEADPRESS)
        // containing `BasicData/Hello.txt` = b"hello wolf-vfs".
        let payload = b"hello wolf-vfs";

        // Name table:
        // Entry 0 (offset 0): root dummy name (not used by root dir) -> 4 bytes
        // Entry 1 (offset 4): "BASICDATA\0" / "BasicData\0" (3 words = 12 bytes each)
        // Entry 2 (offset 32): "HELLO.TXT\0" / "Hello.txt\0" (3 words = 12 bytes each)
        let mut names = Vec::new();
        names.extend_from_slice(&0u32.to_le_bytes()); // offset 0..4

        let push_name = |buf: &mut Vec<u8>, orig: &[u8]| -> u64 {
            let off = buf.len() as u64;
            let upper: Vec<u8> = orig.iter().map(u8::to_ascii_uppercase).collect();
            let padded = (orig.len() + 1).div_ceil(4) * 4;
            let words = (padded / 4) as u16;
            buf.extend_from_slice(&words.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            let mut u = vec![0u8; padded];
            u[..upper.len()].copy_from_slice(&upper);
            let mut o = vec![0u8; padded];
            o[..orig.len()].copy_from_slice(orig);
            buf.extend_from_slice(&u);
            buf.extend_from_slice(&o);
            off
        };
        let dir_name_off = push_name(&mut names, b"BasicData");
        let file_name_off = push_name(&mut names, b"Hello.txt");

        let file_start = names.len();
        // File table (72 bytes each):
        // rec 0 (off 0): root directory placeholder
        // rec 1 (off 72): directory "BasicData" -> dir_off = 32
        // rec 2 (off 144): file "Hello.txt" -> data_addr = 0, size = payload.len()
        let mut files = vec![0u8; 72 * 3];
        // rec 1: directory BasicData
        files[72..80].copy_from_slice(&dir_name_off.to_le_bytes());
        files[80..88].copy_from_slice(&0x10u64.to_le_bytes()); // directory attr
        files[72 + 40..72 + 48].copy_from_slice(&32u64.to_le_bytes()); // child dir off
        // rec 2: file Hello.txt
        files[144..152].copy_from_slice(&file_name_off.to_le_bytes());
        files[144 + 8..144 + 16].copy_from_slice(&0x20u64.to_le_bytes());
        files[144 + 40..144 + 48].copy_from_slice(&0u64.to_le_bytes()); // data_addr = 0
        files[144 + 48..144 + 56].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        files[144 + 56..144 + 64].copy_from_slice(&u64::MAX.to_le_bytes()); // no LZ
        files[144 + 64..144 + 72].copy_from_slice(&u64::MAX.to_le_bytes()); // no Huffman

        let dir_start = file_start + files.len();
        // Dir table (32 bytes each):
        // dir 0 (off 0): root -> 1 entry at file_rec 1 (off 72)
        // dir 1 (off 32): BasicData -> 1 entry at file_rec 2 (off 144)
        let mut dirs = vec![0u8; 64];
        dirs[8..16].copy_from_slice(&u64::MAX.to_le_bytes()); // parent = none
        dirs[16..24].copy_from_slice(&1u64.to_le_bytes());
        dirs[24..32].copy_from_slice(&72u64.to_le_bytes());
        dirs[32..40].copy_from_slice(&72u64.to_le_bytes());
        dirs[32 + 16..32 + 24].copy_from_slice(&1u64.to_le_bytes());
        dirs[32 + 24..32 + 32].copy_from_slice(&144u64.to_le_bytes());

        let mut meta = Vec::new();
        meta.extend_from_slice(&names);
        meta.extend_from_slice(&files);
        meta.extend_from_slice(&dirs);

        let data_start = 64u64;
        let name_start = data_start + payload.len() as u64;
        let mut archive_bytes = vec![0u8; 64];
        archive_bytes[0..4].copy_from_slice(b"DX\x08\x00");
        archive_bytes[4..8].copy_from_slice(&(meta.len() as u32).to_le_bytes());
        archive_bytes[8..16].copy_from_slice(&data_start.to_le_bytes());
        archive_bytes[16..24].copy_from_slice(&name_start.to_le_bytes());
        archive_bytes[24..32].copy_from_slice(&(file_start as u64).to_le_bytes());
        archive_bytes[32..40].copy_from_slice(&(dir_start as u64).to_le_bytes());
        archive_bytes[40..44].copy_from_slice(&932u32.to_le_bytes());
        archive_bytes[44..48].copy_from_slice(&0x0003u32.to_le_bytes()); // NO_KEY | NO_HEADPRESS
        archive_bytes[48] = 255;
        archive_bytes.extend_from_slice(payload);
        archive_bytes.extend_from_slice(&meta);

        let arch = DxaArchive::open(
            Arc::new(MemorySource::new(archive_bytes)),
            &ArchiveOptions::default(),
        )
        .unwrap();
        assert_eq!(arch.profile(), &ArchiveProfile::DxaV8Plain);
        assert_eq!(arch.len(), 1);
        assert_eq!(arch.read_bytes("BasicData/Hello.txt").unwrap(), payload);
        assert_eq!(arch.read_bytes(r"basicdata\HELLO.TXT").unwrap(), payload);
        assert!(arch.read_bytes("BasicData/Missing.txt").is_err());
    }

    /// Builds a synthetic WolfCrypt DXA v8 archive (`NO_HEADPRESS` for compact unit tests)
    /// encrypted with exact native layer order: inner XOR -> body/meta AES -> outer XOR -> address obfuscation.
    pub(crate) fn build_synthetic_wolfcrypt_v8(
        payload: &[u8],
        crypt_version: u16,
        p15: [u8; 15],
        key_string: Option<&[u8]>,
        pro_key: Option<[u8; 4]>,
    ) -> Vec<u8> {
        let mut names = Vec::new();
        names.extend_from_slice(&0u32.to_le_bytes());
        let push_name = |buf: &mut Vec<u8>, orig: &[u8]| -> u64 {
            let off = buf.len() as u64;
            let upper: Vec<u8> = orig.iter().map(u8::to_ascii_uppercase).collect();
            let padded = (orig.len() + 1).div_ceil(4) * 4;
            let words = (padded / 4) as u16;
            buf.extend_from_slice(&words.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            let mut u = vec![0u8; padded];
            u[..upper.len()].copy_from_slice(&upper);
            let mut o = vec![0u8; padded];
            o[..orig.len()].copy_from_slice(orig);
            buf.extend_from_slice(&u);
            buf.extend_from_slice(&o);
            off
        };
        let file_name_off = push_name(&mut names, b"Test.bin");
        let file_start = names.len();

        let mut files = vec![0u8; 72 * 2];
        files[72..80].copy_from_slice(&file_name_off.to_le_bytes());
        files[72 + 8..72 + 16].copy_from_slice(&0x20u64.to_le_bytes());
        files[72 + 40..72 + 48].copy_from_slice(&0u64.to_le_bytes());
        files[72 + 48..72 + 56].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        files[72 + 56..72 + 64].copy_from_slice(&u64::MAX.to_le_bytes());
        files[72 + 64..72 + 72].copy_from_slice(&u64::MAX.to_le_bytes());

        let dir_start = file_start + files.len();
        let mut dirs = vec![0u8; 32];
        dirs[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        dirs[16..24].copy_from_slice(&1u64.to_le_bytes());
        dirs[24..32].copy_from_slice(&72u64.to_le_bytes());

        let mut meta = Vec::new();
        meta.extend_from_slice(&names);
        meta.extend_from_slice(&files);
        meta.extend_from_slice(&dirs);

        let data_start = 64u64;
        let name_start = data_start + payload.len() as u64;
        let file_len = name_start + meta.len() as u64;

        let mut header = [0u8; 64];
        header[0..4].copy_from_slice(b"DX\x08\x00");
        header[4..8].copy_from_slice(&(meta.len() as u32).to_le_bytes());
        header[8..16].copy_from_slice(&data_start.to_le_bytes());
        header[16..24].copy_from_slice(&name_start.to_le_bytes());
        header[24..32].copy_from_slice(&(file_start as u64).to_le_bytes());
        header[32..40].copy_from_slice(&(dir_start as u64).to_le_bytes());
        header[40..44].copy_from_slice(&932u32.to_le_bytes());
        // Flag 0x02 = NO_HEADPRESS; upper 16 bits = crypt_version.
        let flags = ((u32::from(crypt_version)) << 16) | 0x0002;
        header[44..48].copy_from_slice(&flags.to_le_bytes());
        header[48] = 255;
        header[49..64].copy_from_slice(&p15);
        crypt_addresses(&mut header, &p15, crypt_version);

        let outer_key = init_wolf_crypt_key(crypt_version, &p15, None, true, key_string);
        let inner_key = init_wolf_crypt_key(crypt_version, &p15, pro_key.as_ref(), false, None);
        let aes = WolfAes::from_archive_header(&p15, pro_key.as_ref(), crypt_version);
        let body_len = aes_body_len_for_version(crypt_version, &p15, pro_key.as_ref(), file_len);

        // Encrypt member body with inner XOR (`start = payload.len()`), and metadata with inner XOR (`start = 0`).
        let mut enc_body = payload.to_vec();
        wolf_crypt_xor(&mut enc_body, &inner_key, payload.len() as u64, crypt_version);
        let mut enc_meta = meta;
        wolf_crypt_xor(&mut enc_meta, &inner_key, 0, crypt_version);

        // Assemble archive so we can apply native whole-archive AES and outer XOR passes verbatim.
        let mut full = Vec::with_capacity(file_len as usize);
        full.extend_from_slice(&header);
        full.extend_from_slice(&enc_body);
        full.extend_from_slice(&enc_meta);

        // Native pass 1: body AES-CTR over `[64 .. 64 + body_len)` (which overlaps metadata on small archives!).
        let mut aes_stream = aes.clone();
        aes_stream.crypt_region(&mut full[64..64 + body_len as usize]);
        // Native pass 2: metadata AES-CTR over `[name_start .. file_len)` starting at block `ceil(body_len / 16)`.
        let mut meta_aes = aes;
        meta_aes.seek_blocks(body_len.div_ceil(16));
        meta_aes.crypt_region(&mut full[name_start as usize..]);
        // Native pass 3: outer WolfCrypt XOR over `[64 .. file_len - 64)`.
        let outer_end = (file_len as usize).saturating_sub(64);
        if 64 < outer_end {
            wolf_crypt_xor(&mut full[64..outer_end], &outer_key, 64, crypt_version);
        }
        full
    }

    #[test]
    fn opens_wolfcrypt_v331_crossing_1024_byte_aes_boundary() {
        let payload: Vec<u8> = (0..2500usize).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let p15: [u8; 15] = [6, 113, 233, 133, 19, 244, 159, 232, 159, 114, 5, 86, 180, 87, 39];
        let raw = build_synthetic_wolfcrypt_v8(
            &payload,
            0x014B,
            p15,
            Some(WOLF_V331_KEY_STRING),
            None,
        );
        let arch =
            DxaArchive::open(Arc::new(MemorySource::new(raw)), &ArchiveOptions::default()).unwrap();
        assert_eq!(
            arch.profile(),
            &ArchiveProfile::DxaV8WolfCrypt {
                crypt_version: 0x014B,
                pro_protected: false,
            }
        );
        assert_eq!(arch.read_bytes("Test.bin").unwrap(), payload);
    }

    #[test]
    fn opens_small_wolfcrypt_v350_archive_with_body_meta_aes_overlap() {
        // Empty payload -> `name_start == 64`, so `64 + body_len == file_len > name_start` (full overlap).
        let p15: [u8; 15] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        let raw_empty = build_synthetic_wolfcrypt_v8(
            b"",
            0x015E,
            p15,
            Some(WOLF_V350_KEY_STRING),
            None,
        );
        let arch_empty = DxaArchive::open(
            Arc::new(MemorySource::new(raw_empty)),
            &ArchiveOptions::default(),
        )
        .unwrap();
        assert_eq!(arch_empty.read_bytes("Test.bin").unwrap(), b"");

        // Partial overlap: 48-byte payload (`name_start == 112 < 64 + body_len`).
        let payload = b"small-archive-overlap-payload-0123456789abcdef!!";
        let raw_small = build_synthetic_wolfcrypt_v8(
            payload,
            0x015E,
            p15,
            Some(WOLF_V350_KEY_STRING),
            None,
        );
        let arch_small = DxaArchive::open(
            Arc::new(MemorySource::new(raw_small)),
            &ArchiveOptions::default(),
        )
        .unwrap();
        assert_eq!(arch_small.read_bytes("Test.bin").unwrap(), payload);
    }

    #[test]
    fn opens_pro_v350_wolfcrypt_archive_with_derived_key_and_pro_key() {
        let payload = b"pro-protected-asset-bytes";
        let p15: [u8; 15] = [0x91, 0x02, 0xF3, 0x14, 0x85, 0x26, 0xC7, 0x38, 0x69, 0x4A, 0x5B, 0xEC, 0x7D, 0x8E, 0x9F];
        let key_str = b"PRO-SECRET-SALT-KEY";
        let pro_key = [0x42, 0xA9, 0x17, 0xE3];
        let raw = build_synthetic_wolfcrypt_v8(payload, 0x03FC, p15, Some(key_str), Some(pro_key));
        let opts = ArchiveOptions {
            extra_v8_key_strings: vec![("wolf-pro".into(), key_str.to_vec())],
            pro_key: Some(pro_key),
            ..ArchiveOptions::default()
        };
        let arch = DxaArchive::open(Arc::new(MemorySource::new(raw)), &opts).unwrap();
        assert_eq!(
            arch.profile(),
            &ArchiveProfile::DxaV8WolfCrypt {
                crypt_version: 0x03FC,
                pro_protected: true,
            }
        );
        assert_eq!(arch.read_bytes("Test.bin").unwrap(), payload);
    }

    /// Builds a synthetic DXA v8 Key7 archive (`crypt_version = 0x0000`, `NO_HEADPRESS`)
    /// containing a single root file `Test.bin` encrypted with `key_string`.
    pub(crate) fn build_synthetic_key7_v8(payload: &[u8], key_string: &[u8]) -> Vec<u8> {
        let mut names = Vec::new();
        names.extend_from_slice(&0u32.to_le_bytes());
        let push_name = |buf: &mut Vec<u8>, orig: &[u8]| -> u64 {
            let off = buf.len() as u64;
            let upper: Vec<u8> = orig.iter().map(u8::to_ascii_uppercase).collect();
            let padded = (orig.len() + 1).div_ceil(4) * 4;
            let words = (padded / 4) as u16;
            buf.extend_from_slice(&words.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            let mut u = vec![0u8; padded];
            u[..upper.len()].copy_from_slice(&upper);
            let mut o = vec![0u8; padded];
            o[..orig.len()].copy_from_slice(orig);
            buf.extend_from_slice(&u);
            buf.extend_from_slice(&o);
            off
        };
        let file_name_off = push_name(&mut names, b"Test.bin");
        let file_start = names.len();

        let mut files = vec![0u8; 72 * 2];
        files[72..80].copy_from_slice(&file_name_off.to_le_bytes());
        files[72 + 8..72 + 16].copy_from_slice(&0x20u64.to_le_bytes());
        files[72 + 40..72 + 48].copy_from_slice(&0u64.to_le_bytes());
        files[72 + 48..72 + 56].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        files[72 + 56..72 + 64].copy_from_slice(&u64::MAX.to_le_bytes());
        files[72 + 64..72 + 72].copy_from_slice(&u64::MAX.to_le_bytes());

        let dir_start = file_start + files.len();
        let mut dirs = vec![0u8; 32];
        dirs[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        dirs[16..24].copy_from_slice(&1u64.to_le_bytes());
        dirs[24..32].copy_from_slice(&72u64.to_le_bytes());

        let mut meta = Vec::new();
        meta.extend_from_slice(&names);
        meta.extend_from_slice(&files);
        meta.extend_from_slice(&dirs);

        let data_start = 64u64;
        let name_start = data_start + payload.len() as u64;
        let mut header = [0u8; 64];
        header[0..4].copy_from_slice(b"DX\x08\x00");
        header[4..8].copy_from_slice(&(meta.len() as u32).to_le_bytes());
        header[8..16].copy_from_slice(&data_start.to_le_bytes());
        header[16..24].copy_from_slice(&name_start.to_le_bytes());
        header[24..32].copy_from_slice(&(file_start as u64).to_le_bytes());
        header[32..40].copy_from_slice(&(dir_start as u64).to_le_bytes());
        header[40..44].copy_from_slice(&932u32.to_le_bytes());
        // Flag 0x0002 = NO_HEADPRESS; crypt_version = 0x0000 (Key7).
        header[44..48].copy_from_slice(&0x0002u32.to_le_bytes());
        header[48] = 255;

        let mut enc_body = payload.to_vec();
        let mut body_key_buf = Vec::from(key_string);
        body_key_buf.extend_from_slice(b"TEST.BIN");
        let body_k7 = derive_dxa8_key7(&body_key_buf);
        xor_cyclic_7(&mut enc_body, &body_k7, payload.len() as u64);

        let mut enc_meta = meta;
        let meta_k7 = derive_dxa8_key7(key_string);
        xor_cyclic_7(&mut enc_meta, &meta_k7, 0);

        let mut full = Vec::with_capacity(64 + enc_body.len() + enc_meta.len());
        full.extend_from_slice(&header);
        full.extend_from_slice(&enc_body);
        full.extend_from_slice(&enc_meta);
        full
    }
}
