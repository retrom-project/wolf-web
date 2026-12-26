//! `WOLFX` encrypted asset decryption (e.g. `.ttf.wolfx` fonts in WOLF RPG Editor 3.5x Pro).
//!
//! Static-blob and FNV-1 primitives reference MIT-licensed UberWolfLib (`WolfX/detail/GeneratorDetail.hpp`).

use crate::error::{Result, VfsError};

/// 5-byte magic signature at the start of every `WOLFX` container.
pub const WOLFX_MAGIC: &[u8; 5] = b"WOLFX";

/// Standard payload start offset observed in WOLF 3.5x Pro `.wolfx` containers.
pub const DEFAULT_WOLFX_DATA_OFFSET: usize = 852;

/// Minimum valid `WOLFX` header size (`"WOLFX"` + 5-byte salt + 6-byte mask/check).
pub const MIN_WOLFX_LEN: usize = 16;

/// Returns `true` when `data` begins with the 5-byte `WOLFX` magic header.
#[inline]
pub fn is_wolfx(data: &[u8]) -> bool {
    data.len() >= WOLFX_MAGIC.len() && &data[..5] == WOLFX_MAGIC
}

/// 32-bit FNV-1a hash used by `WOLFX` key derivation (`0x811C9DC5` / `0x01000193`).
pub fn fnv1_32(data: &[u8]) -> u32 {
    let mut hash = 0x811C_9DC5u32;
    for &byte in data {
        hash = 0x0100_0193u32.wrapping_mul(hash ^ u32::from(byte));
    }
    hash
}

/// Generates the 64-byte `WOLFX` static key blob for a key byte slice (empty `&[]` = default).
pub fn generate_static_blob(key: &[u8]) -> [u8; 64] {
    let mut data = [0xAAu8; 64];
    let mut dynamic_val = 0xBEu8;

    for (i, &k) in key.iter().enumerate() {
        let idx = i & 63;
        data[idx] ^= k;
        data[idx] = data[idx].wrapping_add(dynamic_val);
        data[idx] = data[idx].rotate_left(3);
        dynamic_val = k ^ 0xB3u8.wrapping_mul(dynamic_val);
    }

    for _ in 0..5 {
        for j in 0..64usize {
            let prev = data[(j + 13) & 63];
            let mix = data[j] ^ data[(j + 7) & 63];
            data[j] = prev.wrapping_add(mix).rotate_right(7);
        }
    }

    for byte in &mut data {
        if *byte == 0 {
            *byte = 1;
        }
    }

    data
}

/// Generates the 256-byte base LCG sequence from `seed` and `static_blob`.
pub fn generate_base_lcg_blob(mut seed: u32, static_blob: &[u8; 64]) -> [u8; 256] {
    for &b in static_blob {
        seed ^= u32::from(b);
    }
    let mut out = [0u8; 256];
    for slot in &mut out {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *slot = seed as u8;
    }
    out
}

/// Checks whether `bytes` is a structurally valid OpenType/TrueType (SFNT) font file,
/// verifying table bounds and table checksums.
pub fn is_valid_sfnt(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    let magic = &bytes[0..4];
    if magic == b"ttcf" {
        return bytes.len() >= 16;
    }
    if magic != b"\x00\x01\x00\x00" && magic != b"OTTO" && magic != b"true" {
        return false;
    }
    let num_tables = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let search_range = u16::from_be_bytes([bytes[6], bytes[7]]);
    if !(4..=64).contains(&num_tables) || search_range == 0 || !search_range.is_power_of_two() {
        return false;
    }
    let table_dir_end = match 12usize.checked_add(num_tables * 16) {
        Some(v) if v <= bytes.len() => v,
        _ => return false,
    };
    let _ = table_dir_end;

    for t in 0..num_tables {
        let rec = &bytes[12 + t * 16..12 + (t + 1) * 16];
        let tag = &rec[0..4];
        let expected_csum = u32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]);
        let offset = u32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]) as usize;
        let len = u32::from_be_bytes([rec[12], rec[13], rec[14], rec[15]]) as usize;
        let padded_len = (len + 3) & !3;
        let Some(end) = offset.checked_add(padded_len) else {
            return false;
        };
        if end > bytes.len() {
            return false;
        }
        let table = &bytes[offset..end];
        let mut calc = 0u32;
        for chunk in table.as_chunks::<4>().0 {
            calc = calc.wrapping_add(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        if tag == b"head" && table.len() >= 12 {
            let adj = u32::from_be_bytes([table[8], table[9], table[10], table[11]]);
            calc = calc.wrapping_sub(adj);
        }
        if calc != expected_csum {
            return false;
        }
    }
    true
}

fn looks_like_known_asset_magic(bytes: &[u8]) -> bool {
    if is_valid_sfnt(bytes) {
        return true;
    }
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return true;
    }
    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        return true;
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return true;
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return true;
    }
    if bytes.len() >= 6 && &bytes[..6] == b"\x00W\x00\x00OL" {
        return true;
    }
    false
}

