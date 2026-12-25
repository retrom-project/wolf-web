//! Multi-generation streaming DXArchive (`DXA` v3/v4/v5, v6, and v8) reader built directly
//! on `RandomAccessSource` (`read_at`).
//!
//! Only archive headers and directory metadata are loaded at open time; individual members
//! are sought, decrypted, and decompressed on demand with strict size budgets.

mod index;
mod open;

use crate::compression::{decode_dx_huffman, decode_dx_lz, decode_segmented_huffman};
use crate::crypto::{
    WolfAes, derive_dxa8_key7, wolf_chacha20_xor, wolf_crypt_xor, xor_cyclic_7, xor_cyclic_12,
};
use crate::error::{Result, VfsError};
use crate::path::{lookup_key, normalize_path};
use crate::source::{MemorySource, RandomAccessSource};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    V8ChaCha20 { key: [u8; 32], nonce: [u8; 12] },
    /// Unencrypted DXA v8 (`DXA_FLAG_NO_KEY`).
    V8Plain,
}

/// Streaming read-only DXArchive supporting DXA v3/v4/v5, v6, and v8.
pub struct DxaArchive {
    source: Arc<dyn RandomAccessSource>,
    profile: ArchiveProfile,
    cipher: Arc<DxaCipher>,
    huffman_kb: u8,
    data_start: u64,
    data_end: u64,
    limits: ArchiveLimits,
    /// Keyed by `lookup_key(&entry.path)` for case-insensitive NFC lookups.
    entries: BTreeMap<String, DxaEntry>,
}

/// Member-bound random-access cipher state (supports arbitrary stored-byte offsets for all 6 ciphers).
struct MemberCipher {
    cipher: Arc<DxaCipher>,
    data_offset: u64,
    member_size: u64,
    v8_key7: Option<[u8; 7]>,
}

impl MemberCipher {
    fn for_entry(cipher: &Arc<DxaCipher>, entry: &DxaEntry) -> Self {
        let v8_key7 = if let DxaCipher::V8Key7(key_str) = cipher.as_ref() {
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
            Some(derive_dxa8_key7(&key_buf))
        } else {
            None
        };
        Self {
            cipher: Arc::clone(cipher),
            data_offset: entry.data_offset,
            member_size: entry.size,
            v8_key7,
        }
    }

    fn decrypt_range(&self, stored_offset: u64, data: &mut [u8]) {
        if data.is_empty() {
            return;
        }
        match self.cipher.as_ref() {
            DxaCipher::ClassicV5(key12) => {
                xor_cyclic_12(data, key12, self.data_offset.wrapping_add(stored_offset));
            }
            DxaCipher::ClassicV6(key12) => {
                xor_cyclic_12(data, key12, self.member_size.wrapping_add(stored_offset));
            }
            DxaCipher::V8Key7(_) => {
                if let Some(k7) = &self.v8_key7 {
                    xor_cyclic_7(data, k7, self.member_size.wrapping_add(stored_offset));
                }
            }
            DxaCipher::V8WolfCrypt {
                crypt_version,
                outer_key,
                inner_key,
                aes,
                body_len,
                archive_len,
            } => {
                let start = self.data_offset.wrapping_add(stored_offset);
                let end = start.saturating_add(data.len() as u64);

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

                // 3. Inner per-member WolfCrypt XOR starts at `entry.size + stored_offset`.
                wolf_crypt_xor(
                    data,
                    inner_key,
                    self.member_size.wrapping_add(stored_offset),
                    *crypt_version,
                );
            }
            DxaCipher::V8ChaCha20 { key, nonce } => {
                wolf_chacha20_xor(
                    key,
                    nonce,
                    self.data_offset.wrapping_add(stored_offset),
                    data,
                );
            }
            DxaCipher::V8Plain => {}
        }
    }
}

/// Zero-materialization streaming view over an uncompressed (possibly encrypted) DXA member.
struct DxaMemberSource {
    source: Arc<dyn RandomAccessSource>,
    cipher: MemberCipher,
    len: u64,
}

