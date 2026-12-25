//! Clean-room DXArchive v8 (`huffman_kb = 12`) writer supporting segmented edge-Huffman
//! streaming members and full-Huffman compact members across multiple subdirectories.

use std::collections::BTreeMap;

use super::binary::{push_u16, push_u32};

/// Edge Huffman window in KiB matching WOLF RPG Editor v3.x DXA v8 archives (`12` KiB per edge).
pub(super) const SYNTH_DXA_HUFFMAN_KB: u8 = 12;

/// Input file entry `(dir_name, file_name, plain_payload)` for [`build_dxa_v8_huffman`].
pub(super) struct DxaInputMember<'a> {
    pub(super) dir_name: &'a [u8],
    pub(super) file_name: &'a [u8],
    pub(super) payload: &'a [u8],
}

struct StoredMember {
    dir_name: Vec<u8>,
    file_name: Vec<u8>,
    orig_size: u64,
    data_offset: u64,
    huffman_size: u64,
}

/// Encodes `plain` using clean-room DXArchive Huffman format with uniform symbol weights (`1`).
///
/// With equal weights and deterministic lowest-index tie-breaking, every byte `b` receives its
/// exact 8-bit code (MSB = root step, LSB = leaf step), emitted LSB-first into payload bytes.
pub(super) fn encode_dx_huffman_equal_weight(plain: &[u8]) -> Vec<u8> {
    let mut header_bits = Vec::with_capacity(2048);
    let mut push_bits = |width: usize, val: u64| {
        for shift in (0..width).rev() {
            header_bits.push(((val >> shift) & 1) as u8);
        }
    };

    let orig_bits = if plain.is_empty() {
        1usize
    } else {
        (usize::BITS - plain.len().leading_zeros()) as usize
    };
    let payload_len = plain.len() + 1;
    let comp_bits = (usize::BITS - payload_len.leading_zeros()) as usize;

    push_bits(6, (orig_bits - 1) as u64);
    push_bits(orig_bits, plain.len() as u64);
    push_bits(6, (comp_bits - 1) as u64);
    push_bits(comp_bits, payload_len as u64);

    for i in 0..256 {
        push_bits(3, 0); // 2-bit delta
        push_bits(1, 0); // positive
        push_bits(2, u64::from(i == 0)); // weight[0] = 1, remaining deltas = 0 -> all weights = 1
    }

    let header_bytes = header_bits.len().div_ceil(8);
    let mut out = vec![0u8; header_bytes + payload_len];
    for (i, bit) in header_bits.into_iter().enumerate() {
        out[i >> 3] |= bit << (7 - (i & 7));
    }
    for (i, &b) in plain.iter().enumerate() {
        out[header_bytes + i] = b.reverse_bits();
    }
    out
}