/// Derives the full 256-byte `WOLFX` decryption blob for a given file header and `key`.
///
/// Validates the header self-check byte at offset 15 (`ds[5] == ds[1] ^ ds[4] ^ 0xC5`).
fn derive_wolfx_blob(data: &[u8], key: &[u8]) -> Option<[u8; 256]> {
    if data.len() < MIN_WOLFX_LEN || &data[..5] != WOLFX_MAGIC {
        return None;
    }
    let static_blob = generate_static_blob(key);
    let seed = fnv1_32(&static_blob) ^ u32::from(data[8]);
    let seq = generate_base_lcg_blob(seed, &static_blob);

    let mut ds = [0u8; 6];
    for k in 0..6 {
        ds[k] = data[10 + k] ^ seq[k];
    }

    // Header invariant verified across WOLF 3.5x Pro WOLFX containers:
    // byte 15 decrypts to 0x00 under `seq[5] ^ a[2] ^ b[1]`.
    if ds[5] != (ds[1] ^ ds[4] ^ 0xC5) {
        return None;
    }

    let a = [ds[2] ^ 0x81, ds[3] ^ 0x81, ds[4] ^ 0xC5];
    let b = [ds[0], ds[1]];

    let mut blob = [0u8; 256];
    for j in 0..256usize {
        blob[j] = seq[j] ^ a[j % 3] ^ b[j & 1];
    }
    Some(blob)
}

fn decrypt_slice_with_blob(data: &[u8], data_offset: usize, blob: &[u8; 256]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().saturating_sub(data_offset));
    for (idx, &byte) in data.iter().enumerate().skip(data_offset) {
        out.push(byte ^ blob[(idx - 10) & 0xFF]);
    }
    out
}

/// Decrypts a `WOLFX` container using a specific `key` (`&[]` for the default key).
pub fn decrypt_wolfx_with_key(data: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    if !is_wolfx(data) {
        return Err(VfsError::Decryption(
            "input does not start with WOLFX magic".into(),
        ));
    }
    if data.len() < MIN_WOLFX_LEN {
        return Err(VfsError::Decryption(format!(
            "WOLFX file too short ({} < {MIN_WOLFX_LEN})",
            data.len()
        )));
    }

    let blob = derive_wolfx_blob(data, key)
        .ok_or_else(|| VfsError::Decryption("WOLFX header key verification failed".into()))?;

    // Fast path: standard WOLF 3.5x Pro payload offset 852.
    if data.len() > DEFAULT_WOLFX_DATA_OFFSET {
        let candidate = decrypt_slice_with_blob(data, DEFAULT_WOLFX_DATA_OFFSET, &blob);
        if looks_like_known_asset_magic(&candidate) {
            return Ok(candidate);
        }
    }

    // Fallback scan for non-default padding sizes (bounded to first 4 KiB).
    let scan_end = data.len().saturating_sub(12).min(4096);
    for offset in 15..scan_end {
        if offset == DEFAULT_WOLFX_DATA_OFFSET {
            continue;
        }
        // Quick 4-byte prefix check before full allocation
        let mut head = [0u8; 8];
        for (k, slot) in head.iter_mut().enumerate() {
            if let Some(&b) = data.get(offset + k) {
                *slot = b ^ blob[(offset + k - 10) & 0xFF];
            }
        }
        let maybe_magic = &head[..4] == b"\x00\x01\x00\x00"
            || &head[..4] == b"OTTO"
            || &head[..4] == b"ttcf"
            || &head[..8] == b"\x89PNG\r\n\x1a\n"
            || &head[..4] == b"OggS"
            || &head[..4] == b"RIFF"
            || &head[..6] == b"\x00W\x00\x00OL";
        if maybe_magic {
            let candidate = decrypt_slice_with_blob(data, offset, &blob);
            if looks_like_known_asset_magic(&candidate) {
                return Ok(candidate);
            }
        }
    }

    // If header invariant passed and file is larger than default offset, return offset 852 payload.
    if data.len() > DEFAULT_WOLFX_DATA_OFFSET {
        return Ok(decrypt_slice_with_blob(
            data,
            DEFAULT_WOLFX_DATA_OFFSET,
            &blob,
        ));
    }

    Ok(decrypt_slice_with_blob(data, 15, &blob))
}

/// Decrypts a `WOLFX` container trying the default empty key first, followed by any
/// caller-supplied candidate keys.
pub fn decrypt_wolfx(data: &[u8], candidate_keys: &[&[u8]]) -> Result<Vec<u8>> {
    if !is_wolfx(data) {
        return Err(VfsError::Decryption(
            "input does not start with WOLFX magic".into(),
        ));
    }

    // Try default empty key first (preferring a verified magic/checksum match).
    let mut fallback: Option<Vec<u8>> = None;
    for key in std::iter::once(&[][..]).chain(candidate_keys.iter().copied()) {
        if let Ok(decoded) = decrypt_wolfx_with_key(data, key) {
            if looks_like_known_asset_magic(&decoded) {
                return Ok(decoded);
            }
            if fallback.is_none() {
                fallback = Some(decoded);
            }
        }
    }

    fallback.ok_or_else(|| {
        VfsError::Decryption(format!(
            "no matching WOLFX key found among {} candidate(s)",
            candidate_keys.len() + 1
        ))
    })
}

#[cfg(test)]
pub(crate) mod tests;
