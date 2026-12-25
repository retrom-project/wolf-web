//! DXArchive header probing, decryption, and metadata loading (DXA v3/v4/v5, v6, and v8).

use super::index::{DirectoryIndexParams, IndexLayout, parse_directory_index};
use super::{
    ArchiveLimits, ArchiveOptions, ArchiveProfile, DxaArchive, DxaCipher, corrupt, read_u32_le,
    read_u64_le,
};
use crate::compression::{decode_dx_huffman, decode_dx_lz};
use crate::crypto::{
    WOLF_CHACHA20_V1_KEY, WOLF_CHACHA20_V1_NONCE, WOLF_V201_CLASSIC_SOURCE,
    WOLF_V210_CLASSIC_SOURCE, WOLF_V220_CLASSIC_SOURCE, WOLF_V300_KEY_STRING, WOLF_V314_KEY_STRING,
    WOLF_V331_KEY_STRING, WOLF_V350_KEY_STRING, WOLF_V2225_KEY_STRING, WolfAes,
    aes_body_len_for_version, crypt_addresses, derive_classic_dxa_key12, derive_dxa8_key7,
    init_wolf_crypt_key, wolf_chacha20_xor, wolf_crypt_xor, xor_cyclic_7, xor_cyclic_12,
};
use crate::error::{Result, VfsError};
use crate::source::RandomAccessSource;
use std::sync::Arc;

#[derive(Clone, Copy)]
struct V8HeaderCommon {
    code_page: u32,
    huffman_kb: u8,
    crypt_version: u16,
    no_head_press: bool,
}

#[derive(Clone, Copy)]
struct V8HeaderFields {
    meta_len: usize,
    data_start: u64,
    name_start: u64,
    file_start: usize,
    dir_start: usize,
}

impl V8HeaderFields {
    fn parse(header: &[u8; 64]) -> Result<Self> {
        let meta_len = read_u32_le(header, 4)? as usize;
        let data_start = read_u64_le(header, 8)?;
        let name_start = read_u64_le(header, 16)?;
        let file_start = usize::try_from(read_u64_le(header, 24)?)
            .map_err(|_| corrupt("file_start overflow"))?;
        let dir_start =
            usize::try_from(read_u64_le(header, 32)?).map_err(|_| corrupt("dir_start overflow"))?;
        Ok(Self {
            meta_len,
            data_start,
            name_start,
            file_start,
            dir_start,
        })
    }

    fn index_params<'a>(
        &self,
        common: V8HeaderCommon,
        store_upper_keys: bool,
        limits: &'a ArchiveLimits,
    ) -> DirectoryIndexParams<'a> {
        DirectoryIndexParams {
            file_start: self.file_start,
            dir_start: self.dir_start,
            data_start: self.data_start,
            data_end: self.name_start,
            huffman_kb: common.huffman_kb,
            code_page: common.code_page,
            layout: IndexLayout::V8,
            store_upper_keys,
            limits,
        }
    }
}

impl DxaArchive {
    pub(super) fn open_v8(
        source: Arc<dyn RandomAccessSource>,
        header: [u8; 64],
        options: &ArchiveOptions,
    ) -> Result<Self> {
        let code_page = read_u32_le(&header, 40)?;
        let flags = read_u32_le(&header, 44)?;
        let huffman_kb = header[48];
        let mut p15 = [0u8; 15];
        p15.copy_from_slice(&header[49..64]);

        let crypt_version = (flags >> 16) as u16;
        let no_key = (flags & 0x0001) != 0;
        let no_head_press = (flags & 0x0002) != 0;
        let common = V8HeaderCommon {
            code_page,
            huffman_kb,
            crypt_version,
            no_head_press,
        };

        if no_key {
            return Self::open_v8_plain(source, &header, common, options);
        }

        // ChaCha20 variant (crypt_version == 0x64 or 0xC8)
        if crypt_version == 0x64 || crypt_version == 0xC8 {
            return Self::open_v8_chacha20(source, &header, common, options);
        }

        // WolfCrypt v3.31 (0x14B), v3.50 (0x15E), or Pro v2/v3 (> 1000): non-zero p15 or crypt_version >= 0x14B
        // (Pro v1 `crypt_version == 1000` with zero `p15` uses the standard DXA v8 7-byte keystream).
        let uses_wolf_crypt = p15 != [0u8; 15] || (crypt_version >= 0x14B && crypt_version != 1000);
        if uses_wolf_crypt {
            return Self::open_v8_wolf_crypt(source, header, &p15, common, options);
        }

        // Standard DXA v8 7-byte CRC keystream (WOLF v2.225 flags=0, v3.00 0x12C, v3.14 0x13A).
        Self::open_v8_key7(source, &header, common, options)
    }

