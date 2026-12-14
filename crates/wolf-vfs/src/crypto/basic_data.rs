//! WOLF BasicData, map `.mps`, and `.project` inner file unprotection
//! (v2.0x stride obfuscation, Pro v1, Pro v3.3, and Pro v3.5).

use super::pro_key::{Mt19937, WolfProRngData};
use super::{ENCRYPTED_GUIDELINES_NOTICE, MsvcRng, WolfAes, wolf_sha512_hex, xorshift32};
use crate::error::{Result, VfsError};

/// Identifies the BasicData `.dat` file type for inner decryption/unprotection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasicDataKind {
    GameDat,
    CommonEvent,
    DataBase,
    TileSetData,
}

impl BasicDataKind {
    /// Infers `BasicDataKind` from a virtual path or filename (case-insensitive).
    pub fn from_path(path: &str) -> Option<Self> {
        let name = path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(path)
            .to_ascii_lowercase();
        match name.as_str() {
            "game.dat" => Some(Self::GameDat),
            "commonevent.dat" => Some(Self::CommonEvent),
            "tilesetdata.dat" => Some(Self::TileSetData),
            "database.dat" | "sysdatabase.dat" | "cdatabase.dat" | "sysdatabasebasic.dat" => {
                Some(Self::DataBase)
            }
            _ => None,
        }
    }

    const fn seed_indices(self) -> [usize; 3] {
        match self {
            Self::GameDat => [0, 8, 6],
            Self::CommonEvent | Self::DataBase | Self::TileSetData => [0, 3, 9],
        }
    }

    pub(super) const fn v2_magic(self) -> [u8; 10] {
        match self {
            Self::CommonEvent => [0x00, b'W', 0x00, 0x00, b'O', b'L', 0x00, b'F', b'C', 0x00],
            Self::GameDat | Self::DataBase | Self::TileSetData => {
                [0x00, b'W', 0x00, 0x00, b'O', b'L', 0x00, b'F', b'M', 0x00]
            }
        }
    }

    pub(super) const fn v35_magic(self) -> [u8; 10] {
        match self {
            Self::GameDat => [0x00, b'W', 0x00, 0x00, b'O', b'L', 0x00, b'F', b'M', b'U'],
            Self::CommonEvent => [0x00, b'W', 0x00, 0x00, b'O', b'L', b'U', b'F', b'C', 0x00],
            Self::DataBase | Self::TileSetData => {
                [0x00, b'W', 0x00, 0x00, b'O', b'L', b'U', b'F', b'M', 0x00]
            }
        }
    }

    pub(super) const fn v35_static_salt(self) -> &'static [u8] {
        match self {
            Self::GameDat => b"basicD1",
            Self::CommonEvent => b"Commo2",
            Self::DataBase => b"DBase4",
            Self::TileSetData => b"TilesetA",
        }
    }
}

fn looks_like_valid_v2_body(body: &[u8], kind: BasicDataKind) -> bool {
    match kind {
        BasicDataKind::GameDat => {
            if body.len() < 4 {
                return false;
            }
            let cfg_len = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            (10..=256).contains(&cfg_len) && (cfg_len as usize) + 4 <= body.len()
        }
        BasicDataKind::TileSetData => !body.is_empty() && (0xCF..=0xD3).contains(&body[0]),
        BasicDataKind::DataBase => !body.is_empty() && (0xC0..=0xC4).contains(&body[0]),
        BasicDataKind::CommonEvent => {
            !body.is_empty() && ((0x89..=0x93).contains(&body[0]) || body[0] == 0xCC)
        }
    }
}

pub(super) fn decrypt_v2_stride(buf: &mut [u8], seeds: [u8; 3], start: usize) {
    const INTERVALS: [usize; 3] = [1, 2, 5];
    for (&seed, &step) in seeds.iter().zip(&INTERVALS) {
        let mut rng = MsvcRng::new(u32::from(seed));
        let mut j = start;
        while j < buf.len() {
            buf[j] ^= (rng.next_u15() >> 12) as u8;
            j += step;
        }
    }
}

