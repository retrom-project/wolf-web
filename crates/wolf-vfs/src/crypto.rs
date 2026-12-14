//! Multi-generation WOLF RPG Editor cryptography:
//! - Classic DXArchive v3/v5/v6 12-byte key derivation and cyclic XOR
//! - Standard DXArchive v8 7-byte even/odd IEEE CRC-32 key derivation and cyclic XOR
//! - WolfCrypt v3.31 / v3.50+ key schedule, address obfuscation, and custom AES-128-CTR with random-access seek
//! - WolfChaCha20 stream cipher
//! - Custom WolfSha512 and WOLF BasicData unprotection (v2.0, Pro v1, Pro v3.3, Pro v3.5)
//!
//! Cryptographic algorithms reference MIT-licensed UberWolfLib (`WolfCrypt/*`, Copyright Sinflower).

use crate::error::{Result, VfsError};

/// 62-byte protection notice prepended by encrypted WOLF archives to selected BasicData members.
pub const ENCRYPTED_GUIDELINES_NOTICE: &[u8] =
    b"Extracting data from encrypted files violates the guidelines.\0";

// ---------------------------------------------------------------------------
// Standard WOLF RPG Editor engine archive key presets (engine versions only)
// ---------------------------------------------------------------------------

/// Classic DXA v3/v5 source key for WOLF RPG Editor v2.01.
pub const WOLF_V201_CLASSIC_SOURCE: [u8; 12] = [
    0x0f, 0x53, 0xe1, 0x3e, 0x04, 0x37, 0x12, 0x17, 0x60, 0x0f, 0x53, 0xe1,
];

/// Classic DXA v3/v5 source key for WOLF RPG Editor v2.10.
pub const WOLF_V210_CLASSIC_SOURCE: [u8; 12] = [
    0x4c, 0xd9, 0x2a, 0xb7, 0x28, 0x9b, 0xac, 0x07, 0x3e, 0x77, 0xec, 0x4c,
];

/// Classic DXA v6 source key for WOLF RPG Editor v2.20.
pub const WOLF_V220_CLASSIC_SOURCE: [u8; 12] = [
    0x38, 0x50, 0x40, 0x28, 0x72, 0x4f, 0x21, 0x70, 0x3b, 0x73, 0x35, 0x38,
];

/// Standard DXA v8 key string for WOLF RPG Editor v2.225–v2.38 (`cryptVersion == 0x0`).
pub const WOLF_V2225_KEY_STRING: &[u8] = b"WLFRPrO!p(;s5((8P@((UFWlu$#5(=";

/// Standard DXA v8 key string for WOLF RPG Editor v3.00 (`cryptVersion == 0x12C`).
pub const WOLF_V300_KEY_STRING: &[u8] = &[
    0x0F, 0x53, 0xE1, 0x3E, 0x8E, 0xB5, 0x41, 0x91, 0x52, 0x16, 0x55, 0xAE, 0x34, 0xC9, 0x8F, 0x79,
    0x59, 0x2F, 0x59, 0x6B, 0x95, 0x19, 0x9B, 0x1B, 0x35, 0x9A, 0x2F, 0xDE, 0xC9, 0x7C, 0x12, 0x96,
    0xC3, 0x14, 0xB5, 0x0F, 0x53, 0xE1, 0x3E, 0x8E,
];

/// Standard DXA v8 key string for WOLF RPG Editor v3.14 (`cryptVersion == 0x13A`).
pub const WOLF_V314_KEY_STRING: &[u8] = &[
    0x31, 0xF9, 0x01, 0x36, 0xA3, 0xE3, 0x8D, 0x3C, 0x7B, 0xC3, 0x7D, 0x25, 0xAD, 0x63, 0x28, 0x19,
    0x1B, 0xF7, 0x8E, 0x6C, 0xC4, 0xE5, 0xE2, 0x76, 0x82, 0xEA, 0x4F, 0xED, 0x61, 0xDA, 0xE0, 0x44,
    0x5B, 0xB6, 0x46, 0x3B, 0x06, 0xD5, 0xCE, 0xB6, 0x78, 0x58, 0xD0, 0x7C, 0x82,
];

/// Standard DXA v8 key string for WOLF RPG Editor v3.31 (`cryptVersion == 0x14B`).
pub const WOLF_V331_KEY_STRING: &[u8] = &[
    0xCA, 0x08, 0x4C, 0x5D, 0x17, 0x0D, 0xDA, 0xA1, 0xD7, 0x27, 0xC8, 0x41, 0x54, 0x38, 0x82, 0x32,
    0x54, 0xB7, 0xF9, 0x46, 0x8E, 0x13, 0x6B, 0xCA, 0xD0, 0x5C, 0x95, 0x95, 0xE2, 0xDC, 0x03, 0x53,
    0x60, 0x9B, 0x4A, 0x38, 0x17, 0xF3, 0x69, 0x59, 0xA4, 0xC7, 0x9A, 0x43, 0x63, 0xE6, 0x54, 0xAF,
    0xDB, 0xBB, 0x43, 0x58,
];

/// Standard DXA v8 key string for WOLF RPG Editor v3.50 (`cryptVersion == 0x15E`).
pub const WOLF_V350_KEY_STRING: &[u8] = &[
    0xD2, 0x84, 0xCE, 0x28, 0xCE, 0x88, 0x82, 0xE4, 0x2A, 0x18, 0x2E, 0x4C, 0x06, 0xB4, 0xEA, 0x84,
    0x06, 0xB8, 0xC6, 0x88, 0x5A, 0xA0, 0x9E, 0x7C, 0x56, 0x40, 0xBA, 0x34, 0x52, 0xCC, 0xC6, 0x7C,
    0x2E, 0x14, 0x12, 0x68, 0xFE, 0x5C, 0x76, 0x94, 0x86, 0x78, 0x8E, 0x4C, 0xBE, 0x88, 0x66, 0x9C,
    0x1E, 0xE0, 0x8E, 0x6C,
];

/// Standard Wolf ChaCha20 v1 32-byte key + 12-byte nonce (`cryptVersion == 0x64`).
pub const WOLF_CHACHA20_V1_KEY: [u8; 32] = [
    0xC9, 0x82, 0xF8, 0xB4, 0x2C, 0x93, 0x9E, 0x83, 0x0E, 0xBC, 0xBC, 0x92, 0x68, 0x8D, 0x59, 0xA1,
    0x4A, 0x9E, 0x7F, 0xB0, 0xAC, 0xAF, 0x1D, 0x8F, 0x8E, 0xB8, 0x3B, 0x9E, 0xE8, 0x89, 0xD9, 0xAD,
];
pub const WOLF_CHACHA20_V1_NONCE: [u8; 12] = [
    0xFF, 0xBC, 0x2D, 0xAB, 0x9D, 0x8B, 0x0F, 0xB4, 0xBB, 0x9A, 0x69, 0x85,
];

// ---------------------------------------------------------------------------
// Basic PRNGs & IEEE CRC-32
// ---------------------------------------------------------------------------

/// Deterministic MSVC CRT `srand` / `rand` LCG (zero global state).
#[derive(Debug, Clone, Copy)]
pub struct MsvcRng(pub u32);

impl MsvcRng {
    pub const fn new(seed: u32) -> Self {
        Self(seed)
    }

    #[inline]
    pub fn next_u15(&mut self) -> u16 {
        self.0 = self.0.wrapping_mul(214_013).wrapping_add(2_531_011);
        ((self.0 >> 16) & 0x7FFF) as u16
    }
}

/// WolfCrypt xorshift32 PRNG step.
#[inline]
pub fn xorshift32(state: &mut u32) -> u32 {
    *state ^= *state << 11;
    *state ^= *state >> 19;
    *state ^= *state << 7;
    *state
}

const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = build_crc32_table();

/// Standard IEEE 802.3 CRC-32.
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

// ---------------------------------------------------------------------------
// Classic DXA v3/v5/v6 12-byte key derivation & cyclic XOR
// ---------------------------------------------------------------------------

/// Expands a variable-length source byte slice (1..=12 bytes) to 12 bytes by repetition
/// (or defaults to `0xAA` if empty) and applies the classic DXA 12-byte key transform.
pub fn derive_classic_dxa_key12(source: &[u8]) -> [u8; 12] {
    let mut s = [0xAAu8; 12];
    if !source.is_empty() {
        for (i, slot) in s.iter_mut().enumerate() {
            *slot = source[i % source.len()];
        }
    }
    [
        !s[0],
        s[1].rotate_right(4),
        s[2] ^ 0x8A,
        !s[3].rotate_right(4),
        !s[4],
        s[5] ^ 0xAC,
        !s[6],
        !s[7].rotate_right(3),
        s[8].rotate_right(5),
        s[9] ^ 0x7F,
        s[10].rotate_right(4) ^ 0xD6,
        s[11] ^ 0xCC,
    ]
}

