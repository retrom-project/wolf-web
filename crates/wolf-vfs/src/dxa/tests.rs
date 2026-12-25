use super::*;
use crate::crypto::{
    WOLF_V331_KEY_STRING, WOLF_V350_KEY_STRING, aes_body_len_for_version, crypt_addresses,
    init_wolf_crypt_key,
};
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
    wolf_crypt_xor(
        &mut enc_body,
        &inner_key,
        payload.len() as u64,
        crypt_version,
    );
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
    let payload: Vec<u8> = (0..2500usize)
        .map(|i| ((i * 73 + 19) & 0xFF) as u8)
        .collect();
    let p15: [u8; 15] = [
        6, 113, 233, 133, 19, 244, 159, 232, 159, 114, 5, 86, 180, 87, 39,
    ];
    let raw = build_synthetic_wolfcrypt_v8(&payload, 0x014B, p15, Some(WOLF_V331_KEY_STRING), None);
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
    let p15: [u8; 15] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
    ];
    let raw_empty =
        build_synthetic_wolfcrypt_v8(b"", 0x015E, p15, Some(WOLF_V350_KEY_STRING), None);
    let arch_empty = DxaArchive::open(
        Arc::new(MemorySource::new(raw_empty)),
        &ArchiveOptions::default(),
    )
    .unwrap();
    assert_eq!(arch_empty.read_bytes("Test.bin").unwrap(), b"");

    // Partial overlap: 48-byte payload (`name_start == 112 < 64 + body_len`).
    let payload = b"small-archive-overlap-payload-0123456789abcdef!!";
    let raw_small =
        build_synthetic_wolfcrypt_v8(payload, 0x015E, p15, Some(WOLF_V350_KEY_STRING), None);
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
    let p15: [u8; 15] = [
        0x91, 0x02, 0xF3, 0x14, 0x85, 0x26, 0xC7, 0x38, 0x69, 0x4A, 0x5B, 0xEC, 0x7D, 0x8E, 0x9F,
    ];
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

fn assert_streaming_matches_read(arch: &DxaArchive, path: &str, expected: &[u8]) {
    let stream = arch.open_source(path).expect("open_source");
    assert_eq!(stream.len(), expected.len() as u64);

    // 1. Odd-stride sequential read across entire member.
    let mut seq = Vec::new();
    let mut off = 0u64;
    let strides = [1usize, 7, 13, 64, 513, 1024, 37];
    let mut step = 0usize;
    while off < stream.len() {
        let len = strides[step % strides.len()];
        step += 1;
        let mut buf = vec![0u8; len];
        let n = stream.read_at(off, &mut buf).expect("stream read_at");
        assert!(n > 0);
        seq.extend_from_slice(&buf[..n]);
        off += n as u64;
    }
    assert_eq!(seq, expected);

    // 2. Random non-aligned seeks (including boundaries, tail, and past EOF).
    for &(pos, len) in &[
        (0usize, 17usize),
        (expected.len().saturating_sub(17), 32),
        (expected.len() / 2, 129),
        (1020.min(expected.len()), 32),
        (expected.len(), 16),
    ] {
        let mut buf = vec![0u8; len];
        let n = stream.read_at(pos as u64, &mut buf).unwrap();
        let want_end = pos.saturating_add(len).min(expected.len());
        let want = &expected[pos.min(expected.len())..want_end];
        assert_eq!(&buf[..n], want, "mismatch at offset {pos} len {len}");
    }
}

#[test]
fn streaming_member_source_matches_full_read_across_ciphers() {
    let payload: Vec<u8> = (0..3200usize)
        .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8)
        .collect();
    let p15: [u8; 15] = [
        6, 113, 233, 133, 19, 244, 159, 232, 159, 114, 5, 86, 180, 87, 39,
    ];

    // WolfCrypt v3.31 crossing 1024-byte AES boundary
    let raw_wc =
        build_synthetic_wolfcrypt_v8(&payload, 0x014B, p15, Some(WOLF_V331_KEY_STRING), None);
    let arch_wc = DxaArchive::open(
        Arc::new(MemorySource::new(raw_wc)),
        &ArchiveOptions::default(),
    )
    .unwrap();
    assert_streaming_matches_read(&arch_wc, "Test.bin", &payload);

    // WolfCrypt Pro v3.50
    let pro_key = [0x42, 0xA9, 0x17, 0xE3];
    let key_str = b"PRO-STREAM-KEY";
    let raw_pro = build_synthetic_wolfcrypt_v8(&payload, 0x03FC, p15, Some(key_str), Some(pro_key));
    let opts_pro = ArchiveOptions {
        extra_v8_key_strings: vec![("wolf-pro".into(), key_str.to_vec())],
        pro_key: Some(pro_key),
        ..ArchiveOptions::default()
    };
    let arch_pro = DxaArchive::open(Arc::new(MemorySource::new(raw_pro)), &opts_pro).unwrap();
    assert_streaming_matches_read(&arch_pro, "Test.bin", &payload);

    // DXA v8 Key7
    let raw_k7 = build_synthetic_key7_v8(&payload, crate::crypto::WOLF_V2225_KEY_STRING);
    let arch_k7 = DxaArchive::open(
        Arc::new(MemorySource::new(raw_k7)),
        &ArchiveOptions::default(),
    )
    .unwrap();
    assert_streaming_matches_read(&arch_k7, "Test.bin", &payload);
}

struct CountingSource {
    inner: MemorySource,
    bytes_read: std::sync::atomic::AtomicU64,
}

impl RandomAccessSource for CountingSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        self.bytes_read
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