fn unprotect_pro_v35(src: &[u8], kind: BasicDataKind) -> Result<Vec<u8>> {
    const KEY_START_OFFSET: usize = 12;
    const IV_START_OFFSET: usize = 73;
    const AES_DATA_OFFSET: usize = 20;
    const PRO_SPECIAL_SIZE: usize = 143;

    if src.len() < PRO_SPECIAL_SIZE {
        return Err(VfsError::Decryption(format!(
            "Pro v3.5 protected data too short ({} < {PRO_SPECIAL_SIZE})",
            src.len()
        )));
    }

    let mut buf = src.to_vec();
    let idx = kind.seed_indices();
    let mut seed = (0x0Bu32 << 24)
        | (u32::from(buf[idx[0]]) << 16)
        | (u32::from(buf[idx[1]]) << 8)
        | u32::from(buf[idx[2]]);
    let mut rn = xorshift32(&mut seed) as i32;

    for byte in &mut buf[0x0A..] {
        let shifted = rn.wrapping_shl(15) ^ rn;
        let v1 = (shifted >> 21) ^ shifted;
        rn = v1.wrapping_shl(9) ^ v1;
        *byte ^= (rn % 0xF9) as u8;
    }

    let mut rng = MsvcRng::new(u32::from(buf[12]));
    let mut aes_size = buf.len() - AES_DATA_OFFSET;
    if aes_size >= (usize::from(rng.next_u15()) % 126) + 200 {
        let new_size = (usize::from(rng.next_u15()) % 126) + 200;
        if aes_size > new_size {
            aes_size = new_size;
        }
    }

    let d0 = buf[7];
    let d1 = buf[11];
    let d2 = buf[13];
    let mut dyn_salt = [
        ((u16::from(d0) + 2 * u16::from(d1)) % 0xF6) as u8,
        d2 ^ buf[14],
        d0 ^ buf[12],
        d0.wrapping_add(d2).wrapping_sub(d1),
    ];
    for c in &mut dyn_salt {
        if *c == 0 {
            *c = 1;
        }
    }

    let static_salt = kind.v35_static_salt();
    let mut salted = Vec::with_capacity(4 + static_salt.len());
    salted.extend_from_slice(&dyn_salt);
    salted.extend_from_slice(static_salt);

    let hash_hex = wolf_sha512_hex(&salted);
    let mut aes_key = [0u8; 16];
    aes_key.copy_from_slice(&hash_hex[KEY_START_OFFSET..KEY_START_OFFSET + 16]);
    let mut aes_iv = [0u8; 16];
    aes_iv.copy_from_slice(&hash_hex[IV_START_OFFSET..IV_START_OFFSET + 16]);

    let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
    aes.crypt_region(&mut buf[AES_DATA_OFFSET..AES_DATA_OFFSET + aes_size]);

    let magic = kind.v35_magic();
    let mut out = Vec::with_capacity(magic.len() + (buf.len() - PRO_SPECIAL_SIZE));
    out.extend_from_slice(&magic);
    out.extend_from_slice(&buf[PRO_SPECIAL_SIZE..]);
    Ok(out)
}

fn unprotect_pro_v33(src: &[u8], kind: BasicDataKind) -> Result<Vec<u8>> {
    const AES_DATA_OFFSET: usize = 20;
    const PRO_SPECIAL_SIZE: usize = 143;

    if src.len() < PRO_SPECIAL_SIZE {
        return Err(VfsError::Decryption(format!(
            "Pro v3.3 protected data too short ({} < {PRO_SPECIAL_SIZE})",
            src.len()
        )));
    }

    let mut buf = src.to_vec();
    let idx = kind.seed_indices();
    let x = (u32::from(buf[idx[0]]) << 16) | (u32::from(buf[idx[1]]) << 8) | u32::from(buf[idx[2]]);
    let y = (x << 13) ^ x;
    let z = (y >> 17) ^ y;
    let mt_seed = z ^ (z << 5);

    let mut mt = Mt19937::new(mt_seed);
    let mut rnds = [0u32; 128];
    for slot in &mut rnds {
        *slot = mt.next_u32();
    }
    for (i, byte) in buf.iter_mut().enumerate().skip(0x0A) {
        *byte ^= rnds[i % 128] as u8;
    }

    let key_bytes = [buf[0x0B], buf[0x0C], buf[0x0D], buf[0x0E]];
    let seed_bytes = [
        buf[7].wrapping_add(3u8.wrapping_mul(key_bytes[0])),
        key_bytes[1] ^ key_bytes[2],
        key_bytes[3] ^ buf[7],
        key_bytes[2].wrapping_add(buf[7]).wrapping_sub(key_bytes[0]),
    ];

    let mut rd = WolfProRngData::new();
    let seed12 = u32::from(key_bytes[1] ^ key_bytes[2]);
    rd.run_rng_chain(seed12, seed12);
    let (aes_key, aes_iv) = rd.aes_key_gen(seed_bytes);

    let aes_len = (buf.len() - AES_DATA_OFFSET).min(326);
    let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
    aes.crypt_region(&mut buf[AES_DATA_OFFSET..AES_DATA_OFFSET + aes_len]);

    let magic = kind.v35_magic();
    let mut out = Vec::with_capacity(magic.len() + (buf.len() - PRO_SPECIAL_SIZE));
    out.extend_from_slice(&magic);
    out.extend_from_slice(&buf[PRO_SPECIAL_SIZE..]);
    Ok(out)
}