impl RandomAccessSource for DxaMemberSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        let max = usize::try_from(self.len - offset).unwrap_or(usize::MAX);
        let to_read = buf.len().min(max);
        let abs_offset = self
            .cipher
            .data_offset
            .checked_add(offset)
            .ok_or_else(|| corrupt("member read offset overflow"))?;
        let n = self.source.read_at(abs_offset, &mut buf[..to_read])?;
        self.cipher.decrypt_range(offset, &mut buf[..n]);
        Ok(n)
    }
}

/// Low-memory streaming view over an edge-Huffman-only (`lz_size == None`, segmented Huffman)
/// DXA v8 member: decodes only the small `2 * edge` Huffman block (e.g. 64 KiB) up front and
/// streams/decrypts the uncompresed middle bytes directly from the underlying archive source.
struct DxaEdgeHuffmanSource {
    source: Arc<dyn RandomAccessSource>,
    cipher: MemberCipher,
    edges: Arc<[u8]>,
    edge_len: u64,
    total_len: u64,
    middle_stored_offset: u64,
}

impl RandomAccessSource for DxaEdgeHuffmanSource {
    fn len(&self) -> u64 {
        self.total_len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() || offset >= self.total_len {
            return Ok(0);
        }
        let max = usize::try_from(self.total_len - offset).unwrap_or(usize::MAX);
        let to_read = buf.len().min(max);
        let tail_start = self.total_len - self.edge_len;

        let mut written = 0usize;
        while written < to_read {
            let pos = offset + written as u64;
            let rem = to_read - written;
            if pos < self.edge_len {
                let avail = (self.edge_len - pos) as usize;
                let take = rem.min(avail);
                let src_start = pos as usize;
                buf[written..written + take]
                    .copy_from_slice(&self.edges[src_start..src_start + take]);
                written += take;
            } else if pos < tail_start {
                let avail = usize::try_from(tail_start - pos).unwrap_or(usize::MAX);
                let take = rem.min(avail);
                let stored_off = self.middle_stored_offset + (pos - self.edge_len);
                let abs_off = self
                    .cipher
                    .data_offset
                    .checked_add(stored_off)
                    .ok_or_else(|| corrupt("edge-huffman middle offset overflow"))?;
                let n = self
                    .source
                    .read_at(abs_off, &mut buf[written..written + take])?;
                if n == 0 {
                    break;
                }
                self.cipher
                    .decrypt_range(stored_off, &mut buf[written..written + n]);
                written += n;
            } else {
                let tail_off = (pos - tail_start) as usize;
                let edge_usize = self.edge_len as usize;
                let avail = edge_usize.saturating_sub(tail_off);
                let take = rem.min(avail);
                let src_start = edge_usize + tail_off;
                buf[written..written + take]
                    .copy_from_slice(&self.edges[src_start..src_start + take]);
                written += take;
            }
        }
        Ok(written)
    }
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
    data.get(at..end).ok_or_else(|| {
        corrupt(format!(
            "metadata range {at}..{end} out of bounds ({})",
            data.len()
        ))
    })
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
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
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
        let stored_len_u64 = compute_stored_len(
            entry.size,
            entry.lz_size,
            entry.huffman_size,
            self.huffman_kb,
        )?;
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

        let inter_len = usize::try_from(entry.lz_size.unwrap_or(entry.size))
            .map_err(|_| corrupt("intermediate size exceeds usize"))?;
        if inter_len > self.limits.max_member_bytes {
            return Err(VfsError::BudgetExceeded {
                kind: "dxa intermediate member",
                actual: inter_len as u64,
                limit: self.limits.max_member_bytes as u64,
            });
        }
        let end = entry
            .data_offset
            .checked_add(stored_len_u64)
            .ok_or_else(|| corrupt("member stored range overflow"))?;
        if end > self.source.len() {
            return Err(corrupt(format!(
                "member '{}' stored range {}..{end} exceeds archive length {}",
                entry.path,
                entry.data_offset,
                self.source.len()
            )));
        }

        // Pre-allocate `stored_len.max(inter_len)` so segmented Huffman can shift the middle
        // payload in place without a 2× peak allocation.
        let alloc_len = stored_len.max(inter_len);
        let mut data = Vec::with_capacity(alloc_len);
        data.resize(stored_len, 0);
        self.source.read_exact_at(entry.data_offset, &mut data)?;

        // Decrypt according to the archive's cipher profile.
        self.decrypt_member_range(entry, 0, &mut data);

