//! DXArchive directory-tree & entry-table parser (DXA v3/v4/v5, v6, and v8).

use super::{
    ArchiveLimits, DxaEntry, compute_stored_len, corrupt, read_u16_le, read_u32_le, read_u64_le,
    slice_range,
};
use crate::error::{Result, VfsError};
use crate::path::{lookup_key, normalize_path};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub(super) enum IndexLayout {
    V5, // 16-byte dir, 44-byte file (u32 offsets)
    V6, // 32-byte dir, 64-byte file (u64 offsets, no huffman_size)
    V8, // 32-byte dir, 72-byte file (u64 offsets + huffman_size)
}

pub(super) struct DirectoryIndexParams<'a> {
    pub file_start: usize,
    pub dir_start: usize,
    pub data_start: u64,
    pub data_end: u64,
    pub huffman_kb: u8,
    pub code_page: u32,
    pub layout: IndexLayout,
    pub store_upper_keys: bool,
    pub limits: &'a ArchiveLimits,
}

struct RawFileRecord {
    name_addr: usize,
    attrs: u64,
    times: [u64; 3],
    data_addr: u64,
    size: u64,
    lz_size: Option<u64>,
    huffman_size: Option<u64>,
}

struct ParsedEntryName<'a> {
    full_path: String,
    orig_raw: &'a [u8],
    upper_raw: &'a [u8],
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

fn parse_file_record(f: &[u8], layout: IndexLayout) -> Result<RawFileRecord> {
    match layout {
        IndexLayout::V5 => {
            let name_addr = read_u32_le(f, 0)? as usize;
            let attrs = u64::from(read_u32_le(f, 4)?);
            let times = [read_u64_le(f, 8)?, read_u64_le(f, 16)?, read_u64_le(f, 24)?];
            let data_addr = u64::from(read_u32_le(f, 32)?);
            let size = u64::from(read_u32_le(f, 36)?);
            let pz = read_u32_le(f, 40)?;
            let lz_size = if pz == u32::MAX {
                None
            } else {
                Some(u64::from(pz))
            };
            Ok(RawFileRecord {
                name_addr,
                attrs,
                times,
                data_addr,
                size,
                lz_size,
                huffman_size: None,
            })
        }
        IndexLayout::V6 => {
            let name_addr =
                usize::try_from(read_u64_le(f, 0)?).map_err(|_| corrupt("name offset overflow"))?;
            let attrs = read_u64_le(f, 8)?;
            let times = [
                read_u64_le(f, 16)?,
                read_u64_le(f, 24)?,
                read_u64_le(f, 32)?,
            ];
            let data_addr = read_u64_le(f, 40)?;
            let size = read_u64_le(f, 48)?;
            let pz = read_u64_le(f, 56)?;
            let lz_size = if pz == u64::MAX { None } else { Some(pz) };
            Ok(RawFileRecord {
                name_addr,
                attrs,
                times,
                data_addr,
                size,
                lz_size,
                huffman_size: None,
            })
        }
        IndexLayout::V8 => {
            let name_addr =
                usize::try_from(read_u64_le(f, 0)?).map_err(|_| corrupt("name offset overflow"))?;
            let attrs = read_u64_le(f, 8)?;
            let times = [
                read_u64_le(f, 16)?,
                read_u64_le(f, 24)?,
                read_u64_le(f, 32)?,
            ];
            let data_addr = read_u64_le(f, 40)?;
            let size = read_u64_le(f, 48)?;
            let pz = read_u64_le(f, 56)?;
            let hz = read_u64_le(f, 64)?;
            let lz_size = if pz == u64::MAX { None } else { Some(pz) };
            let huffman_size = if hz == u64::MAX { None } else { Some(hz) };
            Ok(RawFileRecord {
                name_addr,
                attrs,
                times,
                data_addr,
                size,
                lz_size,
                huffman_size,
            })
        }
    }
}

fn parse_entry_name<'a>(
    names: &'a [u8],
    name_addr: usize,
    parent_path: &str,
    code_page: u32,
) -> Result<ParsedEntryName<'a>> {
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

    Ok(ParsedEntryName {
        full_path,
        orig_raw,
        upper_raw,
    })
}