#[test]
fn streaming_edge_huffman_source_reads_only_edges_at_open_and_streams_middle_on_demand() {
    use std::sync::atomic::Ordering;

    // 1 KiB edge Huffman (`huffman_kb = 1`), 32 KiB uncompressed middle => 34 KiB logical member.
    let edge = 1024usize;
    let middle_len = 32 * 1024;
    let total_len = edge * 2 + middle_len;
    let plain: Vec<u8> = (0..total_len)
        .map(|i| ((i.wrapping_mul(37).wrapping_add(11)) & 0xFF) as u8)
        .collect();

    let mut edges_plain = Vec::with_capacity(edge * 2);
    edges_plain.extend_from_slice(&plain[..edge]);
    edges_plain.extend_from_slice(&plain[total_len - edge..]);
    let huff_block = crate::compression::tests::encode_equal_weight_huffman(&edges_plain);
    let huff_size = huff_block.len();

    let mut stored_body = Vec::with_capacity(huff_size + middle_len);
    stored_body.extend_from_slice(&huff_block);
    stored_body.extend_from_slice(&plain[edge..total_len - edge]);

    // Encrypt with DXA v8 Key7 + NO_HEADPRESS (`huffman_kb = 1`).
    let key_str = crate::crypto::WOLF_V2225_KEY_STRING;
    let mut names = Vec::new();
    names.extend_from_slice(&0u32.to_le_bytes());
    let orig = b"Bgm.ogg";
    let upper = b"BGM.OGG";
    let padded = 8usize;
    names.extend_from_slice(&2u16.to_le_bytes());
    names.extend_from_slice(&0u16.to_le_bytes());
    let mut u = vec![0u8; padded];
    u[..upper.len()].copy_from_slice(upper);
    let mut o = vec![0u8; padded];
    o[..orig.len()].copy_from_slice(orig);
    names.extend_from_slice(&u);
    names.extend_from_slice(&o);
    let file_start = names.len();

    let mut files = vec![0u8; 72 * 2];
    files[72..80].copy_from_slice(&4u64.to_le_bytes());
    files[72 + 8..72 + 16].copy_from_slice(&0x20u64.to_le_bytes());
    files[72 + 40..72 + 48].copy_from_slice(&0u64.to_le_bytes());
    files[72 + 48..72 + 56].copy_from_slice(&(total_len as u64).to_le_bytes());
    files[72 + 56..72 + 64].copy_from_slice(&u64::MAX.to_le_bytes()); // lz_size = None
    files[72 + 64..72 + 72].copy_from_slice(&(huff_size as u64).to_le_bytes());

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
    let name_start = data_start + stored_body.len() as u64;
    let mut header = [0u8; 64];
    header[0..4].copy_from_slice(b"DX\x08\x00");
    header[4..8].copy_from_slice(&(meta.len() as u32).to_le_bytes());
    header[8..16].copy_from_slice(&data_start.to_le_bytes());
    header[16..24].copy_from_slice(&name_start.to_le_bytes());
    header[24..32].copy_from_slice(&(file_start as u64).to_le_bytes());
    header[32..40].copy_from_slice(&(dir_start as u64).to_le_bytes());
    header[40..44].copy_from_slice(&932u32.to_le_bytes());
    header[44..48].copy_from_slice(&0x0002u32.to_le_bytes());
    header[48] = 1; // huffman_kb = 1

    let mut body_key_buf = Vec::from(key_str);
    body_key_buf.extend_from_slice(b"BGM.OGG");
    let body_k7 = derive_dxa8_key7(&body_key_buf);
    xor_cyclic_7(&mut stored_body, &body_k7, total_len as u64);

    let meta_k7 = derive_dxa8_key7(key_str);
    xor_cyclic_7(&mut meta, &meta_k7, 0);

    let mut full = Vec::with_capacity(64 + stored_body.len() + meta.len());
    full.extend_from_slice(&header);
    full.extend_from_slice(&stored_body);
    full.extend_from_slice(&meta);

    let spy = Arc::new(CountingSource {
        inner: MemorySource::new(full),
        bytes_read: std::sync::atomic::AtomicU64::new(0),
    });
    let arch = DxaArchive::open(spy.clone(), &ArchiveOptions::default()).unwrap();
    spy.bytes_read.store(0, Ordering::Relaxed);

    // Opening the streaming source reads ONLY the ~2 KiB Huffman edge block, NOT the 32 KiB middle!
    let stream = arch.open_source("Bgm.ogg").unwrap();
    let bytes_at_open = spy.bytes_read.load(Ordering::Relaxed);
    assert_eq!(bytes_at_open, huff_size as u64);
    assert!(bytes_at_open < (middle_len / 4) as u64);

    // Reading head & tail causes ZERO additional backend I/O!
    let mut head_buf = vec![0u8; edge];
    assert_eq!(stream.read_at(0, &mut head_buf).unwrap(), edge);
    assert_eq!(head_buf, plain[..edge]);
    let mut tail_buf = vec![0u8; edge];
    assert_eq!(
        stream
            .read_at((total_len - edge) as u64, &mut tail_buf)
            .unwrap(),
        edge
    );
    assert_eq!(tail_buf, plain[total_len - edge..]);
    assert_eq!(spy.bytes_read.load(Ordering::Relaxed), bytes_at_open);

    // Full cross-boundary parity (head -> middle -> tail) matches `read_bytes` bit-for-bit.
    assert_streaming_matches_read(&arch, "Bgm.ogg", &plain);
    assert_eq!(arch.read_bytes("Bgm.ogg").unwrap(), plain);
}