    fn open_v8_plain(
        source: Arc<dyn RandomAccessSource>,
        header: &[u8; 64],
        common: V8HeaderCommon,
        options: &ArchiveOptions,
    ) -> Result<Self> {
        let file_len = source.len();
        let limits = options.limits;
        let fields = V8HeaderFields::parse(header)?;
        Self::validate_v8_bounds(file_len, &fields, &limits)?;

        let meta_stored = (file_len - fields.name_start) as usize;
        let raw_meta =
            source.read_vec_at(fields.name_start, meta_stored, limits.max_metadata_bytes)?;
        let meta =
            Self::decompress_v8_meta(&raw_meta, fields.meta_len, common.no_head_press, &limits)?;
        let entries = parse_directory_index(&meta, &fields.index_params(common, false, &limits))?;

        Ok(Self {
            source,
            profile: ArchiveProfile::DxaV8Plain,
            cipher: Arc::new(DxaCipher::V8Plain),
            huffman_kb: common.huffman_kb,
            data_start: fields.data_start,
            data_end: fields.name_start,
            limits,
            entries,
        })
    }

    fn open_v8_chacha20(
        source: Arc<dyn RandomAccessSource>,
        header: &[u8; 64],
        common: V8HeaderCommon,
        options: &ArchiveOptions,
    ) -> Result<Self> {
        let file_len = source.len();
        let limits = options.limits;
        let (cc_key, cc_nonce) = options
            .chacha_key
            .unwrap_or((WOLF_CHACHA20_V1_KEY, WOLF_CHACHA20_V1_NONCE));
        let fields = V8HeaderFields::parse(header)?;
        Self::validate_v8_bounds(file_len, &fields, &limits)?;

        let meta_stored = (file_len - fields.name_start) as usize;
        let mut raw_meta =
            source.read_vec_at(fields.name_start, meta_stored, limits.max_metadata_bytes)?;
        wolf_chacha20_xor(&cc_key, &cc_nonce, fields.name_start, &mut raw_meta);
        let meta =
            Self::decompress_v8_meta(&raw_meta, fields.meta_len, common.no_head_press, &limits)?;
        let entries = parse_directory_index(&meta, &fields.index_params(common, false, &limits))?;

        Ok(Self {
            source,
            profile: ArchiveProfile::DxaV8ChaCha20 {
                crypt_version: common.crypt_version,
            },
            cipher: Arc::new(DxaCipher::V8ChaCha20 {
                key: cc_key,
                nonce: cc_nonce,
            }),
            huffman_kb: common.huffman_kb,
            data_start: fields.data_start,
            data_end: fields.name_start,
            limits,
            entries,
        })
    }