fn build_file_entry(
    record: RawFileRecord,
    entry_name: ParsedEntryName<'_>,
    parent_upper_dirs: &[Vec<u8>],
    params: &DirectoryIndexParams<'_>,
    total_decoded: &mut u64,
) -> Result<DxaEntry> {
    let limits = params.limits;
    *total_decoded = total_decoded
        .checked_add(record.size)
        .ok_or_else(|| corrupt("cumulative decoded size overflow"))?;
    if record.size > limits.max_member_bytes as u64 {
        return Err(VfsError::BudgetExceeded {
            kind: "dxa member size",
            actual: record.size,
            limit: limits.max_member_bytes as u64,
        });
    }
    if *total_decoded > limits.max_total_decoded_bytes {
        return Err(VfsError::BudgetExceeded {
            kind: "dxa total decoded size",
            actual: *total_decoded,
            limit: limits.max_total_decoded_bytes,
        });
    }

    if record
        .lz_size
        .is_some_and(|s| s > limits.max_member_bytes as u64)
        || record
            .huffman_size
            .is_some_and(|s| s > limits.max_member_bytes as u64)
    {
        return Err(VfsError::BudgetExceeded {
            kind: "dxa compressed member size",
            actual: record
                .lz_size
                .unwrap_or(0)
                .max(record.huffman_size.unwrap_or(0)),
            limit: limits.max_member_bytes as u64,
        });
    }

    let abs_offset = params
        .data_start
        .checked_add(record.data_addr)
        .ok_or_else(|| corrupt("member offset overflow"))?;

    let stored_len = compute_stored_len(
        record.size,
        record.lz_size,
        record.huffman_size,
        params.huffman_kb,
    )?;
    let member_end = abs_offset
        .checked_add(stored_len)
        .ok_or_else(|| corrupt("member end offset overflow"))?;
    if abs_offset < params.data_start || member_end > params.data_end {
        return Err(corrupt(format!(
            "member '{}' range {abs_offset}..{member_end} outside data region {}..{}",
            entry_name.full_path, params.data_start, params.data_end
        )));
    }

    let mut upper_key_components = Vec::new();
    if params.store_upper_keys {
        upper_key_components.push(entry_name.upper_raw.to_vec());
        for dir_upper in parent_upper_dirs.iter().rev() {
            upper_key_components.push(dir_upper.clone());
        }
    }

    Ok(DxaEntry {
        path: entry_name.full_path,
        raw_name: entry_name.orig_raw.to_vec(),
        attributes: record.attrs,
        times: record.times,
        data_offset: abs_offset,
        size: record.size,
        lz_size: record.lz_size,
        huffman_size: record.huffman_size,
        upper_key_components,
    })
}

pub(super) fn parse_directory_index(
    meta: &[u8],
    params: &DirectoryIndexParams<'_>,
) -> Result<BTreeMap<String, DxaEntry>> {
    let names = slice_range(meta, 0, params.file_start)?;
    let files = slice_range(
        meta,
        params.file_start,
        params.dir_start.saturating_sub(params.file_start),
    )?;
    let dirs = &meta[params.dir_start..];

    let (dir_rec_size, file_rec_size) = match params.layout {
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
        if depth > params.limits.max_depth {
            return Err(corrupt(format!(
                "directory depth exceeds {}",
                params.limits.max_depth
            )));
        }
        if !seen_dirs.insert(dir_off) {
            return Err(corrupt(format!("directory cycle at offset {dir_off}")));
        }
        if dir_off % dir_rec_size != 0 {
            return Err(corrupt(format!(
                "unaligned directory record offset {dir_off}"
            )));
        }

        let d = slice_range(dirs, dir_off, dir_rec_size)?;
        let (count, first_file) = match params.layout {
            IndexLayout::V5 => (read_u32_le(d, 8)? as usize, read_u32_le(d, 12)? as usize),
            IndexLayout::V6 | IndexLayout::V8 => (
                usize::try_from(read_u64_le(d, 16)?)
                    .map_err(|_| corrupt("directory entry count overflow"))?,
                usize::try_from(read_u64_le(d, 24)?)
                    .map_err(|_| corrupt("file table offset overflow"))?,
            ),
        };

        if first_file % file_rec_size != 0 {
            return Err(corrupt(format!(
                "unaligned file record offset {first_file}"
            )));
        }
        total_records = total_records
            .checked_add(count)
            .ok_or_else(|| corrupt("entry count overflow"))?;
        if total_records > params.limits.max_entries {
            return Err(VfsError::BudgetExceeded {
                kind: "dxa entries",
                actual: total_records as u64,
                limit: params.limits.max_entries as u64,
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
            let record = parse_file_record(f, params.layout)?;

            if (record.attrs & 0x400) != 0 {
                return Err(corrupt("reparse point / symlink attribute in archive"));
            }

            let entry_name =
                parse_entry_name(names, record.name_addr, &parent_path, params.code_page)?;

            // Directory entry
            if (record.attrs & 0x10) != 0 {
                let child_dir_off = usize::try_from(record.data_addr)
                    .map_err(|_| corrupt("child directory offset overflow"))?;
                let mut next_upper = parent_upper_dirs.clone();
                if params.store_upper_keys {
                    next_upper.push(entry_name.upper_raw.to_vec());
                }
                stack.push((child_dir_off, entry_name.full_path, next_upper, depth + 1));
                continue;
            }

            let entry = build_file_entry(
                record,
                entry_name,
                &parent_upper_dirs,
                params,
                &mut total_decoded,
            )?;
            let key = lookup_key(&entry.path);
            entries.insert(key, entry);
        }
    }

    Ok(entries)
}
