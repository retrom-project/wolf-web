//! WolfCrypt v3.31 / v3.50+ key schedule, address obfuscation, and XOR stream
//! (UberWolfLib MIT `WolfCrypt.hpp`).

use super::{MsvcRng, xorshift32};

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
        let raw_addr = u64::from_le_bytes([
            header[24], header[25], header[26], header[27], header[28], header[29], header[30],
            header[31],
        ]);
        let v = raw_addr ^ mask;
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

fn mix_outer_wolf_crypt_key(
    key: &mut [u8; 768],
    crypt_version: u16,
    mut s3: u8,
    key_string: Option<&[u8]>,
) {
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
                        && ((usize::from(round) + j).is_multiple_of(0x33) || crypt_version >= 0x3FC)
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
        mix_outer_wolf_crypt_key(&mut key, crypt_version, s3, key_string);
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