/// Strips the optional 62-byte encrypted guidelines notice and removes inner WOLF
/// BasicData encryption/Pro protection (v2.0x obfuscation, Pro v1, Pro v3.3, Pro v3.5),
/// returning a clean payload ready for `wolf-data` parsers.
///
/// If the payload is already unprotected (starts with `\0W\0\0OL`), returns it cleanly
/// after stripping any 62-byte guidelines notice prefix.
pub fn unprotect_basic_data(raw: &[u8], kind: BasicDataKind) -> Result<Vec<u8>> {
    let data = raw.strip_prefix(ENCRYPTED_GUIDELINES_NOTICE).unwrap_or(raw);

    if data.len() < 10 {
        return Ok(data.to_vec());
    }

    // Already unprotected standard WOLF binary header (`\0W\0\0OL...`).
    if &data[..6] == b"\x00W\x00\x00OL" {
        return Ok(data.to_vec());
    }

    // Pro v3.5 (`bytes[1] == 'P'`, `bytes[5] >= 'W'`)
    if data[1] == 0x50 && data[5] >= 0x57 && data.len() >= 143 {
        return unprotect_pro_v35(data, kind);
    }

    // Pro v3.3 (`bytes[1] == 'P'`, `bytes[5] == 'U'`)
    if data[1] == 0x50 && data[5] == 0x55 && data.len() >= 143 {
        return unprotect_pro_v33(data, kind);
    }

    // WOLF 2.0x BasicData obfuscation: seeds in `data[seed_idx]`, XOR from offset 10.
    let idx = kind.seed_indices();
    let seeds = [data[idx[0]], data[idx[1]], data[idx[2]]];
    let mut v2_candidate = data.to_vec();
    decrypt_v2_stride(&mut v2_candidate, seeds, 10);
    if looks_like_valid_v2_body(&v2_candidate[10..], kind) {
        v2_candidate[..10].copy_from_slice(&kind.v2_magic());
        return Ok(v2_candidate);
    }

    // Pro v1 protected `.dat` (`WolfPro.cpp` lines 597-646): decrypt from offset 0, strip key.
    if data.len() >= 19 {
        let mut pro1 = data.to_vec();
        decrypt_v2_stride(&mut pro1, seeds, 0);
        let key_len = u32::from_le_bytes([pro1[15], pro1[16], pro1[17], pro1[18]]) as usize;
        if let Some(body_start) = 19usize.checked_add(key_len)
            && body_start < pro1.len()
            && looks_like_valid_v2_body(&pro1[body_start..], kind)
        {
            let mut magic = [0x00, b'W', 0x00, 0x00, b'O', b'L', b'U', b'F', b'M', 0x00];
            match kind {
                BasicDataKind::GameDat => magic.swap(6, 9),
                BasicDataKind::CommonEvent => magic[8] = b'C',
                BasicDataKind::DataBase | BasicDataKind::TileSetData => {}
            }
            let mut out = Vec::with_capacity(magic.len() + (pro1.len() - body_start));
            out.extend_from_slice(&magic);
            out.extend_from_slice(&pro1[body_start..]);
            return Ok(out);
        }
    }

    // Unknown or unencrypted custom layout; return notice-stripped data unchanged.
    Ok(data.to_vec())
}

/// Strips the optional 62-byte encrypted guidelines notice and removes WOLF 1.x / 2.0x
/// `.mps` stride obfuscation (seeds at offsets `[0, 3, 9]`, applied from offset 20)
/// when present, restoring the canonical 20-byte plain `.mps` header.
///
/// Already-plain `.mps` buffers (starting with `[0; 10]` + `b"WOLFM\0"`) are returned
/// unchanged (modulo any leading guidelines notice).
pub fn unprotect_map_data(raw: &[u8]) -> Vec<u8> {
    let data = raw.strip_prefix(ENCRYPTED_GUIDELINES_NOTICE).unwrap_or(raw);

    if data.len() < 29 {
        return data.to_vec();
    }

    // Already unprotected standard `.mps` header (`[0; 10]` + `"WOLFM\0"`).
    if data[..10] == [0u8; 10] && &data[10..16] == b"WOLFM\0" {
        return data.to_vec();
    }

    // WOLF 1.x / 2.0x map obfuscation: 3-seed stride starting at byte 20 using seeds [0, 3, 9].
    let seeds = [data[0], data[3], data[9]];
    let mut candidate = data.to_vec();
    decrypt_v2_stride(&mut candidate, seeds, 20);

    let version = u32::from_le_bytes([candidate[20], candidate[21], candidate[22], candidate[23]]);
    let marker_24 = candidate[24];
    let looks_valid = if (100..=102).contains(&version) && (0x64..=0x67).contains(&marker_24) {
        let label_len =
            u32::from_le_bytes([candidate[25], candidate[26], candidate[27], candidate[28]])
                as usize;
        (1..=4096).contains(&label_len)
            && 29usize
                .checked_add(label_len)
                .is_some_and(|end| end <= candidate.len() && candidate[end - 1] == 0)
    } else {
        false
    };

    if looks_valid {
        candidate[..10].fill(0);
        candidate[10..16].copy_from_slice(b"WOLFM\0");
        candidate[16..20].fill(0);
        return candidate;
    }

    data.to_vec()
}