/// Applies a 12-byte repeating XOR key starting at logical position `offset`.
pub fn xor_cyclic_12(buf: &mut [u8], key: &[u8; 12], offset: u64) {
    let mut idx = (offset % 12) as usize;
    for byte in buf {
        *byte ^= key[idx];
        idx += 1;
        if idx == 12 {
            idx = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// Standard DXA v8 7-byte even/odd CRC-32 key derivation & cyclic XOR
// ---------------------------------------------------------------------------

/// Derives the 7-byte DXArchive v8 XOR key from a source byte string.
///
/// Even-indexed bytes (`0, 2, 4, ...`) feed IEEE CRC-32 for key bytes `0..4` (LE),
/// and odd-indexed bytes (`1, 3, 5, ...`) feed IEEE CRC-32 for key bytes `4..7` (LE).
pub fn derive_dxa8_key7(source: &[u8]) -> [u8; 7] {
    let mut crc_even = 0xFFFF_FFFFu32;
    let mut crc_odd = 0xFFFF_FFFFu32;
    for (i, &b) in source.iter().enumerate() {
        if (i & 1) == 0 {
            let idx = ((crc_even ^ u32::from(b)) & 0xFF) as usize;
            crc_even = (crc_even >> 8) ^ CRC32_TABLE[idx];
        } else {
            let idx = ((crc_odd ^ u32::from(b)) & 0xFF) as usize;
            crc_odd = (crc_odd >> 8) ^ CRC32_TABLE[idx];
        }
    }
    let e = (!crc_even).to_le_bytes();
    let o = (!crc_odd).to_le_bytes();
    [e[0], e[1], e[2], e[3], o[0], o[1], o[2]]
}

/// Applies a 7-byte repeating XOR key starting at logical position `offset`.
pub fn xor_cyclic_7(buf: &mut [u8], key: &[u8; 7], offset: u64) {
    let mut idx = (offset % 7) as usize;
    for byte in buf {
        *byte ^= key[idx];
        idx += 1;
        if idx == 7 {
            idx = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// WolfCrypt v3.31 / v3.50+ (UberWolfLib MIT WolfCrypt.hpp / WolfAes.hpp)
// ---------------------------------------------------------------------------

/// Returns `true` when `crypt_version` selects the WOLF v3.50+ cipher variant.
#[inline]
pub const fn is_wolf_v35(crypt_version: u16) -> bool {
    (crypt_version >= 0x15E && crypt_version < 0x3E8) || crypt_version >= 0x3FC
}

/// Deobfuscates (or obfuscates) DXA v8 header address fields (`bytes[8..40]`).
pub fn crypt_addresses(header: &mut [u8; 64], p15: &[u8; 15], crypt_version: u16) {
    if is_wolf_v35(crypt_version) {
        let seed = 0x0Cu32
            .wrapping_add(u32::from(p15[9]) * u32::from(p15[10]))
            .wrapping_add(u32::from(p15[3]));
        let mut rng = MsvcRng::new(seed);

        for base in [8usize, 16usize] {
            for j in (0..4).rev() {
                let at = base + 2 * j;
                let v = u16::from_le_bytes([header[at], header[at + 1]]) ^ rng.next_u15();
                header[at..at + 2].copy_from_slice(&v.to_le_bytes());
            }
        }

        let r0 = u64::from(rng.next_u15()) << 17;
        let r1 = u64::from(rng.next_u15()) << 31;
        let r2 = u64::from(rng.next_u15());
        let mask = r0 | r1 | r2;
        let v = u64::from_le_bytes(header[24..32].try_into().unwrap()) ^ mask;
        header[24..32].copy_from_slice(&v.to_le_bytes());

        for j in (0..4).rev() {
            let at = 32 + 2 * j;
            let v = u16::from_le_bytes([header[at], header[at + 1]]) ^ rng.next_u15();
            header[at..at + 2].copy_from_slice(&v.to_le_bytes());
        }
    } else {
        let seed = u32::from(p15[0]).wrapping_add(u32::from(p15[7]) * u32::from(p15[12]));
        let mut rng = MsvcRng::new(seed);
        for base in [8usize, 16usize, 24usize, 32usize] {
            for j in (0..4).rev() {
                let at = base + 2 * j;
                let v = u16::from_le_bytes([header[at], header[at + 1]]) ^ rng.next_u15();
                header[at..at + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
    }
}

fn calc_salt(key_str: &[u8]) -> [u8; 128] {
    let mut salt = [0u8; 128];
    if key_str.is_empty() {
        return salt;
    }
    let len = key_str.len();
    for (i, slot) in salt.iter_mut().enumerate() {
        *slot = ((i / len) as u8).wrapping_add(key_str[i % len]);
    }
    salt
}

/// Initializes a 768-byte WolfCrypt XOR key table (outer or inner).
pub fn init_wolf_crypt_key(
    crypt_version: u16,
    p15: &[u8; 15],
    pro_key: Option<&[u8; 4]>,
    outer: bool,
    key_string: Option<&[u8]>,
) -> [u8; 768] {
    let mut fac = [0u8; 3];
    let s0 = u32::from(p15[2]);
    let s1 = u32::from(p15[5]);
    let s2 = u32::from(p15[12]);
    let mut s3: u8 = 0;

    if !outer {
        let len = p15[11] / 3;
        for i in 0..len {
            s3 = i ^ (s3 ^ p15[usize::from(i % 15)]).rotate_right(3);
        }
    } else {
        let len = p15[8] / 4;
        for i in 0..len {
            s3 = i ^ (s3 ^ p15[usize::from(i % 15)]).rotate_right(2);
        }
    }

    let seed = s0
        .wrapping_mul(s1)
        .wrapping_add(s2)
        .wrapping_add(u32::from(s3));
    let mut rng = MsvcRng::new(seed);

    fac[usize::from(s3 % 3)] = rng.next_u15() as u8;
    if !outer && is_wolf_v35(crypt_version) {
        fac[1] = (rng.next_u15() % 0xFB) as u8;
    }

    let mut key = [0u8; 768];
    for i in 0..256 {
        let rn = rng.next_u15();
        key[i] = fac[0] ^ (rng.next_u15() as u8);
        key[i + 256] = fac[1] ^ ((rn >> 8) as u8);
        key[i + 512] = fac[2] ^ (rn as u8);
    }

    if let Some(pk) = pro_key {
        for j in 0..128 {
            let rn = rng.next_u15();
            key[j] ^= s3 ^ pk[2] ^ ((rn >> 8) as u8);
            key[j + 256] ^= s3 ^ pk[0] ^ (rn as u8);
        }
    }

    if outer {
        let salt_src = if crypt_version == 0x15E {
            b"958".as_slice()
        } else {
            key_string.unwrap_or(b"")
        };
        let salt = calc_salt(salt_src);
        let mut mod_factor = 7u16;

        if is_wolf_v35(crypt_version) {
            s3 = s3.wrapping_add(0x22);
            mod_factor = 16;
        }

        for bank in 0..3usize {
            let mut t = i32::from(s3);
            for j in 0..256usize {
                let mut skip = false;
                let cur_s = salt[j & 0x7F];
                let cur_s2 = salt[(j + bank) & 0x7F];
                let cur_k = key[bank * 256 + j];
                let sxk = cur_s ^ cur_k;

                let round = ((u16::from(cur_s) << 8) | u16::from(cur_s2)) % mod_factor;
                let mut new_k = sxk;

                match round {
                    1 => {
                        if cur_s2.is_multiple_of(0x0B) {
                            new_k = cur_k;
                        }
                    }
                    2 => {
                        if cur_s.is_multiple_of(0x1D) {
                            new_k = !sxk;
                        }
                    }
                    3 => {
                        if (usize::from(round) + j).is_multiple_of(0x25) {
                            new_k = cur_s2 ^ sxk;
                        }
                    }
                    4 => {
                        if (u16::from(cur_s) + u16::from(cur_s2)).is_multiple_of(97) {
                            new_k = cur_s.wrapping_add(sxk);
                        }
                    }
                    5 => {
                        if (j * usize::from(round)).is_multiple_of(0x7B) {
                            new_k = sxk ^ (t as u8);
                        }
                    }
                    6 => {
                        if cur_s == 0xFF && cur_s2 == 0 {
                            new_k = 0;
                            skip = true;
                        }
                    }
                    7 => {
                        let enabled = !(crypt_version < 0x154
                            || (crypt_version > 0x3E8 && crypt_version < 0x3FC));
                        if enabled
                            && ((usize::from(round) + j).is_multiple_of(0x33)
                                || crypt_version >= 0x3FC)
                        {
                            new_k ^= cur_s;
                        }
                    }
                    8 => {
                        let enabled = !(crypt_version < 0x154
                            || (crypt_version > 0x3E8 && crypt_version < 0x3FC));
                        if enabled && (cur_s.is_multiple_of(0x1D) || crypt_version >= 0x3FC) {
                            new_k ^= cur_s;
                        }
                    }
                    _ => {}
                }

                if (j + bank).is_multiple_of(usize::from(cur_s % 5) + 1) {
                    new_k ^= t as u8;
                } else if skip {
                    new_k = !sxk;
                }

                key[bank * 256 + j] = new_k;
                t = t.wrapping_add(bank as i32);
            }
        }
    }

    key
}

/// Applies the WolfCrypt XOR keystream to `data` starting at stream offset `start`.
pub fn wolf_crypt_xor(data: &mut [u8], key: &[u8; 768], start: u64, crypt_version: u16) {
    let mut v1 = (start % 256) as usize;
    let mut v2 = ((start / 256) % 256) as usize;
    let mut v3 = ((start / 0x1_0000) % 256) as usize;

    if is_wolf_v35(crypt_version) {
        let mut modded = [0u8; 512];
        for (i, slot) in modded.iter_mut().enumerate() {
            *slot = key[i & 0xFF] ^ (7u32.wrapping_mul(i as u32) as u8);
        }
        for byte in data {
            *byte ^= modded[v1] ^ modded[v2 + 256];
            v1 += 1;
            if v1 == 256 {
                v1 = 0;
                v2 = (v2 + 1) & 0xFF;
            }
        }
    } else {
        for byte in data {
            *byte ^= key[v1] ^ key[v2 + 256] ^ key[v3 + 512];
            v1 += 1;
            if v1 == 256 {
                v1 = 0;
                v2 += 1;
                if v2 == 256 {
                    v2 = 0;
                    v3 = (v3 + 1) & 0xFF;
                }
            }
        }
    }
}

/// Computes the byte length of the AES-CTR encrypted prefix region starting at offset 64
/// for non-Pro DXA v8 WolfCrypt v3.50+ archives (`xorshift32` dynamic length in `800..1300`).
pub fn aes_body_len(p15: &[u8; 15], archive_len: u64) -> u64 {
    aes_body_len_for_version(0x015E, p15, None, archive_len)
}

/// Computes the byte length of the AES-CTR encrypted prefix region starting at offset 64
/// for a DXA v8 WolfCrypt archive according to `crypt_version` and optional 4-byte `pro_key`:
/// - WOLF v3.50+ (`is_wolf_v35`, e.g. `0x015E`, `0x03FC`): dynamic `xorshift32` length (`800..1300`)
///   seeded with `p15[2] * p15[4] + p15[12] + pk[0] * pk[1]` (`pk = pro_key.unwrap_or([0; 4])`)
/// - WOLF v3.31 / pre-v3.50 (`!is_wolf_v35`, e.g. `0x014B`, `0x03F2`): fixed `1024` bytes (`64` AES blocks, clamped to `archive_len - 64`)
pub fn aes_body_len_for_version(
    crypt_version: u16,
    p15: &[u8; 15],
    pro_key: Option<&[u8; 4]>,
    archive_len: u64,
) -> u64 {
    let body_avail = archive_len.saturating_sub(64);
    if is_wolf_v35(crypt_version) {
        let pk = pro_key.copied().unwrap_or([0u8; 4]);
        let mut s = (u32::from(p15[2]) * u32::from(p15[4])
            + u32::from(p15[12])
            + u32::from(pk[0]) * u32::from(pk[1]))
        .max(1);
        xorshift32(&mut s);
        let threshold_a = u64::from(xorshift32(&mut s) % 500 + 800);
        if archive_len >= threshold_a {
            xorshift32(&mut s);
        }
        let threshold_b = u64::from(xorshift32(&mut s) % 500 + 800);
        if body_avail >= threshold_b {
            u64::from(xorshift32(&mut s) % 500 + 800)
        } else {
            body_avail
        }
    } else {
        1024u64.min(body_avail)
    }
}

// ---------------------------------------------------------------------------
// WolfAes: Custom AES-128-CTR (modified key schedule) with O(1) CTR seek
// ---------------------------------------------------------------------------

const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            r ^= a;
        }
        a = (a << 1) ^ if (a & 0x80) != 0 { 0x1B } else { 0 };
        b >>= 1;
        i += 1;
    }
    r
}

const fn build_aes_sbox() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut inv = 1u8;
        let mut j = 0;
        while j < 254 {
            inv = gf_mul(inv, i as u8);
            j += 1;
        }
        table[i] = inv
            ^ inv.rotate_left(1)
            ^ inv.rotate_left(2)
            ^ inv.rotate_left(3)
            ^ inv.rotate_left(4)
            ^ 0x63;
        i += 1;
    }
    table
}

const AES_SBOX: [u8; 256] = build_aes_sbox();
const AES_RCON: [u8; 11] = [
    0x8D, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36,
];

/// Custom WOLF AES-128-CTR cipher (non-standard `keyExpansion` per `WolfAes.hpp`).
#[derive(Debug, Clone)]
pub struct WolfAes {
    round_keys: [u8; 176],
    iv: [u8; 16],
}

impl WolfAes {
    /// Constructs a `WolfAes` from raw 16-byte key and 16-byte IV using Wolf's modified key schedule.
    pub fn from_key_iv(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        let mut rk = [0u8; 176];
        rk[..16].copy_from_slice(key);
        for i in 4..44usize {
            let k = (i - 1) * 4;
            let mut t = [rk[k], rk[k + 1], rk[k + 2], rk[k + 3]];
            if (i % 4) == 0 {
                t.rotate_left(1);
                // WolfRPG modified SubWord
                t = [
                    AES_SBOX[usize::from(t[0])] ^ AES_RCON[i / 4],
                    AES_SBOX[usize::from(t[1])] >> 4,
                    !AES_SBOX[usize::from(t[2])],
                    AES_SBOX[usize::from(t[3])].rotate_right(7),
                ];
            }
            let dst = i * 4;
            let prev = (i - 4) * 4;
            rk[dst] = rk[prev] ^ t[0];
            rk[dst + 1] = rk[prev + 1] ^ t[1];
            rk[dst + 2] = rk[prev + 2] ^ t[2];
            rk[dst + 3] = rk[prev + 3] ^ t[3];
        }
        Self {
            round_keys: rk,
            iv: *iv,
        }
    }

    /// Derives the DXA v8 AES-128-CTR key and IV from header `p15`, optional 4-byte `pro_key`,
    /// and `crypt_version`.
    pub fn from_archive_header(
        p15: &[u8; 15],
        pro_key: Option<&[u8; 4]>,
        crypt_version: u16,
    ) -> Self {
        let pk = pro_key.copied().unwrap_or([0u8; 4]);
        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];

        if is_wolf_v35(crypt_version) {
            for i in 0..15usize {
                let pk_i = pk[i & 3];
                let pk_i1 = pk[(i + 1) & 3];
                let pk_i2 = pk[(i + 2) & 3];
                let idx_k = ((i * (usize::from(pk_i % 5) + 7)) ^ (3 * usize::from(p15[i]))) % 15;
                let idx_iv = ((i * (usize::from(pk_i1 % 7) + 11))
                    ^ (5 * usize::from(p15[(i + 3) % 15])))
                    % 15;

                key[i] ^=
                    (((i ^ usize::from(pk_i)) + (usize::from(p15[idx_k]) << (i % 3))) % 0xFB) as u8;
                iv[i] ^= ((usize::from(p15[idx_iv] >> (i % 2)) + ((i * i) ^ usize::from(pk_i2)))
                    % 0xF6) as u8;

                key[15] ^=
                    ((7 * (usize::from(p15[i]) + ((i + 1) ^ usize::from(pk_i)))) % 0xFD) as u8;
                let diff = u16::from(p15[i]).wrapping_sub(u16::from(((i * 2) as u8) ^ pk_i2));
                iv[15] ^= 11u16.wrapping_mul(diff) as u8;
            }
        } else if crypt_version == 0x3F2 {
            for i in 0..15usize {
                let pk_i = pk[i & 3];
                let pk_i2 = pk[(i + 2) & 3];
                let i8 = i as u8;
                key[i] ^= p15[(i * 7) % 15]
                    .wrapping_add(pk_i)
                    .wrapping_mul(i8)
                    .wrapping_mul(i8);
                iv[i] ^= p15[(i * 11) % 15]
                    .wrapping_add(pk_i2)
                    .wrapping_sub(i8.wrapping_mul(i8));
                key[15] ^= i8.wrapping_mul(3).wrapping_add(p15[i]).wrapping_add(pk_i);
                iv[15] ^= i8.wrapping_mul(5).wrapping_add(p15[i]).wrapping_add(pk_i2);
            }
        } else {
            for i in 0..15usize {
                let i8 = i as u8;
                key[i] ^= p15[(i * 7) % 15].wrapping_add(i8.wrapping_mul(i8));
                iv[i] ^= p15[(i * 11) % 15].wrapping_sub(i8.wrapping_mul(i8));
                key[15] ^= p15[i].wrapping_add(i8.wrapping_mul(3));
                iv[15] ^= p15[i].wrapping_add(i8.wrapping_mul(5));
            }
        }

        key[0] ^= pk[0];
        iv[10] ^= pk[0];
        key[4] ^= pk[1];
        iv[1] ^= pk[1];
        key[8] ^= pk[2];
        iv[4] ^= pk[2];
        key[12] ^= pk[3];
        iv[7] ^= pk[3];

        Self::from_key_iv(&key, &iv)
    }

    fn encrypt_block(&self, counter: [u8; 16]) -> [u8; 16] {
        let mut s = counter;
        for (i, b) in s.iter_mut().enumerate() {
            *b ^= self.round_keys[i];
        }
        for round in 1..=10usize {
            for b in &mut s {
                *b = AES_SBOX[usize::from(*b)];
            }
            // ShiftRows (column-major state)
            let t = s;
            for col in 0..4 {
                for row in 0..4 {
                    s[4 * col + row] = t[4 * ((col + row) % 4) + row];
                }
            }
            if round != 10 {
                // MixColumns
                for col in s.as_chunks_mut::<4>().0 {
                    let a = [col[0], col[1], col[2], col[3]];
                    let all = a[0] ^ a[1] ^ a[2] ^ a[3];
                    for i in 0..4 {
                        col[i] ^= all ^ gf_mul(a[i] ^ a[(i + 1) % 4], 2);
                    }
                }
            }
            let rk_off = round * 16;
            for (i, b) in s.iter_mut().enumerate() {
                *b ^= self.round_keys[rk_off + i];
            }
        }
        s
    }

    /// Advances the 128-bit big-endian CTR counter by `blocks` blocks in O(1).
    pub fn seek_blocks(&mut self, blocks: u64) {
        let val = u128::from_be_bytes(self.iv).wrapping_add(u128::from(blocks));
        self.iv = val.to_be_bytes();
    }

    /// Processes a contiguous region starting at a fresh 16-byte CTR block.
    /// The counter advances by `ceil(data.len() / 16)` blocks (discarding unused trailing
    /// keystream bytes, matching `WolfAes::aesCtrXCrypt`).
    pub fn crypt_region(&mut self, data: &mut [u8]) {
        for chunk in data.chunks_mut(16) {
            let keystream = self.encrypt_block(self.iv);
            self.seek_blocks(1);
            for (b, k) in chunk.iter_mut().zip(keystream) {
                *b ^= k;
            }
        }
    }

    /// Random-access CTR encryption/decryption of a sub-slice at `byte_offset` within a
    /// single AES-CTR region, without mutating `self`.
    pub fn crypt_at_byte_offset(&self, byte_offset: u64, mut data: &mut [u8]) {
        if data.is_empty() {
            return;
        }
        let mut cursor = self.clone();
        cursor.seek_blocks(byte_offset / 16);
        let intra = (byte_offset % 16) as usize;
        if intra != 0 {
            let keystream = cursor.encrypt_block(cursor.iv);
            cursor.seek_blocks(1);
            let n = (16 - intra).min(data.len());
            for (b, &k) in data[..n].iter_mut().zip(&keystream[intra..intra + n]) {
                *b ^= k;
            }
            data = &mut data[n..];
        }
        cursor.crypt_region(data);
    }
}

// ---------------------------------------------------------------------------
// WolfChaCha20 (UberWolfLib MIT WolfChaCha20.hpp)
// ---------------------------------------------------------------------------

#[inline]
fn chacha_quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

/// Applies WolfChaCha20 stream cipher starting at byte offset `start_pos`.
pub fn wolf_chacha20_xor(key: &[u8; 32], nonce: &[u8; 12], start_pos: u64, data: &mut [u8]) {
    const CONSTANTS: &[u8; 16] = b"expand 32-byte k";
    let mut state = [0u32; 16];
    for i in 0..4 {
        state[i] = u32::from_le_bytes(CONSTANTS[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 0..8 {
        state[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    let initial_block = 1u64.wrapping_add(start_pos / 64);
    state[12] = initial_block as u32;
    state[13] = u32::from_le_bytes(nonce[0..4].try_into().unwrap())
        .wrapping_add((initial_block >> 32) as u32);
    state[14] = u32::from_le_bytes(nonce[4..8].try_into().unwrap());
    state[15] = u32::from_le_bytes(nonce[8..12].try_into().unwrap());

    let mut pos = 0usize;
    let mut intra = (start_pos % 64) as usize;

    while pos < data.len() {
        let mut ws = state;
        for _ in 0..10 {
            chacha_quarter_round(&mut ws, 0, 4, 8, 12);
            chacha_quarter_round(&mut ws, 1, 5, 9, 13);
            chacha_quarter_round(&mut ws, 2, 6, 10, 14);
            chacha_quarter_round(&mut ws, 3, 7, 11, 15);
            chacha_quarter_round(&mut ws, 0, 5, 10, 15);
            chacha_quarter_round(&mut ws, 1, 6, 11, 12);
            chacha_quarter_round(&mut ws, 2, 7, 8, 13);
            chacha_quarter_round(&mut ws, 3, 4, 9, 14);
        }
        let mut ks = [0u8; 64];
        for i in 0..16 {
            let word = ws[i].wrapping_add(state[i]);
            ks[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        state[12] = state[12].wrapping_add(1);
        if state[12] == 0 {
            state[13] = state[13].wrapping_add(1);
        }

        let n = (64 - intra).min(data.len() - pos);
        for i in 0..n {
            data[pos + i] ^= ks[intra + i];
        }
        pos += n;
        intra = 0;
    }
}

// ---------------------------------------------------------------------------
// WolfSha512 (UberWolfLib MIT WolfSha512.hpp)
// ---------------------------------------------------------------------------

const WOLF_SHA512_HPRIME: [u64; 8] = [
    0x1234_5678_9ABC_DEF0,
    0xFEDC_BA98_7654_3210,
    0x0F1E_2D3C_4B5A_6978,
    0x89AB_CDEF_0123_4567,
    0x1357_9BDF_0246_8ACE,
    0xF0E1_D2C3_B4A5_9687,
    0x5A6B_7C8D_9E0F_1A2B,
    0x1A2B_3C4D_5E6F_7890,
];

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

/// Computes the custom WolfSha512 digest as 128 lowercase hex ASCII bytes.
pub fn wolf_sha512_hex(input: &[u8]) -> [u8; 128] {
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let n_blocks = ((895u64.wrapping_sub(bit_len)) % 1024 + bit_len + 129) / 1024;
    let total_words = (n_blocks as usize) * 16;
    let mut padded = vec![0u64; total_words];

    let mut byte_idx = 0usize;
    for word in &mut padded {
        let mut chunk = 0u64;
        for _ in 0..8 {
            chunk <<= 8;
            if byte_idx < input.len() {
                chunk |= u64::from(input[byte_idx]);
            } else if byte_idx == input.len() {
                chunk |= 0x80;
            }
            byte_idx += 1;
        }
        *word = chunk;
    }
    padded[total_words - 2] = 0;
    padded[total_words - 1] = bit_len;

    let mut h = WOLF_SHA512_HPRIME;
    let mut w = [0u64; 80];

    for block in padded.as_chunks::<16>().0 {
        w[..16].copy_from_slice(block);
        for j in 16..80 {
            let s0 = w[j - 15].rotate_right(1) ^ w[j - 15].rotate_right(8) ^ (w[j - 15] >> 7);
            let s1 = w[j - 2].rotate_right(19) ^ w[j - 2].rotate_right(61) ^ (w[j - 2] >> 6);
            w[j] = w[j - 16]
                .wrapping_add(s0)
                .wrapping_add(w[j - 7])
                .wrapping_add(s1);
        }

        let mut s = h;
        for j in 0..80 {
            let big_s1 = s[4].rotate_right(14) ^ s[4].rotate_right(18) ^ s[4].rotate_right(41);
            let ch = (s[4] & s[5]) ^ ((!s[4]) & s[6]);
            let wolf_ch = (s[4] >> 3) ^ ch;
            let temp1 = s[7]
                .wrapping_add(big_s1)
                .wrapping_add(wolf_ch)
                .wrapping_add(SHA512_K[j])
                .wrapping_add(w[j]);

            let big_s0 = s[0].rotate_right(28) ^ s[0].rotate_right(34) ^ s[0].rotate_right(39);
            let maj = (s[0] & s[1]) ^ (s[0] & s[2]) ^ (s[1] & s[2]);
            let temp2 = big_s0.wrapping_add(maj);

            s[7] = s[6];
            s[6] = s[5];
            s[5] = s[4];
            s[4] = s[3].wrapping_add(temp1);
            s[3] = s[2];
            s[2] = s[1];
            s[1] = s[0];
            s[0] = temp1.wrapping_add(temp2);
        }

        for i in 0..8 {
            h[i] = h[i].wrapping_add(s[i] ^ 0x1234_5678_9ABC_DEF0);
        }
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 128];
    for (idx, &word) in h.iter().enumerate() {
        for nib in 0..16 {
            let shift = (15 - nib) * 4;
            out[idx * 16 + nib] = HEX[((word >> shift) & 0xF) as usize];
        }
    }
    out
}

// ---------------------------------------------------------------------------
// MT19937 & WolfRng chain (for WOLF Pro v3.3 BasicData decryption)
// ---------------------------------------------------------------------------

struct Mt19937 {
    mt: [u32; 624],
    index: usize,
}

impl Mt19937 {
    fn new(seed: u32) -> Self {
        let mut mt = [0u32; 624];
        mt[0] = seed;
        for i in 1..624usize {
            mt[i] = 1_812_433_253u32
                .wrapping_mul(mt[i - 1] ^ (mt[i - 1] >> 30))
                .wrapping_add(i as u32);
        }
        Self { mt, index: 624 }
    }

    fn twist(&mut self) {
        for i in 0..624usize {
            let x = (self.mt[i] & 0x8000_0000) + (self.mt[(i + 1) % 624] & 0x7FFF_FFFF);
            let mut xa = x >> 1;
            if (x & 1) != 0 {
                xa ^= 0x9908_B0DF;
            }
            self.mt[i] = self.mt[(i + 397) % 624] ^ xa;
        }
        self.index = 0;
    }

    fn next_u32(&mut self) -> u32 {
        if self.index >= 624 {
            self.twist();
        }
        let mut y = self.mt[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9D2C_5680;
        y ^= (y << 15) & 0xEFC6_0000;
        y ^= y >> 18;
        y
    }
}

struct WolfProRngData {
    seed1: u32,
    seed2: u32,
    counter: u32,
    data: Box<[[u32; 256]; 32]>,
}

impl WolfProRngData {
    fn new() -> Self {
        Self {
            seed1: 0,
            seed2: 0,
            counter: 0,
            data: Box::new([[0u32; 256]; 32]),
        }
    }

    fn custom_rng1(&mut self) -> u32 {
        let seed1 = self.seed1;
        let seed_p1 = seed1 ^ (((seed1 << 11) ^ seed1) >> 8);
        let seed = (seed1 << 11) ^ seed_p1;
        let mut state = 1_664_525u32.wrapping_mul(seed).wrapping_add(1_013_904_223);
        let state_mod = if (13u32.wrapping_mul(seed_p1).wrapping_add(95) & 1) == 0 {
            state / 8
        } else {
            state.wrapping_mul(4)
        };
        state ^= state_mod;
        let state_mod2 = if (state & 0x400) != 0 {
            state ^= state << 21;
            state >> 9
        } else {
            state ^= state.wrapping_mul(4);
            state >> 22
        };
        state ^= state_mod2;
        if (state & 0xF_FFFF) == 0 {
            state = state.wrapping_add(256);
        }
        self.seed1 = state;
        state
    }

    fn custom_rng2(&mut self) -> u32 {
        let seed = self.seed1;
        let mut state = 1_664_525u32.wrapping_mul(seed).wrapping_add(1_013_904_223);
        let shift = (seed & 7) + 1;
        match state % 3 {
            0 => state ^= state << shift,
            1 => state ^= state >> shift,
            _ => state = (!state).wrapping_add(state << shift),
        }
        if state != 0 {
            if (state as u16) == 0 {
                state ^= 0x55AA_55AA;
            }
        } else {
            state = 0x17_3BEF;
        }
        self.seed1 = state;
        state
    }

    fn custom_rng3(&mut self) -> u32 {
        let seed = self.seed2;
        let mut state = 1_566_083_941u32.wrapping_mul(seed) ^ 292_331_520u32.wrapping_mul(seed);
        state ^= (state >> 17) ^ 32u32.wrapping_mul(state ^ (state >> 17));
        state = 69_069u32.wrapping_mul(state ^ ((state ^ (state >> 11)) & 0x3FFF_FFFF));
        if state != 0 {
            if (state as u16) == 0 {
                state ^= 0x59A6_F141;
            }
            if (state & 0xF_FFFF) == 0 {
                state = state.wrapping_add(256);
            }
        } else {
            state = 1_566_083_941;
        }
        self.seed2 = state;
        state
    }

    fn fill_chain(&mut self, outer_idx: usize) {
        for i in 0..256usize {
            let rn = self.custom_rng2();
            let mut d = rn ^ self.custom_rng3();
            self.counter = self.counter.wrapping_add(1);
            let c = self.counter;
            if (c & 1) == 0 {
                d = d.wrapping_add(self.custom_rng3());
            }
            if c.is_multiple_of(3) {
                d ^= self.custom_rng1().wrapping_add(3);
            }
            if c.is_multiple_of(7) {
                d = d.wrapping_add(self.custom_rng3().wrapping_add(1));
            }
            if (c & 7) == 0 {
                d = d.wrapping_mul(self.custom_rng1());
            }
            if (i as u32).wrapping_add(self.seed1).is_multiple_of(5) {
                d ^= self.custom_rng1();
            }
            if c.is_multiple_of(9) {
                d = d.wrapping_add(self.custom_rng2().wrapping_add(4));
            }
            if c.is_multiple_of(0x18) {
                d = d.wrapping_add(self.custom_rng2().wrapping_add(7));
            }
            if c.is_multiple_of(0x1F) {
                d = d.wrapping_add(3u32.wrapping_mul(self.custom_rng3()));
            }
            if c.is_multiple_of(0x3D) {
                d = d.wrapping_add(self.custom_rng3().wrapping_add(1));
            }
            if c.is_multiple_of(0xA1) {
                d = d.wrapping_add(self.custom_rng2());
            }
            if (rn as u16) == 256 {
                d = d.wrapping_add(3u32.wrapping_mul(self.custom_rng3()));
            }
            self.data[outer_idx][i] = d;
        }
    }

    fn run_rng_chain(&mut self, seed1: u32, seed2: u32) {
        self.seed1 = seed1;
        self.seed2 = seed2;
        self.counter = 0;
        for outer in 0..32 {
            self.fill_chain(outer);
        }
    }

    fn mix_byte(&mut self, mut a2: u32, mut a3: u32, idx: usize, out: &mut [u8; 48]) {
        let mut iters = 20u32;
        let mut i = 0u32;
        while i < iters {
            let idx1 = ((a2 ^ self.custom_rng1()) & 0x1F) as usize;
            let idx2 = ((a3 ^ self.custom_rng2()) & 0xFF) as usize;
            a3 = self.data[idx1][idx2];
            match a2.wrapping_add(self.counter) % 0x14 {
                1 => self.fill_chain((a2.wrapping_add(5) & 0x1F) as usize),
                2 => a3 ^= self.custom_rng1(),
                5 if (a2 & 0xF_FFFF) == 0 => {
                    out[idx] ^= self.custom_rng3() as u8;
                }
                9 | 0x0E => {
                    let target = (self.custom_rng2() % 0x30) as usize;
                    out[target] = out[target].wrapping_add(a3 as u8);
                }
                0x0B => out[idx] ^= self.custom_rng1() as u8,
                0x11 => iters = iters.saturating_add(1),
                0x13 if (a2 as u16) == 0 => {
                    out[idx] ^= self.custom_rng2() as u8;
                }
                _ => {}
            }
            a2 = a2.wrapping_add(self.custom_rng3());
            if iters > 50 {
                iters = 50;
            }
            i += 1;
        }
        out[idx] = out[idx].wrapping_add(a3 as u8);
    }

    fn aes_key_gen(&mut self, seed_bytes: [u8; 4]) -> ([u8; 16], [u8; 16]) {
        self.run_rng_chain(u32::from(seed_bytes[0]), u32::from(seed_bytes[1]));
        let mut crypt_data = [0u8; 48];
        for i in 0..48u32 {
            self.mix_byte(
                i.wrapping_add(u32::from(seed_bytes[3])),
                u32::from(seed_bytes[2]).wrapping_sub(i),
                i as usize,
                &mut crypt_data,
            );
        }

        let mut indexes: [u8; 48] = std::array::from_fn(|i| i as u8);
        let mut rng = MsvcRng::new(u32::from(seed_bytes[1] ^ seed_bytes[2]));
        for i in 0..48usize {
            let swap_idx = (usize::from(rng.next_u15())) % 48;
            indexes.swap(i, swap_idx);
        }
        let mut res = [0u8; 48];
        for i in 0..48 {
            res[i] = crypt_data[usize::from(indexes[i])];
        }
        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];
        key.copy_from_slice(&res[0..16]);
        iv.copy_from_slice(&res[16..32]);
        (key, iv)
    }
}

// ---------------------------------------------------------------------------
// WOLF Pro DXArchive key derivation from `GameFile.wolf` (UberWolfLib MIT)
// ---------------------------------------------------------------------------

/// Derived DXArchive encryption credentials extracted from a WOLF Pro `GameFile.wolf` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProDxArcKey {
    /// WOLF Pro v1 (`bytes[0] == 0xA0`, `crypt_version == 1000`): DXA v8 key string.
    V1KeyString(Vec<u8>),
    /// WOLF Pro v2 / v3.3x / v3.5x (e.g. `bytes[0] == 0xA2`, `crypt_version == 1010` / `1020`):
    /// DXA v8 WolfCrypt outer salt key string plus 4-byte `pro_key`.
    V2WolfCrypt {
        key_string: Vec<u8>,
        pro_key: [u8; 4],
    },
    /// WOLF Pro ChaCha20 (`bytes[0] == 0xF1`, `crypt_version == 0xC8`):
    /// 32-byte ChaCha20 key and 12-byte nonce.
    ChaCha20 { key: [u8; 32], nonce: [u8; 12] },
}

/// Derives WOLF Pro DXArchive keys from the raw bytes of `GameFile.wolf` or legacy `GameFile.data`.
///
/// Supports:
/// - Legacy WOLF Pro `GameFile.data` (magic `E5 ED A1 9C BA 5F 9A 63`, 17,726 bytes, sentinel `0x91`)
/// - WOLF Pro v1 `GameFile.wolf` (`0xA0`, UberWolfLib MIT `WolfPro::findDxArcKeyV1`)
/// - WOLF Pro ChaCha20 `GameFile.wolf` (`0xF1`, UberWolfLib MIT `WolfDxArcKey::cc2::calcKey`)
/// - WOLF Pro v2 / v3.3x / v3.5x `GameFile.wolf` (UberWolfLib MIT `WolfDxArcKey::v2::calcKey`)
pub fn derive_pro_dxarc_key(gamefile_bytes: &[u8]) -> Result<ProDxArcKey> {
    const LEGACY_GAMEFILE_DATA_MAGIC: [u8; 8] = [0xE5, 0xED, 0xA1, 0x9C, 0xBA, 0x5F, 0x9A, 0x63];

    if gamefile_bytes.is_empty() {
        return Err(VfsError::Decryption("empty GameFile key container".into()));
    }

    // Legacy WOLF Pro v2.x `Data/GameFile.data` key container (e.g. One Way Heroics).
    if gamefile_bytes.starts_with(&LEGACY_GAMEFILE_DATA_MAGIC) {
        const SEED_OFFSET: usize = 4;
        const KEY_LEN_OFFSET: usize = 9;
        const XOR_START_OFFSET: usize = 10;
        const KEY_START_OFFSET: usize = 20;
        const PAYLOAD_LEN: usize = 17_705;
        const SENTINEL_OFFSET: usize = KEY_START_OFFSET + PAYLOAD_LEN;
        const TOTAL_LEN: usize = SENTINEL_OFFSET + 1;
        const STEP_DIVISOR: usize = PAYLOAD_LEN - 1_000;
        const SENTINEL_BYTE: u8 = 0x91;

        if gamefile_bytes.len() < TOTAL_LEN {
            return Err(VfsError::Decryption(format!(
                "legacy GameFile.data too short ({} < {TOTAL_LEN})",
                gamefile_bytes.len()
            )));
        }
        if gamefile_bytes[SENTINEL_OFFSET] != SENTINEL_BYTE {
            return Err(VfsError::Decryption(format!(
                "legacy GameFile.data invalid sentinel 0x{:02x} (expected 0x{SENTINEL_BYTE:02x})",
                gamefile_bytes[SENTINEL_OFFSET]
            )));
        }
        let mut buf = gamefile_bytes[..TOTAL_LEN].to_vec();
        let mut rng = MsvcRng::new(u32::from(buf[SEED_OFFSET]));
        for byte in &mut buf[XOR_START_OFFSET..SENTINEL_OFFSET] {
            *byte ^= (rng.next_u15() >> 12) as u8;
        }
        let key_len = usize::from(buf[KEY_LEN_OFFSET]);
        if key_len == 0 {
            return Err(VfsError::Decryption(
                "legacy GameFile.data declares zero key length".into(),
            ));
        }
        let step = STEP_DIVISOR / key_len;
        let mut key = Vec::with_capacity(key_len);
        for i in 0..key_len {
            let offset = KEY_START_OFFSET.saturating_add(i.saturating_mul(step));
            let b = *buf.get(offset).ok_or_else(|| {
                VfsError::Decryption(format!(
                    "legacy GameFile.data key offset {offset} out of bounds ({})",
                    buf.len()
                ))
            })?;
            if b == 0 {
                break;
            }
            key.push(b);
        }
        if key.is_empty() {
            return Err(VfsError::Decryption(
                "legacy GameFile.data produced empty key".into(),
            ));
        }
        return Ok(ProDxArcKey::V1KeyString(key));
    }

    match gamefile_bytes[0] {
        // Pro v1 (`WolfPro.cpp:findDxArcKeyV1`)
        0xA0 => {
            const MIN_FILESIZE: usize = 0x5CB8;
            const SEED_OFFSET: usize = 4;
            const KEY_LEN_OFFSET: usize = 19;
            const XOR_START_OFFSET: usize = 20;
            const KEY_START_OFFSET: usize = 30;
            const STEP_DIVISOR: usize = 0x58B1;

            if gamefile_bytes.len() < MIN_FILESIZE {
                return Err(VfsError::Decryption(format!(
                    "Pro v1 GameFile.wolf too short ({} < {MIN_FILESIZE})",
                    gamefile_bytes.len()
                )));
            }
            let mut buf = gamefile_bytes.to_vec();
            let mut rng = MsvcRng::new(u32::from(buf[SEED_OFFSET]));
            for byte in &mut buf[XOR_START_OFFSET..] {
                *byte ^= (rng.next_u15() >> 12) as u8;
            }
            let key_len = usize::from(buf[KEY_LEN_OFFSET]);
            if key_len == 0 {
                return Err(VfsError::Decryption(
                    "Pro v1 GameFile.wolf declares zero key length".into(),
                ));
            }
            let step = STEP_DIVISOR / key_len;
            let mut offset = KEY_START_OFFSET;
            let mut key = Vec::with_capacity(key_len);
            for _ in 0..key_len {
                let b = *buf.get(offset).ok_or_else(|| {
                    VfsError::Decryption(format!(
                        "Pro v1 GameFile.wolf key offset {offset} out of bounds ({})",
                        buf.len()
                    ))
                })?;
                if b == 0 {
                    break;
                }
                key.push(b);
                offset = offset.saturating_add(step);
            }
            Ok(ProDxArcKey::V1KeyString(key))
        }
        // Pro ChaCha20 (`WolfDxArcKey.hpp:cc2::calcKey`)
        0xF1 => {
            if gamefile_bytes.len() <= 31 {
                return Err(VfsError::Decryption(format!(
                    "Pro ChaCha20 GameFile.wolf too short ({} <= 31)",
                    gamefile_bytes.len()
                )));
            }
            let size = u32::try_from(gamefile_bytes.len() - 31)
                .map_err(|_| VfsError::Decryption("GameFile.wolf size exceeds u32".into()))?;
            let remainder = size % 0x064B;
            let x = size ^ 0x70;
            let sum = remainder.wrapping_add(152);
            let div4 = (size / 4).wrapping_add(1285);
            let div2 = (size / 2).wrapping_add(171);
            let data = [
                (div4 ^ div2) as u8,
                x.wrapping_add(sum) as u8,
                x.wrapping_sub(div4) as u8,
                div4.wrapping_mul(x) as u8,
            ];

            const MOD1: [u8; 4] = [0x3F, 0xA7, 0xD2, 0x1C];
            const MOD2: [u8; 4] = [0xB4, 0xE1, 0x9D, 0x58];
            const MOD3: [u8; 4] = [0x6A, 0x2B, 0x4C, 0x8E];

            let mut raw = [0u8; 64];
            for (i, slot) in raw.iter_mut().enumerate() {
                let idx = i % 4;
                let mut temp = data[idx].wrapping_add(MOD2[idx])
                    ^ MOD1[idx].wrapping_add(17u8.wrapping_mul(i as u8));
                temp = if (i % 2) == 0 {
                    temp.rotate_right(5)
                } else {
                    temp.rotate_right(2)
                };
                *slot = !(temp ^ data[idx] ^ MOD3[idx]);
            }
            let mut key = [0u8; 32];
            let mut nonce = [0u8; 12];
            key.copy_from_slice(&raw[0..32]);
            nonce.copy_from_slice(&raw[32..44]);
            Ok(ProDxArcKey::ChaCha20 { key, nonce })
        }
        // Pro v2 / v3.3x / v3.5x (`WolfDxArcKey.hpp:v2::calcKey`)
        _ => {
            const HEADER_SIZE: usize = 31;
            if gamefile_bytes.len() <= HEADER_SIZE {
                return Err(VfsError::Decryption(format!(
                    "Pro v2 GameFile.wolf too short ({} <= {HEADER_SIZE})",
                    gamefile_bytes.len()
                )));
            }
            let data_size_usize = gamefile_bytes.len() - HEADER_SIZE;
            let data_size = u32::try_from(data_size_usize)
                .map_err(|_| VfsError::Decryption("GameFile.wolf size exceeds u32".into()))?;
            let size_div = data_size / 3;
            let val1 = size_div.wrapping_add(71).wrapping_add(size_div >> 31);
            let val2 = data_size ^ 0x70;
            let val3 = (data_size % 1200).wrapping_add(152);
            let val4 = data_size
                .wrapping_add(2u32.wrapping_mul(data_size))
                .wrapping_add(85);

            let pro_key = [
                (val4 ^ val1) as u8,
                val3.wrapping_add(val2) as u8,
                val2.wrapping_sub(val4) as u8,
                val2.wrapping_mul(val4) as u8,
            ];
            let seed_bytes = [
                val1.wrapping_add(u32::from(gamefile_bytes[3])) as u8,
                val3.wrapping_add(u32::from(gamefile_bytes[7])) as u8,
                val2.wrapping_add(u32::from(gamefile_bytes[5])) as u8,
                val4.wrapping_add(u32::from(gamefile_bytes[6])) as u8,
            ];

            let mut rd = WolfProRngData::new();
            rd.run_rng_chain(val1, val3);
            let (aes_key, aes_iv) = rd.aes_key_gen(seed_bytes);

            let mut buf = gamefile_bytes.to_vec();
            let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
            aes.crypt_region(&mut buf[30..30 + data_size_usize]);

            let mut k = i32::from(buf[4]) + ((i32::from(buf[3]) * i32::from(buf[6])) & 0x3FF);
            let key_len = usize::from(buf[19]);
            let data_size_i32 = i32::try_from(data_size)
                .map_err(|_| VfsError::Decryption("GameFile.wolf size exceeds i32".into()))?;

            loop {
                let mut v1 = data_size_i32;
                let mut v2 = k;
                if k != 0 {
                    loop {
                        let v3 = v1 % v2;
                        v1 = v2;
                        v2 = v3;
                        if v3 == 0 {
                            break;
                        }
                    }
                }
                if v1 <= 1 {
                    break;
                }
                k = k.wrapping_add(1);
            }

            let stride = usize::try_from(k)
                .map_err(|_| VfsError::Decryption("negative GameFile.wolf stride".into()))?;
            let base_off = 30usize + usize::from(buf[7]);
            let mut key_string = Vec::with_capacity(key_len);
            for i in 0..key_len {
                let idx = ((i.wrapping_mul(stride)) % data_size_usize) + base_off;
                let b = *buf.get(idx).ok_or_else(|| {
                    VfsError::Decryption(format!(
                        "Pro v2 GameFile.wolf key index {idx} out of bounds ({})",
                        buf.len()
                    ))
                })?;
                if b == 0 {
                    break;
                }
                key_string.push(b);
            }

            Ok(ProDxArcKey::V2WolfCrypt {
                key_string,
                pro_key,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// BasicData inner file unprotection (v2.0, Pro v1, Pro v3.3, Pro v3.5)
// ---------------------------------------------------------------------------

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

    const fn v2_magic(self) -> [u8; 10] {
        match self {
            Self::CommonEvent => [0x00, b'W', 0x00, 0x00, b'O', b'L', 0x00, b'F', b'C', 0x00],
            Self::GameDat | Self::DataBase | Self::TileSetData => {
                [0x00, b'W', 0x00, 0x00, b'O', b'L', 0x00, b'F', b'M', 0x00]
            }
        }
    }

    const fn v35_magic(self) -> [u8; 10] {
        match self {
            Self::GameDat => [0x00, b'W', 0x00, 0x00, b'O', b'L', 0x00, b'F', b'M', b'U'],
            Self::CommonEvent => [0x00, b'W', 0x00, 0x00, b'O', b'L', b'U', b'F', b'C', 0x00],
            Self::DataBase | Self::TileSetData => {
                [0x00, b'W', 0x00, 0x00, b'O', b'L', b'U', b'F', b'M', 0x00]
            }
        }
    }

    const fn v35_static_salt(self) -> &'static [u8] {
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

fn decrypt_v2_stride(buf: &mut [u8], seeds: [u8; 3], start: usize) {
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
    let aes_key: [u8; 16] = hash_hex[KEY_START_OFFSET..KEY_START_OFFSET + 16]
        .try_into()
        .unwrap();
    let aes_iv: [u8; 16] = hash_hex[IV_START_OFFSET..IV_START_OFFSET + 16]
        .try_into()
        .unwrap();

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_dxa_key12_matches_known_versions() {
        assert_eq!(
            derive_classic_dxa_key12(&WOLF_V201_CLASSIC_SOURCE),
            [
                0xf0, 0x35, 0x6b, 0x1c, 0xfb, 0x9b, 0xed, 0x1d, 0x03, 0x70, 0xe3, 0x2d
            ]
        );
        assert_eq!(
            derive_classic_dxa_key12(&WOLF_V210_CLASSIC_SOURCE),
            [
                0xb3, 0x9d, 0xa0, 0x84, 0xd7, 0x37, 0x53, 0x1f, 0xf1, 0x08, 0x18, 0x80
            ]
        );
        assert_eq!(
            derive_classic_dxa_key12(&WOLF_V220_CLASSIC_SOURCE),
            [
                0xc7, 0x05, 0xca, 0x7d, 0x8d, 0xe3, 0xde, 0xf1, 0xd9, 0x0c, 0x85, 0xf4
            ]
        );
    }

    #[test]
    fn dxa8_key7_matches_known_vectors() {
        assert_eq!(
            derive_dxa8_key7(WOLF_V2225_KEY_STRING),
            [0x56, 0xf0, 0x6c, 0xa7, 0x87, 0xcf, 0x0e]
        );
        assert_eq!(
            derive_dxa8_key7(WOLF_V314_KEY_STRING),
            [0x3f, 0x05, 0xf9, 0xee, 0xf7, 0x1e, 0xcc]
        );
    }

    #[test]
    fn wolf_aes_matches_upstream_cpp_region_vectors_and_seek() {
        // Vectors cross-checked against MIT UberWolfLib WolfAes.hpp (17-byte + 31-byte regions).
        let vectors = [
            "4ba4b988c069d71d2152c96cacf047e17470dae2e3b96c038a134fe34415d2630587f8f441ae5f7add03c5d71a7653bc",
            "f68ba0bcd955a2a0439dad17dc7d36d633938cecfd807f8ef04a5d96837cda0d0d1c1090291ebddb87f0765aed6c67a0",
        ];
        for (i, expected) in vectors.iter().enumerate() {
            let p15: [u8; 15] = if i == 0 {
                std::array::from_fn(|j| j as u8)
            } else {
                [0xFF; 15]
            };
            let aes0 = WolfAes::from_archive_header(&p15, None, 0x15E);

            // Sequential two-region crypt (17 bytes, then 31 bytes).
            let mut aes = aes0.clone();
            let mut full = [0u8; 48];
            aes.crypt_region(&mut full[..17]);
            aes.crypt_region(&mut full[17..]);
            let hex: String = full.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, *expected);

            // Streaming seek to region 2 directly via seek_blocks(17.div_ceil(16) == 2).
            let mut aes_seek = aes0.clone();
            aes_seek.seek_blocks(17u64.div_ceil(16));
            let mut region2 = [0u8; 31];
            aes_seek.crypt_region(&mut region2);
            assert_eq!(&region2[..], &full[17..]);

            // Arbitrary mid-block byte seek within region 1 (offsets 5..17).
            let mut sub = [0u8; 12];
            aes0.crypt_at_byte_offset(5, &mut sub);
            assert_eq!(&sub[..], &full[5..17]);
        }
    }

    #[test]
    fn wolf_crypt_xor_streaming_offset_matches_full_slice() {
        let p15: [u8; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        for crypt_ver in [0x14Bu16, 0x15Eu16] {
            let key = init_wolf_crypt_key(crypt_ver, &p15, None, true, Some(WOLF_V331_KEY_STRING));
            let mut whole: Vec<u8> = (0..1000).map(|i| (i * 37) as u8).collect();
            let mut part = whole[317..789].to_vec();
            wolf_crypt_xor(&mut whole, &key, 64, crypt_ver);
            wolf_crypt_xor(&mut part, &key, 64 + 317, crypt_ver);
            assert_eq!(part, whole[317..789]);
        }
    }

    #[test]
    fn wolf_chacha20_seek_matches_contiguous() {
        let mut full = vec![0xA5u8; 200];
        let mut slice = vec![0xA5u8; 93];
        wolf_chacha20_xor(&WOLF_CHACHA20_V1_KEY, &WOLF_CHACHA20_V1_NONCE, 0, &mut full);
        wolf_chacha20_xor(
            &WOLF_CHACHA20_V1_KEY,
            &WOLF_CHACHA20_V1_NONCE,
            77,
            &mut slice,
        );
        assert_eq!(slice, full[77..170]);
    }

    #[test]
    fn unprotect_basic_data_handles_notice_plain_and_v2_obfuscation() {
        // Notice-prefixed plain Game.dat
        let mut prefixed = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
        let plain = b"\x00W\x00\x00OL\x00FMU\x23\x00\x00\x00payload";
        prefixed.extend_from_slice(plain);
        assert_eq!(
            unprotect_basic_data(&prefixed, BasicDataKind::GameDat).unwrap(),
            plain
        );

        // Synthetic WOLF v2.0 obfuscated TileSetData.dat
        let mut obf = vec![0x69, 0x42, 0x39, 0x2b, 0x7e, 0x37, 0x00, 0x58, 0x00, 0x34];
        obf.extend_from_slice(&[0xD1, 0x06, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
        let seeds = [obf[0], obf[3], obf[9]];
        decrypt_v2_stride(&mut obf, seeds, 10); // symmetric XOR encrypts it
        let clean = unprotect_basic_data(&obf, BasicDataKind::TileSetData).unwrap();
        assert_eq!(&clean[..10], &BasicDataKind::TileSetData.v2_magic());
        assert_eq!(&clean[10..15], &[0xD1, 0x06, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn unprotect_basic_data_handles_pro_v33_and_v35_roundtrip() {
        // Verify custom WolfSha512 produces 128 valid lowercase hex chars deterministically.
        let h1 = wolf_sha512_hex(b"\x01\x02\x03\x04basicD1");
        assert!(
            h1.iter()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_ne!(h1, wolf_sha512_hex(b"\x01\x02\x03\x05basicD1"));

        // Pro v3.5 synthetic roundtrip (`bytes[1] == 'P'`, `bytes[5] >= 'W'`)
        let payload = b"synthetic-pro-v35-body-content-0123456789abcdefghijklmnopqrstuvwxyz";
        let mut buf = vec![0u8; 143 + payload.len()];
        buf[0] = 0x11;
        buf[1] = 0x50; // 'P'
        buf[5] = 0x57; // 'W'
        buf[6] = 0x22;
        buf[7] = 0x33;
        buf[8] = 0x44;
        buf[11] = 0x55;
        buf[12] = 0x66;
        buf[13] = 0x77;
        buf[14] = 0x88;
        buf[143..].copy_from_slice(payload);

        // Encrypt in exact reverse order of `unprotect_pro_v35`:
        // Step A: AES-CTR over `[20 .. 20 + aes_size]` using post-xorshift header bytes.
        let mut rng = MsvcRng::new(u32::from(buf[12]));
        let mut aes_size = buf.len() - 20;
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
        let mut salted = dyn_salt.to_vec();
        salted.extend_from_slice(BasicDataKind::GameDat.v35_static_salt());
        let hh = wolf_sha512_hex(&salted);
        let aes_key: [u8; 16] = hh[12..28].try_into().unwrap();
        let aes_iv: [u8; 16] = hh[73..89].try_into().unwrap();
        let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
        aes.crypt_region(&mut buf[20..20 + aes_size]);

        // Step B: xorshift XOR over `buf[10..]`
        let mut seed = (0x0Bu32 << 24)
            | (u32::from(buf[0]) << 16)
            | (u32::from(buf[8]) << 8)
            | u32::from(buf[6]);
        let mut rn = xorshift32(&mut seed) as i32;
        for byte in &mut buf[0x0A..] {
            let shifted = rn.wrapping_shl(15) ^ rn;
            let v1 = (shifted >> 21) ^ shifted;
            rn = v1.wrapping_shl(9) ^ v1;
            *byte ^= (rn % 0xF9) as u8;
        }

        let dec35 = unprotect_basic_data(&buf, BasicDataKind::GameDat).unwrap();
        assert_eq!(&dec35[..10], &BasicDataKind::GameDat.v35_magic());
        assert_eq!(&dec35[10..], payload);

        // Pro v3.3 synthetic roundtrip (`bytes[1] == 'P'`, `bytes[5] == 'U'`)
        let mut buf33 = vec![0u8; 143 + payload.len()];
        buf33[0] = 0x19;
        buf33[1] = 0x50; // 'P'
        buf33[3] = 0x2A;
        buf33[5] = 0x55; // 'U'
        buf33[7] = 0x3B;
        buf33[9] = 0x4C;
        buf33[11] = 0x5D;
        buf33[12] = 0x6E;
        buf33[13] = 0x7F;
        buf33[14] = 0x80;
        buf33[143..].copy_from_slice(payload);

        let kb = [buf33[0x0B], buf33[0x0C], buf33[0x0D], buf33[0x0E]];
        let sb = [
            buf33[7].wrapping_add(3u8.wrapping_mul(kb[0])),
            kb[1] ^ kb[2],
            kb[3] ^ buf33[7],
            kb[2].wrapping_add(buf33[7]).wrapping_sub(kb[0]),
        ];
        let mut rd = WolfProRngData::new();
        let s12 = u32::from(kb[1] ^ kb[2]);
        rd.run_rng_chain(s12, s12);
        let (k33, iv33) = rd.aes_key_gen(sb);
        let aes_len = (buf33.len() - 20).min(326);
        let mut aes33 = WolfAes::from_key_iv(&k33, &iv33);
        aes33.crypt_region(&mut buf33[20..20 + aes_len]);

        let x = (u32::from(buf33[0]) << 16) | (u32::from(buf33[3]) << 8) | u32::from(buf33[9]);
        let y = (x << 13) ^ x;
        let z = (y >> 17) ^ y;
        let mut mt = Mt19937::new(z ^ (z << 5));
        let rnds: [u32; 128] = std::array::from_fn(|_| mt.next_u32());
        for (i, byte) in buf33.iter_mut().enumerate().skip(0x0A) {
            *byte ^= rnds[i % 128] as u8;
        }

        let dec33 = unprotect_basic_data(&buf33, BasicDataKind::DataBase).unwrap();
        assert_eq!(&dec33[..10], &BasicDataKind::DataBase.v35_magic());
        assert_eq!(&dec33[10..], payload);
    }

    #[test]
    fn aes_body_len_for_version_uses_fixed_1024_for_v331_and_dynamic_for_v350() {
        let p15: [u8; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        // WOLF 3.31 (0x014B) and Pro 3.31 (0x03F2) use fixed 1024 bytes clamped to archive_len - 64.
        assert_eq!(aes_body_len_for_version(0x014B, &p15, None, 100_000), 1024);
        assert_eq!(aes_body_len_for_version(0x014B, &p15, None, 300), 236);
        assert_eq!(
            aes_body_len_for_version(0x03F2, &p15, Some(&[1, 2, 3, 4]), 100_000),
            1024
        );
        // WOLF 3.50 (0x015E) uses dynamic xorshift32 body_len; Pro 3.50 (0x03FC) adds pk[0]*pk[1] to seed.
        assert_eq!(
            aes_body_len_for_version(0x015E, &p15, None, 100_000),
            aes_body_len(&p15, 100_000)
        );
        assert_eq!(
            aes_body_len_for_version(0x03FC, &p15, None, 100_000),
            aes_body_len(&p15, 100_000)
        );
        assert_ne!(
            aes_body_len_for_version(0x03FC, &p15, Some(&[0xDC, 0x0E, 0x45, 0x02]), 100_000),
            aes_body_len(&p15, 100_000)
        );
    }

    #[test]
    fn derive_pro_dxarc_key_roundtrips_v2_v1_and_cc2() {
        // 1) Synthetic Pro v2 GameFile.wolf (`bytes[0] == 0xA2`) roundtrip.
        let total_len = 512usize;
        let data_size = (total_len - 31) as u32;
        let mut plain = vec![0x41u8; total_len];
        plain[0] = 0xA2;
        plain[3] = 7;
        plain[4] = 13;
        plain[5] = 29;
        plain[6] = 11;
        plain[7] = 0; // keep base_off = 30 so all modulo indices stay in [30..30+data_size)
        let expected_key = b"PRO-V2-TEST-KEY";
        plain[19] = expected_key.len() as u8;

        // Compute stride k matching `derive_pro_dxarc_key`.
        let mut k = i32::from(plain[4]) + ((i32::from(plain[3]) * i32::from(plain[6])) & 0x3FF);
        loop {
            let (mut a, mut b) = (data_size as i32, k);
            while b != 0 {
                let r = a % b;
                a = b;
                b = r;
            }
            if a <= 1 {
                break;
            }
            k += 1;
        }
        for (i, &byte) in expected_key.iter().enumerate() {
            let idx = ((i * k as usize) % (data_size as usize)) + 30;
            plain[idx] = byte;
        }

        // Encrypt `[30..30+data_size]` with the same WolfProRngData + WolfAes keystream.
        let size_div = data_size / 3;
        let val1 = size_div.wrapping_add(71).wrapping_add(size_div >> 31);
        let val2 = data_size ^ 0x70;
        let val3 = (data_size % 1200).wrapping_add(152);
        let val4 = data_size
            .wrapping_add(2u32.wrapping_mul(data_size))
            .wrapping_add(85);
        let expected_pro_key = [
            (val4 ^ val1) as u8,
            val3.wrapping_add(val2) as u8,
            val2.wrapping_sub(val4) as u8,
            val2.wrapping_mul(val4) as u8,
        ];
        let seed_bytes = [
            val1.wrapping_add(u32::from(plain[3])) as u8,
            val3.wrapping_add(u32::from(plain[7])) as u8,
            val2.wrapping_add(u32::from(plain[5])) as u8,
            val4.wrapping_add(u32::from(plain[6])) as u8,
        ];
        let mut rd = WolfProRngData::new();
        rd.run_rng_chain(val1, val3);
        let (aes_key, aes_iv) = rd.aes_key_gen(seed_bytes);
        let mut enc = plain.clone();
        let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
        aes.crypt_region(&mut enc[30..30 + data_size as usize]);

        assert_eq!(
            derive_pro_dxarc_key(&enc).unwrap(),
            ProDxArcKey::V2WolfCrypt {
                key_string: expected_key.to_vec(),
                pro_key: expected_pro_key,
            }
        );

        // 2) Synthetic Pro v1 GameFile.wolf (`bytes[0] == 0xA0`) roundtrip.
        let mut v1 = vec![0x55u8; 0x5CB8];
        v1[0] = 0xA0;
        v1[4] = 0x37;
        let v1_key = b"V1KEY";
        v1[19] = v1_key.len() as u8;
        let step = 0x58B1usize / v1_key.len();
        for (i, &b) in v1_key.iter().enumerate() {
            v1[30 + i * step] = b;
        }
        let mut rng = MsvcRng::new(u32::from(v1[4]));
        for byte in &mut v1[20..] {
            *byte ^= (rng.next_u15() >> 12) as u8;
        }
        assert_eq!(
            derive_pro_dxarc_key(&v1).unwrap(),
            ProDxArcKey::V1KeyString(v1_key.to_vec())
        );

        // 3) Synthetic Pro ChaCha20 GameFile.wolf (`bytes[0] == 0xF1`) deterministic output.
        let mut cc2 = vec![0u8; 256];
        cc2[0] = 0xF1;
        assert!(matches!(
            derive_pro_dxarc_key(&cc2).unwrap(),
            ProDxArcKey::ChaCha20 { .. }
        ));

        // 4) Synthetic legacy WOLF Pro `GameFile.data` roundtrip.
        let mut gfd = vec![0x42u8; 17_726];
        gfd[..8].copy_from_slice(&[0xE5, 0xED, 0xA1, 0x9C, 0xBA, 0x5F, 0x9A, 0x63]);
        let gfd_key = b"LEGACY-PRO-KEY";
        gfd[9] = gfd_key.len() as u8;
        gfd[10..15].copy_from_slice(b"wolf\0");
        let gfd_step = (17_705usize - 1_000) / gfd_key.len();
        for (i, &b) in gfd_key.iter().enumerate() {
            gfd[20 + i * gfd_step] = b;
        }
        let mut gfd_rng = MsvcRng::new(u32::from(gfd[4]));
        for byte in &mut gfd[10..17_725] {
            *byte ^= (gfd_rng.next_u15() >> 12) as u8;
        }
        gfd[17_725] = 0x91;
        assert_eq!(
            derive_pro_dxarc_key(&gfd).unwrap(),
            ProDxArcKey::V1KeyString(gfd_key.to_vec())
        );
    }

    #[test]
    fn unprotect_database_project_handles_plain_pro_v35_and_pro_v1() {
        // Minimal valid `.project` prefix: type_count=2, name="Map\0" (len=4), field_count=1, f0="ID\0" (len=3).
        let mut plain = Vec::new();
        plain.extend_from_slice(&2u32.to_le_bytes());
        plain.extend_from_slice(&4u32.to_le_bytes());
        plain.extend_from_slice(b"Map\0");
        plain.extend_from_slice(&1u32.to_le_bytes());
        plain.extend_from_slice(&3u32.to_le_bytes());
        plain.extend_from_slice(b"ID\0");

        // Plaintext passes through unchanged.
        assert_eq!(unprotect_database_project(&plain), plain);

        // Pro v3.5 (`seed = 0`) and Pro v1 (`seed = -42i8 as i32 as u32`) roundtrip cleanly.
        for seed_i8 in [0i8, 65i8, -42i8] {
            let mut enc = plain.clone();
            let mut rng = MsvcRng::new(i32::from(seed_i8) as u32);
            for byte in &mut enc {
                *byte ^= rng.next_u15() as u8;
            }
            assert_ne!(enc, plain);
            assert_eq!(unprotect_database_project(&enc), plain);
        }
    }

    #[test]
    fn unprotect_map_data_handles_plain_and_wolf1_stride_obfuscation() {
        // Minimal valid WOLF 1.x v100 `.mps` header with label "なし\0".
        let mut plain = Vec::new();
        plain.extend_from_slice(&[0u8; 10]);
        plain.extend_from_slice(b"WOLFM\0");
        plain.extend_from_slice(&[0u8; 4]);
        plain.extend_from_slice(&100u32.to_le_bytes()); // offset 20: version 100
        plain.push(0x65); // offset 24: WOLF 1.x marker
        plain.extend_from_slice(&5u32.to_le_bytes()); // label len = 5
        plain.extend_from_slice(&[0x82, 0xC8, 0x82, 0xB5, 0x00]); // "なし\0" in CP932
        plain.extend_from_slice(&[0x11, 0x22, 0x33, 0x66]);

        // Plain passthrough (with and without guidelines notice).
        assert_eq!(unprotect_map_data(&plain), plain);
        let mut noticed = ENCRYPTED_GUIDELINES_NOTICE.to_vec();
        noticed.extend_from_slice(&plain);
        assert_eq!(unprotect_map_data(&noticed), plain);

        // WOLF 1.x obfuscated map: random seeds at [0, 3, 9], stride XOR from offset 20.
        let mut obf = plain.clone();
        obf[..20].copy_from_slice(&[
            0x75, 0x14, 0x84, 0x0D, 0x71, 0x69, 0x00, 0x07, 0x00, 0xCB, 0x09, 0x42, 0x13, 0x4B,
            0x7C, 0x07, 0x47, 0x64, 0x38, 0x40,
        ]);
        let seeds = [obf[0], obf[3], obf[9]];
        decrypt_v2_stride(&mut obf, seeds, 20);
        assert_ne!(&obf[20..], &plain[20..]);
        assert_eq!(unprotect_map_data(&obf), plain);
    }
}