    fn open_v8_wolf_crypt(
        source: Arc<dyn RandomAccessSource>,
        mut header: [u8; 64],
        p15: &[u8; 15],
        common: V8HeaderCommon,
        options: &ArchiveOptions,
    ) -> Result<Self> {
        let file_len = source.len();
        let limits = options.limits;
        let crypt_version = common.crypt_version;

        crypt_addresses(&mut header, p15, crypt_version);
        let fields = V8HeaderFields::parse(&header)?;
        Self::validate_v8_bounds(file_len, &fields, &limits)?;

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
        let outer_key = Box::new(init_wolf_crypt_key(crypt_version, p15, None, true, key_str));
        let inner_key = Box::new(init_wolf_crypt_key(
            crypt_version,
            p15,
            options.pro_key.as_ref(),
            false,
            None,
        ));
        let aes = WolfAes::from_archive_header(p15, options.pro_key.as_ref(), crypt_version);
        let body_len =
            aes_body_len_for_version(crypt_version, p15, options.pro_key.as_ref(), file_len);
        if body_len > file_len.saturating_sub(64) {
            return Err(corrupt("AES body length exceeds archive size"));
        }

        // Streaming metadata read: ONLY `name_start..file_len` is read from the source!
        let meta_stored = (file_len - fields.name_start) as usize;
        let mut raw_meta =
            source.read_vec_at(fields.name_start, meta_stored, limits.max_metadata_bytes)?;

        // Outer WolfCrypt XOR applies over archive bytes `[64 .. file_len - 64)`.
        let outer_end = file_len.saturating_sub(64);
        if fields.name_start < outer_end {
            let overlap_len = (outer_end - fields.name_start).min(raw_meta.len() as u64) as usize;
            wolf_crypt_xor(
                &mut raw_meta[..overlap_len],
                &outer_key,
                fields.name_start,
                crypt_version,
            );
        }

        // When an archive is small (`64 + body_len > name_start`), native DXArchive's
        // body AES-CTR pass (`[64 .. 64 + body_len)`) overlaps the metadata region too.
        let body_aes_end = 64u64.saturating_add(body_len);
        if fields.name_start < body_aes_end {
            let overlap_len =
                (body_aes_end - fields.name_start).min(raw_meta.len() as u64) as usize;
            aes.crypt_at_byte_offset(fields.name_start - 64, &mut raw_meta[..overlap_len]);
        }

        // AES-CTR second region starts immediately after `ceil(body_len / 16)` blocks.
        let mut meta_aes = aes.clone();
        meta_aes.seek_blocks(body_len.div_ceil(16));
        meta_aes.crypt_region(&mut raw_meta);

        // Inner WolfCrypt XOR starts at offset 0 for metadata.
        wolf_crypt_xor(&mut raw_meta, &inner_key, 0, crypt_version);

        let meta =
            Self::decompress_v8_meta(&raw_meta, fields.meta_len, common.no_head_press, &limits)?;
        let entries = parse_directory_index(&meta, &fields.index_params(common, false, &limits))?;

        Ok(Self {
            source,
            profile: ArchiveProfile::DxaV8WolfCrypt {
                crypt_version,
                pro_protected: crypt_version >= 1000 || options.pro_key.is_some(),
            },
            cipher: Arc::new(DxaCipher::V8WolfCrypt {
                crypt_version,
                outer_key,
                inner_key,
                aes,
                body_len,
                archive_len: file_len,
            }),
            huffman_kb: common.huffman_kb,
            data_start: fields.data_start,
            data_end: fields.name_start,
            limits,
            entries,
        })
    }

