//! Multi-generation WOLF RPG Editor cryptography:
//! - Classic DXArchive v3/v5/v6 12-byte key derivation and cyclic XOR
//! - Standard DXArchive v8 7-byte even/odd IEEE CRC-32 key derivation and cyclic XOR
//! - WolfCrypt v3.31 / v3.50+ key schedule, address obfuscation, and custom AES-128-CTR with random-access seek
//! - WolfChaCha20 stream cipher
//! - Custom WolfSha512 and WOLF BasicData unprotection (v2.0, Pro v1, Pro v3.3, Pro v3.5)
//!
//! Cryptographic algorithms reference MIT-licensed UberWolfLib (`WolfCrypt/*`, Copyright Sinflower).

mod aes;
mod basic_data;
mod pro_key;
mod sha512;
mod wolf_crypt;

pub use aes::{WolfAes, wolf_chacha20_xor};
pub use basic_data::{
    BasicDataKind, unprotect_basic_data, unprotect_database_project, unprotect_map_data,
};
pub use pro_key::{ProDxArcKey, derive_pro_dxarc_key};
pub use sha512::wolf_sha512_hex;
pub use wolf_crypt::{
    aes_body_len, aes_body_len_for_version, crypt_addresses, init_wolf_crypt_key, is_wolf_v35,
    wolf_crypt_xor,
};

#[cfg(test)]
use basic_data::decrypt_v2_stride;
#[cfg(test)]
use pro_key::{Mt19937, WolfProRngData};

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

#[cfg(test)]
mod tests;