/// Builds a valid unencrypted DXA v8 archive (`NO_KEY | NO_HEADPRESS` = `0x0003`) with
/// `header[48] = huffman_kb`:
/// - Members with `payload.len() > 2 * huffman_kb * 1024` are stored as segmented edge-Huffman
///   (`huffman(head || tail) || raw_middle`), exercising `wolf_vfs`'s `DxaEdgeHuffmanSource`
///   random-access streaming reader.
/// - Smaller members are stored as full Huffman blocks, exercising `decode_dx_huffman`.
pub(super) fn build_dxa_v8_huffman(members: &[DxaInputMember<'_>], huffman_kb: u8) -> Vec<u8> {
    let edge = usize::from(huffman_kb) * 1024;
    let mut data_blob = Vec::new();
    let mut stored_by_dir: BTreeMap<Vec<u8>, Vec<StoredMember>> = BTreeMap::new();

    for m in members {
        let data_offset = data_blob.len() as u64;
        let huffman_size = if huffman_kb != 255 && edge > 0 && m.payload.len() > edge * 2 {
            let mut edges = Vec::with_capacity(edge * 2);
            edges.extend_from_slice(&m.payload[..edge]);
            edges.extend_from_slice(&m.payload[m.payload.len() - edge..]);
            let huff_block = encode_dx_huffman_equal_weight(&edges);
            let huff_len = huff_block.len() as u64;
            data_blob.extend_from_slice(&huff_block);
            data_blob.extend_from_slice(&m.payload[edge..m.payload.len() - edge]);
            huff_len
        } else {
            let huff_block = encode_dx_huffman_equal_weight(m.payload);
            let huff_len = huff_block.len() as u64;
            data_blob.extend_from_slice(&huff_block);
            huff_len
        };
        stored_by_dir
            .entry(m.dir_name.to_vec())
            .or_default()
            .push(StoredMember {
                dir_name: m.dir_name.to_vec(),
                file_name: m.file_name.to_vec(),
                orig_size: m.payload.len() as u64,
                data_offset,
                huffman_size,
            });
    }

    let mut names = Vec::new();
    push_u32(&mut names, 0);

    let mut dir_name_offs = Vec::with_capacity(stored_by_dir.len());
    let mut file_groups: Vec<Vec<(u64, &StoredMember)>> = Vec::with_capacity(stored_by_dir.len());
    for (dir_name, files) in &stored_by_dir {
        dir_name_offs.push(push_dxa_name(&mut names, dir_name));
        let mut group = Vec::with_capacity(files.len());
        for f in files {
            group.push((push_dxa_name(&mut names, &f.file_name), f));
        }
        file_groups.push(group);
    }

    let num_dirs = stored_by_dir.len();
    let total_files: usize = stored_by_dir.values().map(Vec::len).sum();
    let file_start = names.len();
    let total_file_recs = 1 + num_dirs + total_files;
    let mut files_tbl = vec![0u8; 72 * total_file_recs];

    // Rec 0 = root placeholder; recs `1..=num_dirs` = subdirectories; remaining = member files.
    let mut next_file_rec = 1 + num_dirs;
    let mut dirs_tbl = vec![0u8; 32 * (1 + num_dirs)];
    // Dir 0 (root): parent = u64::MAX, count = num_dirs, first_file_rec = rec 1 (offset 72).
    write_u64(&mut dirs_tbl, 8, u64::MAX);
    write_u64(&mut dirs_tbl, 16, num_dirs as u64);
    write_u64(&mut dirs_tbl, 24, 72);

    for (dir_idx, (dir_name_off, group)) in dir_name_offs.iter().zip(file_groups.iter()).enumerate()
    {
        let dir_rec_off = (1 + dir_idx) * 72;
        let child_dir_off = (1 + dir_idx) * 32;
        write_u64(&mut files_tbl, dir_rec_off, *dir_name_off);
        write_u64(&mut files_tbl, dir_rec_off + 8, 0x10); // directory attribute
        write_u64(&mut files_tbl, dir_rec_off + 40, child_dir_off as u64);

        let first_child_rec_off = next_file_rec * 72;
        write_u64(&mut dirs_tbl, child_dir_off, dir_rec_off as u64);
        write_u64(&mut dirs_tbl, child_dir_off + 8, 0); // parent = root dir (offset 0)
        write_u64(&mut dirs_tbl, child_dir_off + 16, group.len() as u64);
        write_u64(
            &mut dirs_tbl,
            child_dir_off + 24,
            first_child_rec_off as u64,
        );

        for &(fname_off, member) in group {
            let rec_off = next_file_rec * 72;
            write_u64(&mut files_tbl, rec_off, fname_off);
            write_u64(&mut files_tbl, rec_off + 8, 0x20); // regular file attribute
            write_u64(&mut files_tbl, rec_off + 40, member.data_offset);
            write_u64(&mut files_tbl, rec_off + 48, member.orig_size);
            write_u64(&mut files_tbl, rec_off + 56, u64::MAX); // no LZ
            write_u64(&mut files_tbl, rec_off + 64, member.huffman_size);
            let _ = &member.dir_name;
            next_file_rec += 1;
        }
    }

    let dir_start = file_start + files_tbl.len();
    let mut meta = Vec::with_capacity(names.len() + files_tbl.len() + dirs_tbl.len());
    meta.extend_from_slice(&names);
    meta.extend_from_slice(&files_tbl);
    meta.extend_from_slice(&dirs_tbl);

    let data_start = 64u64;
    let name_start = data_start + data_blob.len() as u64;
    let mut hdr = [0u8; 64];
    hdr[0..4].copy_from_slice(b"DX\x08\x00");
    hdr[4..8].copy_from_slice(&(meta.len() as u32).to_le_bytes());
    write_u64(&mut hdr, 8, data_start);
    write_u64(&mut hdr, 16, name_start);
    write_u64(&mut hdr, 24, file_start as u64);
    write_u64(&mut hdr, 32, dir_start as u64);
    hdr[40..44].copy_from_slice(&932u32.to_le_bytes()); // CP932 metadata codepage
    hdr[44..48].copy_from_slice(&0x0003u32.to_le_bytes()); // NO_KEY | NO_HEADPRESS
    hdr[48] = huffman_kb;

    let mut out = Vec::with_capacity(64 + data_blob.len() + meta.len());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&data_blob);
    out.extend_from_slice(&meta);
    out
}

fn push_dxa_name(names: &mut Vec<u8>, orig: &[u8]) -> u64 {
    let off = names.len() as u64;
    let upper: Vec<u8> = orig.iter().map(u8::to_ascii_uppercase).collect();
    let padded = (orig.len() + 1).div_ceil(4) * 4;
    let words = (padded / 4) as u16;
    push_u16(names, words);
    push_u16(names, 0);
    names.extend_from_slice(&upper);
    names.resize(names.len() + (padded - upper.len()), 0);
    names.extend_from_slice(orig);
    names.resize(names.len() + (padded - orig.len()), 0);
    off
}

fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}