        // Decompress Huffman (full or segmented in-place) if present.
        if let Some(huff_size_u64) = entry.huffman_size {
            let huff_size = usize::try_from(huff_size_u64)
                .map_err(|_| corrupt("huffman_size exceeds usize"))?;
            data = decode_segmented_huffman(
                data,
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

    /// Opens a random-access streaming view over a single archive member.
    ///
    /// - Pure uncompressed members stream & decrypt on demand with O(1) RAM.
    /// - Edge-segmented Huffman-only members (`lz_size == None`, `huffman_kb != 255`,
    ///   `size > 2 * edge`) decode only the small `2 * edge` block (typically 64 KiB) up front
    ///   and stream/decrypt the middle payload on demand.
    /// - LZ-compressed or non-segmented Huffman members fall back to `MemorySource`.
    pub fn open_entry_source(&self, entry: &DxaEntry) -> Result<Arc<dyn RandomAccessSource>> {
        let stored_len_u64 = compute_stored_len(
            entry.size,
            entry.lz_size,
            entry.huffman_size,
            self.huffman_kb,
        )?;
        let end = entry
            .data_offset
            .checked_add(stored_len_u64)
            .ok_or_else(|| corrupt("member stored range overflow"))?;
        if end > self.source.len() {
            return Err(corrupt(format!(
                "member '{}' stored range {}..{end} exceeds archive length {}",
                entry.path,
                entry.data_offset,
                self.source.len()
            )));
        }

        if entry.lz_size.is_none() && entry.huffman_size.is_none() {
            let cipher = MemberCipher::for_entry(&self.cipher, entry);
            return Ok(Arc::new(DxaMemberSource {
                source: Arc::clone(&self.source),
                cipher,
                len: entry.size,
            }));
        }

        if entry.lz_size.is_none()
            && let Some(huff_size_u64) = entry.huffman_size
            && self.huffman_kb != 255
        {
            let edge_u64 = u64::from(self.huffman_kb).saturating_mul(1024);
            if edge_u64 > 0 && entry.size > edge_u64.saturating_mul(2) {
                let huff_size = usize::try_from(huff_size_u64)
                    .map_err(|_| corrupt("huffman_size exceeds usize"))?;
                let expected_edges = usize::try_from(edge_u64.saturating_mul(2))
                    .map_err(|_| corrupt("huffman edge size exceeds usize"))?;
                let expected_middle = entry.size - edge_u64 * 2;
                if stored_len_u64 != huff_size_u64.saturating_add(expected_middle) {
                    return Err(corrupt(format!(
                        "member '{}' segmented Huffman stored size mismatch",
                        entry.path
                    )));
                }
                let cipher = MemberCipher::for_entry(&self.cipher, entry);
                let mut raw_huff = self.source.read_vec_at(
                    entry.data_offset,
                    huff_size,
                    self.limits.max_member_bytes,
                )?;
                cipher.decrypt_range(0, &mut raw_huff);
                let expanded = decode_dx_huffman(&raw_huff, expected_edges)?;
                if expanded.len() != expected_edges {
                    return Err(corrupt(format!(
                        "member '{}' edge Huffman length {} != {expected_edges}",
                        entry.path,
                        expanded.len()
                    )));
                }
                return Ok(Arc::new(DxaEdgeHuffmanSource {
                    source: Arc::clone(&self.source),
                    cipher,
                    edges: Arc::from(expanded),
                    edge_len: edge_u64,
                    total_len: entry.size,
                    middle_stored_offset: huff_size_u64,
                }));
            }
        }

        Ok(Arc::new(MemorySource::new(self.read_entry(entry)?)))
    }

    fn decrypt_member_range(&self, entry: &DxaEntry, stored_offset: u64, data: &mut [u8]) {
        let cipher = MemberCipher::for_entry(&self.cipher, entry);
        cipher.decrypt_range(stored_offset, data);
    }

    /// Looks up `path` (case-insensitive NFC) and returns a streaming random-access source.
    pub fn open_source(&self, path: &str) -> Result<Arc<dyn RandomAccessSource>> {
        let entry = self
            .get(path)
            .ok_or_else(|| VfsError::NotFound(path.to_owned()))?;
        self.open_entry_source(entry)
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
pub(crate) mod tests;