    fn open_v8_key7(
        source: Arc<dyn RandomAccessSource>,
        header: &[u8; 64],
        common: V8HeaderCommon,
        options: &ArchiveOptions,
    ) -> Result<Self> {
        let file_len = source.len();
        let limits = options.limits;
        let crypt_version = common.crypt_version;

        let fields = V8HeaderFields::parse(header)?;
        Self::validate_v8_bounds(file_len, &fields, &limits)?;

        let meta_stored = (file_len - fields.name_start) as usize;
        let meta_enc =
            source.read_vec_at(fields.name_start, meta_stored, limits.max_metadata_bytes)?;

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

        let index_params = fields.index_params(common, true, &limits);
        for (label, key_str) in candidates {
            let k7 = derive_dxa8_key7(key_str);
            let mut trial = meta_enc.clone();
            xor_cyclic_7(&mut trial, &k7, 0);
            let Ok(meta) =
                Self::decompress_v8_meta(&trial, fields.meta_len, common.no_head_press, &limits)
            else {
                continue;
            };
            let Ok(entries) = parse_directory_index(&meta, &index_params) else {
                continue;
            };

            return Ok(Self {
                source,
                profile: ArchiveProfile::DxaV8Key7 {
                    crypt_version,
                    key_label: label,
                },
                cipher: Arc::new(DxaCipher::V8Key7(key_str.to_vec())),
                huffman_kb: common.huffman_kb,
                data_start: fields.data_start,
                data_end: fields.name_start,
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
        fields: &V8HeaderFields,
        limits: &ArchiveLimits,
    ) -> Result<()> {
        let V8HeaderFields {
            meta_len,
            data_start,
            name_start,
            file_start,
            dir_start,
        } = *fields;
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

    pub(super) fn open_classic(
        source: Arc<dyn RandomAccessSource>,
        probe: &[u8],
        options: &ArchiveOptions,
    ) -> Result<Self> {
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
                if let Some(archive) =
                    Self::try_open_classic_v5(&source, &hdr, ver, label, key12, limits)?
                {
                    return Ok(archive);
                }
            } else if ver == 6
                && hdr.len() >= 48
                && let Some(archive) =
                    Self::try_open_classic_v6(&source, &hdr, label, key12, limits)?
            {
                return Ok(archive);
            }
        }

        Err(VfsError::UnsupportedArchive(
            "unrecognized archive magic or no matching DXA classic key".into(),
        ))
    }

    fn try_open_classic_v5(
        source: &Arc<dyn RandomAccessSource>,
        hdr: &[u8],
        ver: u16,
        label: String,
        key12: [u8; 12],
        limits: ArchiveLimits,
    ) -> Result<Option<Self>> {
        let file_len = source.len();
        let head_size = read_u32_le(hdr, 4)? as usize;
        let data_start = u64::from(read_u32_le(hdr, 8)?);
        let name_start = u64::from(read_u32_le(hdr, 12)?);
        let file_start = read_u32_le(hdr, 16)? as usize;
        let dir_start = read_u32_le(hdr, 20)? as usize;
        let code_page = if ver >= 4 && hdr.len() >= 28 {
            read_u32_le(hdr, 24)?
        } else {
            932
        };

        if data_start < 24
            || data_start > name_start
            || name_start.checked_add(head_size as u64) != Some(file_len)
            || file_start > dir_start
            || dir_start > head_size
        {
            return Ok(None);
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
            &DirectoryIndexParams {
                file_start,
                dir_start,
                data_start,
                data_end: name_start,
                huffman_kb: 255,
                code_page,
                layout: IndexLayout::V5,
                store_upper_keys: false,
                limits: &limits,
            },
        )?;
        Ok(Some(Self {
            source: Arc::clone(source),
            profile: ArchiveProfile::DxaV5 {
                format_version: ver,
                key_label: label,
            },
            cipher: Arc::new(DxaCipher::ClassicV5(key12)),
            huffman_kb: 255,
            data_start,
            data_end: name_start,
            limits,
            entries,
        }))
    }

    fn try_open_classic_v6(
        source: &Arc<dyn RandomAccessSource>,
        hdr: &[u8],
        label: String,
        key12: [u8; 12],
        limits: ArchiveLimits,
    ) -> Result<Option<Self>> {
        let file_len = source.len();
        let head_size = read_u32_le(hdr, 4)? as usize;
        let data_start = read_u64_le(hdr, 8)?;
        let name_start = read_u64_le(hdr, 16)?;
        let Ok(file_start) = usize::try_from(read_u64_le(hdr, 24)?) else {
            return Ok(None);
        };
        let Ok(dir_start) = usize::try_from(read_u64_le(hdr, 32)?) else {
            return Ok(None);
        };
        let code_page = read_u32_le(hdr, 40)?;

        if data_start < 48
            || data_start > name_start
            || name_start.checked_add(head_size as u64) != Some(file_len)
            || file_start > dir_start
            || dir_start > head_size
        {
            return Ok(None);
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
            &DirectoryIndexParams {
                file_start,
                dir_start,
                data_start,
                data_end: name_start,
                huffman_kb: 255,
                code_page,
                layout: IndexLayout::V6,
                store_upper_keys: false,
                limits: &limits,
            },
        )?;
        Ok(Some(Self {
            source: Arc::clone(source),
            profile: ArchiveProfile::DxaV6 { key_label: label },
            cipher: Arc::new(DxaCipher::ClassicV6(key12)),
            huffman_kb: 255,
            data_start,
            data_end: name_start,
            limits,
            entries,
        }))
    }
}