fn looks_like_plain_database_project(data: &[u8]) -> bool {
    if data.len() < 12 {
        return data == [0, 0, 0, 0];
    }
    let type_count = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let name_len = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if !(1..=10_000).contains(&type_count) || !(1..=4_096).contains(&name_len) {
        return false;
    }
    let Some(after_name) = 8usize.checked_add(name_len) else {
        return false;
    };
    if after_name + 4 > data.len() {
        return false;
    }
    if data[after_name - 1] != 0 || data[8..after_name - 1].contains(&0) {
        return false;
    }
    let field_count = u32::from_le_bytes([
        data[after_name],
        data[after_name + 1],
        data[after_name + 2],
        data[after_name + 3],
    ]);
    if field_count > 10_000 {
        return false;
    }
    if field_count > 0 && after_name + 8 <= data.len() {
        let f0_len = u32::from_le_bytes([
            data[after_name + 4],
            data[after_name + 5],
            data[after_name + 6],
            data[after_name + 7],
        ]) as usize;
        if !(1..=4_096).contains(&f0_len) || after_name + 8 + f0_len > data.len() {
            return false;
        }
    }
    true
}

fn check_project_seed_prefix(data: &[u8], seed: u32) -> bool {
    if data.len() < 12 {
        return false;
    }
    let mut rng = MsvcRng::new(seed);
    let mut head = [0u8; 8];
    for (slot, &b) in head.iter_mut().zip(&data[..8]) {
        *slot = b ^ (rng.next_u15() as u8);
    }
    let type_count = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let name_len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if !(1..=10_000).contains(&type_count) || !(1..=4_096).contains(&name_len) {
        return false;
    }
    let Some(after_name) = 8usize.checked_add(name_len) else {
        return false;
    };
    if after_name + 4 > data.len() {
        return false;
    }
    for (i, &b) in data[8..after_name].iter().enumerate() {
        let dec = b ^ (rng.next_u15() as u8);
        let is_last = i + 1 == name_len;
        if is_last {
            if dec != 0 {
                return false;
            }
        } else if dec == 0 {
            return false;
        }
    }
    let mut fc_bytes = [0u8; 4];
    for (slot, &b) in fc_bytes.iter_mut().zip(&data[after_name..after_name + 4]) {
        *slot = b ^ (rng.next_u15() as u8);
    }
    let field_count = u32::from_le_bytes(fc_bytes);
    if field_count > 10_000 {
        return false;
    }
    if field_count > 0 && after_name + 8 <= data.len() {
        let mut f0_bytes = [0u8; 4];
        for (slot, &b) in f0_bytes
            .iter_mut()
            .zip(&data[after_name + 4..after_name + 8])
        {
            *slot = b ^ (rng.next_u15() as u8);
        }
        let f0_len = u32::from_le_bytes(f0_bytes) as usize;
        if !(1..=4_096).contains(&f0_len) || after_name + 8 + f0_len > data.len() {
            return false;
        }
    }
    true
}

/// Removes any encrypted guidelines notice and WOLF Pro `.project` XOR protection
/// (`MsvcRng::new(seed)` bytewise XOR: `seed == 0` in Pro v3.5, `seed == int8_t` in Pro v1).
///
/// Plaintext `.project` files are detected by header structure and returned unchanged.
pub fn unprotect_database_project(raw: &[u8]) -> Vec<u8> {
    let data = raw.strip_prefix(ENCRYPTED_GUIDELINES_NOTICE).unwrap_or(raw);
    if data.len() < 12 || looks_like_plain_database_project(data) {
        return data.to_vec();
    }

    for seed_i8 in std::iter::once(0i8).chain((i8::MIN..=i8::MAX).filter(|&s| s != 0)) {
        let seed = i32::from(seed_i8) as u32;
        if check_project_seed_prefix(data, seed) {
            let mut out = data.to_vec();
            let mut rng = MsvcRng::new(seed);
            for byte in &mut out {
                *byte ^= rng.next_u15() as u8;
            }
            return out;
        }
    }

    data.to_vec()
}
